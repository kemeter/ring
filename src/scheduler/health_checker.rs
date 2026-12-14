use crate::models::deployment_event::DeploymentEvent;
use crate::models::deployments::{Deployment, DeploymentStatus};
use crate::models::health_check::{
    FailureAction, HealthCheck, HealthCheckResult, HealthCheckStatus,
};
use chrono::Utc;
use sqlx::SqlitePool;
use std::collections::HashMap;
use std::sync::Arc;
use tokio::sync::Mutex;
use tokio::time::timeout;
use uuid::Uuid;

pub(crate) struct HealthCheckOutcome {
    pub(crate) results: Vec<HealthCheckResult>,
    pub(crate) events: Vec<DeploymentEvent>,
    pub(crate) proposed_status: Option<DeploymentStatus>,
    pub(crate) instances_to_remove: Vec<String>,
    /// Structured record of each `on_failure` action that fired this cycle, so
    /// the scheduler can emit a `deployment.health_check_failed` webhook
    /// without re-parsing the human-readable event message.
    pub(crate) health_check_failures: Vec<HealthCheckFailure>,
}

/// One `on_failure` action that fired, captured for the outbound webhook.
pub(crate) struct HealthCheckFailure {
    pub(crate) instance_id: String,
    /// The action that fired: `"restart"`, `"stop"`, or `"alert"`.
    pub(crate) action: &'static str,
    pub(crate) message: String,
}

pub(crate) struct HealthChecker {
    pool: SqlitePool,
    failure_counts: Arc<Mutex<HashMap<String, u32>>>,
}

impl HealthChecker {
    pub(crate) fn new(pool: SqlitePool) -> Self {
        Self {
            pool,
            failure_counts: Arc::new(Mutex::new(HashMap::new())),
        }
    }

    pub(crate) async fn execute_checks(
        &self,
        deployment: &Deployment,
        old_status: DeploymentStatus,
        runtime: &dyn crate::hypervisor::lifecycle_trait::RuntimeLifecycle,
    ) -> HealthCheckOutcome {
        let mut outcome = HealthCheckOutcome {
            results: Vec::new(),
            events: Vec::new(),
            proposed_status: None,
            instances_to_remove: Vec::new(),
            health_check_failures: Vec::new(),
        };

        // Checks run in two statuses of a deployment's life:
        //
        // - `running`: the full set runs (readiness + liveness) and failures
        //   drive the `on_failure` actions (restart / stop / alert). This is
        //   the established behaviour.
        // - `progressing`: only `readiness: true` checks run, and purely to
        //   *record results* — they feed the readiness gate that decides when
        //   the deployment may enter `running` (see
        //   `scheduler::gate_running_on_readiness`). A readiness probe that
        //   isn't green yet during boot is not a failure, so we never touch the
        //   failure counter or fire `on_failure` here.
        //
        // Jobs never run health checks: they go straight to
        // `completed`/`failed` and never sit in a readiness-gated `running`.
        //
        // The mode is keyed on `old_status` — the status *entering* the cycle —
        // not `deployment.status`, which the reconcile pass has already flipped
        // `progressing → running` (once an instance stays up, before
        // `gate_running_on_readiness` validates readiness later in the same
        // cycle). Reading the current status here would treat a still-booting
        // deployment as `running` and fire liveness `on_failure` against an app
        // that isn't ready yet — restarting it in a loop. `old_status` stays
        // `progressing` until a gate-validated `running` is persisted, so
        // liveness checks only act once the deployment is genuinely established.
        let creating_status = match old_status {
            DeploymentStatus::Running => false,
            DeploymentStatus::Progressing if deployment.kind != "job" => true,
            _ => return outcome,
        };

        for instance_id in &deployment.instances {
            for (hc_index, health_check) in deployment.health_checks.iter().enumerate() {
                // While progressing only the readiness checks are relevant; a
                // liveness probe has no meaning before the app is ready.
                if creating_status && !health_check.is_readiness() {
                    continue;
                }

                let mut result = self
                    .execute_single_check_with_runtime(
                        runtime,
                        deployment,
                        health_check,
                        instance_id,
                    )
                    .await;
                result.check_index = u32::try_from(hc_index).ok();

                // In the creating status we only persist the result for the
                // gate to read; no failure counting, no `on_failure` action.
                if !creating_status {
                    let key = format!("{}:{}:{}", deployment.id, instance_id, hc_index);
                    if matches!(
                        result.status,
                        HealthCheckStatus::Failed | HealthCheckStatus::Timeout
                    ) {
                        let should_trigger_action = self
                            .increment_failure_count(&key, health_check.threshold())
                            .await;
                        if should_trigger_action {
                            self.handle_failure(
                                &mut outcome,
                                deployment,
                                health_check,
                                &result,
                                instance_id,
                            );
                            self.reset_failure_count(&key).await;
                        }
                    } else {
                        self.reset_failure_count(&key).await;
                    }
                }

                outcome.results.push(result);
            }
        }

        outcome
    }

    async fn execute_single_check_with_runtime(
        &self,
        runtime: &dyn crate::hypervisor::lifecycle_trait::RuntimeLifecycle,
        deployment: &Deployment,
        health_check: &HealthCheck,
        instance_id: &str,
    ) -> HealthCheckResult {
        let created_time = Utc::now();
        let start_time = Utc::now();
        let timeout_duration = match HealthCheck::parse_duration(health_check.timeout()) {
            Ok(duration) => duration,
            Err(e) => {
                return HealthCheckResult {
                    id: Uuid::new_v4().to_string(),
                    deployment_id: deployment.id.clone(),
                    instance_id: Some(instance_id.to_string()),
                    check_type: health_check.check_type().to_string(),
                    check_index: None,
                    status: HealthCheckStatus::Failed,
                    message: Some(format!("Invalid timeout duration: {}", e)),
                    created_at: created_time.to_rfc3339(),
                    started_at: start_time.to_rfc3339(),
                    finished_at: Utc::now().to_rfc3339(),
                };
            }
        };

        let result = timeout(timeout_duration, async {
            runtime
                .execute_health_check(instance_id, health_check)
                .await
        })
        .await;

        let end_time = Utc::now();

        match result {
            Ok(check_result) => HealthCheckResult {
                id: Uuid::new_v4().to_string(),
                deployment_id: deployment.id.clone(),
                instance_id: Some(instance_id.to_string()),
                check_type: health_check.check_type().to_string(),
                check_index: None,
                status: check_result.0,
                message: check_result.1,
                created_at: created_time.to_rfc3339(),
                started_at: start_time.to_rfc3339(),
                finished_at: end_time.to_rfc3339(),
            },
            Err(_) => HealthCheckResult {
                id: Uuid::new_v4().to_string(),
                deployment_id: deployment.id.clone(),
                instance_id: Some(instance_id.to_string()),
                check_type: health_check.check_type().to_string(),
                check_index: None,
                status: HealthCheckStatus::Timeout,
                message: Some("Health check timed out".to_string()),
                created_at: created_time.to_rfc3339(),
                started_at: start_time.to_rfc3339(),
                finished_at: end_time.to_rfc3339(),
            },
        }
    }

    pub(crate) async fn store_result(&self, result: &HealthCheckResult) {
        debug!(
            "Attempting to store health check result for deployment: {}",
            result.deployment_id
        );

        let status_str = match result.status {
            HealthCheckStatus::Success => "success",
            HealthCheckStatus::Failed => "failed",
            HealthCheckStatus::Timeout => "timeout",
        };

        let message = result.message.as_deref();
        if let Err(e) = sqlx::query(
            "INSERT INTO health_check (id, deployment_id, instance_id, check_type, check_index, status, message, created_at, started_at, finished_at) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?)"
        )
            .bind(&result.id)
            .bind(&result.deployment_id)
            .bind(&result.instance_id)
            .bind(&result.check_type)
            .bind(result.check_index.map(i64::from))
            .bind(status_str)
            .bind(message)
            .bind(&result.created_at)
            .bind(&result.started_at)
            .bind(&result.finished_at)
            .execute(&self.pool)
            .await
        {
            error!("Failed to store health check result for deployment {}: {}", result.deployment_id, e);
        } else {
            debug!("Health check result stored for deployment {}: {:?}", result.deployment_id, result.status);
        }
    }

    async fn increment_failure_count(&self, key: &str, threshold: u32) -> bool {
        let mut counts = self.failure_counts.lock().await;
        let current_count = counts.entry(key.to_string()).or_insert(0);
        *current_count += 1;

        debug!(
            "Health check failure count for {}: {}/{}",
            key, *current_count, threshold
        );

        *current_count >= threshold
    }

    async fn reset_failure_count(&self, key: &str) {
        let mut counts = self.failure_counts.lock().await;
        if counts.remove(key).is_some() {
            debug!("Reset failure count for {}", key);
        }
    }

    fn handle_failure(
        &self,
        outcome: &mut HealthCheckOutcome,
        deployment: &Deployment,
        health_check: &HealthCheck,
        result: &HealthCheckResult,
        instance_id: &str,
    ) {
        let action = health_check.on_failure();

        match action {
            FailureAction::Restart => {
                info!(
                    "Health check failed for instance {} in deployment {}, triggering restart",
                    instance_id, deployment.id
                );

                let message = format!(
                    "Health check failed for instance {} ({}), triggering instance restart",
                    instance_id,
                    result.message.as_deref().unwrap_or("unknown error")
                );
                outcome.events.push(DeploymentEvent::new(
                    deployment.id.clone(),
                    "warning",
                    message.clone(),
                    "health_checker",
                    Some("health_check_instance_restart"),
                ));
                outcome.health_check_failures.push(HealthCheckFailure {
                    instance_id: instance_id.to_string(),
                    action: "restart",
                    message,
                });

                outcome.instances_to_remove.push(instance_id.to_string());
            }
            FailureAction::Stop => {
                info!(
                    "Health check failed for instance {} in deployment {}, triggering deployment stop",
                    instance_id, deployment.id
                );

                outcome.proposed_status = Some(DeploymentStatus::Deleted);
                let message = format!(
                    "Health check failed for instance {} ({}), triggering deployment stop",
                    instance_id,
                    result.message.as_deref().unwrap_or("unknown error")
                );
                outcome.events.push(DeploymentEvent::new(
                    deployment.id.clone(),
                    "warning",
                    message.clone(),
                    "health_checker",
                    Some("health_check_stop"),
                ));
                outcome.health_check_failures.push(HealthCheckFailure {
                    instance_id: instance_id.to_string(),
                    action: "stop",
                    message,
                });

                info!(
                    "Deployment {} marked deleted by health checker due to instance {} failure",
                    deployment.id, instance_id
                );
            }
            FailureAction::Alert => {
                info!(
                    "Health check failed for instance {} in deployment {}, sending alert",
                    instance_id, deployment.id
                );

                let message = format!(
                    "Health check failed for instance {}: {}",
                    instance_id,
                    result.message.as_deref().unwrap_or("unknown error")
                );
                outcome.events.push(DeploymentEvent::new(
                    deployment.id.clone(),
                    "error",
                    message.clone(),
                    "health_checker",
                    Some("health_check_alert"),
                ));
                outcome.health_check_failures.push(HealthCheckFailure {
                    instance_id: instance_id.to_string(),
                    action: "alert",
                    message,
                });
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::hypervisor::mock::MockRuntime;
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

    fn make_deployment(
        id: &str,
        instances: Vec<String>,
        health_checks: Vec<HealthCheck>,
    ) -> Deployment {
        Deployment {
            admitted_image: Default::default(),
            boot_volume_size: None,
            id: id.to_string(),
            created_at: chrono::Utc::now().to_rfc3339(),
            updated_at: None,
            status: DeploymentStatus::Running,
            reason: None,
            message: None,
            restart_count: 0,
            namespace: "test".to_string(),
            name: "test-deployment".to_string(),
            image: "nginx:alpine".to_string(),
            config: None,
            runtime: "mock".to_string(),
            kind: "deployment".to_string(),
            replicas: 1,
            command: vec![],
            instances,
            labels: HashMap::new(),
            environment: HashMap::new(),
            volumes: "".to_string(),
            health_checks,
            resources: None,
            autoscale: None,
            desired_replicas: None,
            image_digest: None,
            ports: vec![],
            pending_events: vec![],
            pending_retire: vec![],
            waiting: None,
            parent_id: None,
            network: None,
            restart: None,
        }
    }

    #[tokio::test]
    async fn tcp_health_check_success() {
        let pool = new_test_pool().await;
        let checker = HealthChecker::new(pool);
        let runtime = MockRuntime::healthy();

        let deployment = make_deployment(
            "test-tcp-success",
            vec!["instance-1".to_string()],
            vec![HealthCheck::Tcp {
                port: 80,
                interval: "5s".to_string(),
                timeout: "10s".to_string(),
                threshold: 3,
                on_failure: FailureAction::Restart,
                readiness: false,
                min_healthy_time: None,
                start_period: None,
            }],
        );

        let outcome = checker
            .execute_checks(&deployment, deployment.status, &runtime)
            .await;

        assert_eq!(outcome.results.len(), 1);
        assert!(matches!(
            outcome.results[0].status,
            HealthCheckStatus::Success
        ));
        assert_eq!(
            outcome.results[0].instance_id.as_ref(),
            deployment.instances.first(),
            "a result records the instance it probed"
        );
        assert!(outcome.instances_to_remove.is_empty());
        assert!(outcome.proposed_status.is_none());
    }

    #[tokio::test]
    async fn tcp_health_check_failure_triggers_restart() {
        let pool = new_test_pool().await;
        let checker = HealthChecker::new(pool);
        let runtime = MockRuntime::unhealthy("connection refused");

        let deployment = make_deployment(
            "test-tcp-fail",
            vec!["instance-1".to_string()],
            vec![HealthCheck::Tcp {
                port: 9999,
                interval: "5s".to_string(),
                timeout: "5s".to_string(),
                threshold: 1,
                on_failure: FailureAction::Restart,
                readiness: false,
                min_healthy_time: None,
                start_period: None,
            }],
        );

        let outcome = checker
            .execute_checks(&deployment, deployment.status, &runtime)
            .await;

        assert_eq!(outcome.results.len(), 1);
        assert!(matches!(
            outcome.results[0].status,
            HealthCheckStatus::Failed
        ));
        assert_eq!(outcome.instances_to_remove, vec!["instance-1".to_string()]);
        assert!(
            outcome
                .events
                .iter()
                .any(|e| e.reason.as_deref() == Some("health_check_instance_restart"))
        );

        // The structured failure record feeding the
        // `deployment.health_check_failed` webhook.
        assert_eq!(outcome.health_check_failures.len(), 1);
        assert_eq!(outcome.health_check_failures[0].action, "restart");
        assert_eq!(outcome.health_check_failures[0].instance_id, "instance-1");
    }

    #[tokio::test]
    async fn http_health_check_success() {
        let pool = new_test_pool().await;
        let checker = HealthChecker::new(pool);
        let runtime = MockRuntime::healthy();

        let deployment = make_deployment(
            "test-http-success",
            vec!["instance-1".to_string()],
            vec![HealthCheck::Http {
                url: "http://localhost:80/".to_string(),
                interval: "5s".to_string(),
                timeout: "10s".to_string(),
                threshold: 3,
                on_failure: FailureAction::Restart,
                readiness: false,
                min_healthy_time: None,
                start_period: None,
            }],
        );

        let outcome = checker
            .execute_checks(&deployment, deployment.status, &runtime)
            .await;

        assert_eq!(outcome.results.len(), 1);
        assert!(matches!(
            outcome.results[0].status,
            HealthCheckStatus::Success
        ));
        assert!(outcome.instances_to_remove.is_empty());
    }

    #[tokio::test]
    async fn command_health_check_success() {
        let pool = new_test_pool().await;
        let checker = HealthChecker::new(pool);
        let runtime = MockRuntime::healthy();

        let deployment = make_deployment(
            "test-cmd-success",
            vec!["instance-1".to_string()],
            vec![HealthCheck::Command {
                command: "true".to_string(),
                interval: "5s".to_string(),
                timeout: "10s".to_string(),
                threshold: 3,
                on_failure: FailureAction::Restart,
                readiness: false,
                min_healthy_time: None,
                start_period: None,
            }],
        );

        let outcome = checker
            .execute_checks(&deployment, deployment.status, &runtime)
            .await;

        assert_eq!(outcome.results.len(), 1);
        assert!(matches!(
            outcome.results[0].status,
            HealthCheckStatus::Success
        ));
        assert!(outcome.instances_to_remove.is_empty());
    }

    #[tokio::test]
    async fn threshold_counting() {
        let pool = new_test_pool().await;
        let checker = HealthChecker::new(pool);
        let runtime = MockRuntime::unhealthy("connection refused");

        let deployment = make_deployment(
            "test-threshold",
            vec!["instance-1".to_string()],
            vec![HealthCheck::Tcp {
                port: 9999,
                interval: "5s".to_string(),
                timeout: "5s".to_string(),
                threshold: 3,
                on_failure: FailureAction::Restart,
                readiness: false,
                min_healthy_time: None,
                start_period: None,
            }],
        );

        // Call 1: failure count = 1/3, no action
        let outcome1 = checker
            .execute_checks(&deployment, deployment.status, &runtime)
            .await;
        assert!(outcome1.instances_to_remove.is_empty());
        assert!(outcome1.events.is_empty());

        // Call 2: failure count = 2/3, no action
        let outcome2 = checker
            .execute_checks(&deployment, deployment.status, &runtime)
            .await;
        assert!(outcome2.instances_to_remove.is_empty());
        assert!(outcome2.events.is_empty());

        // Call 3: failure count = 3/3, triggers restart
        let outcome3 = checker
            .execute_checks(&deployment, deployment.status, &runtime)
            .await;
        assert_eq!(outcome3.instances_to_remove, vec!["instance-1".to_string()]);
        assert!(
            outcome3
                .events
                .iter()
                .any(|e| e.reason.as_deref() == Some("health_check_instance_restart"))
        );
    }

    #[tokio::test]
    async fn failure_action_stop() {
        let pool = new_test_pool().await;
        let checker = HealthChecker::new(pool);
        let runtime = MockRuntime::unhealthy("connection refused");

        let deployment = make_deployment(
            "test-stop",
            vec!["instance-1".to_string()],
            vec![HealthCheck::Tcp {
                port: 9999,
                interval: "5s".to_string(),
                timeout: "5s".to_string(),
                threshold: 1,
                on_failure: FailureAction::Stop,
                readiness: false,
                min_healthy_time: None,
                start_period: None,
            }],
        );

        let outcome = checker
            .execute_checks(&deployment, deployment.status, &runtime)
            .await;

        assert_eq!(outcome.proposed_status, Some(DeploymentStatus::Deleted));
        assert!(
            outcome
                .events
                .iter()
                .any(|e| e.reason.as_deref() == Some("health_check_stop"))
        );
        assert!(outcome.instances_to_remove.is_empty());
    }

    #[tokio::test]
    async fn failure_action_alert() {
        let pool = new_test_pool().await;
        let checker = HealthChecker::new(pool);
        let runtime = MockRuntime::unhealthy("connection refused");

        let deployment = make_deployment(
            "test-alert",
            vec!["instance-1".to_string()],
            vec![HealthCheck::Tcp {
                port: 9999,
                interval: "5s".to_string(),
                timeout: "5s".to_string(),
                threshold: 1,
                on_failure: FailureAction::Alert,
                readiness: false,
                min_healthy_time: None,
                start_period: None,
            }],
        );

        let outcome = checker
            .execute_checks(&deployment, deployment.status, &runtime)
            .await;

        assert!(outcome.proposed_status.is_none());
        assert!(outcome.instances_to_remove.is_empty());
        assert!(
            outcome
                .events
                .iter()
                .any(|e| e.reason.as_deref() == Some("health_check_alert"))
        );
        assert!(outcome.events.iter().any(|e| e.level == "error"));
    }

    #[tokio::test]
    async fn store_result_persists_to_db() {
        let pool = new_test_pool().await;
        let checker = HealthChecker::new(pool.clone());

        let result = HealthCheckResult {
            id: uuid::Uuid::new_v4().to_string(),
            deployment_id: "test-persist".to_string(),
            instance_id: Some("instance-1".to_string()),
            check_type: "tcp".to_string(),
            check_index: None,
            status: HealthCheckStatus::Success,
            message: Some("OK".to_string()),
            created_at: chrono::Utc::now().to_rfc3339(),
            started_at: chrono::Utc::now().to_rfc3339(),
            finished_at: chrono::Utc::now().to_rfc3339(),
        };

        checker.store_result(&result).await;

        let row = sqlx::query_as::<_, (String, String, String, String, Option<String>)>(
            "SELECT id, deployment_id, check_type, status, instance_id FROM health_check WHERE id = ?",
        )
        .bind(&result.id)
        .fetch_one(&pool)
        .await
        .expect("Health check result should be persisted");

        assert_eq!(row.0, result.id);
        assert_eq!(row.1, "test-persist");
        assert_eq!(row.2, "tcp");
        assert_eq!(row.3, "success");
        assert_eq!(row.4.as_deref(), Some("instance-1"));
    }

    // ---- creating-status readiness probing ----

    fn readiness_tcp() -> HealthCheck {
        HealthCheck::Tcp {
            port: 80,
            interval: "5s".to_string(),
            timeout: "5s".to_string(),
            threshold: 1,
            on_failure: FailureAction::Restart,
            readiness: true,
            min_healthy_time: None,
            start_period: None,
        }
    }

    fn liveness_tcp() -> HealthCheck {
        HealthCheck::Tcp {
            port: 9999,
            interval: "5s".to_string(),
            timeout: "5s".to_string(),
            threshold: 1,
            on_failure: FailureAction::Restart,
            readiness: false,
            min_healthy_time: None,
            start_period: None,
        }
    }

    #[tokio::test]
    async fn readiness_checks_run_during_creating() {
        // While progressing, a readiness check still runs so the gate has data
        // to read — even though the deployment isn't running yet.
        let pool = new_test_pool().await;
        let checker = HealthChecker::new(pool);
        let runtime = MockRuntime::healthy();

        let mut deployment = make_deployment(
            "creating-readiness",
            vec!["instance-1".to_string()],
            vec![readiness_tcp()],
        );
        deployment.set_status(DeploymentStatus::Progressing);

        let outcome = checker
            .execute_checks(&deployment, deployment.status, &runtime)
            .await;

        assert_eq!(outcome.results.len(), 1);
        assert!(matches!(
            outcome.results[0].status,
            HealthCheckStatus::Success
        ));
    }

    #[tokio::test]
    async fn liveness_checks_skipped_during_creating() {
        // While progressing, only readiness checks run; the liveness check is
        // skipped (it has no meaning before the app is ready). With a failing
        // runtime, the readiness result is recorded but no action fires.
        let pool = new_test_pool().await;
        let checker = HealthChecker::new(pool);
        let runtime = MockRuntime::unhealthy("connection refused");

        let mut deployment = make_deployment(
            "creating-mixed",
            vec!["instance-1".to_string()],
            vec![readiness_tcp(), liveness_tcp()],
        );
        deployment.set_status(DeploymentStatus::Progressing);

        let outcome = checker
            .execute_checks(&deployment, deployment.status, &runtime)
            .await;

        // Only the readiness check ran (one result), the liveness was skipped.
        assert_eq!(outcome.results.len(), 1);
    }

    #[tokio::test]
    async fn liveness_skipped_when_old_status_progressing_despite_running_flip() {
        // Regression: the scheduler flips `progressing → running` optimistically
        // (the instant an instance exists) *before* health checks run and before
        // the readiness gate validates it. So `deployment.status` can read
        // `running` while the deployment is still booting. The status must key on
        // `old_status` (the status entering the cycle), not the flipped current
        // one — otherwise a liveness check fires `on_failure: restart` against a
        // not-yet-ready app and restarts it in an endless loop.
        let pool = new_test_pool().await;
        let checker = HealthChecker::new(pool);
        let runtime = MockRuntime::unhealthy("connection refused");

        let mut deployment = make_deployment(
            "optimistic-flip",
            vec!["instance-1".to_string()],
            vec![readiness_tcp(), liveness_tcp()],
        );
        // The current status is the optimistic `running`; the status entering the
        // cycle was still `progressing`.
        deployment.set_status(DeploymentStatus::Running);
        let old_status = DeploymentStatus::Progressing;

        let outcome = checker
            .execute_checks(&deployment, old_status, &runtime)
            .await;

        // Treated as the creating status: only readiness ran, liveness skipped,
        // and crucially no restart was queued despite the failing runtime.
        assert_eq!(outcome.results.len(), 1);
        assert!(outcome.instances_to_remove.is_empty());
        assert!(outcome.health_check_failures.is_empty());
    }

    #[tokio::test]
    async fn creating_failures_do_not_trigger_actions() {
        // A readiness probe that fails during boot is not a failure to act on:
        // the result is recorded but no restart/stop is proposed.
        let pool = new_test_pool().await;
        let checker = HealthChecker::new(pool);
        let runtime = MockRuntime::unhealthy("connection refused");

        let mut deployment = make_deployment(
            "creating-fail",
            vec!["instance-1".to_string()],
            vec![readiness_tcp()],
        );
        deployment.set_status(DeploymentStatus::Progressing);

        let outcome = checker
            .execute_checks(&deployment, deployment.status, &runtime)
            .await;

        assert_eq!(outcome.results.len(), 1);
        assert!(matches!(
            outcome.results[0].status,
            HealthCheckStatus::Failed
        ));
        assert!(
            outcome.instances_to_remove.is_empty(),
            "no restart during creating"
        );
        assert!(
            outcome.events.is_empty(),
            "no on_failure events during creating"
        );
        assert!(outcome.proposed_status.is_none());
    }

    #[tokio::test]
    async fn jobs_skip_health_checks_during_creating() {
        // Jobs never gate on readiness; they go straight to completed/failed.
        let pool = new_test_pool().await;
        let checker = HealthChecker::new(pool);
        let runtime = MockRuntime::healthy();

        let mut deployment = make_deployment(
            "creating-job",
            vec!["instance-1".to_string()],
            vec![readiness_tcp()],
        );
        deployment.set_status(DeploymentStatus::Progressing);
        deployment.kind = "job".to_string();

        let outcome = checker
            .execute_checks(&deployment, deployment.status, &runtime)
            .await;

        assert!(outcome.results.is_empty(), "jobs run no checks in creating");
    }
}
