use super::{DockerImage, ImagePullPolicy, ImageReference, parse_image_reference, tiny_id};
use crate::hypervisor::error::RuntimeError;
use crate::hypervisor::lifecycle_trait::VolumeRemoval;
use crate::models::deployments::{
    Deployment, EnvValue, NetworkMode, parse_cpu_string, parse_memory_string,
};
use crate::models::health_check::HealthCheck;
use crate::models::volume::{ResolvedMount, create_live_config};
use bollard::{
    Docker,
    auth::DockerCredentials,
    models::{
        ContainerCreateBody, EndpointSettings, HealthConfig, HostConfig, Mount, MountType,
        MountVolumeOptions, MountVolumeOptionsDriverConfig, NetworkCreateRequest, NetworkingConfig,
        PortBinding,
    },
    query_parameters::{
        CreateContainerOptionsBuilder, CreateImageOptionsBuilder, InspectImageOptions,
        InspectNetworkOptionsBuilder, RemoveContainerOptionsBuilder, StartContainerOptionsBuilder,
        StopContainerOptionsBuilder,
    },
};
use futures::StreamExt;
use std::collections::HashMap;
use std::hash::{Hash, Hasher};

fn build_user_config(
    deployment_config: &Option<crate::models::deployments::DeploymentConfig>,
) -> Option<String> {
    let user = deployment_config.as_ref()?.user.as_ref()?;
    match (user.id, user.group) {
        (Some(uid), Some(gid)) => Some(format!("{}:{}", uid, gid)),
        (Some(uid), None) => Some(uid.to_string()),
        _ => None,
    }
}

fn get_privileged_config(
    deployment_config: &Option<crate::models::deployments::DeploymentConfig>,
) -> Option<bool> {
    deployment_config
        .as_ref()
        .and_then(|c| c.user.as_ref())
        .and_then(|u| u.privileged)
}

/// The deployment's stop grace period, in the shape Docker's `StopTimeout`
/// takes. Set on the container itself rather than passed to each stop call, so
/// every path that stops it (replacement, scale-down, restart) honours it.
fn get_stop_timeout(
    deployment_config: &Option<crate::models::deployments::DeploymentConfig>,
) -> Option<i64> {
    deployment_config
        .as_ref()
        .and_then(|c| c.stop_timeout)
        .map(i64::from)
}

/// Pick the digest entry whose repository prefix matches `repo`. Docker stores
/// one `RepoDigest` per registry an image is tagged with, so blindly taking
/// the first entry could pin a digest from a sibling tag (e.g. `nginx` and
/// `myregistry/nginx` pointing at the same content). We match on the part
/// before `@` so a deployment of `myregistry/nginx:1.25` doesn't end up
/// recorded with a `docker.io/library/nginx@sha256:...` digest.
fn extract_digest(repo_digests: &Option<Vec<String>>, repo: &str) -> Option<String> {
    let entries = repo_digests.as_ref()?;
    if let Some(digest) = entries.iter().find_map(|d| {
        let (entry_repo, digest) = d.split_once('@')?;
        (entry_repo == repo).then(|| digest.to_string())
    }) {
        return Some(digest);
    }

    // Fallback: no entry matched the requested repo. This is expected when
    // Docker normalizes the name (`nginx` → `docker.io/library/nginx`), but
    // it can also signal a registry/repo mismatch worth investigating, so we
    // warn rather than silently substitute.
    let fallback = entries
        .iter()
        .find_map(|d| d.split_once('@').map(|(_, digest)| digest.to_string()));
    if fallback.is_some() {
        warn!(
            "No RepoDigest matched '{}'; using first available digest. Entries: {:?}",
            repo, entries
        );
    }
    fallback
}

/// Translate the first readiness HC of `type: command` into a Docker
/// `HEALTHCHECK`, so the proxy (Traefik / Sozune) can gate traffic via the
/// container's `Status: healthy` flag — without that translation, the proxy
/// would route to the new container as soon as it is `Running`, which is
/// before the application is actually ready.
///
/// Only `command` is translated: Docker's healthcheck takes a shell command,
/// it has no native TCP/HTTP probe. A `tcp` or `http` readiness HC is still
/// honoured by Ring's own scheduler-side gating, but the proxy won't see it.
/// This is documented as a limitation; users who need proxy-aware TCP/HTTP
/// readiness can wrap the probe in a shell command (`curl -fsS …`).
fn build_health_config(health_checks: &[HealthCheck]) -> Option<HealthConfig> {
    let hc = health_checks
        .iter()
        .filter(|hc| hc.is_readiness())
        .find(|hc| matches!(hc, HealthCheck::Command { .. }))?;

    let command = match hc {
        HealthCheck::Command { command, .. } => command.clone(),
        _ => return None,
    };

    // Docker expects nanoseconds. Fall back to safe defaults if the user's
    // duration string is malformed — the Ring scheduler-side gate will still
    // run with the same values, so a misconfiguration doesn't go unnoticed.
    let to_nanos = |s: &str| -> i64 {
        HealthCheck::parse_duration(s)
            .ok()
            .and_then(|d| i64::try_from(d.as_nanos()).ok())
            .unwrap_or(0)
    };

    Some(HealthConfig {
        test: Some(vec!["CMD-SHELL".to_string(), command]),
        interval: Some(to_nanos(hc.interval())),
        timeout: Some(to_nanos(hc.timeout())),
        retries: Some(hc.threshold() as i64),
        // Grace period before Docker's native HEALTHCHECK counts a failure —
        // covers a slow in-container build (e.g. `bun run build` behind Caddy)
        // that isn't serving yet. Mirrors the scheduler-side readiness deadline
        // grace (`start_period_for`). None (Docker's default) when unset.
        start_period: hc.start_period().map(to_nanos),
        start_interval: None,
    })
}

/// Decide whether to serve the image from the local cache instead of going
/// to the registry. Pure decision so it can be unit-tested without a Docker
/// daemon.
///
/// We prefer the cache when:
///   - the policy is `IfNotPresent` (explicitly opts into the cache), or
///   - the reference is a `Digest` (immutable content — re-pulling is a
///     no-op), or
///   - no registry credentials were provided *and the policy is not
///     `Always`* — the implicit/default path stays cache-friendly.
///
/// `Always` always reaches the registry, with or without credentials. A
/// missing `image_pull_policy` defaults to `Always`, so a user who re-pushes
/// the same public tag expects the new content to be pulled; short-circuiting
/// on `!has_auth` silently downgraded that to `IfNotPresent` and served the
/// stale local layer. Without credentials the pull is anonymous: it succeeds
/// for a public image and fails with a clear registry error otherwise — which
/// is what `Always` asks for. The `!has_auth` shortcut therefore guards only
/// the non-`Always` policies (it kept anonymous pulls of private images from
/// crash-looping before 1790c8d, a concern that does not apply once the user
/// has explicitly opted into `Always`).
pub(crate) fn prefer_local_cache(
    policy: ImagePullPolicy,
    reference: &ImageReference,
    has_auth: bool,
) -> bool {
    matches!(policy, ImagePullPolicy::IfNotPresent)
        || matches!(reference, ImageReference::Digest(_))
        || (!has_auth && !matches!(policy, ImagePullPolicy::Always))
}

/// Classify a Docker image-pull error into a `RuntimeError` whose message
/// names the likely cause *and* the fix. Bollard surfaces registry failures
/// as opaque strings; left untouched they reach the operator as
/// `Failed to pull image '…': <bollard dump>`, which says what failed but not
/// why or what to do. We match on the substrings Docker/registries emit and
/// rewrite them into one actionable line. The `image` argument lets the
/// "registry unreachable" case name the host the operator must check.
///
/// Order matters: a missing image (404) is distinct from an unreachable or
/// auth-refusing registry, so it's matched first and kept as `ImageNotFound`.
fn classify_pull_error(msg: &str, image: &str) -> RuntimeError {
    let lower = msg.to_lowercase();

    if lower.contains("404") || lower.contains("not found") || lower.contains("manifest unknown") {
        return RuntimeError::ImageNotFound(msg.to_string());
    }

    if lower.contains("unauthorized")
        || lower.contains("authentication required")
        || lower.contains("denied")
        || lower.contains("forbidden")
    {
        return RuntimeError::ImagePullFailed(format!(
            "registry authentication failed for '{image}' — check config.server, \
             config.username and config.password (original error: {msg})"
        ));
    }

    if lower.contains("connection refused")
        || lower.contains("no such host")
        || lower.contains("dial tcp")
        || lower.contains("timeout")
        || lower.contains("i/o timeout")
        || lower.contains("connection reset")
    {
        return RuntimeError::ImagePullFailed(format!(
            "cannot reach the registry for '{image}' — is it up and the registry \
             host correct? (original error: {msg})"
        ));
    }

    RuntimeError::ImagePullFailed(msg.to_string())
}

/// The digest of the image to start from. Served at once from the local cache
/// when the policy allows it; otherwise pulled in the background, the start
/// answering `ImagePulling` until a later pass picks up the result, so a slow
/// registry never holds the scheduler.
async fn image_digest(
    docker: &Docker,
    image_config: DockerImage,
    policy: ImagePullPolicy,
    pulls: &super::image_pulls::ImagePulls,
    deployment: &mut Deployment,
) -> Result<Option<String>, RuntimeError> {
    use super::image_pulls::PullProgress;

    let image_name = image_config.full_ref();
    if prefer_local_cache(policy, &image_config.reference, image_config.auth.is_some())
        && let Ok(inspect) = docker
            .inspect_image(&image_name, None::<InspectImageOptions>)
            .await
    {
        debug!("Docker image {} served from local cache", image_name);
        return Ok(extract_digest(&inspect.repo_digests, &image_config.name));
    }

    let docker = docker.clone();
    match pulls
        .take_or_start_waiting(&image_name, super::image_pulls::INLINE_WAIT, move || {
            Box::pin(pull_image(docker, image_config, policy))
        })
        .await
    {
        PullProgress::Done(result) => result,
        PullProgress::Started => {
            deployment.emit_event(
                "info",
                format!("Pulling image '{}'", image_name),
                &deployment.runtime.clone(),
                Some("image_pull_started"),
            );
            Err(RuntimeError::ImagePulling(image_name))
        }
        PullProgress::InFlight => Err(RuntimeError::ImagePulling(image_name)),
    }
}

async fn pull_image(
    docker: Docker,
    image_config: DockerImage,
    policy: ImagePullPolicy,
) -> Result<Option<String>, RuntimeError> {
    let image_name = image_config.full_ref();
    let repo = image_config.name.clone();

    // `Never` is handled by the caller (which fails fast on cache miss) and
    // never reaches this function; the assertion pins the contract.
    debug_assert!(
        !matches!(policy, ImagePullPolicy::Never),
        "pull_image must not be called with Never policy"
    );

    let has_auth = image_config.auth.is_some();
    let prefer_cache = prefer_local_cache(policy, &image_config.reference, has_auth);

    if prefer_cache {
        if let Ok(inspect) = docker
            .inspect_image(&image_name, None::<InspectImageOptions>)
            .await
        {
            // Nominal path when no registry is configured: the locally
            // present image is authoritative. Not a degraded mode.
            debug!("Docker image {} served from local cache", image_name);
            return Ok(extract_digest(&inspect.repo_digests, &repo));
        }
        // Not in cache: attempt the pull anyway. With no credentials this is
        // an anonymous pull — it still succeeds for a public image, and
        // otherwise produces a clear registry error.
        debug!("Docker image {} not in local cache, pulling...", image_name);
    } else {
        info!("Pull docker image: {} (policy: Always)", image_name);
    }

    // `from_image` is the repository (with optional registry host), the
    // second field is either a tag or a digest. Bollard accepts the digest
    // form here directly.
    let (tag_param, digest_param) = match &image_config.reference {
        ImageReference::Tag(t) => (Some(t.as_str()), None),
        ImageReference::Digest(d) => (None, Some(d.as_str())),
    };
    let mut builder = CreateImageOptionsBuilder::new().from_image(&repo);
    if let Some(t) = tag_param {
        builder = builder.tag(t);
    }
    // Bollard's `CreateImageOptions` exposes digest via the same `tag` field
    // in practice (Docker's HTTP API accepts `tag=sha256:...`). The
    // distinction matters for the from_image value, which must not embed the
    // digest itself.
    if let Some(d) = digest_param {
        builder = builder.tag(d);
    }
    let create_image_options = builder.build();

    let credentials = image_config
        .auth
        .map(|(server, username, password)| DockerCredentials {
            username: Some(username),
            password: Some(password),
            serveraddress: Some(server),
            ..Default::default()
        });

    let mut stream = docker.create_image(Some(create_image_options), None, credentials);

    while let Some(pull_result) = stream.next().await {
        if let Err(e) = pull_result {
            let error_msg = e.to_string();
            error!("Docker image pull error: {}", error_msg);

            // Bail on the first error instead of draining the rest of the
            // stream — the previous version kept iterating to find the "last"
            // error, which delayed the failure and could mask the root cause
            // behind a later io error. `classify_pull_error` rewrites registry
            // failures into an actionable message (auth / unreachable / 404).
            return Err(classify_pull_error(&error_msg, &image_name));
        }
    }

    match docker
        .inspect_image(&image_name, None::<InspectImageOptions>)
        .await
    {
        Ok(inspect) => {
            info!("Docker successfully pulled image {}", image_name);
            Ok(extract_digest(&inspect.repo_digests, &repo))
        }
        Err(e) => {
            error!(
                "Docker image {} still not available after pull: {}",
                image_name, e
            );
            Err(RuntimeError::ImageNotFound(format!(
                "Image {} not available after pull",
                image_name
            )))
        }
    }
}

/// Provision named volumes explicitly before they are mounted, instead of
/// letting Docker auto-create them on first mount. Auto-created volumes carry
/// no labels, so they are untraceable (which deployment owns them?) and
/// unprunable. Here we tag the volume with Ring labels so it can be attributed
/// and reaped deliberately.
///
/// We deliberately set no `driver_opts`. The obvious idea — `o=sync` on the
/// `local` driver for crash durability — does not work: the `local` driver
/// treats `o` as `mount(8)` options, which require a `type` and `device` too,
/// so `o=sync` alone is rejected with `400 missing required option: "device"`.
/// Honouring it would mean turning the named volume into a host bind-mount,
/// changing its semantics entirely. Durability for a plain named volume is a
/// property of the host filesystem under `/var/lib/docker/volumes` and the
/// workload's own fsync discipline, not a per-volume driver opt — so we leave
/// it to the operator's driver configuration.
///
/// `create_volume` is idempotent in the Docker Engine: creating a volume whose
/// name already exists returns the existing volume rather than erroring, so this
/// is safe to call on every (re)deploy. Existing volumes keep their original
/// options, which is the intended "preserve data across deploys" behaviour.
/// Delete a named volume Ring provisioned for `namespace`, with its data.
///
/// Volume names are host-wide, so the labels `ensure_named_volume` sets are what
/// says whose it is: a volume Ring did not create, or created for another
/// namespace, is reported as not owned and kept.
pub(crate) async fn remove_named_volume(
    docker: &Docker,
    name: &str,
    namespace: &str,
) -> Result<VolumeRemoval, String> {
    let volume = match docker.inspect_volume(name).await {
        Ok(volume) => volume,
        Err(bollard::errors::Error::DockerResponseServerError {
            status_code: 404, ..
        }) => return Ok(VolumeRemoval::Absent),
        Err(e) => return Err(format!("failed to inspect volume '{}': {}", name, e)),
    };

    let labels = volume.labels;
    let owned = labels.get("ring.managed").map(String::as_str) == Some("true")
        && labels.get("ring.namespace").map(String::as_str) == Some(namespace);
    if !owned {
        return Ok(VolumeRemoval::NotOwned);
    }

    match docker
        .remove_volume(name, None::<bollard::query_parameters::RemoveVolumeOptions>)
        .await
    {
        Ok(()) => {
            info!(
                "Removed named volume '{}' of namespace '{}'",
                name, namespace
            );
            Ok(VolumeRemoval::Removed)
        }
        Err(bollard::errors::Error::DockerResponseServerError {
            status_code: 404, ..
        }) => Ok(VolumeRemoval::Absent),
        Err(bollard::errors::Error::DockerResponseServerError {
            status_code: 409, ..
        }) => Ok(VolumeRemoval::InUse),
        Err(e) => Err(format!("failed to remove volume '{}': {}", name, e)),
    }
}

/// Provision `name` for `namespace`, or check that it is this namespace's to
/// mount.
///
/// Named volumes live in one host-wide Docker namespace, so without this check
/// a deployment could mount another namespace's volume, and read or write its
/// data, just by naming it. A volume Ring created for another namespace is
/// refused; one Ring did not label (created by hand, or by a Ring version
/// that did not label its volumes yet) is mounted as before.
async fn ensure_named_volume(
    docker: &Docker,
    name: &str,
    driver: &str,
    namespace: &str,
    deployment_name: &str,
) -> Result<(), RuntimeError> {
    match docker.inspect_volume(name).await {
        Ok(volume) => {
            let labels = volume.labels;
            let managed = labels.get("ring.managed").map(String::as_str) == Some("true");
            match labels.get("ring.namespace") {
                Some(owner) if managed && owner != namespace => {
                    Err(RuntimeError::InstanceCreationFailed(format!(
                        "volume '{}' belongs to namespace '{}' and cannot be mounted from '{}'; \
                         use a volume name of this namespace",
                        name, owner, namespace
                    )))
                }
                _ => Ok(()),
            }
        }
        Err(bollard::errors::Error::DockerResponseServerError {
            status_code: 404, ..
        }) => create_named_volume(docker, name, driver, namespace, deployment_name).await,
        Err(e) => Err(RuntimeError::InstanceCreationFailed(format!(
            "failed to inspect named volume '{}': {}",
            name, e
        ))),
    }
}

async fn create_named_volume(
    docker: &Docker,
    name: &str,
    driver: &str,
    namespace: &str,
    deployment_name: &str,
) -> Result<(), RuntimeError> {
    let driver = if driver.is_empty() { "local" } else { driver };

    let mut labels = HashMap::new();
    labels.insert("ring.managed".to_string(), "true".to_string());
    labels.insert("ring.namespace".to_string(), namespace.to_string());
    labels.insert("ring.deployment".to_string(), deployment_name.to_string());

    let request = bollard::models::VolumeCreateRequest {
        name: Some(name.to_string()),
        driver: Some(driver.to_string()),
        labels: Some(labels),
        ..Default::default()
    };

    match docker.create_volume(request).await {
        Ok(_) => {
            debug!("Ensured named volume '{}' (driver={})", name, driver);
            Ok(())
        }
        Err(e) => Err(RuntimeError::InstanceCreationFailed(format!(
            "failed to provision named volume '{}': {}",
            name, e
        ))),
    }
}

/// Resolve the `(server, username, password)` to pull with, honoring the
/// `use_host_auth` opt-in. When the deployment activates host auth, credentials
/// come from the host's Docker config (gated by the server's authorization);
/// otherwise the inline `config.server`/`username`/`password` path is used. A
/// host-auth failure is a typed `RuntimeError` so the deployment lands in a
/// clear errored state instead of silently falling back to an anonymous pull.
fn resolve_registry_auth(
    deployment: &Deployment,
    host_auth: &crate::runtime::registry_auth::HostAuthSettings,
) -> Result<Option<(String, String, String)>, RuntimeError> {
    let config = deployment.config.as_ref();
    let activated = config.map(|c| c.use_host_auth).unwrap_or(false);
    let inline = config.and_then(|c| {
        match (
            c.server.as_deref(),
            c.username.as_deref(),
            c.password.as_deref(),
        ) {
            (Some(s), Some(u), Some(p)) => Some((s, u, p)),
            _ => None,
        }
    });

    crate::runtime::registry_auth::resolve_deployment_auth(
        &deployment.image,
        activated,
        inline,
        host_auth,
    )
    .map_err(|e| RuntimeError::ImagePullFailed(e.to_string()))
}

/// The labels of a deployment's containers: the user's labels, then the one
/// Ring finds its containers by, which a user label of the same name must not
/// replace.
fn container_labels(
    deployment: &crate::models::deployments::Deployment,
) -> HashMap<String, String> {
    let mut labels = deployment.labels.clone();
    labels.insert(
        super::RING_DEPLOYMENT_LABEL.to_string(),
        deployment.id.clone(),
    );
    labels
}

pub(crate) async fn create_container(
    deployment: &mut Deployment,
    docker: &Docker,
    resolved_mounts: &[crate::models::volume::ResolvedMount],
    host_auth: &crate::runtime::registry_auth::HostAuthSettings,
    log_rotation: Option<&super::log_rotation::LogRotation>,
    pulls: &super::image_pulls::ImagePulls,
) -> Result<(), RuntimeError> {
    debug!("Create container for deployment id: {}", &deployment.id);

    // Admission control before any expensive work (image pull, network create):
    // if the host can't hold the requested memory, the container would only get
    // OOM-killed at runtime (or, with no limit, take the host down with it).
    // Fail here with an actionable message instead.
    let admission = crate::hypervisor::resources::check_host_memory(deployment)?;

    let (name, reference) = parse_image_reference(&deployment.image);

    let image_config = DockerImage {
        name,
        reference,
        auth: resolve_registry_auth(deployment, host_auth)?,
    };

    let policy = deployment
        .config
        .as_ref()
        .map(|c| ImagePullPolicy::parse(&c.image_pull_policy))
        .unwrap_or(ImagePullPolicy::Always);

    match policy {
        ImagePullPolicy::Never => {
            // Contract: never reach out to a registry. If the image isn't
            // already cached, surface a clear `ImageNotFound` that mentions
            // the policy — otherwise the operator sees an opaque bollard 404
            // and has no way to tell whether the registry is unreachable or
            // the policy itself blocked the pull.
            let image_name = image_config.full_ref();
            match docker
                .inspect_image(&image_name, None::<InspectImageOptions>)
                .await
            {
                Ok(inspect) => {
                    deployment.image_digest =
                        extract_digest(&inspect.repo_digests, &image_config.name);
                }
                Err(_) => {
                    return Err(RuntimeError::ImageNotFound(format!(
                        "image '{}' not in local cache and image_pull_policy=Never forbids pulling",
                        image_name
                    )));
                }
            }
        }
        ImagePullPolicy::Always | ImagePullPolicy::IfNotPresent => {
            deployment.image_digest =
                image_digest(docker, image_config, policy, pulls, deployment).await?;
        }
    }

    let use_host_network = matches!(
        deployment.network.as_ref().map(|n| n.mode),
        Some(NetworkMode::Host)
    );

    let network_name = format!("ring_{}", deployment.namespace);
    if !use_host_network {
        create_network(docker.clone(), network_name.clone()).await?;
    }

    let temporary_id = tiny_id();
    let container_name = format!(
        "{}_{}_{}",
        deployment.namespace, deployment.name, temporary_id
    );

    let labels = container_labels(deployment);

    let envs: Vec<String> = deployment.environment
        .iter()
        .filter_map(|(key, env_value)| {
            match env_value {
                EnvValue::Plain(v) => Some(format!("{}={}", key, v)),
                EnvValue::SecretRef { .. } => {
                    // SecretRef should be resolved before reaching the runtime
                    error!("Unresolved secretRef for key '{}' - this should have been resolved before calling create_container", key);
                    None
                }
            }
        })
        .collect();

    let mut mounts: Vec<Mount> = vec![];
    for resolved in resolved_mounts {
        // Provision named volumes explicitly (labels + durability) before the
        // mount, rather than relying on Docker's implicit on-first-mount create.
        if let ResolvedMount::Named { name, driver, .. } = resolved {
            ensure_named_volume(
                docker,
                name,
                driver,
                &deployment.namespace,
                &deployment.name,
            )
            .await?;
        }
        mounts.push(create_mount_from_resolved(resolved, &deployment.id).await?);
    }

    let user_config = build_user_config(&deployment.config);
    let privileged_config = get_privileged_config(&deployment.config);

    let port_bindings: HashMap<String, Option<Vec<PortBinding>>> = deployment
        .ports
        .iter()
        .map(|p| {
            let key = format!("{}/{}", p.target, p.protocol.as_str());
            let binding = PortBinding {
                host_ip: Some(p.host_ip.clone().unwrap_or_else(|| "0.0.0.0".to_string())),
                host_port: Some(p.published.to_string()),
            };
            (key, Some(vec![binding]))
        })
        .collect();

    // ExposedPorts must mirror the PortBindings keys so Docker actually spawns
    // the docker-proxy and installs the DNAT iptables rule. Without this field
    // the binding in HostConfig is silently ignored (no proxy, port never open).
    // Computed before `port_bindings` is moved into `host_config` below.
    let exposed_ports: Option<Vec<String>> = if port_bindings.is_empty() {
        None
    } else {
        Some(port_bindings.keys().cloned().collect())
    };

    let host_config = HostConfig {
        mounts: Some(mounts),
        privileged: privileged_config,
        // Named explicitly: left unset, Docker also attaches the container to its
        // default bridge, which every namespace would then share.
        network_mode: if use_host_network {
            Some("host".to_string())
        } else {
            Some(network_name.clone())
        },
        port_bindings: if port_bindings.is_empty() {
            None
        } else {
            Some(port_bindings)
        },
        nano_cpus: deployment
            .resources
            .as_ref()
            .and_then(|r| r.limits.as_ref())
            .and_then(|l| l.cpu.as_ref())
            .and_then(|cpu| parse_cpu_string(cpu).ok()),
        memory: deployment
            .resources
            .as_ref()
            .and_then(|r| r.limits.as_ref())
            .and_then(|l| l.memory.as_ref())
            .and_then(|m| parse_memory_string(m).ok()),
        memory_reservation: deployment
            .resources
            .as_ref()
            .and_then(|r| r.requests.as_ref())
            .and_then(|req| req.memory.as_ref())
            .and_then(|m| parse_memory_string(m).ok()),
        log_config: log_rotation.map(|r| r.log_config()),
        ..Default::default()
    };

    let networking_config = if use_host_network {
        None
    } else {
        Some(NetworkingConfig {
            endpoints_config: Some(HashMap::from([(
                network_name.clone(),
                EndpointSettings {
                    aliases: Some(vec![deployment.name.clone(), container_name.clone()]),
                    ..Default::default()
                },
            )])),
        })
    };

    let config = ContainerCreateBody {
        image: Some(deployment.image.clone()),
        cmd: Some(deployment.command.clone()),
        env: Some(envs),
        labels: Some(labels),
        host_config: Some(host_config),
        user: user_config,
        healthcheck: build_health_config(&deployment.health_checks),
        exposed_ports,
        stop_timeout: get_stop_timeout(&deployment.config),
        networking_config,
        ..Default::default()
    };

    let options = CreateContainerOptionsBuilder::new()
        .name(&container_name)
        .build();

    match docker.create_container(Some(options), config).await {
        Ok(container) => {
            debug!("Docker create container {:?}", container.id);
            deployment.instances.push(container.id.to_string());

            let start_options = StartContainerOptionsBuilder::new().build();
            if let Err(e) = docker
                .start_container(&container.id, Some(start_options))
                .await
            {
                // Docker accepted `create` but `start` failed — leaving the
                // container in `Created` state. Remove it before returning
                // the error so the next retry isn't shadowed by an orphan
                // container that's neither running nor counted toward
                // restart_count.
                remove_container(docker.clone(), container.id.clone()).await;
                deployment.instances.pop();
                return Err(RuntimeError::InstanceCreationFailed(format!(
                    "Docker failed to start container: {}",
                    e
                )));
            }

            info!(
                "Docker container {} created and started successfully",
                container_name
            );
            admission.keep();
            Ok(())
        }
        Err(e) => {
            error!("Docker failed to create container: {}", e);
            Err(RuntimeError::from(e))
        }
    }
}

async fn create_mount_from_resolved(
    resolved: &ResolvedMount,
    deployment_id: &str,
) -> Result<Mount, RuntimeError> {
    match resolved {
        ResolvedMount::Bind {
            source,
            destination,
            read_only,
        } => {
            let type_mount = if source.starts_with('/') {
                Some(MountType::BIND)
            } else {
                Some(MountType::VOLUME)
            };
            Ok(Mount {
                target: Some(destination.clone()),
                source: Some(source.clone()),
                typ: type_mount,
                read_only: Some(*read_only),
                ..Default::default()
            })
        }
        ResolvedMount::Named {
            name,
            destination,
            read_only,
            driver,
        } => {
            let volume_options = if !driver.is_empty() && driver != "local" {
                Some(MountVolumeOptions {
                    driver_config: Some(MountVolumeOptionsDriverConfig {
                        name: Some(driver.clone()),
                        ..Default::default()
                    }),
                    ..Default::default()
                })
            } else {
                None
            };
            Ok(Mount {
                target: Some(destination.clone()),
                source: Some(name.clone()),
                typ: Some(MountType::VOLUME),
                read_only: Some(*read_only),
                volume_options,
                ..Default::default()
            })
        }
        ResolvedMount::Content {
            content,
            destination,
            live_slot,
        } => {
            let temp_dir =
                crate::runtime::config_files::ensure_deployment_dir(deployment_id).await?;

            let temp_file = match live_slot {
                // A live config keeps one file for the whole deployment, which
                // a config update rewrites under the running instances. Only
                // the first instance creates it; after that the file belongs
                // to the config update. `content` was read at the start of the
                // scheduler cycle, so writing it over an existing file could
                // put back a config an update replaced in the meantime.
                Some(slot) => create_live_config(deployment_id, *slot, content).await?,
                None => {
                    let mut hasher = std::collections::hash_map::DefaultHasher::new();
                    content.hash(&mut hasher);
                    let hash = format!("{:x}", hasher.finish());
                    let file = temp_dir.join(hash).to_string_lossy().into_owned();
                    if !tokio::fs::try_exists(&file).await.unwrap_or(false) {
                        tokio::fs::write(&file, content).await?;
                    }
                    file
                }
            };

            debug!(
                "Created temporary config file: {} -> {}",
                temp_file, destination
            );

            Ok(Mount {
                target: Some(destination.clone()),
                source: Some(temp_file),
                typ: Some(MountType::BIND),
                read_only: Some(true),
                ..Default::default()
            })
        }
    }
}

pub(crate) async fn remove_container(docker: Docker, container_id: String) {
    let stop_options = StopContainerOptionsBuilder::new().build();

    match docker
        .stop_container(&container_id, Some(stop_options))
        .await
    {
        Ok(_) => debug!("Container {} stopped successfully", container_id),
        Err(e) => debug!("Error stopping container {}: {:?}", container_id, e),
    }

    // `v(true)` removes the *anonymous* volumes attached to this container —
    // the ones Docker auto-creates from an image's `VOLUME` directive and which
    // would otherwise pile up as untracked orphans across redeploys. Docker
    // never deletes *named* volumes via this flag, so Ring-managed and
    // operator-named data is preserved. This is a per-container, zero-blast-
    // radius cleanup, not a daemon-wide volume prune.
    let remove_options = RemoveContainerOptionsBuilder::new().v(true).build();
    match docker
        .remove_container(&container_id, Some(remove_options))
        .await
    {
        Ok(_) => info!("Container {} removed successfully", container_id),
        Err(e) => error!("Error removing container {}: {:?}", container_id, e),
    }
}

pub(crate) async fn remove_container_by_id(docker: &Docker, container_id: String) -> bool {
    let stop_options = StopContainerOptionsBuilder::new().build();
    let _ = docker
        .stop_container(&container_id, Some(stop_options))
        .await;

    // See `remove_container`: `v(true)` reaps anonymous volumes only; named
    // (Ring-managed / operator) volumes are untouched.
    let remove_options = RemoveContainerOptionsBuilder::new().v(true).build();
    match docker
        .remove_container(&container_id, Some(remove_options))
        .await
    {
        Ok(_) => {
            info!("Container {} removed successfully", container_id);
            true
        }
        Err(e) => {
            error!("Error removing container {}: {:?}", container_id, e);
            false
        }
    }
}

/// Prefix of the network Ring creates for each namespace.
const NAMESPACE_NETWORK_PREFIX: &str = "ring_";

/// The namespace networks among `names` that no namespace in `active` uses.
fn orphan_namespace_networks(
    names: impl IntoIterator<Item = String>,
    active: &std::collections::HashSet<String>,
) -> Vec<String> {
    names
        .into_iter()
        .filter(|name| {
            name.strip_prefix(NAMESPACE_NETWORK_PREFIX)
                .is_some_and(|namespace| !namespace.is_empty() && !active.contains(namespace))
        })
        .collect()
}

/// Remove the networks of namespaces no longer in use. Each one holds a subnet
/// from the daemon's address pools, so leaving them behind eventually stops any
/// new network from being created. Docker refuses to remove a network with a
/// container on it, so one still in use stays.
pub(crate) async fn release_namespace_networks(
    docker: &Docker,
    active: &std::collections::HashSet<String>,
) {
    let networks = match docker
        .list_networks(None::<bollard::query_parameters::ListNetworksOptions>)
        .await
    {
        Ok(networks) => networks,
        Err(e) => {
            warn!("Could not list Docker networks to release: {}", e);
            return;
        }
    };

    let names = networks.into_iter().filter_map(|network| network.name);
    remove_networks(docker, orphan_namespace_networks(names, active)).await;
}

async fn remove_networks(docker: &Docker, names: Vec<String>) {
    for name in names {
        match docker.remove_network(&name).await {
            Ok(()) => info!("Released Docker network {}", name),
            Err(e) => debug!("Docker network {} stays: {}", name, e),
        }
    }
}

async fn create_network(docker: Docker, network_name: String) -> Result<(), RuntimeError> {
    debug!("Start Docker create network: {}", network_name);

    let inspect_options = InspectNetworkOptionsBuilder::new().build();
    match docker
        .inspect_network(&network_name, Some(inspect_options))
        .await
    {
        Ok(_) => {
            debug!("Docker network {} already exists", network_name);
            Ok(())
        }
        Err(_) => {
            info!("Docker create network: {}", network_name);

            let create_request = NetworkCreateRequest {
                name: network_name.clone(),
                ..Default::default()
            };

            match docker.create_network(create_request).await {
                Ok(info) => {
                    debug!("Network created: {:?}", info);
                    Ok(())
                }
                Err(e) => {
                    error!("Docker network create error: {}", e);
                    Err(RuntimeError::NetworkCreationFailed(format!(
                        "Failed to create network {}: {}",
                        network_name, e
                    )))
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::models::deployments::UserConfig;

    #[test]
    fn only_the_networks_of_unused_namespaces_are_orphans() {
        let active = std::collections::HashSet::from(["kept".to_string()]);
        let names = ["ring_kept", "ring_gone", "ring_", "bridge", "other_gone"].map(String::from);

        assert_eq!(orphan_namespace_networks(names, &active), vec!["ring_gone"]);
    }

    /// Against a real daemon: a namespace mounts its own volumes and those Ring
    /// did not label, never one Ring created for another namespace.
    #[tokio::test]
    async fn a_named_volume_is_only_mounted_from_its_own_namespace() {
        use crate::runtime::docker::test_support::daemon;

        let Some(docker) = daemon().await else {
            eprintln!("skipping: no Docker daemon");
            return;
        };
        let suffix = super::super::tiny_id();
        let shared = format!("ring-test-shared-{suffix}");
        let unlabeled = format!("ring-test-unlabeled-{suffix}");

        // tenant-a creates it, and mounts it again later.
        ensure_named_volume(&docker, &shared, "local", "tenant-a", "db")
            .await
            .unwrap();
        ensure_named_volume(&docker, &shared, "local", "tenant-a", "db")
            .await
            .unwrap();

        match ensure_named_volume(&docker, &shared, "local", "tenant-b", "spy").await {
            Err(RuntimeError::InstanceCreationFailed(msg)) => {
                assert!(msg.contains("belongs to namespace 'tenant-a'"), "{msg}");
            }
            other => panic!("tenant-b must not mount tenant-a's volume, got {other:?}"),
        }

        // A volume Ring did not create (by hand, or by an older Ring) keeps
        // working, labels untouched.
        docker
            .create_volume(bollard::models::VolumeCreateRequest {
                name: Some(unlabeled.clone()),
                ..Default::default()
            })
            .await
            .unwrap();
        ensure_named_volume(&docker, &unlabeled, "local", "tenant-b", "app")
            .await
            .unwrap();
        assert!(
            docker
                .inspect_volume(&unlabeled)
                .await
                .unwrap()
                .labels
                .is_empty()
        );

        for v in [&shared, &unlabeled] {
            let _ = docker
                .remove_volume(v, None::<bollard::query_parameters::RemoveVolumeOptions>)
                .await;
        }
    }

    /// Against a real daemon: only a volume Ring created for the namespace is
    /// deleted, never while a container mounts it, and an absent one is no error.
    #[tokio::test]
    async fn removing_a_named_volume_spares_the_unowned_and_the_mounted() {
        use crate::runtime::docker::test_support::{daemon, ensure_image};
        use bollard::query_parameters::{
            CreateContainerOptionsBuilder, RemoveContainerOptionsBuilder,
        };

        let Some(docker) = daemon().await else {
            eprintln!("skipping: no Docker daemon");
            return;
        };
        if !ensure_image(&docker).await {
            eprintln!("skipping: could not obtain the test image");
            return;
        }

        let suffix = super::super::tiny_id();
        let owned = format!("ring-test-owned-{suffix}");
        let foreign = format!("ring-test-foreign-{suffix}");

        ensure_named_volume(&docker, &owned, "local", "tenant-a", "cache")
            .await
            .unwrap();
        ensure_named_volume(&docker, &foreign, "local", "tenant-b", "cache")
            .await
            .unwrap();

        // Another namespace's volume is not this namespace's to delete.
        assert_eq!(
            remove_named_volume(&docker, &foreign, "tenant-a").await,
            Ok(VolumeRemoval::NotOwned)
        );
        assert!(docker.inspect_volume(&foreign).await.is_ok());

        // Mounted by a container, even a stopped one: kept, and said so.
        let container = format!("ring-test-mount-{suffix}");
        docker
            .create_container(
                Some(
                    CreateContainerOptionsBuilder::new()
                        .name(&container)
                        .build(),
                ),
                ContainerCreateBody {
                    image: Some(crate::runtime::docker::test_support::TEST_IMAGE.to_string()),
                    host_config: Some(HostConfig {
                        binds: Some(vec![format!("{owned}:/data")]),
                        ..Default::default()
                    }),
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        assert_eq!(
            remove_named_volume(&docker, &owned, "tenant-a").await,
            Ok(VolumeRemoval::InUse)
        );

        docker
            .remove_container(
                &container,
                Some(RemoveContainerOptionsBuilder::new().force(true).build()),
            )
            .await
            .unwrap();
        assert_eq!(
            remove_named_volume(&docker, &owned, "tenant-a").await,
            Ok(VolumeRemoval::Removed)
        );
        assert!(docker.inspect_volume(&owned).await.is_err());
        assert_eq!(
            remove_named_volume(&docker, &owned, "tenant-a").await,
            Ok(VolumeRemoval::Absent)
        );

        docker
            .remove_volume(
                &foreign,
                None::<bollard::query_parameters::RemoveVolumeOptions>,
            )
            .await
            .unwrap();
    }

    /// Works on its own networks only: the real release would also remove the
    /// unused namespace networks of whatever daemon the tests run against.
    #[tokio::test]
    async fn removing_a_network_spares_one_with_a_container_on_it() {
        use crate::runtime::docker::test_support::{daemon, ensure_image, remove, start_container};

        let Some(docker) = daemon().await else {
            eprintln!("skipping: no Docker daemon");
            return;
        };
        if !ensure_image(&docker).await {
            eprintln!("skipping: could not obtain the test image");
            return;
        }

        let suffix = super::super::tiny_id();
        let unused = format!("ring_release-unused-{suffix}");
        let attached = format!("ring_release-attached-{suffix}");
        // Explicit subnets, so the test does not depend on the daemon's address
        // pools having room left.
        for (name, subnet) in [(&unused, "10.254.251.0/24"), (&attached, "10.254.252.0/24")] {
            docker
                .create_network(NetworkCreateRequest {
                    name: name.clone(),
                    ipam: Some(bollard::models::Ipam {
                        config: Some(vec![bollard::models::IpamConfig {
                            subnet: Some(subnet.to_string()),
                            ..Default::default()
                        }]),
                        ..Default::default()
                    }),
                    ..Default::default()
                })
                .await
                .unwrap();
        }
        let container = start_container(&docker, &format!("ring-release-{suffix}"), false).await;
        docker
            .connect_network(
                &attached,
                bollard::models::NetworkConnectRequest {
                    container: container.clone(),
                    ..Default::default()
                },
            )
            .await
            .unwrap();

        remove_networks(&docker, vec![unused.clone(), attached.clone()]).await;

        let options = || None::<bollard::query_parameters::InspectNetworkOptions>;
        let unused_left = docker.inspect_network(&unused, options()).await.is_ok();
        let attached_left = docker.inspect_network(&attached, options()).await.is_ok();

        remove(&docker, &container).await;
        let _ = docker.remove_network(&attached).await;

        assert!(!unused_left, "an unused network is removed");
        assert!(attached_left, "a network with a container on it stays");
    }

    #[test]
    fn a_user_label_cannot_take_over_the_deployment_label() {
        let mut deployment: crate::models::deployments::Deployment =
            serde_json::from_value(serde_json::json!({
                "id": "dep-1", "created_at": "now", "status": "running",
                "namespace": "ns", "name": "app", "image": "nginx",
                "runtime": "docker", "kind": "worker", "replicas": 1,
                "command": [], "instances": [], "labels": {}, "environment": {},
                "volumes": "[]", "restart_count": 0
            }))
            .unwrap_or_else(|_| panic!("fixture"));
        deployment.labels = HashMap::from([
            ("team".to_string(), "data".to_string()),
            (
                super::super::RING_DEPLOYMENT_LABEL.to_string(),
                "someone-else".to_string(),
            ),
        ]);

        let labels = container_labels(&deployment);
        assert_eq!(
            labels
                .get(super::super::RING_DEPLOYMENT_LABEL)
                .map(String::as_str),
            Some("dep-1")
        );
        assert_eq!(labels.get("team").map(String::as_str), Some("data"));
    }

    #[test]
    fn test_build_user_config_with_uid_and_gid() {
        let config = Some(crate::models::deployments::DeploymentConfig {
            image_pull_policy: String::from("always"),
            server: None,
            username: None,
            password: None,
            user: Some(UserConfig {
                id: Some(1000),
                group: Some(1000),
                privileged: Some(false),
            }),
            use_host_auth: false,
            image_pull_secret: None,
            stop_timeout: None,
            restart_interval: None,
            boot_volume: None,
            persistent_disk: None,
            cloud_init: None,
            environment_units: Vec::new(),
        });
        assert_eq!(build_user_config(&config), Some("1000:1000".to_string()));
    }

    #[test]
    fn test_build_user_config_with_uid_only() {
        let config = Some(crate::models::deployments::DeploymentConfig {
            image_pull_policy: String::from("always"),
            server: None,
            username: None,
            password: None,
            user: Some(UserConfig {
                id: Some(1000),
                group: None,
                privileged: Some(false),
            }),
            use_host_auth: false,
            image_pull_secret: None,
            stop_timeout: None,
            restart_interval: None,
            boot_volume: None,
            persistent_disk: None,
            cloud_init: None,
            environment_units: Vec::new(),
        });
        assert_eq!(build_user_config(&config), Some("1000".to_string()));
    }

    #[test]
    fn test_build_user_config_none() {
        assert_eq!(build_user_config(&None), None);
    }

    #[test]
    fn extract_digest_none_when_repo_digests_missing() {
        assert_eq!(extract_digest(&None, "nginx"), None);
    }

    #[test]
    fn extract_digest_picks_matching_repo() {
        // Docker can attach the same image content to multiple repos; we must
        // pin to the one we actually pulled, not whichever happens to come
        // back first.
        let digests = Some(vec![
            "docker.io/library/nginx@sha256:aaa".to_string(),
            "ghcr.io/kemeter/nginx@sha256:bbb".to_string(),
        ]);
        assert_eq!(
            extract_digest(&digests, "ghcr.io/kemeter/nginx"),
            Some("sha256:bbb".to_string())
        );
    }

    #[test]
    fn extract_digest_falls_back_to_first_when_no_match() {
        // Docker may normalize names (`nginx` → `docker.io/library/nginx`).
        // The fallback preserves the previous behaviour rather than
        // returning None and losing the digest entirely.
        let digests = Some(vec!["docker.io/library/nginx@sha256:zzz".to_string()]);
        assert_eq!(
            extract_digest(&digests, "nginx"),
            Some("sha256:zzz".to_string())
        );
    }

    #[test]
    fn extract_digest_handles_malformed_entry() {
        // An entry without `@` should not panic; it's silently skipped and
        // the next valid one wins.
        let digests = Some(vec![
            "garbage_without_at_sign".to_string(),
            "nginx@sha256:ok".to_string(),
        ]);
        assert_eq!(
            extract_digest(&digests, "nginx"),
            Some("sha256:ok".to_string())
        );
    }

    #[test]
    fn stop_timeout_is_forwarded_in_seconds() {
        let config = Some(crate::models::deployments::DeploymentConfig {
            image_pull_policy: String::from("always"),
            server: None,
            username: None,
            password: None,
            user: None,
            use_host_auth: false,
            image_pull_secret: None,
            stop_timeout: Some(120),
            restart_interval: None,
            boot_volume: None,
            persistent_disk: None,
            cloud_init: None,
            environment_units: Vec::new(),
        });
        assert_eq!(get_stop_timeout(&config), Some(120));
    }

    #[test]
    fn stop_timeout_unset_leaves_the_runtime_default() {
        let config = Some(crate::models::deployments::DeploymentConfig {
            image_pull_policy: String::from("always"),
            server: None,
            username: None,
            password: None,
            user: None,
            use_host_auth: false,
            image_pull_secret: None,
            stop_timeout: None,
            restart_interval: None,
            boot_volume: None,
            persistent_disk: None,
            cloud_init: None,
            environment_units: Vec::new(),
        });
        assert_eq!(get_stop_timeout(&config), None);
        assert_eq!(get_stop_timeout(&None), None);
    }

    #[test]
    fn test_get_privileged_config() {
        let config = Some(crate::models::deployments::DeploymentConfig {
            image_pull_policy: String::from("always"),
            server: None,
            username: None,
            password: None,
            user: Some(UserConfig {
                id: Some(0),
                group: Some(0),
                privileged: Some(true),
            }),
            use_host_auth: false,
            image_pull_secret: None,
            stop_timeout: None,
            restart_interval: None,
            boot_volume: None,
            persistent_disk: None,
            cloud_init: None,
            environment_units: Vec::new(),
        });
        assert_eq!(get_privileged_config(&config), Some(true));
    }

    #[tokio::test]
    async fn test_bind_mount_from_resolved() {
        let resolved = ResolvedMount::Bind {
            source: "/host/path".to_string(),
            destination: "/container/path".to_string(),
            read_only: false,
        };
        let mount = create_mount_from_resolved(&resolved, "test-deployment")
            .await
            .unwrap();
        assert_eq!(mount.target, Some("/container/path".to_string()));
        assert_eq!(mount.source, Some("/host/path".to_string()));
        assert_eq!(mount.typ, Some(MountType::BIND));
        assert_eq!(mount.read_only, Some(false));
    }

    #[tokio::test]
    async fn test_content_mount_from_resolved() {
        let resolved = ResolvedMount::Content {
            content: "server { listen 80; }".to_string(),
            destination: "/app/nginx.conf".to_string(),
            live_slot: None,
        };
        let mount = create_mount_from_resolved(&resolved, "test-deployment")
            .await
            .unwrap();
        assert_eq!(mount.target, Some("/app/nginx.conf".to_string()));
        let source = mount.source.unwrap();
        let dir = crate::runtime::config_files::deployment_dir("test-deployment");
        assert!(
            std::path::Path::new(&source).starts_with(&dir),
            "{source} should be under {dir:?}"
        );
        assert_eq!(mount.read_only, Some(true));
    }

    #[tokio::test]
    async fn live_content_mount_is_created_once_at_a_stable_path() {
        use crate::models::volume::live_config_path;
        use std::os::unix::fs::MetadataExt;

        let deployment_id = format!("test-live-{}", uuid::Uuid::new_v4());
        let mount_for = |content: &str| ResolvedMount::Content {
            content: content.to_string(),
            destination: "/etc/app.yaml".to_string(),
            live_slot: Some(0),
        };

        let first = create_mount_from_resolved(&mount_for("level: info"), &deployment_id)
            .await
            .unwrap();
        let path = live_config_path(&deployment_id, 0);
        assert_eq!(first.source.as_deref(), Some(path.as_str()));
        let inode = std::fs::metadata(&path).unwrap().ino();

        // A config update rewrites the file in place...
        std::fs::write(&path, "level: debug").unwrap();

        // ...and a later instance, created from content resolved before that
        // update, mounts the same file without writing its stale copy over it.
        let second = create_mount_from_resolved(&mount_for("level: info"), &deployment_id)
            .await
            .unwrap();
        assert_eq!(second.source.as_deref(), Some(path.as_str()));
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "level: debug");
        assert_eq!(std::fs::metadata(&path).unwrap().ino(), inode);

        let _ = crate::runtime::config_files::remove_deployment_dir(&deployment_id);
    }

    #[tokio::test]
    async fn test_named_volume_from_resolved() {
        let resolved = ResolvedMount::Named {
            name: "my-docker-volume".to_string(),
            destination: "/app/data".to_string(),
            read_only: false,
            driver: "local".to_string(),
        };
        let mount = create_mount_from_resolved(&resolved, "test-deployment")
            .await
            .unwrap();
        assert_eq!(mount.target, Some("/app/data".to_string()));
        assert_eq!(mount.source, Some("my-docker-volume".to_string()));
        assert_eq!(mount.typ, Some(MountType::VOLUME));
        assert_eq!(mount.read_only, Some(false));
        assert!(mount.volume_options.is_none());
    }

    #[tokio::test]
    async fn test_named_volume_with_nfs_driver() {
        let resolved = ResolvedMount::Named {
            name: "shared".to_string(),
            destination: "/mnt".to_string(),
            read_only: true,
            driver: "nfs".to_string(),
        };
        let mount = create_mount_from_resolved(&resolved, "test-deployment")
            .await
            .unwrap();
        let driver_name = mount.volume_options.unwrap().driver_config.unwrap().name;
        assert_eq!(driver_name, Some("nfs".to_string()));
    }

    #[test]
    fn extract_digest_none_when_no_at_sign() {
        // Single entry without `@` is malformed → no digest can be recovered.
        let repo_digests = Some(vec!["nginx:latest".to_string()]);
        assert_eq!(extract_digest(&repo_digests, "nginx"), None);
    }

    #[test]
    fn extract_digest_none_when_empty_vec() {
        assert_eq!(extract_digest(&Some(vec![]), "nginx"), None);
    }

    use crate::models::health_check::FailureAction;

    #[test]
    fn build_health_config_returns_none_when_no_readiness_hc() {
        let hcs = vec![HealthCheck::Command {
            command: "echo ok".to_string(),
            interval: "10s".to_string(),
            timeout: "5s".to_string(),
            threshold: 3,
            on_failure: FailureAction::Alert,
            readiness: false,
            min_healthy_time: None,
            start_period: None,
        }];
        assert!(build_health_config(&hcs).is_none());
    }

    #[test]
    fn build_health_config_returns_none_for_tcp_readiness() {
        // TCP readiness gates Ring scheduling but does not become a Docker
        // HEALTHCHECK — Docker's healthcheck takes a shell command only.
        let hcs = vec![HealthCheck::Tcp {
            port: 80,
            interval: "10s".to_string(),
            timeout: "5s".to_string(),
            threshold: 3,
            on_failure: FailureAction::Alert,
            readiness: true,
            min_healthy_time: None,
            start_period: None,
        }];
        assert!(build_health_config(&hcs).is_none());
    }

    #[test]
    fn build_health_config_returns_none_for_http_readiness() {
        let hcs = vec![HealthCheck::Http {
            url: "http://localhost/health".to_string(),
            interval: "10s".to_string(),
            timeout: "5s".to_string(),
            threshold: 3,
            on_failure: FailureAction::Alert,
            readiness: true,
            min_healthy_time: None,
            start_period: None,
        }];
        assert!(build_health_config(&hcs).is_none());
    }

    #[test]
    fn build_health_config_translates_command_readiness() {
        let hcs = vec![HealthCheck::Command {
            command: "test -f /var/run/kemeter/ready".to_string(),
            interval: "10s".to_string(),
            timeout: "5s".to_string(),
            threshold: 3,
            on_failure: FailureAction::Alert,
            readiness: true,
            min_healthy_time: None,
            start_period: None,
        }];
        let cfg = build_health_config(&hcs).expect("should translate");
        assert_eq!(
            cfg.test,
            Some(vec![
                "CMD-SHELL".to_string(),
                "test -f /var/run/kemeter/ready".to_string(),
            ])
        );
        assert_eq!(cfg.interval, Some(10_000_000_000));
        assert_eq!(cfg.timeout, Some(5_000_000_000));
        assert_eq!(cfg.retries, Some(3));
        // No start_period declared → Docker's default (None).
        assert_eq!(cfg.start_period, None);
    }

    #[test]
    fn build_health_config_forwards_start_period() {
        let hcs = vec![HealthCheck::Command {
            command: "test -f /var/run/kemeter/ready".to_string(),
            interval: "10s".to_string(),
            timeout: "5s".to_string(),
            threshold: 3,
            on_failure: FailureAction::Alert,
            readiness: true,
            min_healthy_time: None,
            start_period: Some("180s".to_string()),
        }];
        let cfg = build_health_config(&hcs).expect("should translate");
        // The grace period reaches Docker's native HEALTHCHECK in nanoseconds.
        assert_eq!(cfg.start_period, Some(180_000_000_000));
    }

    #[test]
    fn build_health_config_picks_first_command_readiness_when_mixed() {
        let hcs = vec![
            HealthCheck::Tcp {
                port: 80,
                interval: "10s".to_string(),
                timeout: "5s".to_string(),
                threshold: 3,
                on_failure: FailureAction::Alert,
                readiness: true,
                min_healthy_time: None,
                start_period: None,
            },
            HealthCheck::Command {
                command: "/usr/local/bin/ready.sh".to_string(),
                interval: "15s".to_string(),
                timeout: "3s".to_string(),
                threshold: 5,
                on_failure: FailureAction::Alert,
                readiness: true,
                min_healthy_time: None,
                start_period: None,
            },
        ];
        let cfg = build_health_config(&hcs).expect("should translate the command HC");
        assert_eq!(cfg.test.as_ref().unwrap()[1], "/usr/local/bin/ready.sh");
    }

    // --- prefer_local_cache: without credentials, the non-Always policies
    //     stay cache-friendly, but Always always reaches the registry. ---

    #[test]
    fn prefer_cache_no_auth_non_always_serves_local_first() {
        // Without credentials, the implicit/default cache-friendly path holds
        // for the non-Always policies.
        let r = ImageReference::Tag("9809f6b1".to_string());
        assert!(prefer_local_cache(ImagePullPolicy::IfNotPresent, &r, false));
    }

    #[test]
    fn prefer_cache_always_no_auth_goes_to_registry() {
        // Regression: a missing image_pull_policy defaults to Always, so a
        // re-pushed public tag must be re-pulled. The `!has_auth` shortcut
        // must not downgrade Always to a cache hit.
        let r = ImageReference::Tag("9809f6b1".to_string());
        assert!(!prefer_local_cache(ImagePullPolicy::Always, &r, false));
    }

    #[test]
    fn prefer_cache_ifnotpresent_uses_cache_even_with_registry() {
        // IfNotPresent always opts into the cache, registry or not.
        let r = ImageReference::Tag("9809f6b1".to_string());
        assert!(prefer_local_cache(ImagePullPolicy::IfNotPresent, &r, true));
    }

    #[test]
    fn prefer_cache_digest_reference_uses_cache() {
        // A digest is immutable content — re-pulling buys nothing, so we
        // prefer the cache even under Always and even with a registry.
        let r = ImageReference::Digest("sha256:deadbeef".to_string());
        assert!(prefer_local_cache(ImagePullPolicy::Always, &r, true));
        assert!(prefer_local_cache(ImagePullPolicy::Always, &r, false));
    }

    #[test]
    fn prefer_cache_always_with_registry_goes_to_registry() {
        // A private registry *was* configured: honour strict Always and hit
        // the registry on every reconcile.
        let r = ImageReference::Tag("9809f6b1".to_string());
        assert!(!prefer_local_cache(ImagePullPolicy::Always, &r, true));
    }

    #[test]
    fn classify_pull_error_missing_image_stays_not_found() {
        // 404 / manifest unknown is a missing image, not an unreachable or
        // auth-refusing registry — it must keep the ImageNotFound variant so
        // the deployment backs off with the image_pull reason.
        let e = classify_pull_error(
            "manifest unknown: manifest unknown",
            "registry.example.com/app:v1",
        );
        assert!(matches!(e, RuntimeError::ImageNotFound(_)));

        let e = classify_pull_error("received unexpected HTTP status: 404 Not Found", "app:v1");
        assert!(matches!(e, RuntimeError::ImageNotFound(_)));
    }

    #[test]
    fn classify_pull_error_auth_names_the_credentials_fix() {
        for raw in [
            "unauthorized: authentication required",
            "denied: requested access to the resource is denied",
            "pull access denied, repository does not exist or may require authorization",
        ] {
            let e = classify_pull_error(raw, "private.io/app:v1");
            match e {
                RuntimeError::ImagePullFailed(msg) => {
                    assert!(
                        msg.contains("config.username") && msg.contains("config.password"),
                        "auth error should point at the credential config, got: {msg}"
                    );
                    assert!(msg.contains("private.io/app:v1"), "should name the image");
                }
                other => panic!("expected ImagePullFailed, got {other:?}"),
            }
        }
    }

    #[test]
    fn classify_pull_error_unreachable_names_the_registry() {
        for raw in [
            "dial tcp 10.0.0.1:5000: connect: connection refused",
            "dial tcp: lookup registry.invalid: no such host",
            "Get \"https://registry.invalid/v2/\": net/http: request canceled (Client.Timeout exceeded)",
        ] {
            let e = classify_pull_error(raw, "registry.invalid/app:v1");
            match e {
                RuntimeError::ImagePullFailed(msg) => {
                    assert!(
                        msg.contains("cannot reach the registry"),
                        "unreachable error should say so, got: {msg}"
                    );
                    assert!(
                        msg.contains("registry.invalid/app:v1"),
                        "should name the image"
                    );
                }
                other => panic!("expected ImagePullFailed, got {other:?}"),
            }
        }
    }

    #[test]
    fn classify_pull_error_unknown_keeps_the_original_detail() {
        // An error we don't recognise must still surface its detail rather
        // than being swallowed — operator clarity beats a tidy generic string.
        let e = classify_pull_error("some unexpected daemon hiccup", "app:v1");
        match e {
            RuntimeError::ImagePullFailed(msg) => {
                assert!(msg.contains("some unexpected daemon hiccup"));
            }
            other => panic!("expected ImagePullFailed, got {other:?}"),
        }
    }
}
