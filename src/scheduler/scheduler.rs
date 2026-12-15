use crate::events::{self, Event};
use crate::hypervisor::lifecycle_trait::RuntimeLifecycle;
use crate::models::config;
use crate::models::config::Config;
use crate::models::deployment_event;
use crate::models::deployments::{self, Deployment, DeploymentStatus, EnvValue, Snapshot};
use crate::models::health_check::{HealthCheck, HealthCheckStatus};
use crate::models::health_check_logs;
use crate::models::restart_state;
use crate::models::secret as SecretModel;
use crate::models::security_level::SecurityLevel;
use crate::models::volume::ResolvedMount;
use crate::scheduler::autoscaler::{Autoscaler, Decision};
use crate::scheduler::docker_events::DockerEvent;
use crate::scheduler::health_checker::HealthChecker;
use crate::scheduler::intentional_shutdowns::IntentionalShutdowns;
use crate::scheduler::reconcile;
use crate::scheduler::restart;
use sqlx::SqlitePool;
use std::collections::HashMap;
use std::env;
use std::sync::Arc;
use tokio::sync::mpsc;
use tokio::time::{Duration, Instant, sleep};
use tracing::Instrument as _;

/// Why a secret a deployment references could not be resolved. The message
/// names the secret, never its value. `transient` is set when reading it
/// failed (a database error) rather than finding it missing or unusable, so a
/// retry may succeed on its own.
#[derive(Debug)]
struct Unresolved {
    message: String,
    transient: bool,
}

impl Unresolved {
    fn needs_operator(message: String) -> Self {
        Self {
            message,
            transient: false,
        }
    }

    fn transient(message: String) -> Self {
        Self {
            message,
            transient: true,
        }
    }
}

async fn resolve_environment(
    deployment: &mut Deployment,
    pool: &SqlitePool,
) -> Result<(), Unresolved> {
    let mut resolved = HashMap::new();

    for (key, env_value) in deployment.environment.iter() {
        let value = match env_value {
            EnvValue::Plain(v) => EnvValue::Plain(v.clone()),
            EnvValue::SecretRef { secret_ref } => {
                match SecretModel::find_by_namespace_name(pool, &deployment.namespace, secret_ref)
                    .await
                {
                    Ok(Some(secret)) => match secret.get_decrypted_value() {
                        Ok(v) => EnvValue::Plain(v),
                        Err(e) => {
                            return Err(Unresolved::needs_operator(format!(
                                "Failed to decrypt secret '{}': {}",
                                secret_ref, e
                            )));
                        }
                    },
                    Ok(None) => {
                        return Err(Unresolved::needs_operator(format!(
                            "Secret '{}' not found in namespace '{}'",
                            secret_ref, deployment.namespace
                        )));
                    }
                    Err(e) => {
                        return Err(Unresolved::transient(format!(
                            "Failed to fetch secret '{}': {}",
                            secret_ref, e
                        )));
                    }
                }
            }
        };
        resolved.insert(key.clone(), value);
    }

    deployment.environment = resolved;
    Ok(())
}

/// The size of the boot volume `name` of `namespace`, as the volume declares
/// it, `None` for the size of the image it is filled with. A boot volume no one
/// created is registered as a `block` volume on first use, like a named volume
/// a deployment mounts.
///
/// The start waits when the volume cannot be read, rather than fill it at a
/// size it may not have, and is refused when a volume of that name is not a
/// `block` volume.
async fn boot_volume_size(
    pool: &SqlitePool,
    namespace: &str,
    name: &str,
) -> Result<Option<u64>, reconcile::StartBlocker> {
    let unreadable = |e: sqlx::Error| reconcile::StartBlocker::Unresolved {
        event_reason: "volume_resolution_error",
        message: format!("Failed to read boot volume '{name}': {e}"),
        transient: true,
    };
    crate::models::volumes::register_if_absent(pool, namespace, name, "block")
        .await
        .map_err(unreadable)?;
    let volume = crate::models::volumes::find_by_name(pool, namespace, name)
        .await
        .map_err(unreadable)?
        .ok_or_else(|| reconcile::StartBlocker::Unresolved {
            event_reason: "volume_resolution_error",
            message: format!("Boot volume '{name}' was deleted while being registered"),
            transient: true,
        })?;
    if volume.backend_type != "block" {
        return Err(reconcile::StartBlocker::Unresolved {
            event_reason: "volume_resolution_error",
            message: format!(
                "Volume '{name}' is a {} volume; a VM boots on a block volume",
                volume.backend_type
            ),
            transient: false,
        });
    }
    Ok(volume.size.and_then(|size| u64::try_from(size).ok()))
}

/// Resolve `config.image_pull_secret` into inline registry credentials before
/// the runtime pulls. The named `Secret` (same namespace) holds a Docker
/// `config.json` payload (`dockerconfigjson`); we decrypt it, pick the entry for
/// the image's registry host, and fill `config.server`/`username`/`password` on
/// the deployment. The runtime's existing inline-credentials path then consumes
/// them — so no runtime change and no DB access at pull time, mirroring how
/// `resolve_environment` resolves env `secretRef`s here in the scheduler.
///
/// A no-op when `image_pull_secret` is unset. Errors (secret missing, decrypt
/// failure, no entry for the registry) are returned as a message — never the
/// decrypted value — so the caller can surface them as a deployment event.
async fn resolve_image_pull_secret(
    deployment: &mut Deployment,
    pool: &SqlitePool,
) -> Result<(), Unresolved> {
    let Some(secret_name) = deployment
        .config
        .as_ref()
        .and_then(|c| c.image_pull_secret.clone())
    else {
        return Ok(());
    };

    let payload = match SecretModel::find_by_namespace_name(
        pool,
        &deployment.namespace,
        &secret_name,
    )
    .await
    {
        Ok(Some(secret)) => secret.get_decrypted_value().map_err(|e| {
            Unresolved::needs_operator(format!(
                "Failed to decrypt image_pull_secret '{}': {}",
                secret_name, e
            ))
        })?,
        Ok(None) => {
            return Err(Unresolved::needs_operator(format!(
                "image_pull_secret '{}' not found in namespace '{}'",
                secret_name, deployment.namespace
            )));
        }
        Err(e) => {
            return Err(Unresolved::transient(format!(
                "Failed to fetch image_pull_secret '{}': {}",
                secret_name, e
            )));
        }
    };

    // The payload is a Docker config.json. Reuse the same lookup the host-auth
    // path uses, reading from memory instead of a file on disk.
    let host = crate::runtime::registry_auth::registry_host_for(&deployment.image);
    let (username, password) =
        crate::runtime::registry_auth::resolve_auth_from_payload(&host, &payload).map_err(|e| {
            Unresolved::needs_operator(format!(
                "image_pull_secret '{}' has no usable credential for registry '{}': {}",
                secret_name, host, e
            ))
        })?;

    if let Some(config) = deployment.config.as_mut() {
        config.server = Some(host);
        config.username = Some(username);
        config.password = Some(password);
    }

    Ok(())
}

async fn load_configs(
    pool: &SqlitePool,
    deployment: &Deployment,
) -> Option<HashMap<String, Config>> {
    match config::find_by_namespace(pool, &deployment.namespace).await {
        Ok(configs_vec) => Some(
            configs_vec
                .into_iter()
                .map(|c| (c.name.clone(), c))
                .collect(),
        ),
        Err(e) => {
            error!(
                "Failed to load configs for deployment {}: {}",
                deployment.id, e
            );
            if let Err(e) = deployment_event::log_event(
                pool,
                deployment.id.clone(),
                "error",
                format!("Failed to load configs: {}", e),
                "scheduler",
                Some("config_load_error"),
            )
            .await
            {
                warn!("Failed to log config load error event: {}", e);
            }
            None
        }
    }
}

/// Load only the secrets actually referenced as `type: secret` volumes on
/// this deployment. We avoid loading the full namespace's secret set so a
/// runaway deployment can't accidentally pull plaintext for unrelated
/// secrets into memory.
async fn load_secrets_for_volumes(
    pool: &SqlitePool,
    deployment: &Deployment,
) -> Option<HashMap<String, SecretModel::Secret>> {
    // The volumes field is JSON in the DB row; the same struct is later
    // re-parsed by resolve_volumes. Tolerate a parse error here by
    // returning an empty map — resolve_volumes will surface a clearer error.
    let volumes: Vec<crate::api::dto::deployment::DeploymentVolume> =
        serde_json::from_str(&deployment.volumes).unwrap_or_default();

    let mut secrets = HashMap::new();
    for volume in volumes.iter().filter(|v| v.r#type == "secret") {
        let name = match volume.source.as_ref() {
            Some(n) => n,
            None => continue, // resolve_volumes will report the missing source
        };

        if secrets.contains_key(name) {
            continue;
        }

        match SecretModel::find_by_namespace_name(pool, &deployment.namespace, name).await {
            Ok(Some(secret)) => {
                secrets.insert(name.clone(), secret);
            }
            Ok(None) => {
                // Don't fail here — let resolve_volumes produce the canonical
                // "Secret 'X' not found" error so the message format matches
                // what configs do.
            }
            Err(e) => {
                error!(
                    "Failed to load secret '{}' for deployment {}: {}",
                    name, deployment.id, e
                );
                if let Err(log_err) = deployment_event::log_event(
                    pool,
                    deployment.id.clone(),
                    "error",
                    format!("Failed to load secret '{}': {}", name, e),
                    "scheduler",
                    Some("secret_load_error"),
                )
                .await
                {
                    warn!("Failed to log secret load error event: {}", log_err);
                }
                return None;
            }
        }
    }
    Some(secrets)
}

/// The deployment with its `secretRef` environment values resolved, or why
/// they could not be: a message naming the secret, never its value.
async fn prepare_deployment(
    pool: &SqlitePool,
    deployment: &Deployment,
) -> Result<Deployment, Unresolved> {
    let mut resolved = deployment.clone();
    resolve_environment(&mut resolved, pool)
        .await
        .map_err(|e| Unresolved {
            message: format!("Failed to resolve secrets: {}", e.message),
            transient: e.transient,
        })?;
    Ok(resolved)
}

/// Remove every instance of a deleted deployment. Bounded like a reconcile
/// pass.
#[tracing::instrument(
    name = "scheduler.teardown",
    skip_all,
    fields(
        otel.kind = "internal",
        deployment.id = %deployment.id,
        deployment.namespace = %deployment.namespace,
        deployment.name = %deployment.name,
    )
)]
async fn teardown_runtime(
    pool: &SqlitePool,
    deployment: &Deployment,
    apply_timeout: Duration,
    apply_timeout_secs: u64,
    runtime: &dyn RuntimeLifecycle,
) -> Option<Deployment> {
    let mut result = deployment.clone();
    match tokio::time::timeout(apply_timeout, runtime.teardown(&mut result)).await {
        Ok(Ok(())) => Some(result),
        Ok(Err(e)) => {
            // Kept as deleted, and torn down again next cycle.
            error!("Failed to tear down deployment {}: {}", deployment.id, e);
            None
        }
        Err(_) => {
            log_apply_timeout(pool, &deployment.id, apply_timeout_secs).await;
            None
        }
    }
}

/// Whether a deleted deployment may still have instances after its teardown:
/// the teardown failed or timed out (`None`), or left instances behind.
fn still_holds_instances(torn_down: Option<&Deployment>) -> bool {
    torn_down.is_none_or(|deployment| !deployment.instances.is_empty())
}

async fn log_apply_timeout(pool: &SqlitePool, deployment_id: &str, apply_timeout_secs: u64) {
    error!("runtime apply timed out for deployment {}", deployment_id);
    if let Err(e) = deployment_event::log_event(
        pool,
        deployment_id.to_string(),
        "error",
        format!(
            "Scheduler apply timed out after {} seconds",
            apply_timeout_secs
        ),
        "scheduler",
        Some("apply_timeout"),
    )
    .await
    {
        warn!("Failed to log apply timeout event: {}", e);
    }
}

/// Reconcile a deployment: observe its instances, apply the restart policy and
/// start or stop instances. Bounded by `apply_timeout`, so a runtime that hangs
/// cannot stall the whole scheduler.
//
// The pass covers the image pull and the instance start, the steps whose
// wall-clock dominates a rollout: its span answers "is the delay the pull or
// the boot?" from the trace.
#[tracing::instrument(
    name = "scheduler.reconcile",
    skip_all,
    fields(
        otel.kind = "internal",
        deployment.id = %resolved.id,
        deployment.namespace = %resolved.namespace,
        deployment.name = %resolved.name,
        deployment.status = %resolved.status,
    )
)]
#[allow(clippy::too_many_arguments)]
async fn reconcile_driven(
    pool: &SqlitePool,
    driver: &dyn crate::hypervisor::instance_driver::InstanceDriver,
    policy: &restart::RestartPolicy,
    resolved: Deployment,
    resolved_mounts: Vec<ResolvedMount>,
    start_blocker: Option<&reconcile::StartBlocker>,
    state: &mut restart_state::RestartState,
    apply_timeout: Duration,
    apply_timeout_secs: u64,
    rng: &mut rand::rngs::StdRng,
) -> Option<Deployment> {
    let id = resolved.id.clone();
    let kind = resolved.workload_kind();
    let pass = reconcile::reconcile(
        driver,
        policy,
        kind,
        resolved,
        &resolved_mounts,
        start_blocker,
        state,
        chrono::Utc::now(),
        rng,
    );
    match tokio::time::timeout(apply_timeout, pass).await {
        Ok(result) => Some(result),
        Err(_) => {
            log_apply_timeout(pool, &id, apply_timeout_secs).await;
            None
        }
    }
}

/// Persist the change a cycle made to `restart_count`, through targeted
/// statements rather than the blind full-row write back: two paths touching
/// the counter must never clobber each other. Returns the persisted value.
async fn persist_restart_count(pool: &SqlitePool, id: &str, before: u32, after: u32) -> u32 {
    let result = if after < before {
        // Reset, possibly followed by new failures in the same cycle.
        match deployments::reset_restart_count(pool, id).await {
            Ok(()) if after > 0 => deployments::increment_restart_count(pool, id, after).await,
            Ok(()) => Ok(0),
            Err(e) => Err(e),
        }
    } else if after > before {
        deployments::increment_restart_count(pool, id, after - before).await
    } else {
        return after;
    };
    match result {
        Ok(persisted) => persisted,
        Err(e) => {
            error!(
                "Failed to persist restart_count for deployment {}: {}",
                id, e
            );
            after
        }
    }
}

async fn persist_pending_events(pool: &SqlitePool, deployment: &mut Deployment) {
    for event in &deployment.pending_events {
        if let Err(e) = deployment_event::create_event(pool, event).await {
            warn!(
                "Failed to persist runtime event for deployment {}: {}",
                deployment.id, e
            );
        }

        // Mirror runtime events to subscribers. The runtime can't publish (it
        // has no pool), so we do it here as the events are persisted.
        match event.reason.as_deref() {
            // Scale changes.
            Some("scale_up") => {
                events::publish(
                    pool,
                    Event::deployment_scaled(deployment, "up", deployment.instances.len()),
                )
                .await;
            }
            Some("scale_down") => {
                events::publish(
                    pool,
                    Event::deployment_scaled(deployment, "down", deployment.instances.len()),
                )
                .await;
            }
            // Runtime failures: only those that classify as a runtime error
            // (image pull, container creation, resources, …). Other error-level
            // events — e.g. health_check_alert — are not deployment.error.
            Some(reason) => {
                if let Some(category) = events::error_category(reason) {
                    events::publish(
                        pool,
                        Event::deployment_error(deployment, reason, category, &event.message),
                    )
                    .await;
                }
            }
            None => {}
        }
    }
    deployment.pending_events.clear();
}

async fn schedule_cleanup(
    pool: &SqlitePool,
    deployment: &mut Deployment,
    deleted: &mut Vec<String>,
) {
    if deployment.status == DeploymentStatus::Deleted && deployment.instances.is_empty() {
        info!("Marking deployment {} for cleanup", deployment.id);
        if let Err(e) = deployment_event::log_event(
            pool,
            deployment.id.clone(),
            "info",
            "Deployment marked for cleanup - all containers stopped".to_string(),
            "scheduler",
            Some("cleanup_scheduled"),
        )
        .await
        {
            warn!(
                "Failed to log cleanup event for deployment {}: {}",
                deployment.id, e
            );
        }
        deleted.push(deployment.id.clone());
    }
}

/// Emit the `progressing -> running` `state_transition` event, but only once
/// the status that survives the whole cycle (after the readiness gate) is really
/// `running`. Called at the end of the cycle, after `gate_running_on_readiness`
/// — never before — so the event never lies: a deployment the gate holds back
/// in `progressing` produces no event, matching the lifecycle contract that a
/// `status_changed` event fires only when a tick lands on a *different* status.
async fn log_running_transition(
    pool: &SqlitePool,
    old_status: DeploymentStatus,
    deployment: &Deployment,
) {
    if old_status != DeploymentStatus::Progressing || deployment.status != DeploymentStatus::Running
    {
        return;
    }

    if let Err(e) = deployment_event::log_event(
        pool,
        deployment.id.clone(),
        "info",
        format!(
            "Status changed from progressing to running ({} instances)",
            deployment.instances.len()
        ),
        "scheduler",
        Some("state_transition"),
    )
    .await
    {
        warn!(
            "Failed to log state transition event for deployment {}: {}",
            deployment.id, e
        );
    }
}

/// Publish a `deployment.status_changed` event when a reconciliation cycle
/// moved the deployment to a different status, or reason. Called after the row
/// is persisted (and after the readiness gate has had its say on the final
/// status) so a subscriber that immediately queries Ring sees the same state.
/// Best-effort: enqueue failures are swallowed inside `events::publish`.
async fn publish_status_change(pool: &SqlitePool, old: &Snapshot, deployment: &Deployment) {
    if deployment.condition() != old.condition {
        events::publish(pool, Event::deployment_status_changed(deployment, old)).await;
    }
}

/// Returns the instances a failed liveness check removed, with the end of
/// their output read before the removal took it away.
async fn run_health_checks(
    pool: &SqlitePool,
    deployment: &mut Deployment,
    old_status: DeploymentStatus,
    health_checker: &HealthChecker,
    runtime: &dyn RuntimeLifecycle,
) -> Vec<restart_state::Termination> {
    // Health checks run in `running` (full set, drives `on_failure`) and, for
    // readiness gating, in `progressing` (readiness-only, record-only — see
    // `HealthChecker::execute_checks`). `execute_checks` enforces the
    // readiness-only / no-action rules while progressing; here we just let the
    // call through for both statuses. Jobs never gate, so skip them while
    // progressing.
    let runnable = match deployment.status {
        DeploymentStatus::Running => true,
        DeploymentStatus::Progressing => deployment.kind != "job",
        _ => false,
    };
    if !runnable || deployment.health_checks.is_empty() {
        return Vec::new();
    }

    debug!("Executing health checks for deployment {}", deployment.id);

    let outcome = health_checker
        .execute_checks(deployment, old_status, runtime)
        .await;

    for result in &outcome.results {
        health_checker.store_result(result).await;
    }

    for event in &outcome.events {
        if let Err(e) = deployment_event::create_event(pool, event).await {
            warn!(
                "Failed to persist health check event for deployment {}: {}",
                deployment.id, e
            );
        }
    }

    // Mirror each on_failure action to subscribers as a
    // `deployment.health_check_failed` webhook (structured: instance + action
    // + detail), alongside the human-readable internal events persisted above.
    for failure in &outcome.health_check_failures {
        events::publish(
            pool,
            Event::deployment_health_check_failed(
                deployment,
                &failure.instance_id,
                failure.action,
                &failure.message,
            ),
        )
        .await;
    }

    if let Some(new_status) = outcome.proposed_status {
        deployment.set_status(new_status);
    }

    let mut removed = Vec::new();
    for instance_id in &outcome.instances_to_remove {
        let tail = restart_state::LOGS_TAIL_LINES.to_string();
        let lines: Vec<String> = runtime
            .get_logs(&deployment.id, Some(&tail), None, Some(instance_id))
            .await
            .into_iter()
            .map(|log| log.message)
            .collect();
        // An instance the runtime refused to remove is still there, still
        // serving: forgetting it would count a restart that did not happen,
        // with the failure counter already reset. Kept and retried instead.
        if !runtime.remove_instance(instance_id.clone()).await {
            warn!(
                "Deployment {}: could not remove instance {} after its health check failed, will retry",
                deployment.id, instance_id
            );
            continue;
        }
        deployment.instances.retain(|id| id != instance_id);
        removed.push(restart_state::Termination {
            instance_id: instance_id.clone(),
            exit_code: None,
            finished_at: chrono::Utc::now(),
            started: true,
            logs_tail: restart_state::logs_tail(&lines),
        });
    }
    removed
}

/// Pick the instance `restart_interval` should replace this cycle: the oldest,
/// once it is at least `interval` old.
///
/// Nothing is picked while any instance is younger than `settle`: the last one
/// replaced is still coming up, and replacing another meanwhile could leave no
/// instance serving. One instance per cycle, then, and only once its
/// predecessor has settled.
fn pick_aged_instance(
    ages: &[(String, Duration)],
    interval: Duration,
    settle: Duration,
) -> Option<(String, Duration)> {
    if ages.iter().any(|(_, age)| *age < settle) {
        return None;
    }
    ages.iter()
        .max_by_key(|(_, age)| *age)
        .filter(|(_, age)| *age >= interval)
        .cloned()
}

/// Replace at most one instance of `deployment` that outlived its
/// `config.restart_interval`. The instance is removed the way a failed health
/// check removes one, so it does not count toward `restart_count`, and the
/// next cycle creates its replacement.
///
/// Nothing is replaced unless the deployment is steady: a running worker
/// outside any rolling update (`in_rollout`), at full strength with the same
/// instances as at the end of the previous cycle (`last_instances`, so not
/// while the runtime is scaling it or replacing a crashed instance), and with
/// no failed health check since its youngest instance started.
async fn replace_aged_instance(
    pool: &SqlitePool,
    deployment: &mut Deployment,
    in_rollout: bool,
    last_instances: &mut HashMap<String, Vec<String>>,
    runtime: &dyn RuntimeLifecycle,
) {
    let Some(interval) = deployment
        .config
        .as_ref()
        .and_then(|c| c.restart_interval.as_deref())
        .and_then(|raw| deployments::parse_interval(raw).ok())
    else {
        last_instances.remove(&deployment.id);
        return;
    };

    let mut current = deployment.instances.clone();
    current.sort();
    let unchanged = last_instances.get(&deployment.id) == Some(&current);
    last_instances.insert(deployment.id.clone(), current);

    if deployment.kind != "worker"
        || deployment.status != DeploymentStatus::Running
        || in_rollout
        || !unchanged
        || (deployment.instances.len() as u32) < deployment.target_replicas()
    {
        return;
    }

    let now = chrono::Utc::now();
    let mut ages = Vec::with_capacity(deployment.instances.len());
    let mut youngest: Option<(String, chrono::DateTime<chrono::Utc>)> = None;
    for instance_id in &deployment.instances {
        // An age the runtime cannot tell: decide nothing rather than guess.
        let Some(started_at) = runtime.instance_started_at(instance_id).await else {
            return;
        };
        if youngest
            .as_ref()
            .is_none_or(|(_, start)| started_at > *start)
        {
            youngest = Some((instance_id.clone(), started_at));
        }
        ages.push((
            instance_id.clone(),
            (now - started_at).to_std().unwrap_or_default(),
        ));
    }

    let Some((instance_id, age)) =
        pick_aged_instance(&ages, interval, min_healthy_time_for(deployment))
    else {
        return;
    };

    if let Some((youngest_id, since)) = &youngest
        && !healthy_since(pool, deployment, youngest_id, *since).await
    {
        debug!(
            "Deployment {}: not replacing {} yet, its instances have not all proven healthy",
            deployment.id, instance_id
        );
        return;
    }

    info!(
        "Deployment {}: replacing instance {} after {}s (restart_interval)",
        deployment.id,
        instance_id,
        age.as_secs()
    );
    if !runtime.remove_instance(instance_id.clone()).await {
        deployment.emit_event(
            "warning",
            format!(
                "Could not remove instance {} for its restart_interval; it keeps running",
                &instance_id[..instance_id.len().min(12)]
            ),
            "scheduler",
            Some("scheduled_restart"),
        );
        return;
    }
    deployment.instances.retain(|id| id != &instance_id);
    let mut remaining = deployment.instances.clone();
    remaining.sort();
    last_instances.insert(deployment.id.clone(), remaining);
    deployment.emit_event(
        "info",
        format!(
            "Replaced instance {} after {} of uptime (restart_interval {})",
            &instance_id[..instance_id.len().min(12)],
            format_age(age),
            deployment
                .config
                .as_ref()
                .and_then(|c| c.restart_interval.as_deref())
                .unwrap_or_default()
        ),
        "scheduler",
        Some("scheduled_restart"),
    );
}

/// Whether the health checks of `deployment` vouch for its instances since
/// `since`, when its youngest instance (`youngest_id`) started: no failure
/// recorded since then for an instance still running and, when the deployment
/// has readiness checks, at least one success for the youngest one.
///
/// A failure from an instance that is gone (the one just replaced, failing on
/// its way out) does not count. A failure stored without its instance, from
/// before instances were recorded, counts for all of them.
async fn healthy_since(
    pool: &SqlitePool,
    deployment: &Deployment,
    youngest_id: &str,
    since: chrono::DateTime<chrono::Utc>,
) -> bool {
    if deployment.health_checks.is_empty() {
        return true;
    }
    let Ok(records) =
        health_check_logs::find_by_deployment(pool, deployment.id.clone(), Some(500)).await
    else {
        return false;
    };

    let mut youngest_proven = false;
    for record in records {
        let Ok(finished_at) = chrono::DateTime::parse_from_rfc3339(&record.finished_at) else {
            continue;
        };
        if finished_at < since {
            continue;
        }
        let instance = record.instance_id.as_deref();
        if record.status != "success" {
            if instance.is_none_or(|id| deployment.instances.iter().any(|i| i == id)) {
                return false;
            }
        } else if instance == Some(youngest_id) {
            youngest_proven = true;
        }
    }

    youngest_proven || !deployment.health_checks.iter().any(|hc| hc.is_readiness())
}

fn format_age(age: Duration) -> String {
    let secs = age.as_secs();
    format!("{}h{:02}m", secs / 3600, (secs % 3600) / 60)
}

/// Store the outcome of this cycle for `deployment` and announce its status
/// change. A deployment deleted through the API during the cycle refuses the
/// write; nothing is announced then, since it never took that status.
///
/// A cycle that changed none of the stored columns writes nothing, so
/// `updated_at` keeps the time of the last change rather than of the last
/// cycle. Skipping loses nothing: the only other writer of these columns marks
/// the deployment deleted, and the write would have been refused then.
///
/// False when the write failed: the database still holds what the cycle
/// started from, not what it decided.
async fn write_back(pool: &SqlitePool, old: &Snapshot, deployment: &Deployment) -> bool {
    if deployment.stored() == old.stored {
        return true;
    }
    match deployments::update(pool, deployment).await {
        Ok(true) => publish_status_change(pool, old, deployment).await,
        Ok(false) => info!(
            "Deployment {} was deleted during the scheduler cycle, its {} status was not stored",
            deployment.id, deployment.status
        ),
        Err(e) => {
            error!("Failed to update deployment {}: {}", deployment.id, e);
            return false;
        }
    }
    true
}

/// Store the pass, then retire the instances of a job it finished. Retired
/// first, a crash before the write would leave nothing saying the job ran, and
/// it would run again on restart; this way the worst a crash leaves is a
/// finished job's instance still on the host. A write that failed retires
/// nothing either: the instance keeps being reported ended, and the next
/// cycle finishes the job again.
async fn write_back_then_retire(
    pool: &SqlitePool,
    old: &Snapshot,
    deployment: &mut Deployment,
    runtime: &dyn RuntimeLifecycle,
) {
    if !write_back(pool, old, deployment).await {
        return;
    }
    for instance_id in std::mem::take(&mut deployment.pending_retire) {
        runtime.retire_instance(&instance_id).await;
    }
}

async fn release_namespaces(
    pool: &SqlitePool,
    runtimes: &HashMap<String, Arc<dyn RuntimeLifecycle>>,
) {
    match deployments::active_namespaces(pool).await {
        Ok(active) => {
            for runtime in runtimes.values() {
                runtime.release_namespaces(&active).await;
            }
        }
        Err(e) => error!("Failed to list the namespaces in use: {}", e),
    }
}

async fn cleanup_deleted(pool: &SqlitePool, deleted: Vec<String>) {
    if deleted.is_empty() {
        return;
    }

    info!("Cleaning up {} deployments", deleted.len());

    for id in &deleted {
        if let Ok(count) = deployment_event::delete_by_deployment_id(pool, id).await {
            debug!("Deleted {} events for deployment {}", count, id);
        }
        if let Ok(count) = health_check_logs::delete_by_deployment_id(pool, id).await {
            debug!("Deleted {} health checks for deployment {}", count, id);
        }
    }

    if let Err(e) = deployments::delete_batch(pool, deleted).await {
        error!("Failed to delete deployments: {}", e);
    }
}

/// Built-in anti-flap window when the manifest doesn't override it. Mirrors
/// Nomad's `min_healthy_time` default. Override per readiness HC via the
/// `min_healthy_time` field on the check; the scheduler takes the maximum
/// across readiness checks so the most-cautious wins.
const DEFAULT_MIN_HEALTHY_TIME: Duration = Duration::from_secs(10);

/// Resolve the anti-flap window for a deployment: take the max of the
/// per-HC `min_healthy_time` (parsed via `HealthCheck::parse_duration`)
/// across readiness checks. Falls back to `DEFAULT_MIN_HEALTHY_TIME` when
/// nothing is set. Malformed values are logged at warn and ignored — the
/// rollout shouldn't stall just because someone typo'd a duration.
fn min_healthy_time_for(child: &Deployment) -> Duration {
    let mut window = DEFAULT_MIN_HEALTHY_TIME;
    let mut overridden = false;

    for hc in child.health_checks.iter().filter(|hc| hc.is_readiness()) {
        if let Some(raw) = hc.min_healthy_time() {
            match HealthCheck::parse_duration(raw) {
                Ok(d) => {
                    if !overridden || d > window {
                        window = d;
                    }
                    overridden = true;
                }
                Err(e) => {
                    warn!(
                        "Invalid min_healthy_time '{}' on readiness HC for deployment {}: {} — using default",
                        raw, child.id, e
                    );
                }
            }
        }
    }

    window
}

/// Resolve the build/boot grace period for a deployment: the max of the per-HC
/// `start_period` across readiness checks. Zero when nothing is set. Malformed
/// values are logged at warn and ignored — a typo'd duration shouldn't shorten
/// the grace to zero and fail a healthy slow-building app.
///
/// This is the window during which a readiness probe is expected to fail (the
/// app is still building / booting and not serving yet), so the readiness
/// deadline only starts counting *after* it.
fn start_period_for(child: &Deployment) -> Duration {
    let mut window = Duration::ZERO;

    for hc in child.health_checks.iter().filter(|hc| hc.is_readiness()) {
        if let Some(raw) = hc.start_period() {
            match HealthCheck::parse_duration(raw) {
                Ok(d) => {
                    if d > window {
                        window = d;
                    }
                }
                Err(e) => {
                    warn!(
                        "Invalid start_period '{}' on readiness HC for deployment {}: {} — ignoring",
                        raw, child.id, e
                    );
                }
            }
        }
    }

    window
}

/// True when the child has been alive longer than the rollout deadline.
///
/// Used as a safety valve: if a child's readiness probe never turns green, the
/// parent would otherwise stay up forever. After this deadline we force the
/// drain so a broken probe can't pin two instances indefinitely. Configurable
/// via RING_ROLLOUT_DEADLINE (seconds, default 600). A child with an
/// unparseable created_at is treated as not-yet-expired (fail safe: never force
/// a drain on bad data).
///
/// The deadline starts counting only *after* the readiness checks' grace period
/// (`start_period`), not at `created_at`. A runtime that builds at boot (e.g.
/// `bun run build` behind Caddy) legitimately fails readiness for the whole
/// build; without honouring the grace, a short `RING_ROLLOUT_DEADLINE` fails a
/// healthy app the instant its build outlasts the deadline. The effective
/// budget is therefore `start_period + RING_ROLLOUT_DEADLINE`.
fn rollout_deadline_exceeded(child: &Deployment) -> bool {
    let deadline_secs = rollout_deadline_secs() as i64;

    // Ring stores timestamps as `Utc::now().to_string()`, e.g.
    // "2026-05-30 20:07:20.341309196 UTC" — a space (not `T`) and a trailing
    // ` UTC` zone *name*, which chrono's RFC3339/strptime parsers reject. Strip
    // the zone name and parse the naive datetime; every Ring timestamp is UTC.
    let trimmed = child.created_at.trim_end_matches(" UTC").trim();
    let created = match chrono::NaiveDateTime::parse_from_str(trimmed, "%Y-%m-%d %H:%M:%S%.f") {
        Ok(dt) => dt.and_utc(),
        Err(_) => return false,
    };

    let grace_secs = start_period_for(child).as_secs() as i64;

    (chrono::Utc::now() - created).num_seconds() >= grace_secs + deadline_secs
}

/// Evaluate the readiness state of a deployment from its recorded health-check
/// results. The single source of truth for "are this deployment's readiness
/// checks green?", shared by the rolling-update drain gate
/// ([`is_ready_to_drain`]) and the status gate ([`gate_running_on_readiness`]).
///
/// Returns [`ReadinessDecision::NotConfigured`] when no `readiness: true` check
/// is declared (callers fall back to legacy behaviour), and holds the rollout
/// (`PendingNoResult` / `PendingMinHealthyTime` / `Failing`) on any DB error so
/// a transient read failure never falsely reports "ready".
async fn readiness_decision(
    pool: &SqlitePool,
    deployment: &Deployment,
) -> crate::models::health_check::ReadinessDecision {
    use crate::models::health_check::{ReadinessDecision, evaluate_readiness};

    let expected = deployment
        .health_checks
        .iter()
        .filter(|hc| hc.is_readiness())
        .count();

    if expected == 0 {
        return ReadinessDecision::NotConfigured;
    }

    let child = deployment;

    // Readiness is per instance and per check: every running instance must
    // pass every readiness check. Keyed by `check_type`, two checks of the
    // same type shared one result and the gate never opened, and one ready
    // instance stood for another that had not been probed yet.
    if child.instances.is_empty() {
        return ReadinessDecision::PendingNoResult;
    }
    let readiness_indices: Vec<u32> = child
        .health_checks
        .iter()
        .enumerate()
        .filter(|(_, hc)| hc.is_readiness())
        .filter_map(|(i, _)| u32::try_from(i).ok())
        .collect();
    let expected = readiness_indices.len() * child.instances.len();

    let states = match health_check_logs::find_check_states(pool, &child.id).await {
        Ok(states) => states,
        Err(e) => {
            warn!(
                "Failed to load readiness check results for deployment {}: {} — holding",
                child.id, e
            );
            return ReadinessDecision::PendingNoResult;
        }
    };

    let parse = |at: &str| {
        chrono::DateTime::parse_from_rfc3339(at)
            .ok()
            .map(|t| t.with_timezone(&chrono::Utc))
    };
    let mut filtered: Vec<(HealthCheckStatus, chrono::DateTime<chrono::Utc>)> = Vec::new();
    for instance_id in &child.instances {
        for index in &readiness_indices {
            let Some(state) = states
                .iter()
                .find(|s| &s.instance_id == instance_id && s.check_index == *index)
            else {
                continue; // no result yet: one short of `expected`
            };
            let entry = match (state.latest_status.as_str(), &state.ready_since) {
                // Anchored to the start of the run of successes (stable).
                ("success", Some(since)) => parse(since).map(|t| (HealthCheckStatus::Success, t)),
                ("timeout", _) => {
                    parse(&state.latest_finished_at).map(|t| (HealthCheckStatus::Timeout, t))
                }
                _ => parse(&state.latest_finished_at).map(|t| (HealthCheckStatus::Failed, t)),
            };
            if let Some(entry) = entry {
                filtered.push(entry);
            }
        }
    }

    let min_healthy_time = min_healthy_time_for(child);
    evaluate_readiness(expected, &filtered, chrono::Utc::now(), min_healthy_time)
}

/// True when the child either has no readiness HC at all (legacy behaviour)
/// or all of its readiness HCs have been green for the configured anti-flap
/// window. Thin wrapper over [`readiness_decision`].
async fn is_ready_to_drain(pool: &SqlitePool, child: &Deployment) -> bool {
    use crate::models::health_check::ReadinessDecision;

    match readiness_decision(pool, child).await {
        ReadinessDecision::Ready | ReadinessDecision::NotConfigured => true,
        ReadinessDecision::PendingNoResult => {
            debug!(
                "Rolling update on hold for {}: still waiting for first readiness check result",
                child.id
            );
            false
        }
        ReadinessDecision::PendingMinHealthyTime { remaining } => {
            debug!(
                "Rolling update on hold for {}: readiness green but need {:?} more in the anti-flap window",
                child.id, remaining
            );
            false
        }
        ReadinessDecision::Failing => {
            debug!(
                "Rolling update on hold for {}: at least one readiness check is failing",
                child.id
            );
            false
        }
    }
}

/// Gate the `progressing → running` transition on readiness.
///
/// The reconcile pass flips a deployment to `running` once its new instance is
/// seen still running on the next pass. That only means "the process stayed
/// up" — not "the app is ready". When a deployment declares any
/// `readiness: true` check, we hold it in `progressing` until those checks are
/// green (readiness probes run while progressing, record-only — see
/// `HealthChecker::execute_checks`), so `running` means *really ready* and the
/// `deployment.status_changed → running` event is trustworthy.
///
/// Called right after `run_health_checks`, before `handle_rolling_update`, so
/// the revert is what gets persisted this cycle — the reconcile pass
/// re-proposes `running` next tick and we re-decide, converging without ever
/// persisting a premature `running`.
///
/// Scope: only acts when the deployment *just* moved `progressing → running`
/// this cycle (`old_status == Progressing`), never on an already-established
/// `running` (that's the liveness checks' job, not the gate's — avoids
/// flapping). Jobs are exempt: they go straight to `completed`/`failed`.
///
/// Returns whether a *simple* deployment (no `parent_id`) blew past its
/// readiness deadline ([`readiness_deadline_exceeded`]): the caller then
/// removes its instances and counts the failure, so they are recreated on the
/// backoff curve. A rolling-update *child* is left alone here — its deadline
/// is the forced drain in `handle_rolling_update`, which keeps the old version
/// serving.
async fn gate_running_on_readiness(
    pool: &SqlitePool,
    old_status: DeploymentStatus,
    deployment: &mut Deployment,
    running_since: Option<chrono::DateTime<chrono::Utc>>,
) -> bool {
    use crate::models::health_check::ReadinessDecision;

    // Only gate a fresh progressing → running transition. Jobs never gate.
    if old_status != DeploymentStatus::Progressing
        || deployment.status != DeploymentStatus::Running
        || deployment.kind == "job"
    {
        return false;
    }

    match readiness_decision(pool, deployment).await {
        // No readiness HC, or readiness is green for long enough — let running
        // stand.
        ReadinessDecision::NotConfigured | ReadinessDecision::Ready => false,
        // Readiness not (yet) green: hold in progressing, unless a simple
        // deployment has blown past the deadline.
        ReadinessDecision::PendingNoResult
        | ReadinessDecision::PendingMinHealthyTime { .. }
        | ReadinessDecision::Failing => {
            deployment.set_status(DeploymentStatus::Progressing);
            if deployment.parent_id.is_none()
                && readiness_deadline_exceeded(deployment, running_since, chrono::Utc::now())
            {
                warn!(
                    "Deployment {} never became ready before the deadline — recreating its instances (check its readiness probe)",
                    deployment.id
                );
                return true;
            }
            debug!(
                "Deployment {} held in progressing: readiness not green yet",
                deployment.id
            );
            false
        }
    }
}

/// True when the instances of a deployment have been up longer than the
/// readiness deadline without becoming ready: `start_period` plus
/// `RING_ROLLOUT_DEADLINE` (seconds, default 600), the same knob as the
/// rolling-update drain — mirrors Kubernetes `progressDeadlineSeconds`.
///
/// Counted from `running_since`, the start of the current run, not from the
/// deployment's creation: instances recreated after a timeout get the whole
/// deadline again, instead of being removed as soon as they come up.
fn readiness_deadline_exceeded(
    deployment: &Deployment,
    running_since: Option<chrono::DateTime<chrono::Utc>>,
    now: chrono::DateTime<chrono::Utc>,
) -> bool {
    let Some(since) = running_since else {
        return false;
    };
    let deadline = start_period_for(deployment) + Duration::from_secs(rollout_deadline_secs());
    (now - since).to_std().is_ok_and(|up| up >= deadline)
}

/// `RING_ROLLOUT_DEADLINE`, in seconds: 600 when unset or invalid.
fn rollout_deadline_secs() -> u64 {
    std::env::var("RING_ROLLOUT_DEADLINE")
        .ok()
        .and_then(|v| v.parse().ok())
        .filter(|&v| v > 0)
        .unwrap_or(600)
}

/// Handle rolling update coordination for deployments that have a `parent_id`.
///
/// Called after the reconcile pass + `run_health_checks` for each child deployment.
/// - If the child is `Running` (healthy): remove one instance from the parent.
///   When the parent reaches 0 instances, mark it as `Deleted` and clear `parent_id`.
/// - If the child is `failed`: stop the rollout — parent containers keep running.
async fn handle_rolling_update(
    pool: &SqlitePool,
    child: &mut Deployment,
    deleted: &mut Vec<String>,
    runtime: &dyn RuntimeLifecycle,
) {
    let parent_id = match &child.parent_id {
        Some(id) => id.clone(),
        None => return,
    };

    // If child failed health checks, stop the rollout — leave parent alone.
    if matches!(
        child.status,
        DeploymentStatus::Failed | DeploymentStatus::Deleted
    ) {
        warn!(
            "Rolling update failed for deployment {} (parent: {}): child health checks failed",
            child.id, parent_id
        );
        if let Err(e) = deployment_event::log_event(
            pool,
            child.id.clone(),
            "error",
            format!("Rolling update failed: health checks did not pass. Parent deployment {} is still running.", parent_id),
            "scheduler",
            Some("rolling_update_failed"),
        )
        .await
        {
            warn!("Failed to log rolling update failure event: {}", e);
        }
        events::publish(
            pool,
            Event::deployment_rolling_update(child, &parent_id, "failed", None),
        )
        .await;
        return;
    }

    // Only proceed when the child has at least one running instance.
    if child.status != DeploymentStatus::Running || child.instances.is_empty() {
        return;
    }

    // Readiness gate. If the child declares any HC with `readiness: true`,
    // we hold off on draining the parent until those checks have been
    // green for at least `min_healthy_time`. Deployments without any
    // readiness HC keep the legacy behaviour (drain on `Running`) so this
    // change is fully opt-in for existing manifests.
    //
    // Deadline guard: a child whose readiness probe never turns green would
    // otherwise pin the parent forever — leaving two instances running
    // indefinitely (e.g. a broken probe). Once the child has been alive past
    // RING_ROLLOUT_DEADLINE (default 600s), force the drain: the child is
    // serving traffic regardless, so one instance is strictly better than a
    // stuck pair. Operators still get a warning + event to fix the probe.
    //
    // Not when the child's readiness is failing, though: the child reaches
    // `running` only through the readiness gate, so a failing check here
    // means it was ready once and broke since. Draining then would replace a
    // working version with a broken one; the parent keeps serving instead.
    if !is_ready_to_drain(pool, child).await {
        if matches!(
            readiness_decision(pool, child).await,
            crate::models::health_check::ReadinessDecision::Failing
        ) {
            warn!(
                "Rolling update: child {} is failing its readiness check, keeping parent {} serving",
                child.id, parent_id
            );
            return;
        }
        if rollout_deadline_exceeded(child) {
            warn!(
                "Rolling update: child {} still not ready after deadline — forcing parent drain to avoid a stuck duplicate (check its readiness probe)",
                child.id
            );
            let _ = deployment_event::log_event(
                pool,
                child.id.clone(),
                "warning",
                "Rolling update: readiness never turned green before the deadline; draining the previous deployment anyway to avoid running two instances. Check the readiness health check.".to_string(),
                "scheduler",
                Some("rolling_update_deadline_forced"),
            )
            .await;
        } else {
            return;
        }
    }

    // Load the parent deployment.
    let mut parent = match deployments::find(pool, &parent_id).await {
        Ok(Some(d)) => d,
        Ok(None) => {
            // Parent is already gone — just clear parent_id on the child.
            info!(
                "Rolling update: parent {} no longer exists, clearing parent_id on child {}",
                parent_id, child.id
            );
            child.parent_id = None;
            return;
        }
        Err(e) => {
            error!("Failed to load parent deployment {}: {}", parent_id, e);
            return;
        }
    };

    // Refresh the parent's instance list. Deliberately `all`, not `active`: the
    // drain below is what releases each instance's host resources (tap, rootfs
    // copy, console logs, temp volumes), and a dead-but-not-reaped instance
    // still holds all of them. Listing only the live ones would make an
    // exhausted parent look empty, and the finalization below would mark it
    // deleted without ever calling `remove_instance` — leaking everything a
    // crashed VM left behind.
    //
    // A list call that failed must not read as an empty parent: the parent
    // would be marked deleted with its instances still running, and nothing
    // would ever remove them. Retried on the next cycle instead.
    parent.instances = match runtime.try_list_instances(parent.id.clone(), "all").await {
        Ok(instances) => instances,
        Err(e) => {
            warn!(
                "Rolling update: could not list the instances of parent {}, will retry next cycle: {}",
                parent.id, e
            );
            return;
        }
    };

    // Drain one instance per cycle if the parent still has some. If the
    // remove fails, bail — the next cycle will retry.
    if !parent.instances.is_empty() {
        let instance_id = parent.instances[0].clone();
        if runtime.remove_instance(instance_id.clone()).await {
            parent.instances.remove(0);
            info!(
                "Rolling update: removed instance {} from parent {} ({} remaining)",
                instance_id,
                parent.id,
                parent.instances.len()
            );
        } else {
            warn!(
                "Rolling update: failed to remove instance {} from parent {}, will retry next cycle",
                instance_id, parent.id
            );
            return;
        }

        if let Err(e) = deployment_event::log_event(
            pool,
            child.id.clone(),
            "info",
            format!(
                "Rolling update: removed instance {} from parent {} ({} remaining)",
                instance_id,
                parent_id,
                parent.instances.len()
            ),
            "scheduler",
            Some("rolling_update_step"),
        )
        .await
        {
            warn!("Failed to log rolling update step event: {}", e);
        }
        events::publish(
            pool,
            Event::deployment_rolling_update(child, &parent_id, "step", Some(&instance_id)),
        )
        .await;
    }

    // Finalize in the same cycle the last instance was drained: otherwise
    // the parent's reconcile pass on the next cycle would see replicas=1
    // vs instances=0 and respawn a fresh container, sending us into a
    // spawn/kill loop that never lets the rollout converge.
    if parent.instances.is_empty() {
        info!(
            "Rolling update complete: parent {} has 0 instances, marking as deleted",
            parent.id
        );
        parent.set_status(DeploymentStatus::Deleted);
        if let Err(e) = deployments::mark_deleted(pool, &parent.id).await {
            error!("Failed to mark parent {} as deleted: {}", parent.id, e);
        }
        deleted.push(parent.id.clone());

        child.parent_id = None;

        if let Err(e) = deployment_event::log_event(
            pool,
            child.id.clone(),
            "info",
            format!(
                "Rolling update complete: replaced parent deployment {}",
                parent_id
            ),
            "scheduler",
            Some("rolling_update_complete"),
        )
        .await
        {
            warn!("Failed to log rolling update complete event: {}", e);
        }
        events::publish(
            pool,
            Event::deployment_rolling_update(child, &parent_id, "complete", None),
        )
        .await;
    }
}

/// Drain all Docker events currently in the channel and apply their effects to
/// the database. Non-blocking: returns as soon as the channel is empty so the
/// scheduler can proceed to its reconciliation pass.
///
/// Every event that signals an instance has died (die / oom / kill) is logged
/// as a deployment_event so the user can see the crash trace. Counting the
/// crash is the reconcile pass's job, not this one's.
async fn drain_docker_events(
    pool: &SqlitePool,
    event_rx: &mut mpsc::Receiver<DockerEvent>,
    intentional_shutdowns: &IntentionalShutdowns,
    disconnect_logged: &mut bool,
) {
    loop {
        match event_rx.try_recv() {
            Ok(event) => {
                // A live event means the channel is healthy; re-arm the
                // one-shot log so a *later* disconnect is reported again.
                *disconnect_logged = false;
                apply_docker_event(pool, event, intentional_shutdowns).await
            }
            Err(mpsc::error::TryRecvError::Empty) => return,
            Err(mpsc::error::TryRecvError::Disconnected) => {
                // The channel is disconnected for the whole process lifetime
                // when no Docker event listener was started — the normal case
                // for a Podman- or containerd-only node (crash detection there
                // is reconcile-based, not event-based). Log it ONCE at debug so
                // we don't spam an ERROR every scheduler tick. A genuinely
                // crashed listener on a Docker node also lands here; the single
                // line is enough to notice it.
                if !*disconnect_logged {
                    debug!(
                        "Docker event channel disconnected — no event listener \
                         (Podman/containerd use reconcile-based crash detection)"
                    );
                    *disconnect_logged = true;
                }
                return;
            }
        }
    }
}

async fn apply_docker_event(
    pool: &SqlitePool,
    event: DockerEvent,
    intentional_shutdowns: &IntentionalShutdowns,
) {
    match event {
        DockerEvent::ContainerDied {
            deployment_id,
            container_id,
            exit_code,
        } => {
            // Operator-initiated shutdowns (scale-down, delete, rolling update,
            // health-check kill) are pre-marked in `IntentionalShutdowns` by the
            // runtime before it issues the stop. The matching `die` event for
            // those is consumed here so it never reaches the crash trace below.
            if intentional_shutdowns.take(&container_id).await {
                debug!(
                    "Ignoring die event for {} (intentional shutdown)",
                    container_id
                );
                return;
            }
            // The reconcile loop owns `restart_count` for worker exits: it reads
            // the deployment at the start of a tick and writes the full row back
            // at the end, so a bump issued here would be lost to that write (the
            // race that let crash loops recreate forever and never back off).
            // The reconcile pass counts the same exited
            // container when it observes it, for Docker and Podman. This branch is
            // therefore log-only — it records the crash cause for traceability
            // without mutating the counter.
            if let Err(e) = deployment_event::log_event(
                pool,
                deployment_id,
                "warning",
                format!(
                    "Container {} died (exit_code={})",
                    container_id,
                    exit_code
                        .map(|c| c.to_string())
                        .unwrap_or_else(|| "?".to_string()),
                ),
                "docker-events",
                Some("container_died"),
            )
            .await
            {
                warn!("Failed to log die event: {}", e);
            }
        }
        DockerEvent::ContainerOom {
            deployment_id,
            container_id,
        } => {
            // Docker emits `oom` then `die`; we count on `die` so we don't double-count.
            // This branch only logs the OOM cause for traceability.
            if let Err(e) = deployment_event::log_event(
                pool,
                deployment_id,
                "warning",
                format!("Container {} killed by OOM", container_id),
                "docker-events",
                Some("container_oom"),
            )
            .await
            {
                warn!("Failed to log OOM event: {}", e);
            }
        }
        DockerEvent::ContainerKilled {
            deployment_id,
            container_id,
            signal,
        } => {
            // A `kill` event is fired for any signal sent to the container,
            // including the SIGTERM Ring itself sends on scale-down or delete.
            // We only log it for traceability and let `die` carry the count.
            if let Err(e) = deployment_event::log_event(
                pool,
                deployment_id,
                "info",
                format!(
                    "Container {} received signal {}",
                    container_id,
                    signal.unwrap_or_else(|| "?".to_string()),
                ),
                "docker-events",
                Some("container_killed"),
            )
            .await
            {
                warn!("Failed to log kill event: {}", e);
            }
        }
        DockerEvent::ContainerStarted { .. } => {
            // No-op for now: the scheduler already detects healthy containers
            // via `list_instances` on the next reconciliation pass.
        }
    }
}

/// How old a stats snapshot may be before the autoscaler refuses to act on it.
///
/// Generous relative to the default scheduler interval so a single slow refresh
/// does not stall scaling, but bounded so a wedged stats worker cannot keep
/// resizing deployments from measurements nobody is updating.
const MAX_STATS_AGE_SECS: u64 = 120;

/// Let the autoscaler adjust `desired_replicas` for the deployments that opted
/// into it.
///
/// **Opt-in by construction**: a deployment without an `autoscale` block is
/// skipped before anything else happens, so Ring never second-guesses a replica
/// count that something upstream is managing. This is what lets an external
/// controller (Kemeter, a CI job, a human) own scaling for its own deployments
/// while Ring autoscales only what was explicitly handed to it.
///
/// Decisions are written to `desired_replicas`; `replicas` — what the manifest
/// declared — is never touched, so `ring apply` and the autoscaler cannot fight
/// over the same value.
async fn run_autoscaling(
    pool: &SqlitePool,
    deployments_list: &mut [Deployment],
    stats: &crate::scheduler::stats_cache::StatsCache,
    autoscaler: &mut Autoscaler,
) {
    // Snapshot the per-deployment CPU averages once, keyed the same way the
    // cache is (namespace + name is unique per deployment).
    let measurements: HashMap<String, Option<f64>> = {
        let Ok(snapshot) = stats.read() else {
            warn!("Stats snapshot lock poisoned; skipping autoscaling this tick");
            return;
        };

        // Refuse to act on a stale snapshot. If the refresh worker stalls or a
        // runtime stops answering, the previous numbers stay in the cache and
        // would keep driving decisions after every cooldown — quietly resizing
        // deployments from measurements taken minutes ago. Holding is the safe
        // failure: capacity stays where it is until fresh data arrives.
        let age = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs().saturating_sub(snapshot.last_refresh_unix))
            .unwrap_or(u64::MAX);

        if snapshot.last_refresh_unix == 0 || age > MAX_STATS_AGE_SECS {
            debug!("Stats snapshot is {age}s old; skipping autoscaling this tick");
            return;
        }

        snapshot
            .deployments
            .iter()
            .map(|d| (d.id.clone(), d.cpu_usage_percent_per_instance))
            .collect()
    };

    // A deployment being replaced by a rolling update must not be resized: it
    // is on its way out, and it shares its namespace/name with the incoming
    // child. Its own row carries no `parent_id` (the child points at it), so it
    // has to be recognised from the other side.
    let draining: std::collections::HashSet<String> = deployments_list
        .iter()
        .filter_map(|d| d.parent_id.clone())
        .collect();

    // The autoscaler's cooldowns are wall-clock durations, so use the std
    // clock: this module also has `tokio::time::Instant` in scope for the tick
    // loop, and the two are not interchangeable.
    let now = std::time::Instant::now();

    for deployment in deployments_list.iter_mut() {
        // The opt-in gate.
        let Some(policy) = deployment.autoscale.clone() else {
            continue;
        };
        let policy = &policy;

        // Only reconcile a deployment that is actually up, and stay out of
        // rolling updates entirely: the incoming child is still converging
        // (`parent_id` set), and the outgoing parent is draining (its id shows
        // up as someone's parent). Resizing either reacts to a transient state.
        if deployment.status != DeploymentStatus::Running
            || deployment.parent_id.is_some()
            || draining.contains(&deployment.id)
        {
            continue;
        }

        // Keyed by id, never by name: a rollout puts two running deployments
        // under the same namespace/name, so a name lookup could hand this
        // deployment the other one's CPU.
        let cpu = measurements.get(&deployment.id).copied().flatten();

        let current = deployment.target_replicas();

        match autoscaler.decide(&deployment.id, policy, current, cpu, now) {
            Decision::Hold => {}
            Decision::ScaleTo(target) => {
                match deployments::set_desired_replicas(pool, &deployment.id, target).await {
                    Ok(true) => {}
                    Ok(false) => {
                        // The row vanished mid-tick (deleted, or replaced by a
                        // rollout). Leave the in-memory copy untouched so this
                        // tick does not reconcile against a count that was
                        // never stored.
                        debug!(
                            "Autoscale decision for {} dropped: the deployment no longer exists",
                            deployment.id
                        );
                        continue;
                    }
                    Err(e) => {
                        error!(
                            "Failed to persist autoscale decision for {}: {}",
                            deployment.id, e
                        );
                        continue;
                    }
                }

                // Apply the decision to the in-memory copy too: the
                // reconciliation loop below consumes this list, so without
                // this the new count would only take effect one tick later.
                deployment.desired_replicas = Some(target);

                info!(
                    "Autoscaled {}/{}: {} -> {} instances (cpu {:.1}% vs target {:.1}%)",
                    deployment.namespace,
                    deployment.name,
                    current,
                    target,
                    cpu.unwrap_or(f64::NAN),
                    policy.target_cpu
                );

                let _ = crate::models::deployment_event::log_event(
                    pool,
                    deployment.id.clone(),
                    "info",
                    format!(
                        "Autoscaled from {} to {} instances (average CPU {:.1}% against a {:.1}% target)",
                        current, target, cpu.unwrap_or(f64::NAN), policy.target_cpu
                    ),
                    "autoscaler",
                    Some(if target > current {
                        "scale_up"
                    } else {
                        "scale_down"
                    }),
                )
                .await;
            }
        }
    }

    // Forget deployments that no longer appear, so the cooldown map stays
    // bounded over the life of the process.
    let live: Vec<String> = deployments_list.iter().map(|d| d.id.clone()).collect();
    autoscaler.retain_known(&live);
}

/// Upper bound, in seconds, on a single deployment's `runtime.apply()`.
///
/// Shared with the API so it can refuse a `stop_timeout` that would outlast
/// it: an apply that times out is abandoned, and the scheduler moves on to the
/// next deployment while the instance it was stopping is still shutting down.
pub(crate) fn apply_timeout_secs() -> u64 {
    env::var("RING_APPLY_TIMEOUT")
        .ok()
        .and_then(|s| s.parse::<u64>().ok())
        .unwrap_or(300)
}

/// What blocks a new instance of `deployment` when its namespace's security
/// level does not allow it. Checked on every cycle, not only on submission: the
/// level may have been lowered since the deployment was admitted.
fn admission_blocker(
    deployment: &Deployment,
    levels: &HashMap<String, SecurityLevel>,
    admission: &crate::config::server::AdmissionConfig,
) -> Option<reconcile::StartBlocker> {
    let level = levels
        .get(&deployment.namespace)
        .copied()
        .unwrap_or(admission.default_level);
    let breaches = crate::models::security_level::breaches(
        deployment,
        level,
        &admission.allowed_host_paths,
        &admission.allowed_image_paths,
    );
    if breaches.is_empty() {
        return None;
    }
    Some(reconcile::StartBlocker::Forbidden {
        message: breaches
            .into_iter()
            .map(|b| format!("{}: {}", b.field, b.message))
            .collect::<Vec<_>>()
            .join("; "),
    })
}

pub(crate) async fn schedule(
    pool: SqlitePool,
    config: crate::config::config::Config,
    runtimes: std::sync::Arc<HashMap<String, Arc<dyn RuntimeLifecycle>>>,
    mut event_rx: mpsc::Receiver<DockerEvent>,
    intentional_shutdowns: IntentionalShutdowns,
    stats: crate::scheduler::stats_cache::StatsCache,
) {
    let interval_seconds = env::var("RING_SCHEDULER_INTERVAL")
        .ok()
        .and_then(|s| s.parse::<u64>().ok())
        .unwrap_or(config.server.scheduler.interval);

    let apply_timeout_secs = apply_timeout_secs();
    let apply_timeout = Duration::from_secs(apply_timeout_secs);

    let duration = Duration::from_secs(interval_seconds);
    let health_checker = HealthChecker::new(pool.clone());

    let cleanup_interval = Duration::from_secs(300);
    let mut last_cleanup = Instant::now();
    let mut namespaces_to_release = true;

    // One-shot guard so a permanently disconnected event channel (a node with
    // no Docker event listener) is logged once, not every tick.
    let mut event_disconnect_logged = false;

    // Validated at startup (`commands::server`), so the fallback is never used.
    let policy = config.server.restart.policy().unwrap_or_default();
    let mut rng: rand::rngs::StdRng = rand::make_rng();

    // Per-deployment autoscaling cooldowns. Only ever consulted for deployments
    // that carry an `autoscale` policy — see `run_autoscaling`.
    let mut autoscaler = Autoscaler::new();

    // Instances each deployment with a `restart_interval` had at the end of
    // the previous cycle. A replacement only happens once that set held still
    // for a whole cycle — see `replace_aged_instance`.
    let mut last_instances: HashMap<String, Vec<String>> = HashMap::new();

    info!(
        "Starting scheduler with interval: {}s, apply timeout: {}s",
        interval_seconds, apply_timeout_secs
    );

    loop {
        // Apply any crash events received from Docker since the last cycle.
        // Doing this before `find_all` ensures that the deployments we load
        // already reflect the latest restart_count, so the worker backs off in
        // the same cycle as the crash that caused it.
        drain_docker_events(
            &pool,
            &mut event_rx,
            &intentional_shutdowns,
            &mut event_disconnect_logged,
        )
        .await;

        // The scheduler picks up every status that can still progress on the
        // next tick: everything but a finished job and a deployment that gave
        // up (see `DeploymentStatus::is_reconciled`). A deployment backing off is
        // reconciled too: only its next start waits.
        let filter = deployments::DeploymentFilter {
            statuses: Some(
                DeploymentStatus::all()
                    .into_iter()
                    .filter(|status| status.is_reconciled())
                    .collect(),
            ),
            ..Default::default()
        };
        let mut list_deployments = match deployments::find_all(&pool, &filter).await {
            Ok(list) => list,
            Err(e) => {
                error!("Failed to fetch deployments: {}", e);
                sleep(duration).await;
                continue;
            }
        };

        debug!("Processing {} deployments", list_deployments.len());

        // Read once per cycle: a level changed by an operator applies from the
        // next cycle on.
        let security_levels = match crate::models::namespace::security_levels(&pool).await {
            Ok(levels) => levels,
            Err(e) => {
                error!("Failed to fetch namespace security levels: {}", e);
                sleep(duration).await;
                continue;
            }
        };

        let mut restart_states = match restart_state::find_all(&pool).await {
            Ok(states) => states,
            Err(e) => {
                error!("Failed to fetch restart states: {}", e);
                sleep(duration).await;
                continue;
            }
        };

        // Decide before reconciling, so a fresh decision takes effect on this
        // tick rather than waiting for the next one. Deployments without an
        // `autoscale` block are untouched.
        run_autoscaling(&pool, &mut list_deployments, &stats, &mut autoscaler).await;

        let mut deleted: Vec<String> = Vec::new();

        // Trace a cycle only when it has work to do. An idle tick (no
        // reconcilable deployment) opens no span, so a scheduler polling every
        // few seconds doesn't drown the collector in empty traces — the
        // recommended pattern for periodic background loops. Each productive
        // cycle is its own INTERNAL root span carrying the workload size. The
        // span is attached to the work future via `Instrument` rather than an
        // `entered()` guard, which cannot be held across `.await` on a
        // multi-thread runtime.
        let cycle_span = if list_deployments.is_empty() {
            tracing::Span::none()
        } else {
            info_span!(
                "scheduler.cycle",
                otel.kind = "internal",
                deployments.count = list_deployments.len(),
            )
        };

        // Instrument the reconciliation work with the cycle span. A plain
        // (non-`move`) async block borrows the surrounding state, and awaiting
        // it in place attaches the span without holding an `entered()` guard
        // across `.await` (which would make the loop future non-`Send`). An
        // idle tick uses `Span::none()`, so no span is recorded at all.
        // Deployments a rolling update is draining: their instances are on the
        // way out, so none is replaced for its age.
        let rolling_parents: std::collections::HashSet<String> = list_deployments
            .iter()
            .filter_map(|d| d.parent_id.clone())
            .collect();
        // Deployments a running child is draining: one that loses an instance
        // to the drain must not start it again, or with `replicas >= 2` the
        // drain never reaches zero. A child that is not running yet (or that
        // failed) drains nothing, so its parent keeps replacing what it loses.
        let drained_parents: std::collections::HashSet<String> = list_deployments
            .iter()
            .filter(|d| d.status == DeploymentStatus::Running)
            .filter_map(|d| d.parent_id.clone())
            .collect();
        last_instances.retain(|id, _| list_deployments.iter().any(|d| &d.id == id));

        // Names whose deleted deployment still has instances after this tick's
        // teardown. Deployments are listed oldest first, so a predecessor is
        // torn down before its successor is reached, and the successor must
        // not start an instance beside it: both may mount the same volume.
        let mut held_names: std::collections::HashSet<(String, String)> =
            std::collections::HashSet::new();

        async {
        for deployment in list_deployments.into_iter() {
            let runtime = match runtimes.get(&deployment.runtime) {
                Some(rt) => rt.clone(),
                None => {
                    debug!(
                        "No runtime registered for '{}', skipping deployment {}",
                        deployment.runtime, deployment.id
                    );
                    continue;
                }
            };

            // A deleted deployment is on its way out: its only remaining job is
            // to tear down its containers and be purged. Resolving configs /
            // secrets / volumes is both pointless and actively harmful here —
            // those resources are often deleted alongside the deployment, and a
            // missing one makes the resolution step `continue` before we ever
            // reach `schedule_cleanup`, leaving the deployment stuck in
            // `deleted` forever. The runtime's teardown removes instances
            // without reading env or mounts, so tear down the unresolved
            // deployment and go straight to cleanup.
            if deployment.status == DeploymentStatus::Deleted {
                let torn_down = teardown_runtime(
                    &pool,
                    &deployment,
                    apply_timeout,
                    apply_timeout_secs,
                    runtime.as_ref(),
                )
                .await;
                if still_holds_instances(torn_down.as_ref()) {
                    held_names.insert((deployment.namespace.clone(), deployment.name.clone()));
                }
                let Some(mut result) = torn_down else {
                    continue;
                };

                let old = deployment.snapshot();
                persist_pending_events(&pool, &mut result).await;
                schedule_cleanup(&pool, &mut result, &mut deleted).await;

                write_back(&pool, &old, &result).await;
                continue;
            }

            // Its instances are still reconciled; only a new one waits.
            let predecessor_holds_instances =
                held_names.contains(&(deployment.namespace.clone(), deployment.name.clone()));

            let deployment_policy = deployment.restart_policy(&policy);
            let mut state = restart_states.remove(&deployment.id).unwrap_or_default();
            let state_before = state.clone();
            let now = chrono::Utc::now();

            let configs = match load_configs(&pool, &deployment).await {
                Some(c) => c,
                None => continue,
            };

            let volume_secrets = match load_secrets_for_volumes(&pool, &deployment).await {
                Some(s) => s,
                None => continue,
            };

            // A config or a secret that cannot be resolved only blocks the start
            // of a new instance: the instances already running are still
            // observed, their crashes counted and their health checks run.
            // The blocker is reported when a start is refused, on the restart
            // delays, rather than on every cycle.
            let mut start_blocker = if drained_parents.contains(&deployment.id) {
                Some(reconcile::StartBlocker::BeingReplaced)
            } else {
                predecessor_holds_instances.then_some(reconcile::StartBlocker::PredecessorHoldsInstances)
            };
            if let Some(forbidden) = admission_blocker(
                &deployment,
                &security_levels,
                &config.server.admission,
            ) {
                start_blocker.get_or_insert(forbidden);
            }
            let mut resolved = match prepare_deployment(&pool, &deployment).await {
                Ok(d) => d,
                Err(e) => {
                    start_blocker.get_or_insert(reconcile::StartBlocker::Unresolved {
                        event_reason: "secret_resolution_error",
                        message: e.message,
                        transient: e.transient,
                    });
                    deployment.clone()
                }
            };

            // What a VM may boot on, decided now and checked by the runtime
            // against the very file it opens: a link swapped since cannot
            // make it boot on another one.
            if matches!(resolved.runtime.as_str(), "cloud-hypervisor" | "firecracker") {
                let level = security_levels
                    .get(&resolved.namespace)
                    .copied()
                    .unwrap_or(config.server.admission.default_level);
                resolved.admitted_image = crate::models::security_level::AdmittedImage::decide(
                    &resolved, level, &config.server.admission.allowed_image_paths,
                );
                if deployment.config.as_ref().is_some_and(|c| c.persistent_disk.is_some()) {
                    start_blocker.get_or_insert(reconcile::StartBlocker::Unresolved {
                        event_reason: "persistent_disk_removed",
                        message: "config.persistent_disk was replaced by config.boot_volume: redeploy naming a block volume, or the VM would boot on a fresh copy of its image".to_string(),
                        transient: false,
                    });
                }
                if let Some(name) = deployment.boot_volume() {
                    match boot_volume_size(&pool, &deployment.namespace, name).await {
                        Ok(size) => resolved.boot_volume_size = size,
                        Err(blocker) => {
                            start_blocker.get_or_insert(blocker);
                        }
                    }
                }
            }

            // Resolve config.image_pull_secret into inline credentials before
            // the runtime pulls. The message names only the secret, never its
            // value.
            if start_blocker.is_none()
                && let Err(e) = resolve_image_pull_secret(&mut resolved, &pool).await
            {
                start_blocker = Some(reconcile::StartBlocker::Unresolved {
                    event_reason: "image_pull_secret_resolution_error",
                    message: e.message,
                    transient: e.transient,
                });
            }

            // The message contains only the resource name (e.g. "Secret 'X'
            // not found"), never plaintext values.
            // The namespace names a host directory of named volumes: one
            // stored before namespace names were checked could climb out of it.
            let volumes_resolved = if crate::models::volume::is_path_component(&deployment.namespace) {
                crate::models::volume::resolve_volumes(
                    &deployment.volumes,
                    &configs,
                    &volume_secrets,
                )
            } else {
                Err(format!(
                    "namespace '{}' is not a valid path component",
                    deployment.namespace
                ))
            };
            let resolved_mounts = match volumes_resolved {
                Ok(mounts) => mounts,
                Err(e) => {
                    start_blocker.get_or_insert(reconcile::StartBlocker::Unresolved {
                        event_reason: "volume_resolution_error",
                        message: format!("Failed to resolve volumes: {}", e),
                        transient: false,
                    });
                    Vec::new()
                }
            };

            // Retro-compat: register any named volume this deployment mounts
            // into the volume registry if it isn't there yet, so volumes
            // created via inline `volumes JSON` (the pre-entity shape) become
            // first-class and traceable. Best-effort — a registry hiccup must
            // not block the deployment from being applied.
            let volume_backend = if deployment.runtime == "cloud-hypervisor" {
                "directory"
            } else {
                "local"
            };
            for mount in &resolved_mounts {
                if let crate::models::volume::ResolvedMount::Named { name, .. } = mount
                    && let Err(e) = crate::models::volumes::register_if_absent(
                        &pool,
                        &deployment.namespace,
                        name,
                        volume_backend,
                    )
                    .await
                {
                    warn!(
                        "Failed to register volume '{}' for deployment {}: {}",
                        name, deployment.id, e
                    );
                }
            }

            let restart_count_before = deployment.restart_count;
            // A deployment backing off is still reconciled (an extra instance
            // is stopped, a crash is counted); only starting a new instance
            // waits.
            let mut result = match reconcile_driven(
                &pool,
                runtime.as_ref(),
                &deployment_policy,
                resolved,
                resolved_mounts,
                start_blocker.as_ref(),
                &mut state,
                apply_timeout,
                apply_timeout_secs,
                &mut rng,
            )
            .await
            {
                Some(d) => d,
                None => continue,
            };

            persist_pending_events(&pool, &mut result).await;

            // Re-read the current status from the DB to detect concurrent changes
            // (e.g. an API delete).
            if let Ok(Some(current)) = deployments::find(&pool, &result.id).await
                && current.status == DeploymentStatus::Deleted
                && result.status != DeploymentStatus::Deleted
            {
                info!(
                    "Deployment {} was deleted externally during scheduler cycle, skipping update",
                    result.id
                );
                continue;
            }

            // Status as it stood entering this cycle, before the reconcile pass
            // flipped `result` to `running`. The readiness gate uses it to tell
            // a fresh `progressing → running` transition (which it may hold)
            // from an already-established `running` (which it must not touch),
            // and `publish_status_change` uses it to detect a real change.
            let old = deployment.snapshot();
            let old_status = deployment.status;
            let killed = run_health_checks(
                &pool,
                &mut result,
                old_status,
                &health_checker,
                runtime.as_ref(),
            )
            .await;
            // An instance a liveness check removed failed, like one that exited,
            // and keeps the end of its output like one.
            if !killed.is_empty() {
                let kills = killed.len();
                state.last_termination = killed.into_iter().last();
                let kind = result.workload_kind();
                reconcile::record_removals(
                    &deployment_policy,
                    kind,
                    &mut result,
                    &mut state,
                    kills,
                    reconcile::ended_reason(kind),
                    "Removed by its liveness health check",
                    now,
                    &mut rng,
                );
            }
            // Never ready before the deadline: its instances go, and come back
            // on the backoff curve, like instances that failed.
            if gate_running_on_readiness(&pool, old_status, &mut result, state.running_since).await {
                let message = "Readiness never turned green before the deadline; recreating the instances. Check the readiness health check.";
                let mut removed = Vec::new();
                for instance_id in std::mem::take(&mut result.instances) {
                    if runtime.remove_instance(instance_id.clone()).await {
                        removed.push(instance_id);
                    } else {
                        result.instances.push(instance_id);
                    }
                }
                if let Err(e) =
                    health_check_logs::delete_by_instances(&pool, &result.id, &removed).await
                {
                    warn!(
                        "Failed to forget the health checks of the instances removed from {}: {}",
                        result.id, e
                    );
                }
                // Counted once every instance is gone. One the runtime would
                // not remove keeps the deployment progressing, past its
                // deadline, so the next cycle tries again.
                if result.instances.is_empty() {
                    result.emit_event(
                        "error",
                        message.to_string(),
                        "scheduler",
                        Some("readiness_deadline_exceeded"),
                    );
                    reconcile::record_readiness_timeout(
                        &deployment_policy,
                        &mut result,
                        &mut state,
                        message,
                        now,
                        &mut rng,
                    );
                }
            }
            // Taken before the rolling step, which clears `parent_id` on the
            // cycle a rollout completes: the deployment it just finished
            // draining must not lose an instance in that same cycle.
            let in_rollout =
                result.parent_id.is_some() || rolling_parents.contains(&result.id);
            handle_rolling_update(&pool, &mut result, &mut deleted, runtime.as_ref()).await;
            replace_aged_instance(
                &pool,
                &mut result,
                in_rollout,
                &mut last_instances,
                runtime.as_ref(),
            )
            .await;
            persist_pending_events(&pool, &mut result).await;

            // Log the progressing -> running transition only now that the
            // status for this cycle is settled (the gate above may have reverted
            // it).
            log_running_transition(&pool, old_status, &result).await;

            persist_pending_events(&pool, &mut result).await;
            result.restart_count = persist_restart_count(
                &pool,
                &result.id,
                restart_count_before,
                result.restart_count,
            )
            .await;
            if state != state_before
                && let Err(e) = restart_state::save(&pool, &result.id, &state).await
            {
                error!(
                    "Failed to save restart state for deployment {}: {}",
                    result.id, e
                );
            }

            write_back_then_retire(&pool, &old, &mut result, runtime.as_ref()).await;
        }

        namespaces_to_release |= !deleted.is_empty();
        cleanup_deleted(&pool, deleted).await;
        }
        .instrument(cycle_span)
        .await;

        // A config update stored without its `on_change` having run (the
        // request was cancelled, or the server stopped) is finished here.
        crate::api::action::config::on_change::resume_pending(&pool, &runtimes).await;

        // On the first cycle too, for what a previous run left behind.
        if namespaces_to_release {
            namespaces_to_release = false;
            release_namespaces(&pool, &runtimes).await;
        }

        if last_cleanup.elapsed() >= cleanup_interval {
            last_cleanup = Instant::now();
            if let Err(e) = health_check_logs::cleanup_old_health_checks(&pool).await {
                error!("Failed to cleanup old health checks: {}", e);
            }
        }

        debug!(
            "Scheduler cycle completed, sleeping for {}s",
            duration.as_secs()
        );
        sleep(duration).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::models::health_check::{FailureAction, HealthCheck};
    use sqlx::sqlite::SqlitePoolOptions;

    async fn new_test_pool() -> SqlitePool {
        let pool = SqlitePoolOptions::new()
            .max_connections(1)
            .connect("sqlite::memory:")
            .await
            .expect("Could not create test database pool");

        sqlx::migrate!("./migrations")
            .run(&pool)
            .await
            .expect("Could not execute database migrations");

        pool
    }

    #[tokio::test]
    async fn a_boot_volume_is_registered_on_first_use_and_sized_by_its_volume() {
        let pool = new_test_pool().await;
        assert!(matches!(
            boot_volume_size(&pool, "vms", "root").await,
            Ok(None)
        ));
        let registered = crate::models::volumes::find_by_name(&pool, "vms", "root")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(registered.backend_type, "block");

        let sized = crate::models::volumes::Volume::create(
            "sized".into(),
            "vms".into(),
            Some(4096),
            "block".into(),
            "sized".into(),
            Default::default(),
        );
        crate::models::volumes::insert(&pool, &sized).await.unwrap();
        assert!(matches!(
            boot_volume_size(&pool, "vms", "sized").await,
            Ok(Some(4096))
        ));
    }

    #[tokio::test]
    async fn a_vm_does_not_boot_on_a_volume_that_is_not_a_block_volume() {
        let pool = new_test_pool().await;
        crate::models::volumes::register_if_absent(&pool, "vms", "files", "directory")
            .await
            .unwrap();
        assert!(matches!(
            boot_volume_size(&pool, "vms", "files").await,
            Err(reconcile::StartBlocker::Unresolved {
                transient: false,
                ..
            })
        ));
    }

    #[tokio::test]
    async fn a_boot_volume_that_cannot_be_read_waits_instead_of_filling_unsized() {
        let pool = new_test_pool().await;
        pool.close().await;
        assert!(matches!(
            boot_volume_size(&pool, "vms", "root").await,
            Err(reconcile::StartBlocker::Unresolved {
                transient: true,
                ..
            })
        ));
    }

    #[test]
    fn a_lowered_level_blocks_the_next_instance() {
        let host_network = Deployment {
            network: Some(crate::models::deployments::NetworkConfig {
                mode: crate::models::deployments::NetworkMode::Host,
            }),
            ..simple_running("d1", vec![])
        };
        let namespace = host_network.namespace.clone();

        let at = |default_level| crate::config::server::AdmissionConfig {
            default_level,
            allowed_host_paths: vec![],
            allowed_image_paths: vec![],
        };

        let pinned = HashMap::from([(namespace.clone(), SecurityLevel::Privileged)]);
        assert!(admission_blocker(&host_network, &pinned, &at(SecurityLevel::Baseline)).is_none());

        let lowered = HashMap::from([(namespace, SecurityLevel::Baseline)]);
        let blocker = admission_blocker(&host_network, &lowered, &at(SecurityLevel::Privileged));
        assert!(
            matches!(&blocker, Some(reconcile::StartBlocker::Forbidden { message }) if message.starts_with("network.mode:")),
            "{blocker:?}"
        );

        // A namespace without a level of its own follows the server's default.
        assert!(
            admission_blocker(&host_network, &HashMap::new(), &at(SecurityLevel::Baseline))
                .is_some()
        );
    }

    fn child_with_health_checks(id: &str, hcs: Vec<HealthCheck>) -> Deployment {
        Deployment {
            admitted_image: Default::default(),
            boot_volume_size: None,
            id: id.to_string(),
            // Match how Ring actually stores timestamps (`Utc::now().to_string()`),
            // not RFC3339 — the deadline parser must handle this exact format.
            created_at: chrono::Utc::now().to_string(),
            updated_at: None,
            status: DeploymentStatus::Running,
            reason: None,
            message: None,
            restart_count: 0,
            namespace: "test".to_string(),
            name: "child".to_string(),
            image: "nginx:alpine".to_string(),
            config: None,
            runtime: "docker".to_string(),
            kind: "worker".to_string(),
            replicas: 1,
            command: vec![],
            instances: vec!["instance-1".to_string()],
            labels: HashMap::new(),
            environment: HashMap::new(),
            volumes: "[]".to_string(),
            health_checks: hcs,
            resources: None,
            autoscale: None,
            desired_replicas: None,
            image_digest: None,
            ports: vec![],
            pending_events: vec![],
            pending_retire: vec![],
            waiting: None,
            parent_id: Some("parent-id".to_string()),
            network: None,
            restart: None,
        }
    }

    // A secret value containing `$` (e.g. a password like "pa$$w0rd") must
    // survive resolution untouched: Ring stores the decrypted bytes and injects
    // them verbatim into the container env, with no shell/variable expansion.
    #[tokio::test]
    async fn secret_value_with_dollar_is_preserved_through_resolution() {
        use crate::models::secret::{Secret, create as create_secret, encrypt_value};

        let pool = new_test_pool().await;
        crate::models::secret::set_test_key();

        let raw = "pa$$w0rd$with$dollars";
        let secret = Secret {
            id: "sec-1".to_string(),
            created_at: chrono::Utc::now().to_string(),
            updated_at: None,
            namespace: "test".to_string(),
            name: "DB_PASSWORD".to_string(),
            value: encrypt_value(raw),
        };
        create_secret(&pool, &secret).await.unwrap();

        let mut deployment = child_with_health_checks("d1", vec![]);
        deployment.namespace = "test".to_string();
        deployment.environment.insert(
            "DB_PASSWORD".to_string(),
            EnvValue::SecretRef {
                secret_ref: "DB_PASSWORD".to_string(),
            },
        );

        resolve_environment(&mut deployment, &pool).await.unwrap();

        match deployment.environment.get("DB_PASSWORD") {
            Some(EnvValue::Plain(v)) => assert_eq!(v, raw, "the `$` must not be stripped"),
            other => panic!("expected resolved Plain value, got {other:?}"),
        }
    }

    #[test]
    fn rollout_deadline_not_exceeded_for_fresh_child() {
        // created_at = now → well within the 600s default deadline.
        let child = child_with_health_checks("fresh", vec![]);
        assert!(!rollout_deadline_exceeded(&child));
    }

    #[test]
    fn rollout_deadline_exceeded_for_old_child() {
        let mut child = child_with_health_checks("old", vec![]);
        // created 20 minutes ago → past the 600s default deadline. Uses Ring's
        // real timestamp format (to_string, not RFC3339).
        child.created_at = (chrono::Utc::now() - chrono::Duration::seconds(1200)).to_string();
        assert!(rollout_deadline_exceeded(&child));
    }

    #[test]
    fn rollout_deadline_safe_on_unparseable_created_at() {
        let mut child = child_with_health_checks("bad", vec![]);
        child.created_at = "not-a-date".to_string();
        // Bad data must never force a drain.
        assert!(!rollout_deadline_exceeded(&child));
    }

    fn readiness_command_with_start_period(start_period: &str) -> HealthCheck {
        HealthCheck::Command {
            command: "test -f /var/run/kemeter/ready".to_string(),
            interval: "10s".to_string(),
            timeout: "5s".to_string(),
            threshold: 3,
            on_failure: FailureAction::Alert,
            readiness: true,
            min_healthy_time: None,
            start_period: Some(start_period.to_string()),
        }
    }

    #[test]
    fn start_period_zero_without_readiness_start_period() {
        // No readiness HC declares a start_period → no grace.
        let child = child_with_health_checks("no-grace", vec![readiness_command("ready")]);
        assert_eq!(start_period_for(&child), Duration::ZERO);
    }

    #[test]
    fn start_period_uses_max_across_readiness_checks() {
        let child = child_with_health_checks(
            "max-grace",
            vec![
                readiness_command_with_start_period("60s"),
                readiness_command_with_start_period("180s"),
            ],
        );
        assert_eq!(start_period_for(&child), Duration::from_secs(180));
    }

    #[test]
    fn start_period_ignores_malformed_value() {
        // A typo'd duration must not shorten the grace to zero.
        let child = child_with_health_checks(
            "bad-grace",
            vec![readiness_command_with_start_period("nope")],
        );
        assert_eq!(start_period_for(&child), Duration::ZERO);
    }

    #[test]
    fn rollout_deadline_defers_by_start_period() {
        // A slow-building app: 700s old, 180s build grace, default 600s
        // deadline. Effective budget is 180 + 600 = 780s, so 700s is NOT yet
        // past the deadline — without honouring start_period it would have
        // failed at 600s.
        let mut child = child_with_health_checks(
            "slow-build",
            vec![readiness_command_with_start_period("180s")],
        );
        child.created_at = (chrono::Utc::now() - chrono::Duration::seconds(700)).to_string();
        assert!(!rollout_deadline_exceeded(&child));
    }

    #[test]
    fn rollout_deadline_still_fires_past_grace_plus_deadline() {
        // Same 180s grace, but now 800s old → past the 780s effective budget.
        // The safety valve still fires so a genuinely broken probe can't pin
        // the deployment forever.
        let mut child = child_with_health_checks(
            "stuck-build",
            vec![readiness_command_with_start_period("180s")],
        );
        child.created_at = (chrono::Utc::now() - chrono::Duration::seconds(800)).to_string();
        assert!(rollout_deadline_exceeded(&child));
    }

    /// Insert a health_check row directly so the gate has something to read.
    /// `seconds_ago` is the offset from now() applied to all timestamps —
    /// makes the anti-flap window deterministic without sleeping.
    /// The result is for `instance-1` (the fixtures' instance) and for the
    /// check at `check_index` in the manifest.
    async fn insert_hc_result(
        pool: &SqlitePool,
        deployment_id: &str,
        check_type: &str,
        check_index: i64,
        status: &str,
        seconds_ago: i64,
    ) {
        let ts = (chrono::Utc::now() - chrono::Duration::seconds(seconds_ago)).to_rfc3339();
        sqlx::query(
            "INSERT INTO health_check (id, deployment_id, instance_id, check_type, check_index, status, message, created_at, started_at, finished_at)
             VALUES (?, ?, 'instance-1', ?, ?, ?, NULL, ?, ?, ?)",
        )
        .bind(uuid::Uuid::new_v4().to_string())
        .bind(deployment_id)
        .bind(check_type)
        .bind(check_index)
        .bind(status)
        .bind(&ts)
        .bind(&ts)
        .bind(&ts)
        .execute(pool)
        .await
        .expect("insert HC result");
    }

    fn readiness_command(name: &str) -> HealthCheck {
        let _ = name;
        HealthCheck::Command {
            command: "test -f /var/run/kemeter/ready".to_string(),
            interval: "10s".to_string(),
            timeout: "5s".to_string(),
            threshold: 3,
            on_failure: FailureAction::Alert,
            readiness: true,
            min_healthy_time: None,
            start_period: None,
        }
    }

    fn readiness_tcp() -> HealthCheck {
        HealthCheck::Tcp {
            port: 80,
            interval: "10s".to_string(),
            timeout: "5s".to_string(),
            threshold: 3,
            on_failure: FailureAction::Alert,
            readiness: true,
            min_healthy_time: None,
            start_period: None,
        }
    }

    fn liveness_command() -> HealthCheck {
        HealthCheck::Command {
            command: "true".to_string(),
            interval: "10s".to_string(),
            timeout: "5s".to_string(),
            threshold: 3,
            on_failure: FailureAction::Alert,
            readiness: false,
            min_healthy_time: None,
            start_period: None,
        }
    }

    fn child_with_min_healthy(id: &str, hc_min: Vec<(bool, Option<&str>)>) -> Deployment {
        let hcs: Vec<HealthCheck> = hc_min
            .into_iter()
            .map(|(readiness, raw)| HealthCheck::Tcp {
                port: 80,
                interval: "10s".to_string(),
                timeout: "5s".to_string(),
                threshold: 3,
                on_failure: FailureAction::Alert,
                readiness,
                min_healthy_time: raw.map(|s| s.to_string()),
                start_period: None,
            })
            .collect();
        child_with_health_checks(id, hcs)
    }

    #[test]
    fn min_healthy_time_default_when_no_override() {
        let child = child_with_min_healthy("c", vec![(true, None)]);
        assert_eq!(min_healthy_time_for(&child), DEFAULT_MIN_HEALTHY_TIME);
    }

    #[test]
    fn min_healthy_time_uses_per_hc_value() {
        let child = child_with_min_healthy("c", vec![(true, Some("30s"))]);
        assert_eq!(min_healthy_time_for(&child), Duration::from_secs(30));
    }

    #[test]
    fn min_healthy_time_takes_max_across_readiness_checks() {
        // Two readiness HCs: 15s and 45s — the most-cautious value wins.
        let child = child_with_min_healthy("c", vec![(true, Some("15s")), (true, Some("45s"))]);
        assert_eq!(min_healthy_time_for(&child), Duration::from_secs(45));
    }

    #[test]
    fn min_healthy_time_ignores_non_readiness_hcs() {
        // A non-readiness HC's window must not influence the gate.
        let child = child_with_min_healthy("c", vec![(false, Some("999s")), (true, Some("20s"))]);
        assert_eq!(min_healthy_time_for(&child), Duration::from_secs(20));
    }

    #[test]
    fn min_healthy_time_falls_back_on_malformed_value() {
        let child = child_with_min_healthy("c", vec![(true, Some("not-a-duration"))]);
        assert_eq!(min_healthy_time_for(&child), DEFAULT_MIN_HEALTHY_TIME);
    }

    #[tokio::test]
    async fn drain_allowed_when_no_readiness_hc() {
        // Backward compat: deployments without any readiness HC keep the
        // legacy "drain on Running" behaviour.
        let pool = new_test_pool().await;
        let child = child_with_health_checks("child-1", vec![liveness_command()]);
        assert!(is_ready_to_drain(&pool, &child).await);
    }

    #[tokio::test]
    async fn drain_blocked_when_readiness_has_no_result_yet() {
        let pool = new_test_pool().await;
        let child = child_with_health_checks("child-2", vec![readiness_command("ready")]);
        // No insert into health_check — no result has been recorded yet.
        assert!(!is_ready_to_drain(&pool, &child).await);
    }

    #[tokio::test]
    async fn drain_blocked_when_readiness_too_recent() {
        let pool = new_test_pool().await;
        let child = child_with_health_checks("child-3", vec![readiness_command("ready")]);
        // Success 5s ago, MIN_HEALTHY_TIME is 10s → not enough.
        insert_hc_result(&pool, "child-3", "command", 0, "success", 5).await;
        assert!(!is_ready_to_drain(&pool, &child).await);
    }

    #[tokio::test]
    async fn drain_allowed_when_readiness_old_enough() {
        let pool = new_test_pool().await;
        let child = child_with_health_checks("child-4", vec![readiness_command("ready")]);
        // Success 30s ago — well past MIN_HEALTHY_TIME.
        insert_hc_result(&pool, "child-4", "command", 0, "success", 30).await;
        assert!(is_ready_to_drain(&pool, &child).await);
    }

    #[tokio::test]
    async fn drain_respects_custom_min_healthy_time() {
        // A 60s anti-flap window on the readiness HC: a 30s-old success is
        // not enough anymore. The same data would have unblocked drain with
        // the default 10s window.
        let pool = new_test_pool().await;
        let mut hcs = vec![readiness_command("ready")];
        if let HealthCheck::Command {
            min_healthy_time, ..
        } = &mut hcs[0]
        {
            *min_healthy_time = Some("60s".to_string());
        }
        let child = child_with_health_checks("child-mht", hcs);
        insert_hc_result(&pool, "child-mht", "command", 0, "success", 30).await;
        assert!(
            !is_ready_to_drain(&pool, &child).await,
            "30s should be too recent for a 60s anti-flap window"
        );

        // Bump the recorded success to 90s ago — now past the custom window.
        insert_hc_result(&pool, "child-mht", "command", 0, "success", 90).await;
        assert!(is_ready_to_drain(&pool, &child).await);
    }

    #[tokio::test]
    async fn drain_blocked_when_latest_readiness_failed() {
        let pool = new_test_pool().await;
        let child = child_with_health_checks("child-5", vec![readiness_command("ready")]);
        // An old success and a recent failure — gate must read the latest only.
        insert_hc_result(&pool, "child-5", "command", 0, "success", 60).await;
        insert_hc_result(&pool, "child-5", "command", 0, "failed", 5).await;
        assert!(!is_ready_to_drain(&pool, &child).await);
    }

    #[tokio::test]
    async fn drain_requires_all_readiness_hcs_to_have_a_result() {
        let pool = new_test_pool().await;
        // Two readiness HCs declared (tcp + command) but only one has produced
        // a result. We must wait until both have at least one entry.
        let child =
            child_with_health_checks("child-6", vec![readiness_tcp(), readiness_command("ready")]);
        insert_hc_result(&pool, "child-6", "command", 1, "success", 30).await;
        // tcp has no result yet — gate must hold.
        assert!(!is_ready_to_drain(&pool, &child).await);

        // After both are green and old enough, gate opens.
        insert_hc_result(&pool, "child-6", "tcp", 0, "success", 30).await;
        assert!(is_ready_to_drain(&pool, &child).await);
    }

    #[tokio::test]
    async fn drain_ignores_non_readiness_hc_results() {
        // A non-readiness HC must not influence the decision: even if it has
        // never produced a result, the readiness HC alone gates the drain.
        let pool = new_test_pool().await;
        let mut hcs = vec![readiness_command("ready")];
        hcs.push(HealthCheck::Tcp {
            port: 80,
            interval: "10s".to_string(),
            timeout: "5s".to_string(),
            threshold: 3,
            on_failure: FailureAction::Alert,
            readiness: false, // not a readiness HC
            min_healthy_time: None,
            start_period: None,
        });
        let child = child_with_health_checks("child-7", hcs);
        insert_hc_result(&pool, "child-7", "command", 0, "success", 30).await;
        // tcp has no result, but it's not a readiness HC, so gate opens.
        assert!(is_ready_to_drain(&pool, &child).await);
    }

    fn readiness_http(path: &str) -> HealthCheck {
        HealthCheck::Http {
            url: format!("http://localhost:80{path}"),
            interval: "10s".to_string(),
            timeout: "5s".to_string(),
            threshold: 3,
            on_failure: FailureAction::Alert,
            readiness: true,
            min_healthy_time: None,
            start_period: None,
        }
    }

    /// Two readiness checks of the same type are two checks: both green, the
    /// gate opens (it never did when results were keyed by type).
    #[tokio::test]
    async fn two_readiness_checks_of_the_same_type_can_both_pass() {
        let pool = new_test_pool().await;
        let child = child_with_health_checks(
            "two-http",
            vec![readiness_http("/ready"), readiness_http("/db")],
        );
        insert_hc_result(&pool, "two-http", "http", 0, "success", 30).await;
        assert!(
            !is_ready_to_drain(&pool, &child).await,
            "/db has no result yet"
        );
        insert_hc_result(&pool, "two-http", "http", 1, "success", 30).await;
        assert!(is_ready_to_drain(&pool, &child).await);
    }

    /// One failing check of two of the same type holds the gate.
    #[tokio::test]
    async fn one_failing_check_of_the_same_type_holds_the_gate() {
        let pool = new_test_pool().await;
        let child = child_with_health_checks(
            "two-http-bad",
            vec![readiness_http("/ready"), readiness_http("/db")],
        );
        insert_hc_result(&pool, "two-http-bad", "http", 0, "success", 30).await;
        insert_hc_result(&pool, "two-http-bad", "http", 1, "failed", 1).await;
        assert!(!is_ready_to_drain(&pool, &child).await);
    }

    /// Every instance must be ready: one that was not probed yet is not
    /// covered by its sibling's results.
    #[tokio::test]
    async fn an_unprobed_instance_is_not_ready() {
        let pool = new_test_pool().await;
        let mut child = child_with_health_checks("two-replicas", vec![readiness_command("ready")]);
        child.instances = vec!["instance-1".to_string(), "instance-2".to_string()];
        insert_hc_result(&pool, "two-replicas", "command", 0, "success", 30).await;
        assert!(!is_ready_to_drain(&pool, &child).await);
    }

    async fn rolling_parent(pool: &SqlitePool, id: &str) {
        let mut parent = child_with_health_checks(id, vec![]);
        parent.parent_id = None;
        parent.replicas = 2;
        parent.created_at = (chrono::Utc::now() - chrono::Duration::seconds(5000)).to_string();
        deployments::create(pool, &parent).await.unwrap();
    }

    fn overdue_child(id: &str, parent: &str) -> Deployment {
        let mut child = child_with_health_checks(id, vec![readiness_http("/ready")]);
        child.parent_id = Some(parent.to_string());
        child.created_at = (chrono::Utc::now() - chrono::Duration::seconds(5000)).to_string();
        child
    }

    /// A new version that was ready, then started failing its readiness check,
    /// does not get the old version drained at the rollout deadline: that
    /// would replace a working version with a broken one.
    #[tokio::test]
    async fn a_child_failing_readiness_does_not_evict_its_parent() {
        use crate::hypervisor::mock::MockRuntime;

        let pool = new_test_pool().await;
        rolling_parent(&pool, "healthy-parent").await;
        let mut child = overdue_child("broken-child", "healthy-parent");
        insert_hc_result(&pool, "broken-child", "http", 0, "success", 60).await;
        insert_hc_result(&pool, "broken-child", "http", 0, "failed", 1).await;
        let runtime = MockRuntime::healthy();
        let mut deleted = vec![];

        handle_rolling_update(&pool, &mut child, &mut deleted, &runtime).await;

        assert!(deleted.is_empty(), "the serving parent was drained");
        assert_eq!(child.parent_id.as_deref(), Some("healthy-parent"));
    }

    /// The deadline still ends a rollout whose readiness never reported, so a
    /// silent probe cannot keep two versions running forever.
    #[tokio::test]
    async fn the_deadline_still_drains_when_readiness_never_reported() {
        use crate::hypervisor::mock::MockRuntime;

        let pool = new_test_pool().await;
        rolling_parent(&pool, "old-parent").await;
        let mut child = overdue_child("silent-child", "old-parent");
        let runtime = MockRuntime::healthy();
        let mut deleted = vec![];

        handle_rolling_update(&pool, &mut child, &mut deleted, &runtime).await;

        assert_eq!(deleted, ["old-parent"]);
    }

    // ---- gate_running_on_readiness ----

    /// A simple (non-child) worker that just transitioned to `running` this
    /// cycle — the exact case the gate inspects. `parent_id = None` so the
    /// deadline path applies rather than deferring to rolling-update.
    fn simple_running(id: &str, hcs: Vec<HealthCheck>) -> Deployment {
        let mut d = child_with_health_checks(id, hcs);
        d.kind = "worker".to_string();
        d.parent_id = None;
        d.set_status(DeploymentStatus::Running);
        d
    }

    #[tokio::test]
    async fn gate_keeps_running_when_no_readiness_hc() {
        // Liveness-only → legacy "running on container up", gate is a no-op.
        let pool = new_test_pool().await;
        let mut d = simple_running("gate-1", vec![liveness_command()]);
        gate_running_on_readiness(&pool, DeploymentStatus::Progressing, &mut d, None).await;
        assert_eq!(d.status, DeploymentStatus::Running);
    }

    #[tokio::test]
    async fn gate_holds_progressing_when_readiness_no_result_yet() {
        let pool = new_test_pool().await;
        let mut d = simple_running("gate-2", vec![readiness_command("ready")]);
        // No recorded result yet — not ready, hold in creating.
        gate_running_on_readiness(&pool, DeploymentStatus::Progressing, &mut d, None).await;
        assert_eq!(d.status, DeploymentStatus::Progressing);
    }

    #[tokio::test]
    async fn gate_holds_progressing_when_readiness_too_recent() {
        let pool = new_test_pool().await;
        let mut d = simple_running("gate-3", vec![readiness_command("ready")]);
        // Green only 5s ago, anti-flap default is 10s → still holding.
        insert_hc_result(&pool, "gate-3", "command", 0, "success", 5).await;
        gate_running_on_readiness(&pool, DeploymentStatus::Progressing, &mut d, None).await;
        assert_eq!(d.status, DeploymentStatus::Progressing);
    }

    #[tokio::test]
    async fn gate_keeps_running_when_readiness_green_long_enough() {
        let pool = new_test_pool().await;
        let mut d = simple_running("gate-4", vec![readiness_command("ready")]);
        insert_hc_result(&pool, "gate-4", "command", 0, "success", 30).await;
        gate_running_on_readiness(&pool, DeploymentStatus::Progressing, &mut d, None).await;
        assert_eq!(d.status, DeploymentStatus::Running);
    }

    #[tokio::test]
    async fn gate_reverts_when_readiness_failing() {
        let pool = new_test_pool().await;
        let mut d = simple_running("gate-5", vec![readiness_command("ready")]);
        insert_hc_result(&pool, "gate-5", "command", 0, "success", 60).await;
        insert_hc_result(&pool, "gate-5", "command", 0, "failed", 5).await;
        gate_running_on_readiness(&pool, DeploymentStatus::Progressing, &mut d, None).await;
        assert_eq!(d.status, DeploymentStatus::Progressing);
    }

    #[tokio::test]
    async fn gate_ignores_already_running() {
        // old_status == Running: an established deployment whose readiness is
        // now red must NOT be dragged back to creating — that's the liveness
        // checks' job. The gate only acts on a fresh creating → running.
        let pool = new_test_pool().await;
        let mut d = simple_running("gate-6", vec![readiness_command("ready")]);
        // No result → would be "not ready", but old_status is Running.
        gate_running_on_readiness(&pool, DeploymentStatus::Running, &mut d, None).await;
        assert_eq!(d.status, DeploymentStatus::Running);
    }

    #[tokio::test]
    async fn gate_does_not_touch_jobs() {
        // Jobs go straight to completed/failed and never gate on readiness.
        let pool = new_test_pool().await;
        let mut d = simple_running("gate-7", vec![readiness_command("ready")]);
        d.kind = "job".to_string();
        gate_running_on_readiness(&pool, DeploymentStatus::Progressing, &mut d, None).await;
        assert_eq!(d.status, DeploymentStatus::Running);
    }

    #[tokio::test]
    async fn gate_times_out_a_simple_deployment_after_the_deadline() {
        let pool = new_test_pool().await;
        let mut d = simple_running("gate-8", vec![readiness_command("ready")]);
        // Up for 20 minutes, readiness never green → past the deadline.
        let since = chrono::Utc::now() - chrono::Duration::seconds(1200);
        assert!(
            gate_running_on_readiness(&pool, DeploymentStatus::Progressing, &mut d, Some(since))
                .await
        );
        assert_eq!(
            d.status,
            DeploymentStatus::Progressing,
            "held, never running"
        );
    }

    /// The deadline runs from the start of the current instances, not from the
    /// deployment's creation: instances recreated after a timeout get the whole
    /// deadline again.
    #[tokio::test]
    async fn gate_gives_recreated_instances_the_whole_deadline() {
        let pool = new_test_pool().await;
        let mut d = simple_running("gate-10", vec![readiness_command("ready")]);
        d.created_at = (chrono::Utc::now() - chrono::Duration::seconds(1200)).to_string();
        let since = chrono::Utc::now() - chrono::Duration::seconds(5);
        assert!(
            !gate_running_on_readiness(&pool, DeploymentStatus::Progressing, &mut d, Some(since))
                .await
        );
        assert_eq!(d.status, DeploymentStatus::Progressing);
    }

    #[tokio::test]
    async fn gate_does_not_time_out_a_child_after_deadline() {
        // A rolling-update child past the deadline is left progressing here —
        // its deadline is the forced drain in handle_rolling_update, which
        // keeps the old version serving.
        let pool = new_test_pool().await;
        let mut d = simple_running("gate-9", vec![readiness_command("ready")]);
        d.parent_id = Some("parent-id".to_string());
        let since = chrono::Utc::now() - chrono::Duration::seconds(1200);
        assert!(
            !gate_running_on_readiness(&pool, DeploymentStatus::Progressing, &mut d, Some(since))
                .await
        );
        assert_eq!(d.status, DeploymentStatus::Progressing);
    }

    // ---- log_running_transition ----

    /// Count the `state_transition` events recorded for a deployment.
    async fn count_state_transition_events(pool: &SqlitePool, deployment_id: &str) -> i64 {
        sqlx::query_scalar::<_, i64>(
            "SELECT COUNT(*) FROM deployment_event \
             WHERE deployment_id = ? AND reason = 'state_transition'",
        )
        .bind(deployment_id)
        .fetch_one(pool)
        .await
        .expect("count state_transition events")
    }

    #[tokio::test]
    async fn running_transition_logged_when_status_lands_on_running() {
        // The honest case: entered the cycle progressing, the reconcile pass
        // flipped it to running, and the gate left it running → exactly one
        // event.
        let pool = new_test_pool().await;
        let d = simple_running("trans-1", vec![]);
        log_running_transition(&pool, DeploymentStatus::Progressing, &d).await;
        assert_eq!(count_state_transition_events(&pool, "trans-1").await, 1);
    }

    #[tokio::test]
    async fn running_transition_not_logged_when_gate_holds_progressing() {
        // The bug this fixes: the reconcile pass proposed running, the gate held
        // it progressing. No event must be persisted — `running` never
        // happened.
        let pool = new_test_pool().await;
        let mut d = simple_running("trans-2", vec![readiness_command("ready")]);
        d.set_status(DeploymentStatus::Progressing); // gate reverted it this cycle
        log_running_transition(&pool, DeploymentStatus::Progressing, &d).await;
        assert_eq!(count_state_transition_events(&pool, "trans-2").await, 0);
    }

    #[tokio::test]
    async fn running_transition_not_logged_for_already_running() {
        // Entered the cycle already Running → not a fresh transition, no event
        // (otherwise every tick of a healthy deployment would re-log it).
        let pool = new_test_pool().await;
        let d = simple_running("trans-3", vec![]);
        log_running_transition(&pool, DeploymentStatus::Running, &d).await;
        assert_eq!(count_state_transition_events(&pool, "trans-3").await, 0);
    }

    async fn queued_events(pool: &SqlitePool) -> i64 {
        sqlx::query_scalar("SELECT COUNT(*) FROM events")
            .fetch_one(pool)
            .await
            .unwrap()
    }

    /// `deployment` as it stood when the cycle loaded it, progressing.
    fn progressing(deployment: &Deployment) -> Snapshot {
        let mut loaded = deployment.clone();
        loaded.set_status(DeploymentStatus::Progressing);
        loaded.snapshot()
    }

    /// The old and new states each carry their status, and a failure only
    /// when backing off or failed.
    #[test]
    fn status_changed_payload_nests_the_old_and_new_states() {
        let mut deployment = child_with_health_checks("d1", vec![]);
        deployment.back_off(
            deployments::Reason::CrashLoop,
            "Instance a exited with code 1",
        );
        let mut loaded = deployment.clone();
        loaded.set_status(DeploymentStatus::Running);
        let old = loaded.snapshot();

        let payload = Event::deployment_status_changed(&deployment, &old).payload;

        assert_eq!(
            payload["old"],
            serde_json::json!({ "status": "running", "failure": null })
        );
        assert_eq!(
            payload["new"],
            serde_json::json!({
                "status": "backing_off",
                "failure": { "reason": "crash_loop", "message": "Instance a exited with code 1" },
            })
        );
    }

    /// A finished job's instance is retired after its `Completed` is stored.
    #[tokio::test]
    async fn a_finished_job_is_stored_before_its_instance_is_retired() {
        use crate::hypervisor::mock::MockRuntime;

        let pool = new_test_pool().await;
        let mut deployment = child_with_health_checks("job1", vec![]);
        deployment.set_status(DeploymentStatus::Progressing);
        deployments::create(&pool, &deployment).await.unwrap();
        deployment.set_status(DeploymentStatus::Completed);
        deployment.pending_retire = vec!["vm-1".to_string()];
        let runtime = MockRuntime::healthy();
        let retired = runtime.retired_log();

        write_back_then_retire(&pool, &progressing(&deployment), &mut deployment, &runtime).await;

        let stored = deployments::find(&pool, "job1").await.unwrap().unwrap();
        assert_eq!(stored.status, DeploymentStatus::Completed);
        assert_eq!(*retired.lock().unwrap(), ["vm-1"]);
        assert!(deployment.pending_retire.is_empty());
    }

    /// A finished job whose `Completed` could not be stored keeps its
    /// instance. Retired, a VM runtime would remove it, and the next cycle,
    /// reading the deployment still progressing and seeing no instance, would
    /// run the job again. Kept, it is reported ended again, and the next cycle
    /// stores the completion then retires it.
    #[tokio::test]
    async fn a_finished_job_whose_completion_was_not_stored_keeps_its_instance() {
        use crate::hypervisor::mock::MockRuntime;

        let pool = new_test_pool().await;
        let mut deployment = child_with_health_checks("job1", vec![]);
        deployment.set_status(DeploymentStatus::Progressing);
        deployments::create(&pool, &deployment).await.unwrap();
        sqlx::query(
            "CREATE TRIGGER refuse_update BEFORE UPDATE ON deployment \
             BEGIN SELECT RAISE(ABORT, 'injected'); END",
        )
        .execute(&pool)
        .await
        .unwrap();
        deployment.set_status(DeploymentStatus::Completed);
        deployment.pending_retire = vec!["vm-1".to_string()];
        let runtime = MockRuntime::healthy();
        let retired = runtime.retired_log();

        write_back_then_retire(&pool, &progressing(&deployment), &mut deployment, &runtime).await;

        let stored = deployments::find(&pool, "job1").await.unwrap().unwrap();
        assert_eq!(stored.status, DeploymentStatus::Progressing);
        assert!(
            retired.lock().unwrap().is_empty(),
            "the instance was retired with its completion unstored"
        );
    }

    /// A runtime that cannot list the parent's instances must not make a
    /// rolling parent look empty: it would be deleted with its instances
    /// still running, and nothing would remove them.
    #[tokio::test]
    async fn a_failed_listing_does_not_finish_a_rolling_update() {
        use crate::hypervisor::mock::MockRuntime;

        let pool = new_test_pool().await;
        let mut parent = child_with_health_checks("parent", vec![]);
        parent.parent_id = None;
        parent.replicas = 2;
        parent.created_at = (chrono::Utc::now() - chrono::Duration::seconds(5000)).to_string();
        deployments::create(&pool, &parent).await.unwrap();
        let mut child = child_with_health_checks("child", vec![]);
        child.parent_id = Some("parent".to_string());
        let runtime = MockRuntime::healthy().failing_list();
        let removed = runtime.removed_log();
        let mut deleted = vec![];

        handle_rolling_update(&pool, &mut child, &mut deleted, &runtime).await;

        assert!(
            deleted.is_empty(),
            "the parent was finalized on a failed listing"
        );
        assert!(removed.lock().unwrap().is_empty());
        let stored = deployments::find(&pool, "parent").await.unwrap().unwrap();
        assert_ne!(stored.status, DeploymentStatus::Deleted);
        assert_eq!(child.parent_id.as_deref(), Some("parent"));
    }

    /// A failing liveness check whose instance the runtime refuses to remove
    /// keeps the instance, and counts no restart.
    #[tokio::test]
    async fn a_removal_the_runtime_refuses_is_not_a_restart() {
        use crate::hypervisor::mock::MockRuntime;
        use crate::scheduler::health_checker::HealthChecker;

        let pool = new_test_pool().await;
        let checker = HealthChecker::new(pool.clone());
        let liveness = HealthCheck::Http {
            url: "http://localhost:80/".to_string(),
            interval: "10s".to_string(),
            timeout: "5s".to_string(),
            threshold: 1,
            on_failure: FailureAction::Restart,
            readiness: false,
            min_healthy_time: None,
            start_period: None,
        };
        let mut deployment = child_with_health_checks("sick", vec![liveness]);
        deployment.parent_id = None;
        deployment.instances = vec!["i1".to_string()];
        let runtime = MockRuntime::unhealthy("down").refusing_removal();
        let removed = runtime.removed_log();

        let terminations = run_health_checks(
            &pool,
            &mut deployment,
            DeploymentStatus::Running,
            &checker,
            &runtime,
        )
        .await;

        assert_eq!(
            *removed.lock().unwrap(),
            ["i1"],
            "the removal was attempted"
        );
        assert!(
            terminations.is_empty(),
            "a refused removal is not a restart"
        );
        assert_eq!(deployment.instances, ["i1"]);
    }

    #[tokio::test]
    async fn write_back_announces_the_status_it_stored() {
        let pool = new_test_pool().await;
        let mut deployment = child_with_health_checks("d1", vec![]);
        deployment.set_status(DeploymentStatus::Progressing);
        deployments::create(&pool, &deployment).await.unwrap();

        deployment.set_status(DeploymentStatus::Running);
        write_back(&pool, &progressing(&deployment), &deployment).await;

        assert_eq!(queued_events(&pool).await, 1);
    }

    #[tokio::test]
    async fn write_back_announces_nothing_for_a_deployment_deleted_meanwhile() {
        let pool = new_test_pool().await;
        let mut deployment = child_with_health_checks("d1", vec![]);
        deployment.set_status(DeploymentStatus::Progressing);
        deployments::create(&pool, &deployment).await.unwrap();

        // Deleted through the API while this cycle held the deployment.
        deployments::mark_deleted(&pool, "d1").await.unwrap();

        deployment.set_status(DeploymentStatus::Running);
        write_back(&pool, &progressing(&deployment), &deployment).await;

        assert_eq!(
            queued_events(&pool).await,
            0,
            "no webhook for a status never stored"
        );
        let stored = deployments::find(&pool, "d1").await.unwrap().unwrap();
        assert_eq!(stored.status, DeploymentStatus::Deleted);
    }

    /// A cycle that changed nothing stores nothing, so `updated_at` keeps the
    /// time of the last change. A change to any stored column is still
    /// written, even one that leaves the status as it was.
    #[tokio::test]
    async fn write_back_stores_only_a_change() {
        const LAST_CHANGE: &str = "2020-01-01 00:00:00";
        let pool = new_test_pool().await;
        let mut deployment = child_with_health_checks("d1", vec![]);
        deployment.set_status(DeploymentStatus::Running);
        deployments::create(&pool, &deployment).await.unwrap();
        sqlx::query("UPDATE deployment SET updated_at = ? WHERE id = 'd1'")
            .bind(LAST_CHANGE)
            .execute(&pool)
            .await
            .unwrap();

        write_back(&pool, &deployment.snapshot(), &deployment).await;

        let stored = deployments::find(&pool, "d1").await.unwrap().unwrap();
        assert_eq!(
            stored.updated_at.as_deref(),
            Some(LAST_CHANGE),
            "an unchanged deployment is not written"
        );

        let old = deployment.snapshot();
        deployment.image_digest = Some("sha256:abc".to_string());
        write_back(&pool, &old, &deployment).await;

        let stored = deployments::find(&pool, "d1").await.unwrap().unwrap();
        assert_eq!(stored.image_digest.as_deref(), Some("sha256:abc"));
        let updated_at = stored
            .updated_at
            .expect("a written row keeps an updated_at");
        assert!(
            updated_at.as_str() > LAST_CHANGE,
            "a changed column moves updated_at, got {updated_at}"
        );
        assert_eq!(
            queued_events(&pool).await,
            0,
            "the status did not change, so nothing is announced"
        );
    }

    #[test]
    fn a_failed_teardown_holds_the_name() {
        assert!(still_holds_instances(None));
    }

    #[test]
    fn a_teardown_that_left_instances_holds_the_name() {
        let mut deployment = child_with_health_checks("d1", vec![]);
        deployment.instances = vec!["c1".to_string()];
        assert!(still_holds_instances(Some(&deployment)));
    }

    #[test]
    fn a_complete_teardown_releases_the_name() {
        let mut deployment = child_with_health_checks("d1", vec![]);
        deployment.instances.clear();
        assert!(!still_holds_instances(Some(&deployment)));
    }

    fn ages(entries: &[(&str, u64)]) -> Vec<(String, Duration)> {
        entries
            .iter()
            .map(|(id, secs)| (id.to_string(), Duration::from_secs(*secs)))
            .collect()
    }

    #[test]
    fn pick_aged_instance_takes_only_the_oldest_past_the_interval() {
        let picked = pick_aged_instance(
            &ages(&[("a", 7_200), ("b", 9_000), ("c", 4_000)]),
            Duration::from_secs(3_600),
            Duration::from_secs(10),
        );
        assert_eq!(picked, Some(("b".to_string(), Duration::from_secs(9_000))));
    }

    #[test]
    fn pick_aged_instance_waits_for_the_interval() {
        let picked = pick_aged_instance(
            &ages(&[("a", 3_000), ("b", 3_500)]),
            Duration::from_secs(3_600),
            Duration::from_secs(10),
        );
        assert_eq!(picked, None);
    }

    #[test]
    fn pick_aged_instance_waits_for_the_last_replacement_to_settle() {
        // `b` was just recreated: replacing `a` now could leave no instance up.
        let picked = pick_aged_instance(
            &ages(&[("a", 9_000), ("b", 3)]),
            Duration::from_secs(3_600),
            Duration::from_secs(10),
        );
        assert_eq!(picked, None);
    }

    fn rotating(instances: &[&str], restart_interval: &str) -> Deployment {
        let mut deployment = child_with_health_checks("d1", vec![]);
        deployment.parent_id = None;
        deployment.replicas = instances.len() as u32;
        deployment.instances = instances.iter().map(|i| i.to_string()).collect();
        deployment.config = Some(crate::models::deployments::DeploymentConfig {
            image_pull_policy: "IfNotPresent".to_string(),
            server: None,
            username: None,
            password: None,
            user: None,
            use_host_auth: false,
            image_pull_secret: None,
            stop_timeout: None,
            restart_interval: Some(restart_interval.to_string()),
            boot_volume: None,
            persistent_disk: None,
            cloud_init: None,
            environment_units: Vec::new(),
        });
        deployment
    }

    fn hours_ago(hours: i64) -> chrono::DateTime<chrono::Utc> {
        chrono::Utc::now() - chrono::Duration::hours(hours)
    }

    /// Run the replacement step once, as a scheduler cycle would.
    async fn cycle(
        pool: &SqlitePool,
        deployment: &mut Deployment,
        in_rollout: bool,
        last_instances: &mut HashMap<String, Vec<String>>,
        runtime: &dyn RuntimeLifecycle,
    ) {
        replace_aged_instance(pool, deployment, in_rollout, last_instances, runtime).await;
    }

    /// The set of instances `deployment` had at the end of a previous cycle,
    /// as the scheduler would have recorded it.
    fn steady(deployment: &Deployment) -> HashMap<String, Vec<String>> {
        let mut instances = deployment.instances.clone();
        instances.sort();
        HashMap::from([(deployment.id.clone(), instances)])
    }

    async fn record_check(
        pool: &SqlitePool,
        deployment_id: &str,
        instance_id: Option<&str>,
        status: &str,
    ) {
        let now = chrono::Utc::now().to_rfc3339();
        sqlx::query(
            "INSERT INTO health_check (id, deployment_id, instance_id, check_type, status, message, created_at, started_at, finished_at) VALUES (?, ?, ?, 'tcp', ?, NULL, ?, ?, ?)",
        )
        .bind(uuid::Uuid::new_v4().to_string())
        .bind(deployment_id)
        .bind(instance_id)
        .bind(status)
        .bind(&now)
        .bind(&now)
        .bind(&now)
        .execute(pool)
        .await
        .unwrap();
    }

    fn readiness_check() -> HealthCheck {
        serde_json::from_value(serde_json::json!({
            "type": "tcp", "port": 80, "interval": "2s", "timeout": "1s",
            "threshold": 2, "on_failure": "restart", "readiness": true
        }))
        .unwrap()
    }

    #[tokio::test]
    async fn replace_aged_instance_removes_one_instance_per_cycle() {
        use crate::hypervisor::mock::MockRuntime;

        let pool = new_test_pool().await;
        let runtime = MockRuntime::healthy()
            .with_started_at("a", hours_ago(30))
            .with_started_at("b", hours_ago(26));
        let removed = runtime.removed_log();
        let mut deployment = rotating(&["a", "b"], "24h");
        let mut last = steady(&deployment);

        cycle(&pool, &mut deployment, false, &mut last, &runtime).await;

        // Both are past 24h; only the oldest goes, and not as a crash.
        assert_eq!(*removed.lock().unwrap(), vec!["a".to_string()]);
        assert_eq!(deployment.instances, vec!["b".to_string()]);
        assert_eq!(deployment.restart_count, 0);
        assert!(
            deployment
                .pending_events
                .iter()
                .any(|e| e.reason.as_deref() == Some("scheduled_restart"))
        );

        // Next cycle, before the replacement exists: one instance short, so
        // `b` is left alone.
        cycle(&pool, &mut deployment, false, &mut last, &runtime).await;
        assert_eq!(removed.lock().unwrap().len(), 1);
    }

    #[tokio::test]
    async fn replace_aged_instance_waits_for_a_first_steady_cycle() {
        use crate::hypervisor::mock::MockRuntime;

        let pool = new_test_pool().await;
        let runtime = MockRuntime::healthy().with_started_at("a", hours_ago(30));
        let removed = runtime.removed_log();
        let mut deployment = rotating(&["a"], "24h");
        let mut last = HashMap::new();

        // First sight of the deployment: nothing to compare with yet.
        cycle(&pool, &mut deployment, false, &mut last, &runtime).await;
        assert!(removed.lock().unwrap().is_empty());

        // Same instances one cycle later: now it is steady.
        cycle(&pool, &mut deployment, false, &mut last, &runtime).await;
        assert_eq!(*removed.lock().unwrap(), vec!["a".to_string()]);
    }

    #[tokio::test]
    async fn replace_aged_instance_skips_a_cycle_that_changed_the_instances() {
        use crate::hypervisor::mock::MockRuntime;

        // An autoscaler scale-down: the runtime removed `c` this cycle, which
        // leaves the deployment exactly at its new, lower target.
        let pool = new_test_pool().await;
        let runtime = MockRuntime::healthy()
            .with_started_at("a", hours_ago(30))
            .with_started_at("b", hours_ago(26));
        let removed = runtime.removed_log();
        let mut deployment = rotating(&["a", "b"], "24h");
        let mut last = HashMap::from([(
            deployment.id.clone(),
            vec!["a".to_string(), "b".to_string(), "c".to_string()],
        )]);

        cycle(&pool, &mut deployment, false, &mut last, &runtime).await;

        assert!(removed.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn replace_aged_instance_leaves_a_rolling_update_alone() {
        use crate::hypervisor::mock::MockRuntime;

        let pool = new_test_pool().await;
        let runtime = MockRuntime::healthy().with_started_at("a", hours_ago(30));
        let removed = runtime.removed_log();

        // A deployment in a rollout at the start of the cycle, including one
        // whose rollout just completed and lost its `parent_id`.
        let mut deployment = rotating(&["a"], "24h");
        let mut last = steady(&deployment);
        cycle(&pool, &mut deployment, true, &mut last, &runtime).await;

        assert!(removed.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn replace_aged_instance_decides_nothing_without_every_age() {
        use crate::hypervisor::mock::MockRuntime;

        // `b`'s start time is unknown to the runtime.
        let pool = new_test_pool().await;
        let runtime = MockRuntime::healthy().with_started_at("a", hours_ago(30));
        let removed = runtime.removed_log();
        let mut deployment = rotating(&["a", "b"], "24h");
        let mut last = steady(&deployment);

        cycle(&pool, &mut deployment, false, &mut last, &runtime).await;

        assert!(removed.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn replace_aged_instance_waits_for_failing_checks_to_clear() {
        use crate::hypervisor::mock::MockRuntime;

        // `b` replaced an instance an hour ago and has been failing since.
        let pool = new_test_pool().await;
        let runtime = MockRuntime::healthy()
            .with_started_at("a", hours_ago(30))
            .with_started_at("b", hours_ago(1));
        let removed = runtime.removed_log();
        let mut deployment = rotating(&["a", "b"], "24h");
        deployment.health_checks = vec![readiness_check()];
        let mut last = steady(&deployment);
        record_check(&pool, &deployment.id, Some("b"), "success").await;
        record_check(&pool, &deployment.id, Some("b"), "failed").await;

        cycle(&pool, &mut deployment, false, &mut last, &runtime).await;

        assert!(removed.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn replace_aged_instance_waits_for_readiness_to_be_proven() {
        use crate::hypervisor::mock::MockRuntime;

        let pool = new_test_pool().await;
        let runtime = MockRuntime::healthy()
            .with_started_at("a", hours_ago(30))
            .with_started_at("b", hours_ago(1));
        let removed = runtime.removed_log();
        let mut deployment = rotating(&["a", "b"], "24h");
        deployment.health_checks = vec![readiness_check()];
        let mut last = steady(&deployment);

        // No readiness result since `b` started: not proven ready.
        cycle(&pool, &mut deployment, false, &mut last, &runtime).await;
        assert!(removed.lock().unwrap().is_empty());

        // A success from `a` says nothing about `b`.
        record_check(&pool, &deployment.id, Some("a"), "success").await;
        cycle(&pool, &mut deployment, false, &mut last, &runtime).await;
        assert!(removed.lock().unwrap().is_empty());

        record_check(&pool, &deployment.id, Some("b"), "success").await;
        cycle(&pool, &mut deployment, false, &mut last, &runtime).await;
        assert_eq!(*removed.lock().unwrap(), vec!["a".to_string()]);
    }

    #[tokio::test]
    async fn replace_aged_instance_ignores_failures_of_an_instance_already_gone() {
        use crate::hypervisor::mock::MockRuntime;

        // `old` failed while it was being replaced by `b`; it no longer runs.
        let pool = new_test_pool().await;
        let runtime = MockRuntime::healthy()
            .with_started_at("a", hours_ago(30))
            .with_started_at("b", hours_ago(1));
        let removed = runtime.removed_log();
        let mut deployment = rotating(&["a", "b"], "24h");
        deployment.health_checks = vec![readiness_check()];
        let mut last = steady(&deployment);
        record_check(&pool, &deployment.id, Some("old"), "failed").await;
        record_check(&pool, &deployment.id, Some("b"), "success").await;

        cycle(&pool, &mut deployment, false, &mut last, &runtime).await;

        assert_eq!(*removed.lock().unwrap(), vec!["a".to_string()]);
    }

    #[tokio::test]
    async fn replace_aged_instance_holds_on_a_failure_of_unknown_instance() {
        use crate::hypervisor::mock::MockRuntime;

        // A result stored before instances were recorded.
        let pool = new_test_pool().await;
        let runtime = MockRuntime::healthy()
            .with_started_at("a", hours_ago(30))
            .with_started_at("b", hours_ago(1));
        let removed = runtime.removed_log();
        let mut deployment = rotating(&["a", "b"], "24h");
        deployment.health_checks = vec![readiness_check()];
        let mut last = steady(&deployment);
        record_check(&pool, &deployment.id, Some("b"), "success").await;
        record_check(&pool, &deployment.id, None, "failed").await;

        cycle(&pool, &mut deployment, false, &mut last, &runtime).await;

        assert!(removed.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn replace_aged_instance_keeps_an_instance_the_runtime_would_not_remove() {
        use crate::hypervisor::mock::MockRuntime;

        let pool = new_test_pool().await;
        let runtime = MockRuntime::healthy()
            .with_started_at("a", hours_ago(30))
            .refusing_removal();
        let mut deployment = rotating(&["a"], "24h");
        let mut last = steady(&deployment);

        cycle(&pool, &mut deployment, false, &mut last, &runtime).await;

        assert_eq!(deployment.instances, vec!["a".to_string()]);
        let event = deployment.pending_events.last().unwrap();
        assert_eq!(event.level, "warning");
        assert!(event.message.contains("keeps running"));
    }
}
