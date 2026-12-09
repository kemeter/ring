use crate::api::json::ApiJson;
use chrono::Utc;
use std::borrow::Cow;
use uuid::Uuid;

use axum::{
    Json,
    extract::{Query, State},
    http::StatusCode,
    response::IntoResponse,
};

use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use validator::{Validate, ValidationError};

use crate::api::auth::{Auth, require_namespace, require_scope};
use crate::api::dto::deployment::DeploymentOutput;
use crate::api::server::{Db, RuntimeMap};
use crate::api::validation::{Violation, ViolationList, problem_response};
use crate::models::audit_log;
use crate::models::deployment_event;
use crate::models::deployments;
use crate::models::deployments::{
    Deployment, DeploymentConfig, DeploymentPort, DeploymentStatus, EnvValue, NetworkConfig,
    NetworkMode, Resource, default_image_pull_policy,
};
use crate::models::namespace;
use crate::models::security_level;
use crate::models::volume::{OnChange, ReloadSignal};

fn default_replicas() -> u32 {
    1
}

fn validate_runtime(runtime: &str) -> Result<(), ValidationError> {
    match runtime {
        "docker" | "podman" | "containerd" | "cloud-hypervisor" | "firecracker" => Ok(()),
        _ => Err(
            ValidationError::new("deployment.runtime.unsupported").with_message(Cow::Borrowed(
                "runtime must be one of: docker, podman, containerd, cloud-hypervisor, firecracker",
            )),
        ),
    }
}

fn validate_network_constraints(input: &DeploymentInput, errors: &mut ViolationList) {
    let Some(network) = &input.network else {
        return;
    };
    if !matches!(network.mode, NetworkMode::Host) {
        return;
    }

    // Podman shares the Docker-compatible lifecycle and honours
    // `NetworkMode: host` identically, so both runtimes support host networking.
    // containerd, Cloud Hypervisor and Firecracker have their own network models.
    if !matches!(input.runtime.as_str(), "docker" | "podman") {
        errors.push(Violation::new(
            "network.mode",
            format!(
                "host networking is only supported on the docker and podman runtimes, got '{}'",
                input.runtime
            ),
            "deployment.network.host_runtime_unsupported",
        ));
    }

    if !input.ports.is_empty() {
        errors.push(Violation::new(
            "ports",
            "host networking bypasses Docker's port bindings; remove `ports` and let the container bind directly on the host",
            "deployment.ports.host_network_conflict",
        ));
    }

    if input.replicas > 1 {
        errors.push(Violation::new(
            "replicas",
            format!(
                "host networking is incompatible with replicas > 1 (got {}): all replicas would compete for the same host ports",
                input.replicas
            ),
            "deployment.replicas.host_network_conflict",
        ));
    }

    // Same conflict, one step removed: an autoscaler allowed to reach more than
    // one instance would recreate the situation the check above rejects.
    if let Some(policy) = &input.autoscale
        && policy.max > 1
    {
        errors.push(Violation::new(
            "autoscale.max",
            format!(
                "host networking is incompatible with autoscale.max > 1 (got {}): all instances would compete for the same host ports",
                policy.max
            ),
            "deployment.autoscale.host_network_conflict",
        ));
    }
}

/// Validate environment variable names against POSIX/Docker rules:
/// `[A-Za-z_][A-Za-z0-9_]*`. Names like `bad-name` or `1NOT_ALLOWED`
/// silently become unusable variables in the container shell — surface
/// them at API time so the user catches typos before deploy.
fn validate_environment(input: &DeploymentInput, errors: &mut ViolationList) {
    static ENV_VAR_PATTERN: once_cell::sync::Lazy<regex::Regex> =
        once_cell::sync::Lazy::new(|| regex::Regex::new(r"^[A-Za-z_][A-Za-z0-9_]*$").unwrap());

    for key in input.environment.keys() {
        if !ENV_VAR_PATTERN.is_match(key) {
            errors.push(Violation::new(
                format!("environment.{}", key),
                format!(
                    "'{}' is not a valid env var name (must match [A-Za-z_][A-Za-z0-9_]*)",
                    key
                ),
                "deployment.environment.key.invalid",
            ));
        }
    }
}

/// Validate `resources.limits.{cpu,memory}` and `resources.requests.{cpu,memory}`
/// strings parse correctly. `parse_cpu_string` accepts forms like `"500m"` or
/// `"2"`; `parse_memory_string` handles binary (`Ki`, `Mi`, …) and decimal
/// (`K`, `M`, …) suffixes. Anything else used to be a silent runtime crash.
/// Reject an autoscaling policy that cannot be satisfied (min below 1, max
/// below min, a target outside 0-100). Rejecting at the API boundary keeps the
/// scheduler free of "what does this even mean" cases.
fn validate_autoscale(input: &DeploymentInput, errors: &mut ViolationList) {
    let Some(policy) = &input.autoscale else {
        return;
    };

    if let Err(message) = policy.validate() {
        errors.push(Violation::new(
            "autoscale".to_string(),
            message,
            "deployment.autoscale.invalid".to_string(),
        ));
    }

    if let Some(violation) = autoscale_runtime_violation(&input.runtime, cgroup_v2_host()) {
        errors.push(violation);
    }
}

/// Reject a `restart` block that does not parse, that contradicts the server
/// policy it is merged over (a `cap` below the server's `base`), or that sets a
/// key meaningless for the deployment's kind.
fn validate_restart(
    input: &DeploymentInput,
    server: &crate::scheduler::restart::RestartPolicy,
    errors: &mut ViolationList,
) {
    let Some(spec) = &input.restart else {
        return;
    };

    if let Err(message) = spec.resolve(server) {
        errors.push(Violation::new(
            "restart".to_string(),
            message,
            "deployment.restart.invalid".to_string(),
        ));
    }

    match input.kind {
        DeploymentKind::Worker if spec.backoff_limit.is_some() => {
            errors.push(Violation::new(
                "restart.backoff_limit".to_string(),
                "backoff_limit applies to jobs only; a worker is restarted on any exit".to_string(),
                "deployment.restart.job_only".to_string(),
            ));
        }
        DeploymentKind::Job
            if spec.on_exhaustion.is_some()
                || spec.max_attempts.is_some()
                || spec.stable_after.is_some() =>
        {
            errors.push(Violation::new(
                "restart".to_string(),
                "on_exhaustion, max_attempts and stable_after apply to workers only; a job uses backoff_limit"
                    .to_string(),
                "deployment.restart.worker_only".to_string(),
            ));
        }
        _ => {}
    }
}

/// Whether the host uses the unified cgroup v2 hierarchy, which is where
/// containerd reports a task's CPU time. Ring runs on the same host as the
/// runtimes it drives.
fn cgroup_v2_host() -> bool {
    std::path::Path::new("/sys/fs/cgroup/cgroup.controllers").exists()
}

/// containerd measures CPU from cgroup v2 only. On a cgroup v1 host every
/// instance would read 0%, and a CPU-driven controller fed that walks the
/// deployment down to `min` whatever the real load.
fn autoscale_runtime_violation(runtime: &str, cgroup_v2: bool) -> Option<Violation> {
    (runtime == "containerd" && !cgroup_v2).then(|| {
        Violation::new(
            "autoscale",
            "the containerd runtime reports CPU usage on cgroup v2 hosts only, and this host uses cgroup v1",
            "deployment.autoscale.runtime_unsupported",
        )
    })
}

fn validate_resources(input: &DeploymentInput, errors: &mut ViolationList) {
    let Some(resources) = &input.resources else {
        return;
    };
    let check = |spec: Option<&crate::models::deployments::ResourceSpec>,
                 kind: &str,
                 errors: &mut ViolationList| {
        let Some(spec) = spec else { return };
        if let Some(cpu) = &spec.cpu
            && crate::models::deployments::parse_cpu_string(cpu).is_err()
        {
            errors.push(Violation::new(
                format!("resources.{}.cpu", kind),
                format!("'{}' is not a valid CPU spec (e.g. '500m' or '2')", cpu),
                format!("deployment.resources.{}.cpu.invalid", kind),
            ));
        }
        if let Some(memory) = &spec.memory
            && crate::models::deployments::parse_memory_string(memory).is_err()
        {
            errors.push(Violation::new(
                format!("resources.{}.memory", kind),
                format!(
                    "'{}' is not a valid memory spec (e.g. '512Mi' or '2Gi')",
                    memory
                ),
                format!("deployment.resources.{}.memory.invalid", kind),
            ));
        }
    };
    check(resources.limits.as_ref(), "limits", errors);
    check(resources.requests.as_ref(), "requests", errors);
}

/// Validate `config.image_pull_policy` is one of Docker's accepted values.
/// Anything else is silently ignored at runtime; reject upfront.
fn validate_config(input: &DeploymentInput, errors: &mut ViolationList) {
    let Some(config) = &input.config else {
        return;
    };
    let policy = config.image_pull_policy.as_str();
    if !matches!(policy, "Always" | "IfNotPresent" | "Never") {
        errors.push(Violation::new(
            "config.image_pull_policy",
            format!(
                "'{}' is not a supported pull policy (must be one of: Always, IfNotPresent, Never)",
                policy
            ),
            "deployment.config.image_pull_policy.unsupported",
        ));
    }

    // `use_host_auth` resolves credentials from the host's Docker config, so
    // inlining `server`/`username`/`password` alongside it is contradictory —
    // it would silently be ignored at pull time. Reject upfront so the operator
    // fixes the manifest rather than wondering which credentials won.
    if config.use_host_auth
        && (config.server.is_some() || config.username.is_some() || config.password.is_some())
    {
        errors.push(Violation::new(
            "config.use_host_auth",
            "use_host_auth cannot be combined with inline server/username/password \
             — remove the inline credentials or unset use_host_auth",
            "deployment.config.use_host_auth.conflict",
        ));
    }

    // `image_pull_secret` is a third, mutually exclusive credential source: the
    // scheduler resolves it into server/username/password before the pull, so
    // combining it with inline credentials or `use_host_auth` is contradictory.
    if config.image_pull_secret.is_some()
        && (config.server.is_some()
            || config.username.is_some()
            || config.password.is_some()
            || config.use_host_auth)
    {
        errors.push(Violation::new(
            "config.image_pull_secret",
            "image_pull_secret cannot be combined with inline server/username/password \
             or use_host_auth — pick a single credential source",
            "deployment.config.image_pull_secret.conflict",
        ));
    }

    // The grace period is spent inside the scheduler's apply of the deployment
    // being stopped. One that reaches the apply timeout would have the apply
    // abandoned mid-stop and the successor created while its predecessor is
    // still shutting down — the very overlap a long grace period is meant to
    // avoid for a workload that owns a data directory.
    if let Some(stop_timeout) = config.stop_timeout {
        let apply_timeout = crate::scheduler::scheduler::apply_timeout_secs();
        if u64::from(stop_timeout) >= apply_timeout {
            errors.push(Violation::new(
                "config.stop_timeout",
                format!(
                    "stop_timeout ({stop_timeout}s) must be shorter than the scheduler's apply timeout ({apply_timeout}s, RING_APPLY_TIMEOUT)"
                ),
                "deployment.config.stop_timeout.exceeds_apply_timeout",
            ));
        }
    }

    if let Some(interval) = &config.restart_interval {
        match crate::models::deployments::parse_interval(interval) {
            Err(message) => errors.push(Violation::new(
                "config.restart_interval",
                message,
                "deployment.config.restart_interval.invalid",
            )),
            Ok(duration) if duration < crate::models::deployments::MIN_RESTART_INTERVAL => {
                errors.push(Violation::new(
                    "config.restart_interval",
                    format!(
                        "restart_interval ({}) must be at least 5m: a tighter interval is a restart loop, not a maintenance schedule",
                        interval
                    ),
                    "deployment.config.restart_interval.too_short",
                ))
            }
            Ok(_) => {}
        }
    }
}

/// Per-port rules. The `DeploymentPort` struct already constrains
/// `published`/`target` to `u16` so anything > 65535 is caught at deserialize
/// time; we still need to reject `0` (reserved + "any port" semantics) and
/// to surface duplicate `published` values that would race for the same host
/// port. Paths use JSONPath form (`ports[idx].published`) so a client can
/// point straight at the offending entry.
/// Most instances a deployment may ask for. Ring runs on one machine: past
/// this a count is a typo (or `4294967295`, which used to be stored as `-1`
/// and started one more container every pass until the host ran out).
pub(crate) const MAX_REPLICAS: u32 = 1000;

/// Longest deployment name: it goes into container names and runtime ids.
pub(crate) const DEPLOYMENT_NAME_MAX: usize = 63;

/// A deployment name: the characters a Docker container name allows.
static DEPLOYMENT_NAME_PATTERN: once_cell::sync::Lazy<regex::Regex> =
    once_cell::sync::Lazy::new(|| regex::Regex::new(r"^[a-zA-Z0-9][a-zA-Z0-9_.-]*$").unwrap());

static HOSTNAME_LABEL_PATTERN: once_cell::sync::Lazy<regex::Regex> =
    once_cell::sync::Lazy::new(|| {
        regex::Regex::new(r"^[A-Za-z0-9]([A-Za-z0-9-]{0,61}[A-Za-z0-9])?$").unwrap()
    });
static UNIX_USER_PATTERN: once_cell::sync::Lazy<regex::Regex> =
    once_cell::sync::Lazy::new(|| regex::Regex::new(r"^[a-z_][a-z0-9_-]{0,31}$").unwrap());

/// Key types OpenSSH accepts in `authorized_keys` today.
const SSH_KEY_TYPES: [&str; 7] = [
    "ssh-ed25519",
    "ssh-rsa",
    "ecdsa-sha2-nistp256",
    "ecdsa-sha2-nistp384",
    "ecdsa-sha2-nistp521",
    "sk-ssh-ed25519@openssh.com",
    "sk-ecdsa-sha2-nistp256@openssh.com",
];
const MAX_SSH_KEYS: usize = 64;
const MAX_CLOUD_INIT_USERS: usize = 32;
const MAX_USER_DATA_BYTES: usize = 16 * 1024;

/// Total size of all the public keys of a deployment, so the seed stays small.
const MAX_SSH_KEYS_BYTES: usize = 256 * 1024;

/// One public key, as one `authorized_keys` line: a known type, the key whose
/// encoded blob starts with that same type, an optional comment, and no control
/// character anywhere.
fn valid_ssh_key(key: &str) -> bool {
    use base64::Engine as _;

    if key.len() > 16 * 1024 || key.chars().any(char::is_control) {
        return false;
    }
    let mut parts = key.split(' ').filter(|p| !p.is_empty());
    let (Some(kind), Some(blob)) = (parts.next(), parts.next()) else {
        return false;
    };
    if !SSH_KEY_TYPES.contains(&kind) {
        return false;
    }
    // The blob is the key in SSH wire format: a length-prefixed type name
    // first, which must be the one declared.
    let Ok(bytes) = base64::engine::general_purpose::STANDARD.decode(blob) else {
        return false;
    };
    let Some(len) = bytes
        .get(..4)
        .map(|b| u32::from_be_bytes([b[0], b[1], b[2], b[3]]) as usize)
    else {
        return false;
    };
    bytes.len() > 4 + len && bytes.get(4..4 + len) == Some(kind.as_bytes())
}

fn validate_ssh_keys(field: &str, keys: &[String], errors: &mut ViolationList) {
    if keys.len() > MAX_SSH_KEYS {
        errors.push(Violation::new(
            field,
            format!("at most {MAX_SSH_KEYS} keys, got {}", keys.len()),
            "deployment.config.cloud_init.ssh_authorized_keys.too_many",
        ));
    }
    for (index, key) in keys.iter().enumerate() {
        if !valid_ssh_key(key) {
            errors.push(Violation::new(
                format!("{field}[{index}]"),
                format!(
                    "must be one public key line: a type ({}), the key, an optional comment",
                    SSH_KEY_TYPES.join(", ")
                ),
                "deployment.config.cloud_init.ssh_authorized_keys.invalid",
            ));
        }
    }
}

/// `config.cloud_init`: VM runtimes only, and every value cloud-init will act
/// on checked here rather than left for the guest to choke on.
fn validate_cloud_init(input: &DeploymentInput, errors: &mut ViolationList) {
    let Some(access) = input.config.as_ref().and_then(|c| c.cloud_init.as_ref()) else {
        return;
    };
    if !matches!(input.runtime.as_str(), "cloud-hypervisor" | "firecracker") {
        errors.push(Violation::new(
            "config.cloud_init",
            format!(
                "cloud_init is not supported on the {} runtime (supported: cloud-hypervisor, firecracker)",
                input.runtime
            ),
            "deployment.config.cloud_init.runtime_unsupported",
        ));
        return;
    }
    if let Some(hostname) = &access.hostname
        && (hostname.len() > 253
            || !hostname
                .split('.')
                .all(|l| HOSTNAME_LABEL_PATTERN.is_match(l)))
    {
        errors.push(Violation::new(
            "config.cloud_init.hostname",
            "must be a hostname: labels of 1 to 63 letters, digits or '-', separated by '.', at most 253 characters",
            "deployment.config.cloud_init.hostname.invalid",
        ));
    }

    validate_ssh_keys(
        "config.cloud_init.ssh_authorized_keys",
        &access.ssh_authorized_keys,
        errors,
    );
    let keys_bytes: usize = access
        .ssh_authorized_keys
        .iter()
        .chain(
            access
                .users
                .iter()
                .flat_map(|u| u.ssh_authorized_keys.iter()),
        )
        .map(String::len)
        .sum();
    if keys_bytes > MAX_SSH_KEYS_BYTES {
        errors.push(Violation::new(
            "config.cloud_init",
            format!(
                "the public keys add up to at most {MAX_SSH_KEYS_BYTES} bytes, got {keys_bytes}"
            ),
            "deployment.config.cloud_init.ssh_authorized_keys.too_large",
        ));
    }

    if access.users.len() > MAX_CLOUD_INIT_USERS {
        errors.push(Violation::new(
            "config.cloud_init.users",
            format!(
                "at most {MAX_CLOUD_INIT_USERS} users, got {}",
                access.users.len()
            ),
            "deployment.config.cloud_init.users.too_many",
        ));
    }
    let mut seen = std::collections::HashSet::new();
    for (index, user) in access.users.iter().enumerate() {
        let field = format!("config.cloud_init.users[{index}]");
        if !UNIX_USER_PATTERN.is_match(&user.name) {
            errors.push(Violation::new(
                format!("{field}.name"),
                "must be 1 to 32 lowercase letters, digits, '_' or '-', starting with a letter or '_'",
                "deployment.config.cloud_init.users.name.invalid",
            ));
        } else if user.name == "root" || user.name == "default" {
            errors.push(Violation::new(
                format!("{field}.name"),
                "root and default (cloud-init's name for the image's own user) are reserved; use ssh_authorized_keys for the default user, or create a user with sudo",
                "deployment.config.cloud_init.users.name.reserved",
            ));
        } else if !seen.insert(user.name.as_str()) {
            errors.push(Violation::new(
                format!("{field}.name"),
                format!("user '{}' is declared twice", user.name),
                "deployment.config.cloud_init.users.name.duplicate",
            ));
        }
        validate_ssh_keys(
            &format!("{field}.ssh_authorized_keys"),
            &user.ssh_authorized_keys,
            errors,
        );
    }

    if let Some(user_data) = &access.user_data {
        if user_data.len() > MAX_USER_DATA_BYTES {
            errors.push(Violation::new(
                "config.cloud_init.user_data",
                format!(
                    "at most {MAX_USER_DATA_BYTES} bytes, got {}",
                    user_data.len()
                ),
                "deployment.config.cloud_init.user_data.too_large",
            ));
        } else {
            match serde_norway::from_str::<serde_norway::Value>(user_data) {
                Ok(serde_norway::Value::Mapping(map)) if user_data.starts_with("#cloud-config") => {
                    // These would make cloud-init merge it its own way, and
                    // could drop the environment, mounts and network Ring sets.
                    for key in ["merge_how", "merge_type"] {
                        if map.contains_key(key) {
                            errors.push(Violation::new(
                                "config.cloud_init.user_data",
                                format!("{key} is not allowed: Ring decides how user_data is merged into its own cloud-config"),
                                "deployment.config.cloud_init.user_data.merge_forbidden",
                            ));
                        }
                    }
                }
                _ => errors.push(Violation::new(
                    "config.cloud_init.user_data",
                    "must be a cloud-config document: a first line '#cloud-config', then a YAML mapping",
                    "deployment.config.cloud_init.user_data.invalid",
                )),
            }
        }
    }
}

fn validate_replicas(input: &DeploymentInput, errors: &mut ViolationList) {
    if input.replicas > MAX_REPLICAS {
        errors.push(Violation::new(
            "replicas",
            format!("must be at most {MAX_REPLICAS}"),
            "deployment.replicas.too_many",
        ));
    }
    if let Some(autoscale) = &input.autoscale
        && autoscale.max > MAX_REPLICAS
    {
        errors.push(Violation::new(
            "autoscale.max",
            format!("must be at most {MAX_REPLICAS}"),
            "deployment.autoscale.max.too_many",
        ));
    }
}

/// Most health checks a deployment may declare.
const MAX_HEALTH_CHECKS: usize = 16;
/// Longest the probes of one instance may take together, at worst.
const MAX_HEALTH_CHECK_TIMEOUTS: std::time::Duration = std::time::Duration::from_secs(60);

/// Health checks run one after the other in the scheduler, for every
/// instance: a probe that hangs holds every other deployment for its whole
/// `timeout`. A timeout that does not parse made every probe fail instead.
fn validate_health_checks(input: &DeploymentInput, errors: &mut ViolationList) {
    use crate::models::health_check::HealthCheck;
    let Some(checks) = input.health_checks.as_ref() else {
        return;
    };
    if checks.len() > MAX_HEALTH_CHECKS {
        errors.push(Violation::new(
            "health_checks",
            format!("must hold at most {MAX_HEALTH_CHECKS} checks"),
            "deployment.health_checks.too_many",
        ));
    }
    let mut total = std::time::Duration::ZERO;
    for (index, check) in checks.iter().enumerate() {
        match HealthCheck::parse_duration(check.timeout()) {
            Ok(timeout) if !timeout.is_zero() => total += timeout,
            _ => errors.push(Violation::new(
                format!("health_checks[{index}].timeout"),
                "must be a positive duration in milliseconds or seconds, such as \"500ms\" or \"5s\"",
                "deployment.health_checks.timeout.invalid",
            )),
        }
    }
    if total > MAX_HEALTH_CHECK_TIMEOUTS {
        errors.push(Violation::new(
            "health_checks",
            format!(
                "the timeouts add up to {}s; they must add up to at most {}s, since the checks of every instance run one after the other",
                total.as_secs(),
                MAX_HEALTH_CHECK_TIMEOUTS.as_secs()
            ),
            "deployment.health_checks.timeouts_too_long",
        ));
    }
}

/// The name and namespace end up in container names, network names and
/// runtime ids, which refuse most characters; and a namespace a deployment
/// names is created on the fly, so it follows the same rules as
/// `POST /namespaces`.
fn validate_names(input: &DeploymentInput, errors: &mut ViolationList) {
    use crate::api::action::namespace::validation::{
        NAMESPACE_NAME_MAX, NAMESPACE_NAME_MIN, NAMESPACE_NAME_PATTERN,
    };

    let len = input.namespace.chars().count() as u64;
    if !(NAMESPACE_NAME_MIN..=NAMESPACE_NAME_MAX).contains(&len)
        || !NAMESPACE_NAME_PATTERN.is_match(&input.namespace)
    {
        errors.push(Violation::new(
            "namespace",
            format!(
                "must be {NAMESPACE_NAME_MIN} to {NAMESPACE_NAME_MAX} lowercase letters, digits or dashes, starting and ending with a letter or digit"
            ),
            "deployment.namespace.invalid",
        ));
    }
    if input.name.chars().count() > DEPLOYMENT_NAME_MAX
        || !DEPLOYMENT_NAME_PATTERN.is_match(&input.name)
    {
        errors.push(Violation::new(
            "name",
            format!(
                "must be 1 to {DEPLOYMENT_NAME_MAX} letters, digits, '_', '.' or '-', starting with a letter or digit"
            ),
            "deployment.name.invalid",
        ));
    }
}

/// Whether two host bindings can collide: `0.0.0.0` (or no address) listens
/// on every interface, so it overlaps any address.
fn host_ips_overlap(a: Option<&str>, b: Option<&str>) -> bool {
    let any = |ip: Option<&str>| matches!(ip, None | Some("") | Some("0.0.0.0"));
    any(a) || any(b) || a == b
}

/// A published host port another active deployment already holds. Checked
/// across namespaces and runtimes, which all bind on the same host; the
/// deployment being redeployed (same namespace and name) is not a conflict,
/// since the new one replaces it.
async fn published_port_conflicts(pool: &Db, input: &DeploymentInput) -> ViolationList {
    let mut errors = ViolationList::new();
    if input.ports.is_empty() {
        return errors;
    }
    let active = match deployments::find_all(pool, HashMap::new()).await {
        Ok(all) => all,
        Err(e) => {
            error!("Failed to load deployments to check published ports: {}", e);
            return errors;
        }
    };
    for (idx, port) in input.ports.iter().enumerate() {
        let holder = active.iter().find(|other| {
            !matches!(
                other.status,
                DeploymentStatus::Deleted | DeploymentStatus::Completed | DeploymentStatus::Failed
            ) && !(other.namespace == input.namespace && other.name == input.name)
                && other.ports.iter().any(|theirs| {
                    theirs.published == port.published
                        && theirs.protocol == port.protocol
                        && host_ips_overlap(theirs.host_ip.as_deref(), port.host_ip.as_deref())
                })
        });
        if let Some(holder) = holder {
            errors.push(Violation::new(
                format!("ports[{}].published", idx),
                format!(
                    "host port {} is already published by deployment '{}/{}'",
                    port.published, holder.namespace, holder.name
                ),
                "deployment.ports.published.in_use",
            ));
        }
    }
    errors
}

/// Another active VM deployment using the same disk, when either one boots on
/// it as a persistent disk. Two VMs writing one disk would corrupt it, and a
/// private copy taken while another VM writes the disk would be inconsistent.
/// The runtime also refuses a held disk, but only once the VM starts. The same
/// namespace and name is a redeploy, which replaces its holder. Disks are
/// compared by identity, so a hard link or another path to them still counts.
async fn persistent_disk_conflicts(
    pool: &Db,
    input: &deployments::Deployment,
    errors: &mut ViolationList,
) {
    const VM_RUNTIMES: [&str; 2] = ["cloud-hypervisor", "firecracker"];
    if !VM_RUNTIMES.contains(&input.runtime.as_str()) {
        return;
    }
    let persistent =
        |config: &Option<DeploymentConfig>| config.as_ref().is_some_and(|c| c.persistent_disk);
    let input_persistent = persistent(&input.config);
    let active = match deployments::find_all(pool, HashMap::new()).await {
        Ok(all) => all,
        Err(e) => {
            error!(
                "Failed to load deployments to check persistent disks: {}",
                e
            );
            return;
        }
    };
    let input_id =
        crate::hypervisor::persistent_disk::disk_id(std::path::Path::new(&input.image)).ok();
    let same_disk = |image: &str| {
        image == input.image
            || input_id.is_some_and(|id| {
                crate::hypervisor::persistent_disk::disk_id(std::path::Path::new(image)).ok()
                    == Some(id)
            })
    };
    let holder = active.iter().find(|other| {
        !matches!(
            other.status,
            DeploymentStatus::Deleted | DeploymentStatus::Completed | DeploymentStatus::Failed
        ) && !(other.namespace == input.namespace && other.name == input.name)
            && VM_RUNTIMES.contains(&other.runtime.as_str())
            && (input_persistent || persistent(&other.config))
            && same_disk(&other.image)
    });
    if let Some(holder) = holder {
        errors.push(Violation::new(
            "image",
            format!(
                "disk '{}' is already used by deployment '{}/{}', and a persistent disk is used by one VM at a time",
                input.image, holder.namespace, holder.name
            ),
            "deployment.image.persistent_disk_in_use",
        ));
    }
}

fn validate_ports(input: &DeploymentInput, errors: &mut ViolationList) {
    use std::collections::HashMap;

    // Keyed by (published port, protocol): the same host port may be bound
    // once for TCP and once for UDP — those are separate namespaces — but not
    // twice for the same protocol.
    let mut published_seen: HashMap<(u16, crate::models::deployments::PortProtocol), usize> =
        HashMap::new();

    for (idx, port) in input.ports.iter().enumerate() {
        if port.published == 0 {
            errors.push(Violation::new(
                format!("ports[{}].published", idx),
                "must be between 1 and 65535",
                "deployment.ports.published.out_of_range",
            ));
        }
        if port.target == 0 {
            errors.push(Violation::new(
                format!("ports[{}].target", idx),
                "must be between 1 and 65535",
                "deployment.ports.target.out_of_range",
            ));
        }

        // `host_ip` reaches Docker's PortBindings / socat's bind= verbatim.
        // A malformed value would otherwise surface only at runtime as an
        // opaque error event, so reject it here with a field-scoped path.
        if let Some(host_ip) = &port.host_ip
            && host_ip.parse::<std::net::IpAddr>().is_err()
        {
            errors.push(Violation::new(
                format!("ports[{}].host_ip", idx),
                format!("'{}' is not a valid IP address", host_ip),
                "deployment.ports.host_ip.invalid",
            ));
        }

        if port.published != 0 {
            let key = (port.published, port.protocol);
            if let Some(prev_idx) = published_seen.get(&key) {
                errors.push(Violation::new(
                    format!("ports[{}].published", idx),
                    format!(
                        "duplicates ports[{}].published = {}/{}; each host port can only be bound once per protocol",
                        prev_idx,
                        port.published,
                        port.protocol.as_str()
                    ),
                    "deployment.ports.published.duplicate",
                ));
            } else {
                published_seen.insert(key, idx);
            }
        }
    }
}

/// Cross-field rules that catch configurations which are syntactically valid
/// but semantically broken. Every rule pushes one violation per affected
/// field — when a rule could be fixed by changing either of two fields, both
/// get a violation so the user picks which one to change.
fn validate_cross_field_constraints(input: &DeploymentInput, errors: &mut ViolationList) {
    // `ports[] + replicas > 1`: every replica would race for the same
    // host port. Either drop the ports or scale down to 1.
    if !input.ports.is_empty() && input.replicas > 1 {
        errors.push(Violation::new(
            "ports",
            format!(
                "publishing host ports with replicas > 1 ({}) causes port conflicts between replicas — drop `ports` or reduce `replicas` to 1",
                input.replicas
            ),
            "deployment.ports.replicas_conflict",
        ));
        errors.push(Violation::new(
            "replicas",
            format!(
                "replicas > 1 ({}) is incompatible with `ports` — drop `ports` or reduce `replicas` to 1",
                input.replicas
            ),
            "deployment.replicas.ports_conflict",
        ));
    }

    // `volume (rw) + replicas > 1`: every replica would mount the same named
    // volume read-write. The local driver gives no cross-container coordination,
    // so concurrent writers (e.g. a database) corrupt each other's data silently.
    // Read-only sharing is safe. Either scale down to 1 or mount the volume `ro`.
    if input.replicas > 1 {
        for (idx, volume) in input.volumes.iter().enumerate() {
            if matches!(volume.r#type, VolumeType::Volume)
                && matches!(volume.permission, Permission::Rw)
            {
                let source = volume.source.as_deref().unwrap_or("<unnamed>");
                errors.push(Violation::new(
                    format!("volumes[{}].permission", idx),
                    format!(
                        "named volume '{}' is mounted read-write with replicas > 1 ({}); replicas share the same volume with no write coordination, which corrupts data — reduce `replicas` to 1 or mount the volume `ro`",
                        source, input.replicas
                    ),
                    "deployment.volumes.shared_rw_replicas",
                ));
            }
        }
    }

    // `kind: job + replicas > 1`: a job is one-shot. Multiple replicas
    // would mean N parallel runs of the same task which is not what the
    // job kind models.
    if matches!(input.kind, DeploymentKind::Job) && input.replicas > 1 {
        errors.push(Violation::new(
            "replicas",
            format!(
                "kind=job runs once and exits; replicas must be 1, got {}",
                input.replicas
            ),
            "deployment.replicas.job_must_be_one",
        ));
    }

    // `kind: job + restart_interval`: a job runs to completion; replacing it
    // on a schedule would run it again from the start.
    if matches!(input.kind, DeploymentKind::Job)
        && input
            .config
            .as_ref()
            .is_some_and(|c| c.restart_interval.is_some())
    {
        errors.push(Violation::new(
            "config.restart_interval",
            "kind=job runs once and exits; it cannot be restarted on a schedule",
            "deployment.config.restart_interval.job_unsupported",
        ));
    }

    // `kind: job + autoscale`: same reasoning as the replicas guard above, and
    // there is nothing to measure anyway — a job has no steady-state CPU, it
    // runs and exits, so a controller aiming at a CPU setpoint is meaningless.
    if matches!(input.kind, DeploymentKind::Job) && input.autoscale.is_some() {
        errors.push(Violation::new(
            "autoscale",
            "kind=job runs once and exits; it cannot be autoscaled",
            "deployment.autoscale.job_unsupported",
        ));
    }

    // `kind: job + readiness check`: readiness gates a rolling update.
    // Jobs don't roll — they run once. A readiness flag here is a config
    // gap that would never trigger anything useful.
    if matches!(input.kind, DeploymentKind::Job)
        && let Some(hcs) = input.health_checks.as_ref()
        && hcs.iter().any(|hc| hc.is_readiness())
    {
        errors.push(Violation::new(
            "health_checks",
            "kind=job is incompatible with readiness health checks (readiness gates rolling updates, which don't apply to one-shot jobs)",
            "deployment.health_checks.job_readiness_unsupported",
        ));
    }
}

/// `config.environment_units`: VM runtimes only, and service unit names, which
/// become directories of the guest.
fn validate_environment_units(input: &DeploymentInput, errors: &mut ViolationList) {
    use crate::models::deployments::{MAX_ENVIRONMENT_UNITS, is_service_unit};
    let Some(units) = input
        .config
        .as_ref()
        .map(|c| &c.environment_units)
        .filter(|units| !units.is_empty())
    else {
        return;
    };
    if !matches!(input.runtime.as_str(), "cloud-hypervisor" | "firecracker") {
        errors.push(Violation::new(
            "config.environment_units",
            format!(
                "environment_units is not supported on the {} runtime (supported: cloud-hypervisor, firecracker)",
                input.runtime
            ),
            "deployment.config.environment_units.runtime_unsupported",
        ));
        return;
    }
    if units.len() > MAX_ENVIRONMENT_UNITS {
        errors.push(Violation::new(
            "config.environment_units",
            format!("at most {MAX_ENVIRONMENT_UNITS} services"),
            "deployment.config.environment_units.too_many",
        ));
        // The list is refused anyway: checking each name against the others
        // would only cost time on a list of any length.
        return;
    }
    for (index, unit) in units.iter().enumerate() {
        if !is_service_unit(unit) {
            errors.push(Violation::new(
                format!("config.environment_units[{index}]"),
                format!("{unit:?} is not a systemd service name, such as \"app.service\""),
                "deployment.config.environment_units.invalid",
            ));
        } else if units[..index].contains(unit) {
            errors.push(Violation::new(
                format!("config.environment_units[{index}]"),
                format!("{unit:?} is listed twice"),
                "deployment.config.environment_units.duplicate",
            ));
        }
    }
}

/// What the image's content rules out: a squashfs root boots through ring-init,
/// without cloud-init, and is read-only. Refused here rather than at boot,
/// where the deployment it replaces would already be gone. Reads the image, so
/// it runs once the request is authorized and the image admitted: an image the
/// caller may not use is never opened on their behalf. `admitted` is what
/// admission decided, and the file opened is checked against it, as the
/// runtime does: a link swapped since admission is not read.
fn validate_image_content(
    input: &deployments::Deployment,
    admitted: &crate::models::security_level::AdmittedImage,
    errors: &mut ViolationList,
) {
    if input.runtime != "firecracker" {
        return;
    }
    let config = input.config.as_ref();
    let wants_cloud_init = config.is_some_and(|c| c.cloud_init.is_some());
    let persistent = config.is_some_and(|c| c.persistent_disk);
    if !(wants_cloud_init || persistent) {
        return;
    }
    // An image that cannot be opened as admitted (missing, swapped since
    // admission), or whose header cannot be read, is refused, not taken for
    // one that is not a squashfs: the boot would fail after a redeploy
    // removed the deployment it replaces. The violation stays generic, so it
    // tells nothing of the file.
    let probed = crate::hypervisor::image::VmImage::open(&input.image, admitted)
        .ok()
        .and_then(|image| image.is_squashfs().ok());
    let squashfs = match probed {
        Some(squashfs) => squashfs,
        None => {
            errors.push(Violation::new(
                "image",
                "the image cannot be opened as admitted, or read",
                "deployment.image.unavailable",
            ));
            return;
        }
    };
    if !squashfs {
        return;
    }
    if wants_cloud_init {
        errors.push(Violation::new(
            "config.cloud_init",
            "a squashfs image boots without cloud-init; use an ext4 image with cloud-init",
            "deployment.config.cloud_init.runtime_unsupported",
        ));
    }
    if persistent {
        errors.push(Violation::new(
            "image",
            "a squashfs image is read-only and cannot be a persistent disk; use an ext4 image",
            "deployment.image.persistent_disk_read_only",
        ));
    }
}

fn validate_runtime_constraints(input: &DeploymentInput, errors: &mut ViolationList) {
    validate_cloud_init(input, errors);
    validate_environment_units(input, errors);

    // A persistent disk is the VM's own image, booted in place: only the VM
    // runtimes boot on an image file, and only one VM may write it at a time.
    if input.config.as_ref().is_some_and(|c| c.persistent_disk) {
        if !matches!(input.runtime.as_str(), "cloud-hypervisor" | "firecracker") {
            errors.push(Violation::new(
                "config.persistent_disk",
                format!(
                    "persistent_disk is not supported on the {} runtime (supported: cloud-hypervisor, firecracker); use a volume to keep data",
                    input.runtime
                ),
                "deployment.config.persistent_disk.runtime_unsupported",
            ));
        }
        if input.replicas > 1 {
            errors.push(Violation::new(
                "replicas",
                format!(
                    "a persistent disk is written by one VM at a time; replicas must be 1, got {}",
                    input.replicas
                ),
                "deployment.replicas.persistent_disk_conflict",
            ));
        }
        if input.autoscale.is_some() {
            errors.push(Violation::new(
                "autoscale",
                "a persistent disk is written by one VM at a time; it cannot be autoscaled",
                "deployment.autoscale.persistent_disk_conflict",
            ));
        }
    }

    // Only the container runtimes carry a per-instance stop grace period.
    // Accepting the field elsewhere would leave an operator believing their
    // workload is given time to shut down when it is not.
    if input
        .config
        .as_ref()
        .is_some_and(|c| c.stop_timeout.is_some())
        && !matches!(input.runtime.as_str(), "docker" | "podman" | "containerd")
    {
        errors.push(Violation::new(
            "config.stop_timeout",
            format!(
                "stop_timeout is not supported on the {} runtime (supported: docker, podman, containerd)",
                input.runtime
            ),
            "deployment.config.stop_timeout.runtime_unsupported",
        ));
    }

    // A live config is a host file bind-mounted into the instance and
    // rewritten in place. The VM runtimes hand configs to the guest as a disk
    // image, which cannot be changed under a running VM.
    if !matches!(input.runtime.as_str(), "docker" | "podman" | "containerd") {
        for (idx, volume) in input.volumes.iter().enumerate() {
            if volume.on_change == OnChange::Live {
                errors.push(Violation::new(
                    format!("volumes[{}].on_change", idx),
                    format!(
                        "on_change: live is not supported on the {} runtime (supported: docker, podman, containerd); use rollout to redeploy on change",
                        input.runtime
                    ),
                    "deployment.volumes.on_change.runtime_unsupported",
                ));
            }
        }
    }

    // The age of an instance comes from the container runtime; the VM
    // runtimes do not report it, so an interval there would never trigger
    // anything.
    if input
        .config
        .as_ref()
        .is_some_and(|c| c.restart_interval.is_some())
        && !matches!(input.runtime.as_str(), "docker" | "podman" | "containerd")
    {
        errors.push(Violation::new(
            "config.restart_interval",
            format!(
                "restart_interval is not supported on the {} runtime (supported: docker, podman, containerd)",
                input.runtime
            ),
            "deployment.config.restart_interval.runtime_unsupported",
        ));
    }

    if input.runtime == "cloud-hypervisor" {
        // `command` health checks are now supported via the in-guest
        // `ring-agent` daemon (vsock). The guest image must ship the agent
        // listening on AF_VSOCK port 2375 — see the runtime documentation.

        // Reject silently-dropped fields up front so users get a clear error
        // instead of a deployment that runs but ignores half its configuration.
        // (environment is now supported via cloud-init NoCloud — see
        //  src/runtime/cloud_hypervisor/cloud_init.rs. Requires the guest
        //  image to ship cloud-init, which every standard cloud image does.)
        if !input.command.is_empty() {
            errors.push(Violation::new(
                "command",
                "custom commands are not supported on cloud-hypervisor runtime (alpha); the VM boots whatever its image is configured to run",
                "deployment.command.cloud_hypervisor_unsupported",
            ));
        }

        // CH expects a raw disk image path on the host, not a Docker image
        // reference. Anything that doesn't start with '/' is almost certainly
        // a Docker reference (e.g. `nginx:latest`) — fail early instead of
        // letting it fail much later with a confusing "VM image not found".
        if !input.image.starts_with('/') {
            errors.push(Violation::new(
                "image",
                format!(
                    "cloud-hypervisor runtime expects an absolute path to a raw disk image, got '{}' (Docker image references are not supported)",
                    input.image
                ),
                "deployment.image.cloud_hypervisor_requires_absolute_path",
            ));
        }
    }
}

/// Fields that are accepted by the API but have no effect on the
/// cloud-hypervisor runtime, returned by their manifest path so the warning
/// names exactly what the user wrote. CH sizes the VM from `resources.limits`
/// only and never pulls from a registry, so `resources.requests` and the
/// `config.*` registry/user knobs are dropped.
fn cloud_hypervisor_ignored_fields(deployment: &Deployment) -> Vec<String> {
    let mut ignored = Vec::new();

    if deployment
        .resources
        .as_ref()
        .is_some_and(|r| r.requests.is_some())
    {
        ignored.push("resources.requests".to_string());
    }

    if let Some(config) = &deployment.config {
        // `image_pull_policy` has a default, so only flag it when it isn't the
        // default — a user who explicitly set `Never`/`IfNotPresent` should
        // know it does nothing here.
        if config.image_pull_policy != default_image_pull_policy() {
            ignored.push("config.image_pull_policy".to_string());
        }
        if config.server.is_some() {
            ignored.push("config.server".to_string());
        }
        if config.username.is_some() {
            ignored.push("config.username".to_string());
        }
        if config.password.is_some() {
            ignored.push("config.password".to_string());
        }
        if config.user.is_some() {
            ignored.push("config.user".to_string());
        }
    }

    ignored
}

#[derive(Serialize, Deserialize, Debug, Clone)]
#[serde(rename_all = "lowercase")]
#[derive(Default, utoipa::ToSchema)]
pub enum VolumeType {
    #[default]
    Bind,
    Config,
    Volume,
    Secret,
}

#[derive(Serialize, Deserialize, Debug, Clone, utoipa::ToSchema)]
#[serde(rename_all = "lowercase")]
pub enum Driver {
    Local,
    Nfs,
}

#[derive(Serialize, Deserialize, Debug, Clone, utoipa::ToSchema)]
#[serde(rename_all = "lowercase")]
pub enum Permission {
    Ro,
    Rw,
}

#[derive(Serialize, Deserialize, Debug, Clone, utoipa::ToSchema)]
pub struct Volume {
    pub r#type: VolumeType,

    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub source: Option<String>,

    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub key: Option<String>,

    pub destination: String,
    pub driver: Driver,
    pub permission: Permission,

    #[serde(default, skip_serializing_if = "OnChange::is_none")]
    pub on_change: OnChange,

    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub reload_signal: Option<ReloadSignal>,
}

impl Validate for Volume {
    fn validate(&self) -> Result<(), validator::ValidationErrors> {
        let mut errors = validator::ValidationErrors::new();

        if self.destination.is_empty() {
            errors.add(
                "destination",
                ValidationError::new("destination cannot be empty"),
            );
        } else if !crate::models::volume::is_valid_destination(&self.destination) {
            let error = ValidationError {
                code: Cow::from("invalid_destination"),
                message: Some(Cow::from(
                    "must be an absolute path in the instance, without control characters",
                )),
                params: HashMap::new(),
            };
            errors.add("destination", error);
        }

        match self.r#type {
            VolumeType::Bind => match &self.source {
                None => {
                    errors.add(
                        "source",
                        ValidationError::new("source is required for bind volumes"),
                    );
                }
                Some(source) if source.is_empty() => {
                    errors.add("source", ValidationError::new("source cannot be empty"));
                }
                _ => {}
            },
            VolumeType::Config => {
                let fields_to_validate = [
                    (&self.source, "source", "source"),
                    (&self.key, "key", "key"),
                ];

                for (field, field_name, error_prefix) in fields_to_validate.iter() {
                    match field {
                        None => {
                            let message =
                                format!("{} is required for config volumes", error_prefix);
                            let error = ValidationError {
                                code: Cow::from("required"),
                                message: Some(Cow::Owned(message)),
                                params: HashMap::new(),
                            };
                            errors.add(field_name, error);
                        }
                        Some(value) if value.is_empty() => {
                            let message = format!("{} cannot be empty", error_prefix);
                            let error = ValidationError {
                                code: Cow::from("empty"),
                                message: Some(Cow::Owned(message)),
                                params: HashMap::new(),
                            };
                            errors.add(field_name, error);
                        }
                        _ => {}
                    }
                }

                if !matches!(self.permission, Permission::Ro) {
                    let error = ValidationError {
                        code: Cow::from("invalid_permission"),
                        message: Some(Cow::from("config volumes must be read-only (ro)")),
                        params: HashMap::new(),
                    };
                    errors.add("permission", error);
                }
            }
            VolumeType::Volume => match &self.source {
                None => {
                    errors.add(
                        "source",
                        ValidationError::new("source is required for named volumes"),
                    );
                }
                Some(source) if source.is_empty() => {
                    errors.add("source", ValidationError::new("source cannot be empty"));
                }
                Some(source) if !crate::models::volume::is_volume_name(source) => {
                    let error = ValidationError {
                        code: Cow::from("invalid_volume_name"),
                        message: Some(Cow::from(
                            "must be a volume name: 2 to 253 lowercase letters, digits, '_', '.' or '-', starting and ending with a letter or digit",
                        )),
                        params: HashMap::new(),
                    };
                    errors.add("source", error);
                }
                _ => {}
            },
            VolumeType::Secret => {
                match &self.source {
                    None => {
                        errors.add(
                            "source",
                            ValidationError::new("source is required for secret volumes"),
                        );
                    }
                    Some(source) if source.is_empty() => {
                        errors.add("source", ValidationError::new("source cannot be empty"));
                    }
                    _ => {}
                }

                // A secret holds a single opaque value — there is no `key:`
                // to pick. Reject explicitly so users coming from Kubernetes
                // (where Secret resources are multi-key dicts) get a clear
                // error instead of silent omission.
                if let Some(key) = &self.key
                    && !key.is_empty()
                {
                    let error = ValidationError {
                        code: Cow::from("unexpected_field"),
                        message: Some(Cow::from(
                            "secret volumes have no key — a secret holds a single opaque value",
                        )),
                        params: HashMap::new(),
                    };
                    errors.add("key", error);
                }

                if !matches!(self.permission, Permission::Ro) {
                    let error = ValidationError {
                        code: Cow::from("invalid_permission"),
                        message: Some(Cow::from("secret volumes must be read-only (ro)")),
                        params: HashMap::new(),
                    };
                    errors.add("permission", error);
                }
            }
        }

        // Only a config has content Ring can push again: a bind or named
        // volume is the operator's own storage, and a secret is out of scope.
        if !matches!(self.r#type, VolumeType::Config) && !self.on_change.is_none() {
            errors.add(
                "on_change",
                ValidationError {
                    code: Cow::from("unsupported_volume_type"),
                    message: Some(Cow::from("on_change applies only to config volumes")),
                    params: HashMap::new(),
                },
            );
        }

        // The signal follows a live rewrite. With `rollout` the instances are
        // replaced and start from the new content, and with `none` nothing
        // happens, so a signal would never be sent.
        if self.reload_signal.is_some() && self.on_change != OnChange::Live {
            errors.add(
                "reload_signal",
                ValidationError {
                    code: Cow::from("requires_live"),
                    message: Some(Cow::from("reload_signal requires on_change: live")),
                    params: HashMap::new(),
                },
            );
        }

        if errors.is_empty() {
            Ok(())
        } else {
            Err(errors)
        }
    }
}

#[derive(Serialize, Deserialize, Debug, Clone)]
#[serde(rename_all = "lowercase")]
#[derive(Default, utoipa::ToSchema)]
pub enum DeploymentKind {
    #[default]
    Worker,
    Job,
}

#[derive(Deserialize, Serialize, Debug, Clone, Validate, utoipa::ToSchema)]
pub(crate) struct DeploymentInput {
    #[serde(default)]
    kind: DeploymentKind,
    name: String,
    #[validate(custom(function = "validate_runtime"))]
    runtime: String,
    namespace: String,
    image: String,
    config: Option<DeploymentConfig>,
    #[serde(default = "default_replicas")]
    replicas: u32,
    #[serde(default)]
    labels: HashMap<String, String>,
    #[serde(default)]
    environment: HashMap<String, EnvValue>,
    #[serde(default)]
    #[validate(nested)]
    volumes: Vec<Volume>,
    #[serde(default)]
    command: Vec<String>,
    #[serde(default)]
    health_checks: Option<Vec<crate::models::health_check::HealthCheck>>,
    #[serde(default)]
    resources: Option<Resource>,
    #[serde(default)]
    autoscale: Option<crate::models::deployments::Autoscale>,
    #[serde(default)]
    ports: Vec<DeploymentPort>,
    #[serde(default)]
    network: Option<NetworkConfig>,
    #[serde(default)]
    restart: Option<crate::models::deployments::RestartSpec>,
}

#[derive(Serialize, Deserialize, Debug)]
struct Message {
    message: String,
}

#[derive(Deserialize, Debug, Default)]
pub(crate) struct CreateQueryParams {
    #[serde(default)]
    force: bool,
}

#[utoipa::path(
    post,
    path = "/deployments",
    operation_id = "createDeployment",
    tag = "deployments",
    params(
        ("force" = Option<bool>, Query, description = "Replace a running deployment of the same name even when nothing changed"),
    ),
    request_body = crate::api::action::deployment::create::DeploymentInput,
    responses(
        (status = 201, description = "The deployment, pending", body = crate::api::dto::deployment::DeploymentOutput),
        (status = 401, description = "Missing, invalid or revoked token", body = crate::api::validation::Problem, content_type = "application/problem+json"),
        (status = 403, description = "The token lacks the scope, or the namespace, this needs"),
        (status = 409, description = "A deployment of that name exists in the namespace"),
        (status = 503, description = "The runtime is not available on this node"),
        (status = 400, description = "The body is not JSON", body = crate::api::validation::Problem, content_type = "application/problem+json"),
        (status = 413, description = "The body is over 2 MiB", body = crate::api::validation::Problem, content_type = "application/problem+json"),
        (status = 415, description = "The `Content-Type` is not JSON", body = crate::api::validation::Problem, content_type = "application/problem+json"),
        (status = 422, description = "A field is missing, invalid or unknown", body = crate::api::validation::Problem, content_type = "application/problem+json"),
    ),
)]
pub(crate) async fn create(
    State(pool): State<Db>,
    State(runtimes): State<RuntimeMap>,
    State(configuration): State<std::sync::Arc<crate::config::config::Config>>,
    auth: Auth,
    Query(params): Query<CreateQueryParams>,
    ApiJson(input): ApiJson<DeploymentInput>,
) -> impl IntoResponse {
    // Accumulate every validation error in one pass: a manifest that
    // violates several rules surfaces the full list in one response so
    // the user can fix everything in one apply cycle. Order:
    //   1. `validator` field rules driven by #[validate(...)] attributes
    //   2. Runtime-specific constraints (e.g. cloud-hypervisor expects an
    //      absolute image path, no custom command, …)
    //   3. Cross-field constraints (e.g. host networking + replicas > 1).
    let mut violations = ViolationList::new();
    if let Err(errs) = input.validate() {
        violations.extend_from_validator(errs);
    }
    validate_names(&input, &mut violations);
    validate_replicas(&input, &mut violations);
    validate_health_checks(&input, &mut violations);
    validate_runtime_constraints(&input, &mut violations);
    validate_network_constraints(&input, &mut violations);
    validate_ports(&input, &mut violations);
    validate_environment(&input, &mut violations);
    validate_resources(&input, &mut violations);
    validate_autoscale(&input, &mut violations);
    validate_restart(
        &input,
        &configuration.server.restart.policy().unwrap_or_default(),
        &mut violations,
    );
    validate_config(&input, &mut violations);
    validate_cross_field_constraints(&input, &mut violations);
    if violations.is_empty() {
        violations = published_port_conflicts(&pool, &input).await;
    }
    if !violations.is_empty() {
        return violations.into_response();
    }

    // Scope (`deployments:write`) is enforced centrally by the auth middleware.
    // The namespace boundary is this deployment's target namespace: a
    // namespace-scoped PAT may only deploy into a namespace it is scoped to.
    // Checked after validation (so the namespace is well-formed) but before any
    // mutation. A human session passes through unconditionally.
    if let Err(resp) = require_namespace(&auth.source, &input.namespace) {
        return resp;
    }

    // A runtime that is valid but disabled on this node would never schedule
    // the deployment: the scheduler skips it on every tick and it stays
    // `creating` with nothing saying why. One that was unreachable at startup
    // and has not answered since is refused too, so a new deployment is not
    // queued behind a daemon that may never come back; those it already ran
    // are picked up again once it does. Refuse it before anything is stored.
    if !runtimes
        .get(&input.runtime)
        .is_some_and(|runtime| runtime.is_connected())
    {
        return problem_response(
            StatusCode::SERVICE_UNAVAILABLE,
            "Service Unavailable",
            format!(
                "runtime '{}' is not available on this node: it is disabled, or it has been unreachable since the server started",
                input.runtime
            ),
        );
    }

    let volumes = match serde_json::to_string(&input.volumes) {
        Ok(json_str) => json_str,
        Err(e) => {
            error!("Volume serialization error: {}", e);
            let message = Message {
                message: "Internal server error".to_string(),
            };
            return (StatusCode::INTERNAL_SERVER_ERROR, Json(message)).into_response();
        }
    };

    let deployment = deployments::Deployment {
        admitted_image: Default::default(),
        id: Uuid::new_v4().to_string(),
        name: input.name.clone(),
        runtime: input.runtime.clone(),
        namespace: input.namespace.clone(),
        kind: match input.kind {
            DeploymentKind::Worker => "worker".to_string(),
            DeploymentKind::Job => "job".to_string(),
        },
        image: input.image.clone(),
        config: input.config.clone(),
        status: DeploymentStatus::Pending,
        reason: None,
        message: None,
        created_at: Utc::now().to_string(),
        updated_at: None,
        labels: input.labels,
        environment: input.environment,
        replicas: input.replicas,
        command: input.command,
        instances: [].to_vec(),
        restart_count: 0,
        volumes,
        health_checks: input.health_checks.unwrap_or_default(),
        resources: input.resources,
        autoscale: input.autoscale.clone(),
        // Set by `deploy` when the deployment rolls over a running one.
        desired_replicas: None,
        image_digest: None,
        ports: input.ports,
        pending_events: vec![],
        pending_retire: vec![],
        waiting: None,
        parent_id: None,
        network: input.network.clone(),
        restart: input.restart.clone(),
    };

    // What the deployment asks of the host is held to its namespace's
    // security level before anything is stored, the namespace included.
    let level = match namespace::security_level(
        &pool,
        &input.namespace,
        configuration.server.admission.default_level,
    )
    .await
    {
        Ok(level) => level,
        Err(e) => {
            error!(
                "Failed to read the security level of '{}': {}",
                input.namespace, e
            );
            let message = Message {
                message: "Internal server error".to_string(),
            };
            return (StatusCode::INTERNAL_SERVER_ERROR, Json(message)).into_response();
        }
    };
    let breaches = security_level::breaches(
        &deployment,
        level,
        &configuration.server.admission.allowed_host_paths,
        &configuration.server.admission.allowed_image_paths,
    );
    if !breaches.is_empty() {
        let mut violations = ViolationList::new();
        for breach in breaches {
            violations.push(Violation::new(breach.field, breach.message, breach.code));
        }
        return violations.into_response();
    }

    // Auto-create namespace if it doesn't exist. Creating a namespace is an
    // administrative act gated by `namespaces:write`. Deploying into a
    // namespace that does not exist yet must not become a side door around
    // that: without this check, `deployments:write` alone would let an
    // operator create namespaces simply by naming one, and the boundary we
    // document would not hold. Checked before the image is read, which only
    // an authorized request may have done.
    let namespace_exists = match namespace::find_by_name(&pool, &input.namespace).await {
        Ok(found) => found.is_some(),
        Err(e) => {
            error!("Failed to check namespace '{}': {}", input.namespace, e);
            let message = Message {
                message: "Internal server error".to_string(),
            };
            return (StatusCode::INTERNAL_SERVER_ERROR, Json(message)).into_response();
        }
    };
    if !namespace_exists && let Err(response) = require_scope(&auth.source, "namespaces:write") {
        return response;
    }

    // The checks that read the image, once the caller may use it, and only
    // the file admission allowed.
    let admitted = security_level::AdmittedImage::decide(
        &deployment,
        level,
        &configuration.server.admission.allowed_image_paths,
    );
    let mut violations = ViolationList::new();
    let scoped = security_level::restrict_managed_disk(
        admitted.clone(),
        &deployment,
        configuration.server.disks.root.as_deref(),
    );
    if !matches!(admitted, security_level::AdmittedImage::Refused)
        && matches!(scoped, security_level::AdmittedImage::Refused)
    {
        violations.push(Violation::new(
            "image",
            "Managed VM disks belong to their storage namespace.",
            "deployment.image.disk_namespace_forbidden",
        ));
    } else {
        validate_image_content(&deployment, &scoped, &mut violations);
    }
    if violations.is_empty() {
        persistent_disk_conflicts(&pool, &deployment, &mut violations).await;
    }
    if !violations.is_empty() {
        return violations.into_response();
    }

    if !namespace_exists {
        let new_namespace = namespace::Namespace {
            id: Uuid::new_v4().to_string(),
            created_at: Utc::now().to_string(),
            updated_at: None,
            name: input.namespace.clone(),
            security_level: None,
        };
        if let Err(e) = namespace::create(&pool, new_namespace).await
            && !e.to_string().contains("UNIQUE constraint failed")
        {
            error!("Failed to create namespace '{}': {}", input.namespace, e);
            let message = Message {
                message: "Failed to create namespace".to_string(),
            };
            return (StatusCode::INTERNAL_SERVER_ERROR, Json(message)).into_response();
        }
        info!("Namespace '{}' created automatically", input.namespace);
    }

    match deploy(&pool, deployment, params.force).await {
        Ok(deployment) => {
            let _ = audit_log::record(
                &pool,
                Some(&auth.user.id),
                "create",
                "deployment",
                &input.name,
                Some(&input.namespace),
            )
            .await;

            let deployment_output = DeploymentOutput::from_to_model(deployment);
            (StatusCode::CREATED, Json(deployment_output)).into_response()
        }
        Err(DeployError::Database) => {
            let message = Message {
                message: "Internal server error".to_string(),
            };
            (StatusCode::INTERNAL_SERVER_ERROR, Json(message)).into_response()
        }
        Err(DeployError::Conflict) => {
            let message = Message {
                message: format!(
                    "A deployment with name '{}' already exists in namespace '{}'",
                    input.name, input.namespace
                ),
            };
            (StatusCode::CONFLICT, Json(message)).into_response()
        }
    }
}

#[derive(Debug, thiserror::Error)]
pub(crate) enum DeployError {
    /// Looking up the deployments it replaces failed.
    #[error("the active deployments could not be looked up")]
    Database,
    /// The new deployment could not be stored.
    #[error("the new deployment could not be stored")]
    Conflict,
}

/// Store `deployment` as the new version of its namespace/name, taking over
/// from the active deployments of the same name.
///
/// This is the redeploy rule shared by `POST /deployments` and by a config
/// change on a deployment that asked to be rolled out (`on_change: rollout`):
/// the current deployment stays up as the rolling parent when it can, and is
/// replaced at once otherwise, with an event saying why. `deployment` comes in
/// without a parent; its id, spec and status are stored as given.
pub(crate) async fn deploy(
    pool: &Db,
    mut deployment: Deployment,
    force: bool,
) -> Result<Deployment, DeployError> {
    // The lookup, the replaced deployments and the new one are written in one
    // transaction. Taken IMMEDIATE, it holds the write lock from the lookup on:
    // a second deploy of the same name waits, then sees this one's row, so two
    // concurrent rollouts cannot both pick the same parent; and a failed insert
    // leaves the deployments it was replacing as they were, instead of deleted
    // with nothing in their place.
    let mut tx = pool.begin_with("BEGIN IMMEDIATE").await.map_err(|e| {
        error!("Failed to start the deploy transaction: {}", e);
        DeployError::Database
    })?;
    let active_deployments = deployments::find_active_by_namespace_name(
        &mut *tx,
        &deployment.namespace,
        &deployment.name,
    )
    .await;

    // Determine whether rolling update is possible:
    // - only when there is exactly one active deployment (the current one)
    // - it has health checks configured
    // - force is not set
    //
    // Captured to log a `ForceReplace` event on the new deployment once
    // it exists. We collect the reason here so the caller of the API
    // gets a clear explanation for why rolling didn't happen, instead
    // of having to compare timestamps across two deployments.
    let mut replaced_deployment_ids: Vec<String> = Vec::new();
    let mut replace_reason: Option<&'static str> = None;

    match active_deployments {
        Ok(deployments_list) => {
            info!(
                "Checking for existing deployments: namespace='{}', name='{}' - found: {}",
                deployment.namespace,
                deployment.name,
                deployments_list.len()
            );

            if !deployments_list.is_empty() {
                info!(
                    "Found {} active deployments with the same namespace and name",
                    deployments_list.len()
                );

                let has_health_checks = !deployment.health_checks.is_empty();

                // A published host port can be bound by only one container at a
                // time. Rolling update creates the new container *before*
                // draining the old one, so the new bind collides with the old
                // ("port is already allocated") and the deployment loops in
                // instance_creation_failed. For these deployments we must
                // recreate (drop old, then create new) instead — a brief
                // downtime, but deterministic and loop-free.
                let publishes_host_port = deployment.ports.iter().any(|p| p.published > 0);

                // Same collision without a published port: a container on the
                // host's network binds its ports on the host directly, so the
                // new one cannot listen while the old one still does, and dies
                // on "address in use" while the old one keeps running.
                let uses_host_network = deployment
                    .network
                    .as_ref()
                    .is_some_and(|network| matches!(network.mode, NetworkMode::Host));

                // A job runs once and has no instance left to hand traffic
                // over to: it always replaces its predecessor.
                let is_job = deployment.kind == "job";

                // A rolling update boots the new VM before stopping the old
                // one: both would use the same persistent disk. That holds when
                // the disk is persistent on either side: turning the option off
                // would otherwise copy the image while the old VM still writes it.
                let persistent = |config: &Option<DeploymentConfig>| {
                    config.as_ref().is_some_and(|c| c.persistent_disk)
                };
                let uses_persistent_disk = persistent(&deployment.config)
                    || deployments_list.iter().any(|d| persistent(&d.config));

                // Rolling update: keep old deployment running if conditions are met
                if !force
                    && !is_job
                    && has_health_checks
                    && deployments_list.len() == 1
                    && !publishes_host_port
                    && !uses_host_network
                    && !uses_persistent_disk
                {
                    let existing = &deployments_list[0];
                    info!(
                        "Rolling update: keeping deployment {} running as parent",
                        existing.id
                    );
                    deployment.parent_id = Some(existing.id.clone());
                    // Carry the parent's scaled-up capacity into the child.
                    // Without this a redeploy silently drops an autoscaled
                    // deployment back to the manifest count — a service running
                    // 8 instances under load would restart at 2 and have to
                    // climb again, one cooldown at a time, exactly when it is
                    // least able to afford it.
                    deployment.desired_replicas = existing.desired_replicas;
                } else {
                    // Immediate replace. Pick the most specific reason so
                    // operators can fix the root cause: `force=true` is a
                    // deliberate caller choice, the others are config gaps,
                    // and `host_port_published` / `host_network` are the
                    // rolling-incompatible cases.
                    replace_reason = Some(if force {
                        "force"
                    } else if is_job {
                        "job"
                    } else if !has_health_checks {
                        "no_health_checks"
                    } else if deployments_list.len() > 1 {
                        "multiple_active_deployments"
                    } else if uses_host_network {
                        "host_network"
                    } else if uses_persistent_disk {
                        "persistent_disk"
                    } else {
                        "host_port_published"
                    });
                    for replaced in deployments_list {
                        info!("Marking deployment {} as deleted", replaced.id);
                        replaced_deployment_ids.push(replaced.id.clone());
                        if let Err(e) = deployments::mark_deleted(&mut *tx, &replaced.id).await {
                            error!(
                                "Failed to mark deployment {} as deleted: {}",
                                replaced.id, e
                            );
                            return Err(DeployError::Database);
                        }
                    }
                }
            }
        }
        Err(e) => {
            error!("Database error while checking active deployments: {}", e);
            return Err(DeployError::Database);
        }
    }

    let deployment = match deployments::create(&mut *tx, &deployment).await {
        Ok(deployment) => deployment,
        Err(e) => {
            error!("Failed to create deployment: {}", e);
            return Err(DeployError::Conflict);
        }
    };
    tx.commit().await.map_err(|e| {
        error!("Failed to commit the deploy transaction: {}", e);
        DeployError::Conflict
    })?;

    let _ = deployment_event::log_event(
        pool,
        deployment.id.clone(),
        "info",
        format!("Deployment '{}' created successfully", deployment.name),
        "api",
        Some("deployment_created"),
    )
    .await;

    // A worker held at zero replicas starts nothing and stays pending: valid
    // (a paused service), but say so instead of leaving it silent.
    if deployment.kind == "worker" && deployment.replicas == 0 && deployment.autoscale.is_none() {
        let _ = deployment_event::log_event(
            pool,
            deployment.id.clone(),
            "warning",
            "replicas is 0: no instance will be started".to_string(),
            "api",
            Some("zero_replicas"),
        )
        .await;
    }

    // Cloud Hypervisor silently ignores some fields that Docker
    // honours (no registry pull, sizing from `limits` only). Rather
    // than drop them without a trace, surface a single warning event
    // naming exactly what won't take effect, so an operator isn't left
    // wondering why their `requests`/registry creds did nothing.
    if deployment.runtime == "cloud-hypervisor" {
        let ignored = cloud_hypervisor_ignored_fields(&deployment);
        if !ignored.is_empty() {
            let _ = deployment_event::log_event(
                pool,
                deployment.id.clone(),
                "warning",
                format!(
                    "These fields are ignored by the cloud-hypervisor runtime and have no effect: {}",
                    ignored.join(", ")
                ),
                "api",
                Some("cloud_hypervisor_ignored_fields"),
            )
            .await;
        }
    }

    // When a previous active deployment was wiped instead of
    // being kept as a rolling parent, surface the reason as a
    // dedicated event. Operators inspecting "why didn't my
    // rolling update happen?" find the answer in one place
    // (event level: warning so it shows up under
    // `--level warning` filters).
    if let Some(reason) = replace_reason {
        let replaced = if replaced_deployment_ids.len() == 1 {
            format!("deployment {}", replaced_deployment_ids[0])
        } else {
            format!(
                "{} deployments ({})",
                replaced_deployment_ids.len(),
                replaced_deployment_ids.join(", ")
            )
        };
        let message = match reason {
            "force" => format!(
                "Replaced {} immediately because force=true was set on the request — rolling update skipped",
                replaced
            ),
            "job" => format!(
                "Replaced {} immediately because a job runs once — rolling update applies to workers only",
                replaced
            ),
            "no_health_checks" => format!(
                "Replaced {} immediately because no health checks are declared — rolling update requires at least one health check",
                replaced
            ),
            "multiple_active_deployments" => format!(
                "Replaced {} immediately because more than one active deployment was found for {}/{} — rolling update only applies when exactly one parent exists",
                replaced, deployment.namespace, deployment.name
            ),
            "host_port_published" => format!(
                "Replaced {} immediately because it publishes a host port — rolling update would collide on the port (it creates the new container before stopping the old), so Ring recreated it instead (brief downtime)",
                replaced
            ),
            "host_network" => format!(
                "Replaced {} immediately because it runs on the host's network — rolling update would collide on the ports it binds (it creates the new container before stopping the old), so Ring recreated it instead (brief downtime)",
                replaced
            ),
            "persistent_disk" => format!(
                "Replaced {} immediately because it boots on a persistent disk: a rolling update would boot the new VM on the disk while the old one still writes it, so Ring recreated it instead (brief downtime)",
                replaced
            ),
            other => format!("Replaced {} immediately ({})", replaced, other),
        };
        let _ = deployment_event::log_event(
            pool,
            deployment.id.clone(),
            "warning",
            message,
            "api",
            Some("force_replace"),
        )
        .await;
    }

    Ok(deployment)
}

#[cfg(test)]
mod tests {
    use crate::api::testing::TestApp;

    use super::*;
    use crate::api::dto::namespace::NamespaceOutput;
    use crate::api::server::tests::{login, new_test_app, new_test_app_with_pool};
    use crate::models::security_level::SecurityLevel;
    use axum_test::{TestResponse, TestServer};
    use serde_json::json;

    #[tokio::test]
    async fn create_with_invalid_runtime() {
        let app = new_test_app().await;
        let token = login(app.clone(), "admin", "changeme").await;
        let server = TestServer::new(app);

        let response: TestResponse = server
            .post("/deployments")
            .add_header("Authorization", format!("Bearer {}", token))
            .json(&json!({
                "runtime": "null",
                "name": "nginx",
                "namespace": "ring",
                "image": "nginx:latest"
            }))
            .await;

        assert_eq!(response.status_code(), StatusCode::UNPROCESSABLE_ENTITY);
    }

    #[tokio::test]
    async fn create_refuses_an_unknown_nested_key() {
        let app = new_test_app().await;
        let token = login(app.clone(), "admin", "changeme").await;
        let server = TestServer::new(app);

        let response: TestResponse = server
            .post("/deployments")
            .add_header("Authorization", format!("Bearer {}", token))
            .json(&json!({
                "runtime": "docker",
                "name": "nginx",
                "namespace": "ring",
                "image": "nginx:latest",
                "config": { "persistent_disc": true }
            }))
            .await;

        assert_eq!(response.status_code(), StatusCode::UNPROCESSABLE_ENTITY);
        let body: serde_json::Value = response.json();
        assert_eq!(
            body["violations"][0]["property_path"],
            "config.persistent_disc"
        );
        assert_eq!(body["violations"][0]["code"], "body.unknown_field");
    }

    #[tokio::test]
    async fn create_cloud_hypervisor_accepts_volumes() {
        // virtio-fs covers all three volume types on the CH runtime, so the
        // API no longer rejects them. The runtime layer is responsible for
        // spawning virtiofsd and enriching cloud-init at boot.
        let app = app_privileged_in(&["ring"]).await;
        let token = login(app.clone(), "admin", "changeme").await;
        let server = TestServer::new(app);

        let response: TestResponse = server
            .post("/deployments")
            .add_header("Authorization", format!("Bearer {}", token))
            .json(&json!({
                "runtime": "cloud-hypervisor",
                "name": "vm-with-vol",
                "namespace": "ring",
                "image": "/tmp/fake.raw",
                "volumes": [
                    {
                        "type": "bind",
                        "source": "/host",
                        "destination": "/guest",
                        "driver": "local",
                        "permission": "rw"
                    }
                ]
            }))
            .await;

        assert_eq!(response.status_code(), StatusCode::CREATED);
    }

    #[tokio::test]
    async fn create_cloud_hypervisor_accepts_command_health_check() {
        // command health checks now route through `ring-agent` over vsock.
        let app = app_privileged_in(&["ring"]).await;
        let token = login(app.clone(), "admin", "changeme").await;
        let server = TestServer::new(app);

        let response: TestResponse = server
            .post("/deployments")
            .add_header("Authorization", format!("Bearer {}", token))
            .json(&json!({
                "runtime": "cloud-hypervisor",
                "name": "vm-with-cmd-hc",
                "namespace": "ring",
                "image": "/tmp/fake.raw",
                "health_checks": [
                    {
                        "type": "command",
                        "command": "/bin/true",
                        "interval": "10s",
                        "timeout": "2s",
                        "on_failure": "restart"
                    }
                ]
            }))
            .await;

        assert_eq!(response.status_code(), StatusCode::CREATED);
    }

    #[tokio::test]
    async fn create_cloud_hypervisor_accepts_environment() {
        let app = app_privileged_in(&["ring"]).await;
        let token = login(app.clone(), "admin", "changeme").await;
        let server = TestServer::new(app);

        let response: TestResponse = server
            .post("/deployments")
            .add_header("Authorization", format!("Bearer {}", token))
            .json(&json!({
                "runtime": "cloud-hypervisor",
                "name": "vm-with-env",
                "namespace": "ring",
                "image": "/tmp/fake.raw",
                "environment": { "FOO": "bar" }
            }))
            .await;

        // env vars are now injected via cloud-init NoCloud.
        assert_eq!(response.status_code(), StatusCode::CREATED);
    }

    #[tokio::test]
    async fn create_cloud_hypervisor_rejects_command() {
        let app = new_test_app().await;
        let token = login(app.clone(), "admin", "changeme").await;
        let server = TestServer::new(app);

        let response: TestResponse = server
            .post("/deployments")
            .add_header("Authorization", format!("Bearer {}", token))
            .json(&json!({
                "runtime": "cloud-hypervisor",
                "name": "vm-with-cmd",
                "namespace": "ring",
                "image": "/tmp/fake.raw",
                "command": ["/bin/sh", "-c", "echo hi"]
            }))
            .await;

        assert_eq!(response.status_code(), StatusCode::UNPROCESSABLE_ENTITY);
        let body: serde_json::Value = response.json();
        assert!(
            body["detail"]
                .as_str()
                .unwrap()
                .contains("custom commands are not supported"),
            "unexpected error: {}",
            body["detail"]
        );
    }

    #[tokio::test]
    async fn create_rejects_shared_rw_volume_with_replicas() {
        let app = new_test_app().await;
        let token = login(app.clone(), "admin", "changeme").await;
        let server = TestServer::new(app);

        let response: TestResponse = server
            .post("/deployments")
            .add_header("Authorization", format!("Bearer {}", token))
            .json(&json!({
                "runtime": "docker",
                "name": "db-scaled-rw",
                "namespace": "ring",
                "image": "couchdb:latest",
                "replicas": 2,
                "volumes": [
                    {
                        "type": "volume",
                        "source": "db-data",
                        "destination": "/opt/couchdb/data",
                        "driver": "local",
                        "permission": "rw"
                    }
                ]
            }))
            .await;

        assert_eq!(response.status_code(), StatusCode::UNPROCESSABLE_ENTITY);
        let body: serde_json::Value = response.json();
        assert!(
            body["detail"].as_str().unwrap().contains("corrupts data"),
            "unexpected error: {}",
            body["detail"]
        );
    }

    #[tokio::test]
    async fn create_accepts_shared_ro_volume_with_replicas() {
        let app = new_test_app().await;
        let token = login(app.clone(), "admin", "changeme").await;
        let server = TestServer::new(app);

        let response: TestResponse = server
            .post("/deployments")
            .add_header("Authorization", format!("Bearer {}", token))
            .json(&json!({
                "runtime": "docker",
                "name": "app-scaled-ro",
                "namespace": "ring",
                "image": "nginx:latest",
                "replicas": 2,
                "volumes": [
                    {
                        "type": "volume",
                        "source": "assets",
                        "destination": "/usr/share/nginx/html",
                        "driver": "local",
                        "permission": "ro"
                    }
                ]
            }))
            .await;

        assert_eq!(response.status_code(), StatusCode::CREATED);
    }

    #[tokio::test]
    async fn create_accepts_rw_volume_with_single_replica() {
        let app = new_test_app().await;
        let token = login(app.clone(), "admin", "changeme").await;
        let server = TestServer::new(app);

        let response: TestResponse = server
            .post("/deployments")
            .add_header("Authorization", format!("Bearer {}", token))
            .json(&json!({
                "runtime": "docker",
                "name": "db-single-rw",
                "namespace": "ring",
                "image": "couchdb:latest",
                "replicas": 1,
                "volumes": [
                    {
                        "type": "volume",
                        "source": "db-data",
                        "destination": "/opt/couchdb/data",
                        "driver": "local",
                        "permission": "rw"
                    }
                ]
            }))
            .await;

        assert_eq!(response.status_code(), StatusCode::CREATED);
    }

    #[tokio::test]
    async fn create_cloud_hypervisor_rejects_docker_image_reference() {
        let app = new_test_app().await;
        let token = login(app.clone(), "admin", "changeme").await;
        let server = TestServer::new(app);

        let response: TestResponse = server
            .post("/deployments")
            .add_header("Authorization", format!("Bearer {}", token))
            .json(&json!({
                "runtime": "cloud-hypervisor",
                "name": "vm-with-docker-image",
                "namespace": "ring",
                "image": "nginx:latest"
            }))
            .await;

        assert_eq!(response.status_code(), StatusCode::UNPROCESSABLE_ENTITY);
        let body: serde_json::Value = response.json();
        assert!(
            body["detail"]
                .as_str()
                .unwrap()
                .contains("absolute path to a raw disk image"),
            "unexpected error: {}",
            body["detail"]
        );
    }

    #[tokio::test]
    async fn create_cloud_hypervisor_accepts_tcp_health_check() {
        let app = app_privileged_in(&["ring"]).await;
        let token = login(app.clone(), "admin", "changeme").await;
        let server = TestServer::new(app);

        let response: TestResponse = server
            .post("/deployments")
            .add_header("Authorization", format!("Bearer {}", token))
            .json(&json!({
                "runtime": "cloud-hypervisor",
                "name": "vm-with-tcp-hc",
                "namespace": "ring",
                "image": "/tmp/fake.raw",
                "health_checks": [
                    {
                        "type": "tcp",
                        "port": 80,
                        "interval": "10s",
                        "timeout": "2s",
                        "on_failure": "restart"
                    }
                ]
            }))
            .await;

        // Accepted at validation. Runtime-level failures (missing image, etc.)
        // happen later in the scheduler, not in the API handler.
        assert_eq!(response.status_code(), StatusCode::CREATED);
    }

    #[tokio::test]
    async fn create_with_without_auth() {
        let app = new_test_app().await;
        let server = TestServer::new(app);

        let response: TestResponse = server
            .post("/deployments")
            .json(&json!({
                "runtime": "docker",
                "name": "coucou",
                "namespace": "ring",
                "image": "nginx:latest"
            }))
            .await;

        assert_eq!(response.status_code(), StatusCode::UNAUTHORIZED);
    }

    #[tokio::test]
    async fn create() {
        let app = new_test_app().await;
        let token = login(app.clone(), "admin", "changeme").await;
        let server = TestServer::new(app);

        let response: TestResponse = server
            .post("/deployments")
            .add_header("Authorization", format!("Bearer {}", token))
            .json(&json!({
                "runtime": "docker",
                "name": "nginx",
                "namespace": "ring",
                "image": "nginx:latest"
            }))
            .await;

        assert_eq!(response.status_code(), StatusCode::CREATED);
    }

    #[tokio::test]
    async fn create_with_volumes() {
        let app = app_privileged_in(&["ring"]).await;
        let token = login(app.clone(), "admin", "changeme").await;
        let server = TestServer::new(app);

        let response: TestResponse = server
            .post("/deployments")
            .add_header("Authorization", format!("Bearer {}", token))
            .json(&json!({
                "runtime": "docker",
                "name": "nginx",
                "namespace": "ring",
                "image": "nginx:latest",
                "volumes": [
                    {
                        "type": "bind",
                        "source": "/var/run/docker.sock",
                        "destination": "/var/run/docker.sock",
                        "driver": "local",
                        "permission": "ro"
                    },
                    {
                        "type": "bind",
                        "source": "toto",
                        "destination": "/opt/toto",
                        "driver": "local",
                        "permission": "ro"
                    }
                ]
            }))
            .await;

        assert_eq!(response.status_code(), StatusCode::CREATED);
    }

    #[tokio::test]
    async fn create_with_invalid_volume_permission() {
        let app = new_test_app().await;
        let token = login(app.clone(), "admin", "changeme").await;
        let server = TestServer::new(app);

        let response: TestResponse = server
            .post("/deployments")
            .add_header("Authorization", format!("Bearer {}", token))
            .json(&json!({
                "runtime": "docker",
                "name": "nginx",
                "namespace": "ring",
                "image": "nginx:latest",
                "volumes": [
                    {
                        "type": "bind",
                        "source": "/var/run/docker.sock",
                        "destination": "/var/run/docker.sock",
                        "driver": "local",
                        "permission": "invalid_permission"
                    }
                ]
            }))
            .await;

        assert_eq!(response.status_code(), StatusCode::UNPROCESSABLE_ENTITY);

        let error_text = response.text();
        assert!(
            error_text.contains("unknown variant") || error_text.contains("invalid_permission")
        );
    }

    #[tokio::test]
    async fn create_with_bind_volume_missing_source() {
        let app = new_test_app().await;
        let token = login(app.clone(), "admin", "changeme").await;
        let server = TestServer::new(app);

        let response: TestResponse = server
            .post("/deployments")
            .add_header("Authorization", format!("Bearer {}", token))
            .json(&json!({
                "runtime": "docker",
                "name": "nginx",
                "namespace": "ring",
                "image": "nginx:latest",
                "volumes": [
                    {
                        "type": "bind",
                        "destination": "/var/run/docker.sock",
                        "driver": "local",
                        "permission": "ro"
                    }
                ]
            }))
            .await;

        assert_eq!(response.status_code(), StatusCode::UNPROCESSABLE_ENTITY);
        let error_body: serde_json::Value = response.json();
        assert!(
            error_body["detail"]
                .as_str()
                .unwrap()
                .contains("source is required for bind volumes")
        );
    }

    #[tokio::test]
    async fn create_with_invalid_volume_driver() {
        let app = new_test_app().await;
        let token = login(app.clone(), "admin", "changeme").await;
        let server = TestServer::new(app);

        let response: TestResponse = server
            .post("/deployments")
            .add_header("Authorization", format!("Bearer {}", token))
            .json(&json!({
                "runtime": "docker",
                "name": "nginx",
                "namespace": "ring",
                "image": "nginx:latest",
                "volumes": [
                    {
                        "type": "bind",
                        "source": "/var/run/docker.sock",
                        "destination": "/var/run/docker.sock",
                        "driver": "invalid_driver",
                        "permission": "ro"
                    }
                ]
            }))
            .await;

        assert_eq!(response.status_code(), StatusCode::UNPROCESSABLE_ENTITY);

        let error_text = response.text();
        assert!(error_text.contains("unknown variant") || error_text.contains("invalid_driver"));
    }

    #[tokio::test]
    async fn create_with_bind_volume_empty_source() {
        let app = new_test_app().await;
        let token = login(app.clone(), "admin", "changeme").await;
        let server = TestServer::new(app);

        let response: TestResponse = server
            .post("/deployments")
            .add_header("Authorization", format!("Bearer {}", token))
            .json(&json!({
                "runtime": "docker",
                "name": "nginx",
                "namespace": "ring",
                "image": "nginx:latest",
                "volumes": [
                    {
                        "type": "bind",
                        "source": "",
                        "destination": "/var/run/docker.sock",
                        "driver": "local",
                        "permission": "ro"
                    }
                ]
            }))
            .await;

        assert_eq!(response.status_code(), StatusCode::UNPROCESSABLE_ENTITY);
        let error_body: serde_json::Value = response.json();
        assert!(
            error_body["detail"]
                .as_str()
                .unwrap()
                .contains("source cannot be empty")
        );
    }

    #[tokio::test]
    async fn create_with_config_volume_missing_config_reference() {
        let app = new_test_app().await;
        let token = login(app.clone(), "admin", "changeme").await;
        let server = TestServer::new(app);

        let response: TestResponse = server
            .post("/deployments")
            .add_header("Authorization", format!("Bearer {}", token))
            .json(&json!({
                "runtime": "docker",
                "name": "nginx",
                "namespace": "ring",
                "image": "nginx:latest",
                "volumes": [
                    {
                        "type": "config",
                        "destination": "/etc/nginx/nginx.conf",
                        "driver": "local",
                        "permission": "ro"
                    }
                ]
            }))
            .await;

        assert_eq!(response.status_code(), StatusCode::UNPROCESSABLE_ENTITY);
        let error_body: serde_json::Value = response.json();
        assert!(
            error_body["detail"]
                .as_str()
                .unwrap()
                .contains("source is required for config volumes")
                || error_body["detail"]
                    .as_str()
                    .unwrap()
                    .contains("key is required for config volumes")
        );
    }

    #[tokio::test]
    async fn create_with_config_volume_empty_config_reference() {
        let app = new_test_app().await;
        let token = login(app.clone(), "admin", "changeme").await;
        let server = TestServer::new(app);

        let response: TestResponse = server
            .post("/deployments")
            .add_header("Authorization", format!("Bearer {}", token))
            .json(&json!({
                "runtime": "docker",
                "name": "nginx",
                "namespace": "ring",
                "image": "nginx:latest",
                "volumes": [
                    {
                        "type": "config",
                        "source": "",
                        "key": "",
                        "destination": "/etc/nginx/nginx.conf",
                        "driver": "local",
                        "permission": "ro"
                    }
                ]
            }))
            .await;

        assert_eq!(response.status_code(), StatusCode::UNPROCESSABLE_ENTITY);
        let error_body: serde_json::Value = response.json();
        assert!(
            error_body["detail"]
                .as_str()
                .unwrap()
                .contains("source cannot be empty")
                || error_body["detail"]
                    .as_str()
                    .unwrap()
                    .contains("key cannot be empty")
        );
    }

    #[tokio::test]
    async fn create_with_volume_empty_destination() {
        let app = new_test_app().await;
        let token = login(app.clone(), "admin", "changeme").await;
        let server = TestServer::new(app);

        let response: TestResponse = server
            .post("/deployments")
            .add_header("Authorization", format!("Bearer {}", token))
            .json(&json!({
                "runtime": "docker",
                "name": "nginx",
                "namespace": "ring",
                "image": "nginx:latest",
                "volumes": [
                    {
                        "type": "bind",
                        "source": "/var/run/docker.sock",
                        "destination": "",
                        "driver": "local",
                        "permission": "ro"
                    }
                ]
            }))
            .await;

        assert_eq!(response.status_code(), StatusCode::UNPROCESSABLE_ENTITY);
        let error_body: serde_json::Value = response.json();
        assert!(
            error_body["detail"]
                .as_str()
                .unwrap()
                .contains("destination cannot be empty")
        );
    }

    #[tokio::test]
    async fn create_with_invalid_volume_type() {
        let app = new_test_app().await;
        let token = login(app.clone(), "admin", "changeme").await;
        let server = TestServer::new(app);

        let response: TestResponse = server
            .post("/deployments")
            .add_header("Authorization", format!("Bearer {}", token))
            .json(&json!({
                "runtime": "docker",
                "name": "nginx",
                "namespace": "ring",
                "image": "nginx:latest",
                "volumes": [
                    {
                        "type": "invalid_type",
                        "source": "/var/run/docker.sock",
                        "destination": "/var/run/docker.sock",
                        "driver": "local",
                        "permission": "ro"
                    }
                ]
            }))
            .await;

        assert_eq!(response.status_code(), StatusCode::UNPROCESSABLE_ENTITY);

        let error_text = response.text();
        assert!(error_text.contains("unknown variant") || error_text.contains("invalid_type"));
    }

    #[tokio::test]
    async fn create_with_valid_bind_volume() {
        let app = app_privileged_in(&["ring"]).await;
        let token = login(app.clone(), "admin", "changeme").await;
        let server = TestServer::new(app);

        let response: TestResponse = server
            .post("/deployments")
            .add_header("Authorization", format!("Bearer {}", token))
            .json(&json!({
                "runtime": "docker",
                "name": "nginx",
                "namespace": "ring",
                "image": "nginx:latest",
                "volumes": [
                    {
                        "type": "bind",
                        "source": "/var/run/docker.sock",
                        "destination": "/var/run/docker.sock",
                        "driver": "local",
                        "permission": "ro"
                    }
                ]
            }))
            .await;

        assert_eq!(response.status_code(), StatusCode::CREATED);
    }

    #[tokio::test]
    async fn create_with_valid_config_volume() {
        let app = new_test_app().await;
        let token = login(app.clone(), "admin", "changeme").await;
        let server = TestServer::new(app);

        let response: TestResponse = server
            .post("/deployments")
            .add_header("Authorization", format!("Bearer {}", token))
            .json(&json!({
                "runtime": "docker",
                "name": "nginx",
                "namespace": "ring",
                "image": "nginx:latest",
                "volumes": [
                    {
                        "type": "config",
                        "source": "nginx-config",
                        "key": "nginx.conf",
                        "destination": "/etc/nginx/nginx.conf",
                        "driver": "local",
                        "permission": "ro"
                    }
                ]
            }))
            .await;

        assert_eq!(response.status_code(), StatusCode::CREATED);
    }

    #[tokio::test]
    async fn create_with_valid_named_volume() {
        let app = new_test_app().await;
        let token = login(app.clone(), "admin", "changeme").await;
        let server = TestServer::new(app);

        let response: TestResponse = server
            .post("/deployments")
            .add_header("Authorization", format!("Bearer {}", token))
            .json(&json!({
                "runtime": "docker",
                "name": "nginx",
                "namespace": "ring",
                "image": "nginx:latest",
                "volumes": [
                    {
                        "type": "volume",
                        "source": "my-volume",
                        "destination": "/data",
                        "driver": "local",
                        "permission": "rw"
                    }
                ]
            }))
            .await;

        assert_eq!(response.status_code(), StatusCode::CREATED);
    }

    #[tokio::test]
    async fn create_with_multiple_volumes_mixed_types() {
        let app = app_privileged_in(&["ring"]).await;
        let token = login(app.clone(), "admin", "changeme").await;
        let server = TestServer::new(app);

        let response: TestResponse = server
            .post("/deployments")
            .add_header("Authorization", format!("Bearer {}", token))
            .json(&json!({
                "runtime": "docker",
                "name": "nginx",
                "namespace": "ring",
                "image": "nginx:latest",
                "volumes": [
                    {
                        "type": "bind",
                        "source": "/var/run/docker.sock",
                        "destination": "/var/run/docker.sock",
                        "driver": "local",
                        "permission": "ro"
                    },
                    {
                        "type": "config",
                        "source": "nginx-config",
                        "key": "nginx.conf",
                        "destination": "/etc/nginx/nginx.conf",
                        "driver": "nfs",
                        "permission": "ro"
                    },
                    {
                        "type": "volume",
                        "source": "data-volume",
                        "destination": "/data",
                        "driver": "local",
                        "permission": "rw"
                    }
                ]
            }))
            .await;

        assert_eq!(response.status_code(), StatusCode::CREATED);
    }

    #[tokio::test]
    async fn create_with_multiple_validation_errors() {
        let app = new_test_app().await;
        let token = login(app.clone(), "admin", "changeme").await;
        let server = TestServer::new(app);

        let response: TestResponse = server
            .post("/deployments")
            .add_header("Authorization", format!("Bearer {}", token))
            .json(&json!({
                "runtime": "docker",
                "name": "nginx",
                "namespace": "ring",
                "image": "nginx:latest",
                "volumes": [
                    {
                        "type": "bind",
                        "destination": "",
                        "driver": "local",
                        "permission": "ro"
                    }
                ]
            }))
            .await;

        assert_eq!(response.status_code(), StatusCode::UNPROCESSABLE_ENTITY);
        let error_body: serde_json::Value = response.json();
        let detail = error_body["detail"].as_str().unwrap_or("");
        assert!(detail.contains("source") || detail.contains("destination"));
    }

    #[tokio::test]
    async fn create_with_config_volume_missing_source_only() {
        let app = new_test_app().await;
        let token = login(app.clone(), "admin", "changeme").await;
        let server = TestServer::new(app);

        let response: TestResponse = server
            .post("/deployments")
            .add_header("Authorization", format!("Bearer {}", token))
            .json(&json!({
                "runtime": "docker",
                "name": "nginx",
                "namespace": "ring",
                "image": "nginx:latest",
                "volumes": [
                    {
                        "type": "config",
                        "key": "nginx.conf",
                        "destination": "/etc/nginx/nginx.conf",
                        "driver": "local",
                        "permission": "ro"
                    }
                ]
            }))
            .await;

        assert_eq!(response.status_code(), StatusCode::UNPROCESSABLE_ENTITY);
        let error_body: serde_json::Value = response.json();
        assert!(
            error_body["detail"]
                .as_str()
                .unwrap()
                .contains("source is required for config volumes")
        );
    }

    #[tokio::test]
    async fn create_with_config_volume_missing_key_only() {
        let app = new_test_app().await;
        let token = login(app.clone(), "admin", "changeme").await;
        let server = TestServer::new(app);

        let response: TestResponse = server
            .post("/deployments")
            .add_header("Authorization", format!("Bearer {}", token))
            .json(&json!({
                "runtime": "docker",
                "name": "nginx",
                "namespace": "ring",
                "image": "nginx:latest",
                "volumes": [
                    {
                        "type": "config",
                        "source": "nginx-config",
                        "destination": "/etc/nginx/nginx.conf",
                        "driver": "local",
                        "permission": "ro"
                    }
                ]
            }))
            .await;

        assert_eq!(response.status_code(), StatusCode::UNPROCESSABLE_ENTITY);
        let error_body: serde_json::Value = response.json();
        assert!(
            error_body["detail"]
                .as_str()
                .unwrap()
                .contains("key is required for config volumes")
        );
    }

    #[tokio::test]
    async fn create_with_config_volume_empty_source_only() {
        let app = new_test_app().await;
        let token = login(app.clone(), "admin", "changeme").await;
        let server = TestServer::new(app);

        let response: TestResponse = server
            .post("/deployments")
            .add_header("Authorization", format!("Bearer {}", token))
            .json(&json!({
                "runtime": "docker",
                "name": "nginx",
                "namespace": "ring",
                "image": "nginx:latest",
                "volumes": [
                    {
                        "type": "config",
                        "source": "",
                        "key": "nginx.conf",
                        "destination": "/etc/nginx/nginx.conf",
                        "driver": "local",
                        "permission": "ro"
                    }
                ]
            }))
            .await;

        assert_eq!(response.status_code(), StatusCode::UNPROCESSABLE_ENTITY);
        let error_body: serde_json::Value = response.json();
        assert!(
            error_body["detail"]
                .as_str()
                .unwrap()
                .contains("source cannot be empty")
        );
    }

    #[tokio::test]
    async fn create_with_config_volume_empty_key_only() {
        let app = new_test_app().await;
        let token = login(app.clone(), "admin", "changeme").await;
        let server = TestServer::new(app);

        let response: TestResponse = server
            .post("/deployments")
            .add_header("Authorization", format!("Bearer {}", token))
            .json(&json!({
                "runtime": "docker",
                "name": "nginx",
                "namespace": "ring",
                "image": "nginx:latest",
                "volumes": [
                    {
                        "type": "config",
                        "source": "nginx-config",
                        "key": "",
                        "destination": "/etc/nginx/nginx.conf",
                        "driver": "local",
                        "permission": "ro"
                    }
                ]
            }))
            .await;

        assert_eq!(response.status_code(), StatusCode::UNPROCESSABLE_ENTITY);
        let error_body: serde_json::Value = response.json();
        assert!(
            error_body["detail"]
                .as_str()
                .unwrap()
                .contains("key cannot be empty")
        );
    }

    #[tokio::test]
    async fn create_with_named_volume_missing_source() {
        let app = new_test_app().await;
        let token = login(app.clone(), "admin", "changeme").await;
        let server = TestServer::new(app);

        let response: TestResponse = server
            .post("/deployments")
            .add_header("Authorization", format!("Bearer {}", token))
            .json(&json!({
                "runtime": "docker",
                "name": "nginx",
                "namespace": "ring",
                "image": "nginx:latest",
                "volumes": [
                    {
                        "type": "volume",
                        "destination": "/data",
                        "driver": "local",
                        "permission": "rw"
                    }
                ]
            }))
            .await;

        assert_eq!(response.status_code(), StatusCode::UNPROCESSABLE_ENTITY);
        let error_body: serde_json::Value = response.json();
        assert!(
            error_body["detail"]
                .as_str()
                .unwrap()
                .contains("source is required for named volumes")
        );
    }

    #[tokio::test]
    async fn create_with_named_volume_empty_source() {
        let app = new_test_app().await;
        let token = login(app.clone(), "admin", "changeme").await;
        let server = TestServer::new(app);

        let response: TestResponse = server
            .post("/deployments")
            .add_header("Authorization", format!("Bearer {}", token))
            .json(&json!({
                "runtime": "docker",
                "name": "nginx",
                "namespace": "ring",
                "image": "nginx:latest",
                "volumes": [
                    {
                        "type": "volume",
                        "source": "",
                        "destination": "/data",
                        "driver": "local",
                        "permission": "rw"
                    }
                ]
            }))
            .await;

        assert_eq!(response.status_code(), StatusCode::UNPROCESSABLE_ENTITY);
        let error_body: serde_json::Value = response.json();
        assert!(
            error_body["detail"]
                .as_str()
                .unwrap()
                .contains("source cannot be empty")
        );
    }

    #[tokio::test]
    async fn create_with_config_volume_invalid_permission() {
        let app = new_test_app().await;
        let token = login(app.clone(), "admin", "changeme").await;
        let server = TestServer::new(app);

        let response: TestResponse = server
            .post("/deployments")
            .add_header("Authorization", format!("Bearer {}", token))
            .json(&json!({
                "runtime": "docker",
                "name": "nginx",
                "namespace": "ring",
                "image": "nginx:latest",
                "volumes": [
                    {
                        "type": "config",
                        "source": "nginx-config",
                        "key": "nginx.conf",
                        "destination": "/etc/nginx/nginx.conf",
                        "driver": "local",
                        "permission": "rw"
                    }
                ]
            }))
            .await;

        assert_eq!(response.status_code(), StatusCode::UNPROCESSABLE_ENTITY);
        let error_body: serde_json::Value = response.json();
        assert!(
            error_body["detail"]
                .as_str()
                .unwrap()
                .contains("config volumes must be read-only")
        );
    }

    #[tokio::test]
    async fn create_worker_with_json_array_command() {
        let app = new_test_app().await;
        let token = login(app.clone(), "admin", "changeme").await;
        let server = TestServer::new(app);

        let response: TestResponse = server
            .post("/deployments")
            .add_header("Authorization", format!("Bearer {}", token))
            .json(&json!({
                "kind": "worker",
                "runtime": "docker",
                "name": "echo-worker",
                "namespace": "test",
                "image": "alpine:latest",
                "command": ["sh", "-c", "while true; do echo 'Worker running'; sleep 30; done"],
                "replicas": 2
            }))
            .await;

        assert_eq!(response.status_code(), StatusCode::CREATED);

        let deployment: DeploymentOutput = response.json();
        assert_eq!(deployment.kind, "worker");
        assert_eq!(deployment.replicas, 2);
    }

    #[tokio::test]
    async fn create_with_health_checks() {
        let app = new_test_app().await;
        let token = login(app.clone(), "admin", "changeme").await;
        let server = TestServer::new(app);

        let response: TestResponse = server
            .post("/deployments")
            .add_header("Authorization", format!("Bearer {}", token))
            .json(&json!({
                "runtime": "docker",
                "name": "web-service",
                "namespace": "production",
                "image": "nginx:latest",
                "health_checks": [
                    {
                        "type": "tcp",
                        "port": 8080,
                        "interval": "10s",
                        "timeout": "5s",
                        "threshold": 3,
                        "on_failure": "restart"
                    },
                    {
                        "type": "http",
                        "url": "http://localhost:8080/health",
                        "interval": "30s",
                        "timeout": "10s",
                        "threshold": 2,
                        "on_failure": "alert"
                    },
                    {
                        "type": "command",
                        "command": "curl -f http://localhost:8080/ping",
                        "interval": "20s",
                        "timeout": "5s",
                        "threshold": 1,
                        "on_failure": "stop"
                    }
                ]
            }))
            .await;

        assert_eq!(response.status_code(), StatusCode::CREATED);

        let deployment: DeploymentOutput = response.json();
        assert_eq!(deployment.name, "web-service");
        assert_eq!(deployment.namespace, "production");
        assert_eq!(deployment.health_checks.len(), 3);

        let check_types: Vec<String> = deployment
            .health_checks
            .iter()
            .map(|check| check.check_type().to_string())
            .collect();
        assert!(check_types.contains(&"tcp".to_string()));
        assert!(check_types.contains(&"http".to_string()));
        assert!(check_types.contains(&"command".to_string()));
    }

    #[tokio::test]
    async fn create_with_resources() {
        let app = new_test_app().await;
        let token = login(app.clone(), "admin", "changeme").await;
        let server = TestServer::new(app);

        let response: TestResponse = server
            .post("/deployments")
            .add_header("Authorization", format!("Bearer {}", token))
            .json(&json!({
                "runtime": "docker",
                "name": "limited-nginx",
                "namespace": "ring",
                "image": "nginx:latest",
                "resources": {
                    "limits": {
                        "cpu": "0.5",
                        "memory": "512Mi"
                    },
                    "requests": {
                        "cpu": "0.25",
                        "memory": "256Mi"
                    }
                }
            }))
            .await;

        assert_eq!(response.status_code(), StatusCode::CREATED);

        let deployment: DeploymentOutput = response.json();
        assert_eq!(deployment.name, "limited-nginx");
        let resources = deployment.resources.expect("resources should be present");
        let limits = resources.limits.expect("limits should be present");
        assert_eq!(limits.cpu, Some("0.5".to_string()));
        assert_eq!(limits.memory, Some("512Mi".to_string()));
        let requests = resources.requests.expect("requests should be present");
        assert_eq!(requests.cpu, Some("0.25".to_string()));
        assert_eq!(requests.memory, Some("256Mi".to_string()));
    }

    #[tokio::test]
    async fn create_without_resources() {
        let app = new_test_app().await;
        let token = login(app.clone(), "admin", "changeme").await;
        let server = TestServer::new(app);

        let response: TestResponse = server
            .post("/deployments")
            .add_header("Authorization", format!("Bearer {}", token))
            .json(&json!({
                "runtime": "docker",
                "name": "no-limits-nginx",
                "namespace": "ring",
                "image": "nginx:latest"
            }))
            .await;

        assert_eq!(response.status_code(), StatusCode::CREATED);

        let deployment: DeploymentOutput = response.json();
        assert!(deployment.resources.is_none());
    }

    #[tokio::test]
    async fn create_with_partial_resources() {
        let app = new_test_app().await;
        let token = login(app.clone(), "admin", "changeme").await;
        let server = TestServer::new(app);

        let response: TestResponse = server
            .post("/deployments")
            .add_header("Authorization", format!("Bearer {}", token))
            .json(&json!({
                "runtime": "docker",
                "name": "partial-nginx",
                "namespace": "ring",
                "image": "nginx:latest",
                "resources": {
                    "limits": {
                        "memory": "1Gi"
                    }
                }
            }))
            .await;

        assert_eq!(response.status_code(), StatusCode::CREATED);

        let deployment: DeploymentOutput = response.json();
        let resources = deployment.resources.expect("resources should be present");
        let limits = resources.limits.expect("limits should be present");
        assert_eq!(limits.memory, Some("1Gi".to_string()));
        assert!(limits.cpu.is_none());
        assert!(resources.requests.is_none());
    }

    #[tokio::test]
    async fn create_returns_null_image_digest() {
        let app = new_test_app().await;
        let token = login(app.clone(), "admin", "changeme").await;
        let server = TestServer::new(app);

        let response: TestResponse = server
            .post("/deployments")
            .add_header("Authorization", format!("Bearer {}", token))
            .json(&json!({
                "runtime": "docker",
                "name": "digest-test",
                "namespace": "ring",
                "image": "nginx:latest"
            }))
            .await;

        assert_eq!(response.status_code(), StatusCode::CREATED);
        let body: serde_json::Value = response.json();
        assert!(body.get("image_digest").is_none() || body["image_digest"].is_null());
    }

    #[tokio::test]
    async fn create_with_invalid_health_check_threshold() {
        let app = new_test_app().await;
        let token = login(app.clone(), "admin", "changeme").await;
        let server = TestServer::new(app);

        let response: TestResponse = server
            .post("/deployments")
            .add_header("Authorization", format!("Bearer {}", token))
            .json(&json!({
                "runtime": "docker",
                "name": "test-service",
                "namespace": "test",
                "image": "nginx:latest",
                "health_checks": [
                    {
                        "type": "tcp",
                        "port": 8080,
                        "interval": "10s",
                        "timeout": "5s",
                        "threshold": -1,  // Invalid negative threshold
                        "on_failure": "restart"
                    }
                ]
            }))
            .await;

        assert!(
            response.status_code() == StatusCode::CREATED
                || response.status_code() == StatusCode::UNPROCESSABLE_ENTITY
                || response.status_code() == StatusCode::UNPROCESSABLE_ENTITY
        );
    }

    #[tokio::test]
    async fn auto_creating_a_namespace_requires_the_namespace_write_scope() {
        // `namespaces:write` is the scope that governs creating a namespace.
        // Deploying into one that does not exist must not be a way around it:
        // a token holding only `deployments:write` names a new namespace and
        // must be refused rather than silently provisioning it.
        let app = new_test_app().await;
        let session = login(app.clone(), "admin", "changeme").await;
        let server = TestServer::new(app);

        let mint = server
            .post("/tokens")
            .add_header("Authorization", format!("Bearer {}", session))
            .json(&json!({
                "name": "deployer",
                "scopes": ["deployments:write", "deployments:read"],
                "namespaces": []
            }))
            .await;
        assert_eq!(mint.status_code(), StatusCode::CREATED);
        let pat = mint.json::<serde_json::Value>()["token"]
            .as_str()
            .expect("minted token")
            .to_string();

        let response = server
            .post("/deployments")
            .add_header("Authorization", format!("Bearer {}", pat))
            .json(&json!({
                "runtime": "docker",
                "name": "nginx",
                "namespace": "smuggled-ns",
                "image": "nginx:latest"
            }))
            .await;
        assert_eq!(
            response.status_code(),
            StatusCode::FORBIDDEN,
            "deployments:write alone must not create a namespace"
        );

        // And nothing was provisioned on the way out.
        let namespaces = server
            .get("/namespaces")
            .add_header("Authorization", format!("Bearer {}", session))
            .await
            .json::<Vec<NamespaceOutput>>();
        assert!(
            namespaces.iter().all(|n| n.name != "smuggled-ns"),
            "the namespace must not exist after a refused deployment"
        );
    }

    #[tokio::test]
    async fn create_auto_creates_namespace() {
        let app = new_test_app().await;
        let token = login(app.clone(), "admin", "changeme").await;
        let server = TestServer::new(app);

        // Verify namespace doesn't exist yet
        let response = server
            .get("/namespaces")
            .add_header("Authorization", format!("Bearer {}", token))
            .await;
        let namespaces: Vec<NamespaceOutput> = response.json();
        assert!(namespaces.is_empty());

        // Create a deployment in a new namespace
        let response = server
            .post("/deployments")
            .add_header("Authorization", format!("Bearer {}", token))
            .json(&json!({
                "runtime": "docker",
                "name": "nginx",
                "namespace": "auto-created-ns",
                "image": "nginx:latest"
            }))
            .await;
        assert_eq!(response.status_code(), StatusCode::CREATED);

        // Verify namespace was auto-created
        let response = server
            .get("/namespaces")
            .add_header("Authorization", format!("Bearer {}", token))
            .await;
        let namespaces: Vec<NamespaceOutput> = response.json();
        assert_eq!(namespaces.len(), 1);
        assert_eq!(namespaces[0].name, "auto-created-ns");
    }

    #[tokio::test]
    async fn rolling_update_sets_parent_id_with_health_checks() {
        let (pool, app) = new_test_app_with_pool().await;
        let token = login(app.clone(), "admin", "changeme").await;
        let server = TestServer::new(app);

        // Create initial deployment with health checks
        let response = server
            .post("/deployments")
            .add_header("Authorization", format!("Bearer {}", token))
            .json(&json!({
                "runtime": "docker",
                "name": "rolling-app",
                "namespace": "rolling-ns",
                "image": "nginx:1.0",
                "health_checks": [{"type": "tcp", "port": 80, "interval": "10s", "timeout": "5s", "on_failure": "restart"}]
            }))
            .await;
        assert_eq!(response.status_code(), StatusCode::CREATED);
        let first: serde_json::Value = response.json();
        let first_id = first["id"].as_str().unwrap().to_string();

        // Manually set status to running so it qualifies as active
        sqlx::query("UPDATE deployment SET status = 'running' WHERE id = ?")
            .bind(&first_id)
            .execute(&pool)
            .await
            .unwrap();

        // Re-apply with new image and health checks → should trigger rolling update
        let response = server
            .post("/deployments")
            .add_header("Authorization", format!("Bearer {}", token))
            .json(&json!({
                "runtime": "docker",
                "name": "rolling-app",
                "namespace": "rolling-ns",
                "image": "nginx:2.0",
                "health_checks": [{"type": "tcp", "port": 80, "interval": "10s", "timeout": "5s", "on_failure": "restart"}]
            }))
            .await;
        assert_eq!(response.status_code(), StatusCode::CREATED);

        // Check parent deployment is still running (not deleted)
        let response = server
            .get(&format!("/deployments/{}", first_id))
            .add_header("Authorization", format!("Bearer {}", token))
            .await;
        assert_eq!(response.status_code(), StatusCode::OK);
        let parent: serde_json::Value = response.json();
        assert_eq!(parent["status"], "running");
    }

    #[tokio::test]
    async fn force_flag_bypasses_rolling_update() {
        let (pool, app) = new_test_app_with_pool().await;
        let token = login(app.clone(), "admin", "changeme").await;
        let server = TestServer::new(app);

        // Create initial deployment with health checks
        let response = server
            .post("/deployments")
            .add_header("Authorization", format!("Bearer {}", token))
            .json(&json!({
                "runtime": "docker",
                "name": "force-app",
                "namespace": "force-ns",
                "image": "nginx:1.0",
                "health_checks": [{"type": "tcp", "port": 80, "interval": "10s", "timeout": "5s", "on_failure": "restart"}]
            }))
            .await;
        assert_eq!(response.status_code(), StatusCode::CREATED);
        let first: serde_json::Value = response.json();
        let first_id = first["id"].as_str().unwrap().to_string();

        // Set status to running
        sqlx::query("UPDATE deployment SET status = 'running' WHERE id = ?")
            .bind(&first_id)
            .execute(&pool)
            .await
            .unwrap();

        // Re-apply with --force → should NOT do rolling update
        let response = server
            .post("/deployments?force=true")
            .add_header("Authorization", format!("Bearer {}", token))
            .json(&json!({
                "runtime": "docker",
                "name": "force-app",
                "namespace": "force-ns",
                "image": "nginx:2.0",
                "health_checks": [{"type": "tcp", "port": 80, "interval": "10s", "timeout": "5s", "on_failure": "restart"}]
            }))
            .await;
        assert_eq!(response.status_code(), StatusCode::CREATED);

        // Check parent deployment was marked as deleted
        let response = server
            .get(&format!("/deployments/{}", first_id))
            .add_header("Authorization", format!("Bearer {}", token))
            .await;
        assert_eq!(response.status_code(), StatusCode::OK);
        let parent: serde_json::Value = response.json();
        assert_eq!(parent["status"], "deleted");

        // The new deployment must carry a ForceReplace event explaining why
        // the parent was wiped instead of kept as a rolling parent.
        let list_response = server
            .get("/deployments")
            .add_header("Authorization", format!("Bearer {}", token))
            .await;
        let deployments: Vec<serde_json::Value> = list_response.json();
        let new_deployment = deployments
            .iter()
            .find(|d| d["name"] == "force-app" && d["id"].as_str() != Some(&first_id))
            .expect("new deployment must exist");
        let new_id = new_deployment["id"].as_str().unwrap();
        let event: (String, String) = sqlx::query_as(
            "SELECT level, message FROM deployment_event WHERE deployment_id = ? AND reason = 'force_replace'",
        )
        .bind(new_id)
        .fetch_one(&pool)
        .await
        .expect("ForceReplace event must be logged");
        assert_eq!(event.0, "warning");
        assert!(event.1.contains("force=true"), "got message: {}", event.1);
    }

    #[tokio::test]
    async fn a_worker_at_zero_replicas_gets_a_warning_event() {
        let (pool, app) = new_test_app_with_pool().await;
        let token = login(app.clone(), "admin", "changeme").await;
        let server = TestServer::new(app);

        let mut ids = Vec::new();
        for (name, replicas) in [("paused", 0), ("running", 1)] {
            let response = server
                .post("/deployments")
                .add_header("Authorization", format!("Bearer {}", token))
                .json(&json!({
                    "runtime": "docker",
                    "name": name,
                    "namespace": "zero-ns",
                    "image": "nginx:alpine",
                    "replicas": replicas,
                }))
                .await;
            assert_eq!(response.status_code(), StatusCode::CREATED);
            ids.push(
                response.json::<serde_json::Value>()["id"]
                    .as_str()
                    .unwrap()
                    .to_string(),
            );
        }

        let count = |id: String| {
            let pool = pool.clone();
            async move {
                sqlx::query_scalar::<_, i64>(
                    "SELECT COUNT(*) FROM deployment_event WHERE deployment_id = ? AND reason = 'zero_replicas' AND level = 'warning'",
                )
                .bind(id)
                .fetch_one(&pool)
                .await
                .unwrap()
            }
        };
        assert_eq!(count(ids[0].clone()).await, 1);
        assert_eq!(count(ids[1].clone()).await, 0);
    }

    #[tokio::test]
    async fn host_port_forces_recreate_instead_of_rolling() {
        let (pool, app) = new_test_app_with_pool().await;
        let token = login(app.clone(), "admin", "changeme").await;
        let server = TestServer::new(app);

        // Initial deployment: health checks AND a published host port. Rolling
        // would normally apply (HC present, single active), but the host port
        // makes it rolling-incompatible.
        let response = server
            .post("/deployments")
            .add_header("Authorization", format!("Bearer {}", token))
            .json(&json!({
                "runtime": "docker",
                "name": "edge-app",
                "namespace": "edge-ns",
                "image": "nginx:1.0",
                "ports": [{"published": 18080, "target": 80}],
                "health_checks": [{"type": "tcp", "port": 80, "interval": "10s", "timeout": "5s", "on_failure": "restart"}]
            }))
            .await;
        assert_eq!(response.status_code(), StatusCode::CREATED);
        let first: serde_json::Value = response.json();
        let first_id = first["id"].as_str().unwrap().to_string();

        sqlx::query("UPDATE deployment SET status = 'running' WHERE id = ?")
            .bind(&first_id)
            .execute(&pool)
            .await
            .unwrap();

        // Re-apply (same name, new image, same host port). Must recreate, not roll.
        let response = server
            .post("/deployments")
            .add_header("Authorization", format!("Bearer {}", token))
            .json(&json!({
                "runtime": "docker",
                "name": "edge-app",
                "namespace": "edge-ns",
                "image": "nginx:2.0",
                "ports": [{"published": 18080, "target": 80}],
                "health_checks": [{"type": "tcp", "port": 80, "interval": "10s", "timeout": "5s", "on_failure": "restart"}]
            }))
            .await;
        assert_eq!(response.status_code(), StatusCode::CREATED);

        // Parent must be wiped (recreate), not kept running as a rolling parent.
        let parent: serde_json::Value = server
            .get(&format!("/deployments/{}", first_id))
            .add_header("Authorization", format!("Bearer {}", token))
            .await
            .json();
        assert_eq!(
            parent["status"], "deleted",
            "host-port deployment must recreate, not roll"
        );

        // The new deployment carries the host_port_published reason.
        let deployments: Vec<serde_json::Value> = server
            .get("/deployments")
            .add_header("Authorization", format!("Bearer {}", token))
            .await
            .json();
        let new_id = deployments
            .iter()
            .find(|d| d["name"] == "edge-app" && d["id"].as_str() != Some(&first_id))
            .expect("new deployment must exist")["id"]
            .as_str()
            .unwrap()
            .to_string();
        let event: (String, String) = sqlx::query_as(
            "SELECT level, message FROM deployment_event WHERE deployment_id = ? AND reason = 'force_replace'",
        )
        .bind(&new_id)
        .fetch_one(&pool)
        .await
        .expect("recreate event must be logged");
        assert_eq!(event.0, "warning");
        assert!(event.1.contains("host port"), "got message: {}", event.1);
    }

    #[tokio::test]
    async fn host_network_forces_recreate_instead_of_rolling() {
        let test_app = TestApp::anonymous().await;
        test_app
            .namespace_at("host-ns", SecurityLevel::Privileged)
            .await;
        let (pool, app) = (test_app.pool.clone(), test_app.router());
        let token = login(app.clone(), "admin", "changeme").await;
        let server = TestServer::new(app);

        // Health checks and a single active parent would allow rolling, but on
        // the host's network the new container cannot bind while the old does.
        let manifest = |image: &str| {
            json!({
                "runtime": "docker",
                "name": "host-app",
                "namespace": "host-ns",
                "image": image,
                "network": { "mode": "host" },
                "health_checks": [{"type": "command", "command": "true", "interval": "10s", "timeout": "5s", "on_failure": "restart"}]
            })
        };
        let response = server
            .post("/deployments")
            .add_header("Authorization", format!("Bearer {}", token))
            .json(&manifest("nginx:1.0"))
            .await;
        assert_eq!(response.status_code(), StatusCode::CREATED);
        let first_id = response.json::<serde_json::Value>()["id"]
            .as_str()
            .unwrap()
            .to_string();

        sqlx::query("UPDATE deployment SET status = 'running' WHERE id = ?")
            .bind(&first_id)
            .execute(&pool)
            .await
            .unwrap();

        let response = server
            .post("/deployments")
            .add_header("Authorization", format!("Bearer {}", token))
            .json(&manifest("nginx:2.0"))
            .await;
        assert_eq!(response.status_code(), StatusCode::CREATED);
        let new_id = response.json::<serde_json::Value>()["id"]
            .as_str()
            .unwrap()
            .to_string();

        let parent: serde_json::Value = server
            .get(&format!("/deployments/{}", first_id))
            .add_header("Authorization", format!("Bearer {}", token))
            .await
            .json();
        assert_eq!(
            parent["status"], "deleted",
            "host-network deployment must recreate, not roll"
        );

        let event: (String, String) = sqlx::query_as(
            "SELECT level, message FROM deployment_event WHERE deployment_id = ? AND reason = 'force_replace'",
        )
        .bind(&new_id)
        .fetch_one(&pool)
        .await
        .expect("recreate event must be logged");
        assert_eq!(event.0, "warning");
        assert!(
            event.1.contains("host's network"),
            "got message: {}",
            event.1
        );
    }

    #[tokio::test]
    async fn rolling_update_without_host_port_still_rolls() {
        let (pool, app) = new_test_app_with_pool().await;
        let token = login(app.clone(), "admin", "changeme").await;
        let server = TestServer::new(app);

        // Non-regression: HC present, single active, NO host port → still rolling.
        let response = server
            .post("/deployments")
            .add_header("Authorization", format!("Bearer {}", token))
            .json(&json!({
                "runtime": "docker",
                "name": "noport-app",
                "namespace": "noport-ns",
                "image": "nginx:1.0",
                "health_checks": [{"type": "tcp", "port": 80, "interval": "10s", "timeout": "5s", "on_failure": "restart"}]
            }))
            .await;
        assert_eq!(response.status_code(), StatusCode::CREATED);
        let first_id = response.json::<serde_json::Value>()["id"]
            .as_str()
            .unwrap()
            .to_string();

        sqlx::query("UPDATE deployment SET status = 'running' WHERE id = ?")
            .bind(&first_id)
            .execute(&pool)
            .await
            .unwrap();

        let response = server
            .post("/deployments")
            .add_header("Authorization", format!("Bearer {}", token))
            .json(&json!({
                "runtime": "docker",
                "name": "noport-app",
                "namespace": "noport-ns",
                "image": "nginx:2.0",
                "health_checks": [{"type": "tcp", "port": 80, "interval": "10s", "timeout": "5s", "on_failure": "restart"}]
            }))
            .await;
        assert_eq!(response.status_code(), StatusCode::CREATED);

        // Parent kept running → rolling, not recreate.
        let parent: serde_json::Value = server
            .get(&format!("/deployments/{}", first_id))
            .add_header("Authorization", format!("Bearer {}", token))
            .await
            .json();
        assert_eq!(parent["status"], "running");
    }

    #[tokio::test]
    async fn a_job_replaces_its_predecessor_instead_of_rolling() {
        let (pool, app) = new_test_app_with_pool().await;
        let token = login(app.clone(), "admin", "changeme").await;
        let server = TestServer::new(app);
        let job = |image: &str| {
            json!({
                "runtime": "docker",
                "kind": "job",
                "name": "migrate",
                "namespace": "jobs-ns",
                "image": image,
                "health_checks": [{
                    "type": "command",
                    "command": "/bin/true",
                    "interval": "10s",
                    "timeout": "2s",
                    "on_failure": "restart"
                }]
            })
        };

        let response = server
            .post("/deployments")
            .add_header("Authorization", format!("Bearer {}", token))
            .json(&job("migrate:1"))
            .await;
        assert_eq!(response.status_code(), StatusCode::CREATED);
        let first: serde_json::Value = response.json();
        let first_id = first["id"].as_str().unwrap().to_string();
        sqlx::query("UPDATE deployment SET status = 'running' WHERE id = ?")
            .bind(&first_id)
            .execute(&pool)
            .await
            .unwrap();

        let response = server
            .post("/deployments")
            .add_header("Authorization", format!("Bearer {}", token))
            .json(&job("migrate:2"))
            .await;
        assert_eq!(response.status_code(), StatusCode::CREATED);
        let second: serde_json::Value = response.json();

        assert!(second["parent_id"].is_null(), "a job never rolls: {second}");
        let (status,): (String,) = sqlx::query_as("SELECT status FROM deployment WHERE id = ?")
            .bind(&first_id)
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(status, "deleted");
    }

    #[tokio::test]
    async fn no_health_checks_bypasses_rolling_update() {
        let (pool, app) = new_test_app_with_pool().await;
        let token = login(app.clone(), "admin", "changeme").await;
        let server = TestServer::new(app);

        // Create initial deployment WITHOUT health checks
        let response = server
            .post("/deployments")
            .add_header("Authorization", format!("Bearer {}", token))
            .json(&json!({
                "runtime": "docker",
                "name": "nohc-app",
                "namespace": "nohc-ns",
                "image": "nginx:1.0"
            }))
            .await;
        assert_eq!(response.status_code(), StatusCode::CREATED);
        let first: serde_json::Value = response.json();
        let first_id = first["id"].as_str().unwrap().to_string();

        // Set status to running
        sqlx::query("UPDATE deployment SET status = 'running' WHERE id = ?")
            .bind(&first_id)
            .execute(&pool)
            .await
            .unwrap();

        // Re-apply without health checks → should NOT do rolling update
        let response = server
            .post("/deployments")
            .add_header("Authorization", format!("Bearer {}", token))
            .json(&json!({
                "runtime": "docker",
                "name": "nohc-app",
                "namespace": "nohc-ns",
                "image": "nginx:2.0"
            }))
            .await;
        assert_eq!(response.status_code(), StatusCode::CREATED);

        // Check parent deployment was marked as deleted
        let response = server
            .get(&format!("/deployments/{}", first_id))
            .add_header("Authorization", format!("Bearer {}", token))
            .await;
        assert_eq!(response.status_code(), StatusCode::OK);
        let parent: serde_json::Value = response.json();
        assert_eq!(parent["status"], "deleted");

        // The new deployment must carry a ForceReplace event with reason
        // "no_health_checks" so the operator can fix the config.
        let list_response = server
            .get("/deployments")
            .add_header("Authorization", format!("Bearer {}", token))
            .await;
        let deployments: Vec<serde_json::Value> = list_response.json();
        let new_deployment = deployments
            .iter()
            .find(|d| d["name"] == "nohc-app" && d["id"].as_str() != Some(&first_id))
            .expect("new deployment must exist");
        let new_id = new_deployment["id"].as_str().unwrap();
        let event: (String, String) = sqlx::query_as(
            "SELECT level, message FROM deployment_event WHERE deployment_id = ? AND reason = 'force_replace'",
        )
        .bind(new_id)
        .fetch_one(&pool)
        .await
        .expect("ForceReplace event must be logged");
        assert_eq!(event.0, "warning");
        assert!(
            event.1.contains("no health checks"),
            "got message: {}",
            event.1
        );
    }

    #[tokio::test]
    async fn create_with_ports() {
        let app = new_test_app().await;
        let token = login(app.clone(), "admin", "changeme").await;
        let server = TestServer::new(app);

        let response: TestResponse = server
            .post("/deployments")
            .add_header("Authorization", format!("Bearer {}", token))
            .json(&json!({
                "runtime": "docker",
                "name": "nginx",
                "namespace": "ring",
                "image": "nginx:latest",
                "ports": [
                    { "published": 8080, "target": 80 },
                    { "published": 3000, "target": 3000 }
                ]
            }))
            .await;

        assert_eq!(response.status_code(), StatusCode::CREATED);
        let body: serde_json::Value = response.json();
        let ports = body["ports"].as_array().unwrap();
        assert_eq!(ports.len(), 2);
        assert_eq!(ports[0]["published"], 8080);
        assert_eq!(ports[0]["target"], 80);
        assert_eq!(ports[1]["published"], 3000);
        assert_eq!(ports[1]["target"], 3000);
    }

    #[tokio::test]
    async fn create_with_host_network_mode() {
        let app = app_privileged_in(&["edge"]).await;
        let token = login(app.clone(), "admin", "changeme").await;
        let server = TestServer::new(app);

        let response: TestResponse = server
            .post("/deployments")
            .add_header("Authorization", format!("Bearer {}", token))
            .json(&json!({
                "runtime": "docker",
                "name": "haproxy",
                "namespace": "edge",
                "image": "haproxy:2.9",
                "network": { "mode": "host" }
            }))
            .await;

        assert_eq!(response.status_code(), StatusCode::CREATED);
        let body: serde_json::Value = response.json();
        assert_eq!(body["network"]["mode"], "host");
    }

    #[tokio::test]
    async fn create_host_network_mode_accepted_on_podman() {
        // Podman shares the Docker-compatible lifecycle and honours
        // `NetworkMode: host`, so host mode must be accepted on podman too.
        let app = app_privileged_in(&["edge"]).await;
        let token = login(app.clone(), "admin", "changeme").await;
        let server = TestServer::new(app);

        let response: TestResponse = server
            .post("/deployments")
            .add_header("Authorization", format!("Bearer {}", token))
            .json(&json!({
                "runtime": "podman",
                "name": "haproxy",
                "namespace": "edge",
                "image": "haproxy:2.9",
                "network": { "mode": "host" }
            }))
            .await;

        assert_eq!(response.status_code(), StatusCode::CREATED);
        let body: serde_json::Value = response.json();
        assert_eq!(body["network"]["mode"], "host");
    }

    #[tokio::test]
    async fn create_host_mode_rejects_ports() {
        let app = new_test_app().await;
        let token = login(app.clone(), "admin", "changeme").await;
        let server = TestServer::new(app);

        let response: TestResponse = server
            .post("/deployments")
            .add_header("Authorization", format!("Bearer {}", token))
            .json(&json!({
                "runtime": "docker",
                "name": "haproxy",
                "namespace": "edge",
                "image": "haproxy:2.9",
                "network": { "mode": "host" },
                "ports": [{ "published": 80, "target": 80 }]
            }))
            .await;

        assert_eq!(response.status_code(), StatusCode::UNPROCESSABLE_ENTITY);
        let body: serde_json::Value = response.json();
        // Match on the stable `code` slug instead of human text — the
        // wording of `message` may evolve without breaking clients.
        let codes: Vec<String> = body["violations"]
            .as_array()
            .unwrap_or(&vec![])
            .iter()
            .map(|v| v["code"].as_str().unwrap_or("").to_string())
            .collect();
        assert!(
            codes.contains(&"deployment.ports.host_network_conflict".to_string()),
            "expected deployment.ports.host_network_conflict, got {:?}",
            codes
        );
    }

    #[tokio::test]
    async fn create_host_mode_rejects_replicas_above_one() {
        let app = new_test_app().await;
        let token = login(app.clone(), "admin", "changeme").await;
        let server = TestServer::new(app);

        let response: TestResponse = server
            .post("/deployments")
            .add_header("Authorization", format!("Bearer {}", token))
            .json(&json!({
                "runtime": "docker",
                "name": "haproxy",
                "namespace": "edge",
                "image": "haproxy:2.9",
                "network": { "mode": "host" },
                "replicas": 2
            }))
            .await;

        assert_eq!(response.status_code(), StatusCode::UNPROCESSABLE_ENTITY);
        let body: serde_json::Value = response.json();
        assert!(
            body["detail"].as_str().unwrap().contains("replicas"),
            "unexpected message: {}",
            body["detail"]
        );
    }

    #[tokio::test]
    async fn create_host_mode_rejected_on_cloud_hypervisor() {
        let app = new_test_app().await;
        let token = login(app.clone(), "admin", "changeme").await;
        let server = TestServer::new(app);

        let response: TestResponse = server
            .post("/deployments")
            .add_header("Authorization", format!("Bearer {}", token))
            .json(&json!({
                "runtime": "cloud-hypervisor",
                "name": "vm",
                "namespace": "edge",
                "image": "/tmp/fake.raw",
                "network": { "mode": "host" }
            }))
            .await;

        assert_eq!(response.status_code(), StatusCode::UNPROCESSABLE_ENTITY);
        let body: serde_json::Value = response.json();
        // Match on the stable `code` slug instead of human text — the wording
        // of `message` may evolve without breaking clients.
        let codes: Vec<String> = body["violations"]
            .as_array()
            .unwrap_or(&vec![])
            .iter()
            .map(|v| v["code"].as_str().unwrap_or("").to_string())
            .collect();
        assert!(
            codes.contains(&"deployment.network.host_runtime_unsupported".to_string()),
            "expected deployment.network.host_runtime_unsupported, got {:?}",
            codes
        );
    }

    #[tokio::test]
    async fn create_with_bridge_network_mode_explicit() {
        // bridge mode is the existing default — declaring it explicitly
        // must not change anything. `ports` and `replicas: 1` remain
        // a valid pair (replicas > 1 with ports is rejected separately,
        // see `create_rejects_ports_with_replicas_above_one`).
        let app = new_test_app().await;
        let token = login(app.clone(), "admin", "changeme").await;
        let server = TestServer::new(app);

        let response: TestResponse = server
            .post("/deployments")
            .add_header("Authorization", format!("Bearer {}", token))
            .json(&json!({
                "runtime": "docker",
                "name": "nginx",
                "namespace": "ring",
                "image": "nginx:latest",
                "network": { "mode": "bridge" },
                "ports": [{ "published": 8080, "target": 80 }],
                "replicas": 1
            }))
            .await;

        assert_eq!(response.status_code(), StatusCode::CREATED);
    }

    #[tokio::test]
    async fn create_without_ports_defaults_to_empty() {
        let app = new_test_app().await;
        let token = login(app.clone(), "admin", "changeme").await;
        let server = TestServer::new(app);

        let response: TestResponse = server
            .post("/deployments")
            .add_header("Authorization", format!("Bearer {}", token))
            .json(&json!({
                "runtime": "docker",
                "name": "nginx",
                "namespace": "ring",
                "image": "nginx:latest"
            }))
            .await;

        assert_eq!(response.status_code(), StatusCode::CREATED);
        let body: serde_json::Value = response.json();
        let ports = body["ports"].as_array().unwrap();
        assert!(ports.is_empty());
    }

    // ────────────────────────────────────────────────────────────────────────
    // Property paths
    // ────────────────────────────────────────────────────────────────────────

    #[tokio::test]
    async fn create_violation_paths_use_jsonpath_for_lists() {
        // A violation on volumes[N].source must surface that exact path so
        // the operator can point at the right entry in their manifest. The
        // path adapter in `api/validation.rs` is generic; this test pins
        // the JSONPath convention for any nested-list validation.
        let app = new_test_app().await;
        let token = login(app.clone(), "admin", "changeme").await;
        let server = TestServer::new(app);

        let response: TestResponse = server
            .post("/deployments")
            .add_header("Authorization", format!("Bearer {}", token))
            .json(&json!({
                "runtime": "docker",
                "name": "nginx",
                "namespace": "ring",
                "image": "nginx:latest",
                "volumes": [
                    {
                        "type": "bind",
                        "destination": "/var/run/docker.sock",
                        "driver": "local",
                        "permission": "ro"
                    }
                ]
            }))
            .await;

        assert_eq!(response.status_code(), StatusCode::UNPROCESSABLE_ENTITY);
        let body: serde_json::Value = response.json();
        let paths: Vec<&str> = body["violations"]
            .as_array()
            .unwrap()
            .iter()
            .map(|v| v["property_path"].as_str().unwrap())
            .collect();
        assert!(
            paths.contains(&"volumes[0].source"),
            "expected JSONPath `volumes[0].source`, got {:?}",
            paths
        );
    }

    // ────────────────────────────────────────────────────────────────────────
    // Port validation
    // ────────────────────────────────────────────────────────────────────────

    #[tokio::test]
    async fn create_rejects_port_zero() {
        // 0 is reserved by the kernel — Docker uses it to mean "pick any
        // free port", which is not what the user typed. Reject explicitly.
        let app = new_test_app().await;
        let token = login(app.clone(), "admin", "changeme").await;
        let server = TestServer::new(app);

        let response: TestResponse = server
            .post("/deployments")
            .add_header("Authorization", format!("Bearer {}", token))
            .json(&json!({
                "runtime": "docker",
                "name": "nginx",
                "namespace": "ring",
                "image": "nginx:latest",
                "ports": [{ "published": 0, "target": 80 }]
            }))
            .await;

        assert_eq!(response.status_code(), StatusCode::UNPROCESSABLE_ENTITY);
        let body: serde_json::Value = response.json();
        let v = body["violations"].as_array().unwrap();
        let codes: Vec<&str> = v.iter().map(|x| x["code"].as_str().unwrap()).collect();
        let paths: Vec<&str> = v
            .iter()
            .map(|x| x["property_path"].as_str().unwrap())
            .collect();
        assert!(
            codes.contains(&"deployment.ports.published.out_of_range"),
            "got codes {:?}",
            codes
        );
        assert!(
            paths.contains(&"ports[0].published"),
            "got paths {:?}",
            paths
        );
    }

    #[tokio::test]
    async fn create_rejects_target_zero() {
        let app = new_test_app().await;
        let token = login(app.clone(), "admin", "changeme").await;
        let server = TestServer::new(app);

        let response: TestResponse = server
            .post("/deployments")
            .add_header("Authorization", format!("Bearer {}", token))
            .json(&json!({
                "runtime": "docker",
                "name": "nginx",
                "namespace": "ring",
                "image": "nginx:latest",
                "ports": [{ "published": 8080, "target": 0 }]
            }))
            .await;

        assert_eq!(response.status_code(), StatusCode::UNPROCESSABLE_ENTITY);
        let body: serde_json::Value = response.json();
        let v = body["violations"].as_array().unwrap();
        let codes: Vec<&str> = v.iter().map(|x| x["code"].as_str().unwrap()).collect();
        let paths: Vec<&str> = v
            .iter()
            .map(|x| x["property_path"].as_str().unwrap())
            .collect();
        assert!(
            codes.contains(&"deployment.ports.target.out_of_range"),
            "got codes {:?}",
            codes
        );
        assert!(paths.contains(&"ports[0].target"), "got paths {:?}", paths);
    }

    #[tokio::test]
    async fn create_rejects_duplicate_published_ports() {
        // Two entries publishing the same host port can't both bind.
        let app = new_test_app().await;
        let token = login(app.clone(), "admin", "changeme").await;
        let server = TestServer::new(app);

        let response: TestResponse = server
            .post("/deployments")
            .add_header("Authorization", format!("Bearer {}", token))
            .json(&json!({
                "runtime": "docker",
                "name": "nginx",
                "namespace": "ring",
                "image": "nginx:latest",
                "ports": [
                    { "published": 8080, "target": 80 },
                    { "published": 8080, "target": 81 }
                ]
            }))
            .await;

        assert_eq!(response.status_code(), StatusCode::UNPROCESSABLE_ENTITY);
        let body: serde_json::Value = response.json();
        let codes: Vec<String> = body["violations"]
            .as_array()
            .unwrap()
            .iter()
            .map(|x| x["code"].as_str().unwrap().to_string())
            .collect();
        assert!(
            codes.contains(&"deployment.ports.published.duplicate".to_string()),
            "got {:?}",
            codes
        );
    }

    #[tokio::test]
    async fn create_rejects_invalid_host_ip() {
        // host_ip is forwarded verbatim to Docker / socat. A non-IP value
        // must be caught at the API with a field-scoped path, not as an
        // opaque runtime event later.
        let app = new_test_app().await;
        let token = login(app.clone(), "admin", "changeme").await;
        let server = TestServer::new(app);

        let response: TestResponse = server
            .post("/deployments")
            .add_header("Authorization", format!("Bearer {}", token))
            .json(&json!({
                "runtime": "docker",
                "name": "nginx",
                "namespace": "ring",
                "image": "nginx:latest",
                "ports": [{ "published": 8080, "target": 80, "host_ip": "not-an-ip" }]
            }))
            .await;

        assert_eq!(response.status_code(), StatusCode::UNPROCESSABLE_ENTITY);
        let body: serde_json::Value = response.json();
        let v = body["violations"].as_array().unwrap();
        let codes: Vec<&str> = v.iter().map(|x| x["code"].as_str().unwrap()).collect();
        let paths: Vec<&str> = v
            .iter()
            .map(|x| x["property_path"].as_str().unwrap())
            .collect();
        assert!(
            codes.contains(&"deployment.ports.host_ip.invalid"),
            "got codes {:?}",
            codes
        );
        assert!(paths.contains(&"ports[0].host_ip"), "got paths {:?}", paths);
    }

    #[tokio::test]
    async fn create_accepts_valid_host_ip() {
        // A well-formed loopback address must pass validation untouched.
        let app = new_test_app().await;
        let token = login(app.clone(), "admin", "changeme").await;
        let server = TestServer::new(app);

        let response: TestResponse = server
            .post("/deployments")
            .add_header("Authorization", format!("Bearer {}", token))
            .json(&json!({
                "runtime": "docker",
                "name": "nginx",
                "namespace": "ring",
                "image": "nginx:latest",
                "ports": [{ "published": 8080, "target": 80, "host_ip": "127.0.0.1" }]
            }))
            .await;

        assert_ne!(
            response.status_code(),
            StatusCode::UNPROCESSABLE_ENTITY,
            "valid host_ip must not trip validation: {:?}",
            response.json::<serde_json::Value>()
        );
    }

    // ────────────────────────────────────────────────────────────────────────
    // Environment / Resources / Config rules
    // ────────────────────────────────────────────────────────────────────────

    #[tokio::test]
    async fn create_rejects_invalid_env_var_name() {
        // POSIX/Docker env var names: [A-Za-z_][A-Za-z0-9_]*. Names with
        // spaces, dots, or dashes silently become unusable variables in
        // the container shell. Reject up front.
        let app = new_test_app().await;
        let token = login(app.clone(), "admin", "changeme").await;
        let server = TestServer::new(app);

        let response: TestResponse = server
            .post("/deployments")
            .add_header("Authorization", format!("Bearer {}", token))
            .json(&json!({
                "runtime": "docker",
                "name": "nginx",
                "namespace": "ring",
                "image": "nginx:latest",
                "environment": {
                    "bad-name": "value",
                    "1NOT_ALLOWED": "value",
                    "GOOD_ONE": "ok"
                }
            }))
            .await;

        assert_eq!(response.status_code(), StatusCode::UNPROCESSABLE_ENTITY);
        let body: serde_json::Value = response.json();
        let codes: Vec<String> = body["violations"]
            .as_array()
            .unwrap()
            .iter()
            .map(|x| x["code"].as_str().unwrap().to_string())
            .collect();
        assert!(
            codes
                .iter()
                .filter(|c| *c == "deployment.environment.key.invalid")
                .count()
                >= 2,
            "expected at least 2 invalid env keys, got {:?}",
            codes
        );
    }

    #[tokio::test]
    async fn create_rejects_invalid_cpu_string() {
        let app = new_test_app().await;
        let token = login(app.clone(), "admin", "changeme").await;
        let server = TestServer::new(app);

        let response: TestResponse = server
            .post("/deployments")
            .add_header("Authorization", format!("Bearer {}", token))
            .json(&json!({
                "runtime": "docker",
                "name": "nginx",
                "namespace": "ring",
                "image": "nginx:latest",
                "resources": {
                    "limits": { "cpu": "notanumber" }
                }
            }))
            .await;

        assert_eq!(response.status_code(), StatusCode::UNPROCESSABLE_ENTITY);
        let body: serde_json::Value = response.json();
        let codes: Vec<String> = body["violations"]
            .as_array()
            .unwrap()
            .iter()
            .map(|x| x["code"].as_str().unwrap().to_string())
            .collect();
        assert!(
            codes.contains(&"deployment.resources.limits.cpu.invalid".to_string()),
            "got {:?}",
            codes
        );
    }

    #[tokio::test]
    async fn create_rejects_invalid_memory_string() {
        let app = new_test_app().await;
        let token = login(app.clone(), "admin", "changeme").await;
        let server = TestServer::new(app);

        let response: TestResponse = server
            .post("/deployments")
            .add_header("Authorization", format!("Bearer {}", token))
            .json(&json!({
                "runtime": "docker",
                "name": "nginx",
                "namespace": "ring",
                "image": "nginx:latest",
                "resources": {
                    "requests": { "memory": "lots" }
                }
            }))
            .await;

        assert_eq!(response.status_code(), StatusCode::UNPROCESSABLE_ENTITY);
        let body: serde_json::Value = response.json();
        let codes: Vec<String> = body["violations"]
            .as_array()
            .unwrap()
            .iter()
            .map(|x| x["code"].as_str().unwrap().to_string())
            .collect();
        assert!(
            codes.contains(&"deployment.resources.requests.memory.invalid".to_string()),
            "got {:?}",
            codes
        );
    }

    #[tokio::test]
    async fn create_rejects_unknown_image_pull_policy() {
        // Docker accepts: Always, IfNotPresent, Never. Anything else is
        // silently ignored at runtime — fail at API time instead.
        let app = new_test_app().await;
        let token = login(app.clone(), "admin", "changeme").await;
        let server = TestServer::new(app);

        let response: TestResponse = server
            .post("/deployments")
            .add_header("Authorization", format!("Bearer {}", token))
            .json(&json!({
                "runtime": "docker",
                "name": "nginx",
                "namespace": "ring",
                "image": "nginx:latest",
                "config": { "image_pull_policy": "Maybe" }
            }))
            .await;

        assert_eq!(response.status_code(), StatusCode::UNPROCESSABLE_ENTITY);
        let body: serde_json::Value = response.json();
        let codes: Vec<String> = body["violations"]
            .as_array()
            .unwrap()
            .iter()
            .map(|x| x["code"].as_str().unwrap().to_string())
            .collect();
        assert!(
            codes.contains(&"deployment.config.image_pull_policy.unsupported".to_string()),
            "got {:?}",
            codes
        );
    }

    #[tokio::test]
    async fn create_rejects_use_host_auth_with_inline_credentials() {
        // use_host_auth resolves credentials from the host Docker config, so
        // inlining server/username/password alongside it is contradictory.
        let app = new_test_app().await;
        let token = login(app.clone(), "admin", "changeme").await;
        let server = TestServer::new(app);

        let response: TestResponse = server
            .post("/deployments")
            .add_header("Authorization", format!("Bearer {}", token))
            .json(&json!({
                "runtime": "docker",
                "name": "nginx",
                "namespace": "ring",
                "image": "private.io/nginx:latest",
                "config": {
                    "use_host_auth": true,
                    "server": "private.io",
                    "username": "u",
                    "password": "p"
                }
            }))
            .await;

        assert_eq!(response.status_code(), StatusCode::UNPROCESSABLE_ENTITY);
        let body: serde_json::Value = response.json();
        let codes: Vec<String> = body["violations"]
            .as_array()
            .unwrap()
            .iter()
            .map(|x| x["code"].as_str().unwrap().to_string())
            .collect();
        assert!(
            codes.contains(&"deployment.config.use_host_auth.conflict".to_string()),
            "got {:?}",
            codes
        );
    }

    #[tokio::test]
    async fn create_accepts_use_host_auth_without_inline_credentials() {
        // use_host_auth on its own (no inline creds) is the supported shape.
        let app = new_test_app().await;
        let token = login(app.clone(), "admin", "changeme").await;
        let server = TestServer::new(app);

        let response: TestResponse = server
            .post("/deployments")
            .add_header("Authorization", format!("Bearer {}", token))
            .json(&json!({
                "runtime": "docker",
                "name": "nginx-host-auth",
                "namespace": "ring",
                "image": "private.io/nginx:latest",
                "config": { "use_host_auth": true }
            }))
            .await;

        assert_eq!(response.status_code(), StatusCode::CREATED);
    }

    async fn stop_timeout_violation_codes(runtime: &str, stop_timeout: u64) -> Vec<String> {
        let app = new_test_app().await;
        let token = login(app.clone(), "admin", "changeme").await;
        let server = TestServer::new(app);

        let response: TestResponse = server
            .post("/deployments")
            .add_header("Authorization", format!("Bearer {}", token))
            .json(&json!({
                "runtime": runtime,
                "name": "db",
                "namespace": "ring",
                "image": "postgres:18",
                "config": { "stop_timeout": stop_timeout }
            }))
            .await;

        assert_eq!(response.status_code(), StatusCode::UNPROCESSABLE_ENTITY);
        let body: serde_json::Value = response.json();
        body["violations"]
            .as_array()
            .unwrap()
            .iter()
            .map(|x| x["code"].as_str().unwrap().to_string())
            .collect()
    }

    #[tokio::test]
    async fn create_accepts_a_stop_timeout_and_stores_it() {
        let app = new_test_app().await;
        let token = login(app.clone(), "admin", "changeme").await;
        let server = TestServer::new(app);

        let response: TestResponse = server
            .post("/deployments")
            .add_header("Authorization", format!("Bearer {}", token))
            .json(&json!({
                "runtime": "docker",
                "name": "db",
                "namespace": "ring",
                "image": "postgres:18",
                "config": { "stop_timeout": 120 }
            }))
            .await;

        assert_eq!(response.status_code(), StatusCode::CREATED);
        let body: serde_json::Value = response.json();
        assert_eq!(body["config"]["stop_timeout"], 120);

        let response: TestResponse = server
            .post("/deployments")
            .add_header("Authorization", format!("Bearer {}", token))
            .json(&json!({
                "runtime": "containerd",
                "name": "db-ctr",
                "namespace": "ring",
                "image": "postgres:18",
                "config": { "stop_timeout": 120 }
            }))
            .await;
        assert_eq!(response.status_code(), StatusCode::CREATED);
    }

    #[tokio::test]
    async fn create_rejects_a_stop_timeout_reaching_the_apply_timeout() {
        // The scheduler abandons an apply at RING_APPLY_TIMEOUT (300s unless
        // overridden) and moves on, so a stop still in progress by then would
        // overlap with the successor's start.
        let codes = stop_timeout_violation_codes("docker", 300).await;
        assert!(
            codes.contains(&"deployment.config.stop_timeout.exceeds_apply_timeout".to_string()),
            "expected the apply-timeout violation, got {:?}",
            codes
        );
    }

    #[tokio::test]
    async fn create_rejects_a_stop_timeout_on_a_runtime_that_ignores_it() {
        let codes = stop_timeout_violation_codes("firecracker", 120).await;
        assert!(
            codes.contains(&"deployment.config.stop_timeout.runtime_unsupported".to_string()),
            "expected the unsupported-runtime violation, got {:?}",
            codes
        );
    }

    #[tokio::test]
    async fn create_rejects_image_pull_secret_with_inline_credentials() {
        // image_pull_secret is resolved into credentials by the scheduler, so
        // combining it with inline server/username/password is contradictory.
        let app = new_test_app().await;
        let token = login(app.clone(), "admin", "changeme").await;
        let server = TestServer::new(app);

        let response: TestResponse = server
            .post("/deployments")
            .add_header("Authorization", format!("Bearer {}", token))
            .json(&json!({
                "runtime": "docker",
                "name": "nginx-pull-secret-conflict",
                "namespace": "ring",
                "image": "private.io/nginx:latest",
                "config": {
                    "image_pull_secret": "dockercfg",
                    "username": "u",
                    "password": "p"
                }
            }))
            .await;

        assert_eq!(response.status_code(), StatusCode::UNPROCESSABLE_ENTITY);
        let body: serde_json::Value = response.json();
        let codes: Vec<String> = body["violations"]
            .as_array()
            .unwrap()
            .iter()
            .map(|x| x["code"].as_str().unwrap().to_string())
            .collect();
        assert!(
            codes.contains(&"deployment.config.image_pull_secret.conflict".to_string()),
            "got {:?}",
            codes
        );
    }

    #[tokio::test]
    async fn create_rejects_image_pull_secret_with_use_host_auth() {
        // image_pull_secret and use_host_auth are two mutually exclusive
        // credential sources.
        let app = new_test_app().await;
        let token = login(app.clone(), "admin", "changeme").await;
        let server = TestServer::new(app);

        let response: TestResponse = server
            .post("/deployments")
            .add_header("Authorization", format!("Bearer {}", token))
            .json(&json!({
                "runtime": "docker",
                "name": "nginx-two-sources",
                "namespace": "ring",
                "image": "private.io/nginx:latest",
                "config": { "image_pull_secret": "dockercfg", "use_host_auth": true }
            }))
            .await;

        assert_eq!(response.status_code(), StatusCode::UNPROCESSABLE_ENTITY);
        let body: serde_json::Value = response.json();
        let codes: Vec<String> = body["violations"]
            .as_array()
            .unwrap()
            .iter()
            .map(|x| x["code"].as_str().unwrap().to_string())
            .collect();
        assert!(
            codes.contains(&"deployment.config.image_pull_secret.conflict".to_string()),
            "got {:?}",
            codes
        );
    }

    #[tokio::test]
    async fn create_accepts_image_pull_secret_alone() {
        // image_pull_secret on its own (no inline creds, no host auth) is the
        // supported shape.
        let app = new_test_app().await;
        let token = login(app.clone(), "admin", "changeme").await;
        let server = TestServer::new(app);

        let response: TestResponse = server
            .post("/deployments")
            .add_header("Authorization", format!("Bearer {}", token))
            .json(&json!({
                "runtime": "docker",
                "name": "nginx-pull-secret",
                "namespace": "ring",
                "image": "private.io/nginx:latest",
                "config": { "image_pull_secret": "dockercfg" }
            }))
            .await;

        assert_eq!(response.status_code(), StatusCode::CREATED);
    }

    // ────────────────────────────────────────────────────────────────────────
    // Cross-field rules
    // ────────────────────────────────────────────────────────────────────────
    //
    // These rules catch combinations that are syntactically valid but
    // semantically broken — the apply would silently produce a non-working
    // deployment. They surface BOTH affected fields so the user can pick
    // which one to change, as per the convention agreed for cross-field
    // violations.

    #[tokio::test]
    async fn create_rejects_ports_with_replicas_above_one() {
        // Two replicas binding the same host port collide. Either reduce
        // replicas or drop the ports — surface both options.
        let app = new_test_app().await;
        let token = login(app.clone(), "admin", "changeme").await;
        let server = TestServer::new(app);

        let response: TestResponse = server
            .post("/deployments")
            .add_header("Authorization", format!("Bearer {}", token))
            .json(&json!({
                "runtime": "docker",
                "name": "nginx",
                "namespace": "ring",
                "image": "nginx:latest",
                "replicas": 3,
                "ports": [{ "published": 80, "target": 80 }]
            }))
            .await;

        assert_eq!(response.status_code(), StatusCode::UNPROCESSABLE_ENTITY);
        let body: serde_json::Value = response.json();
        let codes: Vec<String> = body["violations"]
            .as_array()
            .unwrap_or(&vec![])
            .iter()
            .map(|v| v["code"].as_str().unwrap_or("").to_string())
            .collect();
        assert!(
            codes.contains(&"deployment.ports.replicas_conflict".to_string()),
            "missing ports code, got {:?}",
            codes
        );
        assert!(
            codes.contains(&"deployment.replicas.ports_conflict".to_string()),
            "missing replicas code, got {:?}",
            codes
        );
    }

    #[tokio::test]
    async fn create_rejects_job_with_replicas_above_one() {
        // A job is one-shot by definition. replicas > 1 is meaningless.
        let app = new_test_app().await;
        let token = login(app.clone(), "admin", "changeme").await;
        let server = TestServer::new(app);

        let response: TestResponse = server
            .post("/deployments")
            .add_header("Authorization", format!("Bearer {}", token))
            .json(&json!({
                "runtime": "docker",
                "kind": "job",
                "name": "batch",
                "namespace": "ring",
                "image": "busybox:latest",
                "replicas": 4
            }))
            .await;

        assert_eq!(response.status_code(), StatusCode::UNPROCESSABLE_ENTITY);
        let body: serde_json::Value = response.json();
        let codes: Vec<String> = body["violations"]
            .as_array()
            .unwrap_or(&vec![])
            .iter()
            .map(|v| v["code"].as_str().unwrap_or("").to_string())
            .collect();
        assert!(
            codes.contains(&"deployment.replicas.job_must_be_one".to_string()),
            "expected job/replicas violation, got {:?}",
            codes
        );
    }

    #[tokio::test]
    async fn create_rejects_job_with_readiness_check() {
        // Readiness gates a rolling update — but jobs don't roll, they
        // run once and exit. A readiness check on a job is a config gap.
        let app = new_test_app().await;
        let token = login(app.clone(), "admin", "changeme").await;
        let server = TestServer::new(app);

        let response: TestResponse = server
            .post("/deployments")
            .add_header("Authorization", format!("Bearer {}", token))
            .json(&json!({
                "runtime": "docker",
                "kind": "job",
                "name": "batch",
                "namespace": "ring",
                "image": "busybox:latest",
                "health_checks": [{
                    "type": "tcp",
                    "port": 8080,
                    "interval": "5s",
                    "timeout": "2s",
                    "on_failure": "restart",
                    "readiness": true
                }]
            }))
            .await;

        assert_eq!(response.status_code(), StatusCode::UNPROCESSABLE_ENTITY);
        let body: serde_json::Value = response.json();
        let codes: Vec<String> = body["violations"]
            .as_array()
            .unwrap_or(&vec![])
            .iter()
            .map(|v| v["code"].as_str().unwrap_or("").to_string())
            .collect();
        assert!(
            codes.contains(&"deployment.health_checks.job_readiness_unsupported".to_string()),
            "expected job/readiness violation, got {:?}",
            codes
        );
    }

    /// POST a deployment with one volume and return the response status and
    /// the `(field, code)` of each violation.
    async fn post_with_volume(
        runtime: &str,
        volume: serde_json::Value,
    ) -> (StatusCode, Vec<(String, String)>) {
        // A VM image is a host file, refused below `privileged` outside the
        // allowed host paths: these tests are about volumes, not admission.
        let app = if matches!(runtime, "cloud-hypervisor" | "firecracker") {
            app_privileged_in(&["ring"]).await
        } else {
            new_test_app().await
        };
        let token = login(app.clone(), "admin", "changeme").await;
        let server = TestServer::new(app);

        let image = if runtime == "cloud-hypervisor" {
            "/var/lib/ring/images/app.raw"
        } else {
            "nginx:latest"
        };
        let response: TestResponse = server
            .post("/deployments")
            .add_header("Authorization", format!("Bearer {}", token))
            .json(&json!({
                "runtime": runtime,
                "name": "app",
                "namespace": "ring",
                "image": image,
                "volumes": [volume]
            }))
            .await;

        let status = response.status_code();
        // A body the JSON extractor rejects (an unknown enum value) comes back
        // as plain text, with no violation list.
        let body: serde_json::Value = serde_json::from_str(&response.text()).unwrap_or_default();
        let violations = if status == StatusCode::UNPROCESSABLE_ENTITY {
            body["violations"]
                .as_array()
                .map(|violations| {
                    violations
                        .iter()
                        .map(|v| {
                            (
                                v["propertyPath"]
                                    .as_str()
                                    .or(v["field"].as_str())
                                    .unwrap_or_default()
                                    .to_string(),
                                v["code"].as_str().unwrap_or_default().to_string(),
                            )
                        })
                        .collect()
                })
                .unwrap_or_default()
        } else {
            Vec::new()
        };
        (status, violations)
    }

    fn on_change_config_volume(on_change: &str) -> serde_json::Value {
        json!({
            "type": "config",
            "source": "app-config",
            "key": "app.yaml",
            "destination": "/etc/app.yaml",
            "driver": "local",
            "permission": "ro",
            "on_change": on_change
        })
    }

    #[tokio::test]
    async fn create_accepts_every_on_change_mode_on_container_runtimes() {
        for runtime in ["docker", "podman", "containerd"] {
            for mode in ["none", "live", "rollout"] {
                let (status, violations) =
                    post_with_volume(runtime, on_change_config_volume(mode)).await;
                assert_eq!(
                    status,
                    StatusCode::CREATED,
                    "{runtime}/{mode}: {violations:?}"
                );
            }
        }
    }

    #[tokio::test]
    async fn create_accepts_a_reload_signal_on_a_live_config() {
        let mut volume = on_change_config_volume("live");
        volume["reload_signal"] = json!("SIGHUP");
        let (status, violations) = post_with_volume("docker", volume).await;
        assert_eq!(status, StatusCode::CREATED, "{violations:?}");
    }

    #[tokio::test]
    async fn create_rejects_live_on_runtimes_without_a_host_file_mount() {
        for runtime in ["firecracker", "cloud-hypervisor"] {
            let (status, violations) =
                post_with_volume(runtime, on_change_config_volume("live")).await;
            assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{runtime}");
            assert!(
                violations
                    .iter()
                    .any(|(_, code)| code == "deployment.volumes.on_change.runtime_unsupported"),
                "{runtime}: {violations:?}"
            );
        }
    }

    #[tokio::test]
    async fn create_accepts_rollout_on_vm_runtimes() {
        let (status, violations) =
            post_with_volume("firecracker", on_change_config_volume("rollout")).await;
        assert_eq!(status, StatusCode::CREATED, "{violations:?}");
    }

    #[tokio::test]
    async fn create_rejects_on_change_outside_config_volumes() {
        let (status, violations) = post_with_volume(
            "docker",
            json!({
                "type": "bind",
                "source": "/srv/data",
                "destination": "/data",
                "driver": "local",
                "permission": "ro",
                "on_change": "live"
            }),
        )
        .await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
        assert!(
            violations
                .iter()
                .any(|(_, code)| code == "unsupported_volume_type"),
            "{violations:?}"
        );
    }

    #[tokio::test]
    async fn create_rejects_a_reload_signal_without_live() {
        for mode in ["none", "rollout"] {
            let mut volume = on_change_config_volume(mode);
            volume["reload_signal"] = json!("SIGHUP");
            let (status, violations) = post_with_volume("docker", volume).await;
            assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{mode}");
            assert!(
                violations.iter().any(|(_, code)| code == "requires_live"),
                "{mode}: {violations:?}"
            );
        }
    }

    #[tokio::test]
    async fn create_rejects_an_unknown_on_change_or_signal() {
        let (status, _) = post_with_volume("docker", on_change_config_volume("restart")).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);

        let mut volume = on_change_config_volume("live");
        volume["reload_signal"] = json!("SIGKILL");
        let (status, _) = post_with_volume("docker", volume).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    }

    #[tokio::test]
    async fn create_refuses_a_runtime_this_node_did_not_load() {
        use crate::hypervisor::lifecycle_trait::RuntimeLifecycle;
        use crate::hypervisor::mock::MockRuntime;
        use std::sync::Arc;

        // Only Docker came up on this node.
        let mut map: HashMap<String, Arc<dyn RuntimeLifecycle>> = HashMap::new();
        map.insert("docker".to_string(), Arc::new(MockRuntime::healthy()));
        let (pool, app) =
            crate::api::server::tests::new_test_app_with_runtimes(Arc::new(map)).await;
        let token = login(app.clone(), "admin", "changeme").await;
        let server = TestServer::new(app);

        let deploy = |runtime: &'static str| {
            server
                .post("/deployments")
                .add_header("Authorization", format!("Bearer {}", token))
                .json(&json!({
                    "runtime": runtime,
                    "name": "app",
                    "namespace": "unloaded",
                    "image": "nginx:latest"
                }))
        };

        let response = deploy("podman").await;
        assert_eq!(response.status_code(), StatusCode::SERVICE_UNAVAILABLE);
        let body: serde_json::Value = response.json();
        assert!(
            body["detail"]
                .as_str()
                .unwrap()
                .contains("runtime 'podman' is not available on this node")
        );
        // Refused before anything is stored, the namespace included.
        assert!(
            namespace::find_by_name(&pool, "unloaded")
                .await
                .unwrap()
                .is_none()
        );

        assert_eq!(deploy("docker").await.status_code(), StatusCode::CREATED);
    }

    async fn restart_interval_response(
        runtime: &str,
        kind: &str,
        interval: &str,
    ) -> (StatusCode, Vec<String>) {
        let app = new_test_app().await;
        let token = login(app.clone(), "admin", "changeme").await;
        let server = TestServer::new(app);

        let response: TestResponse = server
            .post("/deployments")
            .add_header("Authorization", format!("Bearer {}", token))
            .json(&json!({
                "runtime": runtime,
                "kind": kind,
                "name": "vector",
                "namespace": "ring",
                "image": "timberio/vector:0.41.0-alpine",
                "config": { "restart_interval": interval }
            }))
            .await;

        let status = response.status_code();
        let body: serde_json::Value = serde_json::from_str(&response.text()).unwrap_or_default();
        let codes = body["violations"]
            .as_array()
            .map(|v| {
                v.iter()
                    .map(|x| x["code"].as_str().unwrap_or_default().to_string())
                    .collect()
            })
            .unwrap_or_default();
        (status, codes)
    }

    #[tokio::test]
    async fn create_accepts_a_restart_interval_and_stores_it() {
        let (status, codes) = restart_interval_response("docker", "worker", "24h").await;
        assert_eq!(status, StatusCode::CREATED, "{codes:?}");
        let (status, codes) = restart_interval_response("podman", "worker", "1h30m").await;
        assert_eq!(status, StatusCode::CREATED, "{codes:?}");
        let (status, codes) = restart_interval_response("containerd", "worker", "2d").await;
        assert_eq!(status, StatusCode::CREATED, "{codes:?}");
    }

    #[tokio::test]
    async fn create_rejects_a_restart_interval_under_five_minutes() {
        let (status, codes) = restart_interval_response("docker", "worker", "2m").await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
        assert!(
            codes.contains(&"deployment.config.restart_interval.too_short".to_string()),
            "{codes:?}"
        );
    }

    #[tokio::test]
    async fn create_rejects_an_unreadable_restart_interval() {
        let (status, codes) = restart_interval_response("docker", "worker", "daily").await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
        assert!(
            codes.contains(&"deployment.config.restart_interval.invalid".to_string()),
            "{codes:?}"
        );
    }

    #[tokio::test]
    async fn create_rejects_a_restart_interval_where_it_would_never_trigger() {
        let (_, codes) = restart_interval_response("firecracker", "worker", "24h").await;
        assert!(
            codes.contains(&"deployment.config.restart_interval.runtime_unsupported".to_string()),
            "{codes:?}"
        );

        let (_, codes) = restart_interval_response("docker", "job", "24h").await;
        assert!(
            codes.contains(&"deployment.config.restart_interval.job_unsupported".to_string()),
            "{codes:?}"
        );
    }

    #[tokio::test]
    async fn create_accepts_autoscale_on_every_container_runtime() {
        let app = new_test_app().await;
        let token = login(app.clone(), "admin", "changeme").await;
        let server = TestServer::new(app);

        for runtime in ["docker", "podman", "containerd"] {
            let response: TestResponse = server
                .post("/deployments")
                .add_header("Authorization", format!("Bearer {}", token))
                .json(&json!({
                    "runtime": runtime,
                    "name": format!("web-{runtime}"),
                    "namespace": "ring",
                    "image": "nginx:latest",
                    "autoscale": { "min": 1, "max": 3, "target_cpu": 70 }
                }))
                .await;
            assert_eq!(
                response.status_code(),
                StatusCode::CREATED,
                "{runtime}: {}",
                response.text()
            );
        }
    }

    async fn post_restart(
        kind: &str,
        restart: serde_json::Value,
    ) -> (StatusCode, Vec<String>, serde_json::Value) {
        let app = new_test_app().await;
        let token = login(app.clone(), "admin", "changeme").await;
        let server = TestServer::new(app);
        let response: TestResponse = server
            .post("/deployments")
            .add_header("Authorization", format!("Bearer {}", token))
            .json(&json!({
                "runtime": "docker",
                "kind": kind,
                "name": "app",
                "namespace": "ring",
                "image": "nginx:latest",
                "restart": restart
            }))
            .await;
        let status = response.status_code();
        let body: serde_json::Value = serde_json::from_str(&response.text()).unwrap_or_default();
        let codes = body["violations"]
            .as_array()
            .map(|vs| {
                vs.iter()
                    .filter_map(|v| v["code"].as_str().map(str::to_string))
                    .collect()
            })
            .unwrap_or_default();
        (status, codes, body)
    }

    #[tokio::test]
    async fn create_stores_and_returns_the_restart_block() {
        let (status, codes, body) =
            post_restart("worker", json!({ "cap": "30s", "on_exhaustion": "fail" })).await;
        assert_eq!(status, StatusCode::CREATED, "{codes:?}");
        assert_eq!(
            body["restart"],
            json!({ "cap": "30s", "on_exhaustion": "fail" })
        );

        let (status, codes, body) = post_restart("job", json!({ "backoff_limit": 3 })).await;
        assert_eq!(status, StatusCode::CREATED, "{codes:?}");
        assert_eq!(body["restart"]["backoff_limit"], json!(3));
    }

    #[tokio::test]
    async fn create_rejects_an_invalid_restart_block() {
        for restart in [
            json!({ "base": "soon" }),
            json!({ "on_exhaustion": "never" }),
            // Below the server's `base` (10s).
            json!({ "cap": "5s" }),
            json!({ "max_attempts": 0 }),
        ] {
            let (status, codes, _) = post_restart("worker", restart.clone()).await;
            assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{restart}");
            assert!(
                codes.contains(&"deployment.restart.invalid".to_string()),
                "{restart}: {codes:?}"
            );
        }
    }

    #[tokio::test]
    async fn create_rejects_restart_keys_of_the_other_kind() {
        let (status, codes, _) = post_restart("worker", json!({ "backoff_limit": 2 })).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
        assert!(
            codes.contains(&"deployment.restart.job_only".to_string()),
            "{codes:?}"
        );

        for restart in [
            json!({ "on_exhaustion": "fail" }),
            json!({ "max_attempts": 2 }),
            json!({ "stable_after": "1h" }),
        ] {
            let (status, codes, _) = post_restart("job", restart.clone()).await;
            assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{restart}");
            assert!(
                codes.contains(&"deployment.restart.worker_only".to_string()),
                "{restart}: {codes:?}"
            );
        }
    }

    #[test]
    fn containerd_autoscale_needs_a_cgroup_v2_host() {
        assert!(autoscale_runtime_violation("containerd", true).is_none());
        let violation = autoscale_runtime_violation("containerd", false).expect("refused on v1");
        assert_eq!(violation.code, "deployment.autoscale.runtime_unsupported");
        assert!(autoscale_runtime_violation("docker", false).is_none());
    }

    /// A test app where `namespaces` exist at the `privileged` level, for
    /// tests about host-level options rather than about what a level allows.
    async fn app_privileged_in(namespaces: &[&str]) -> axum::Router {
        let app = TestApp::anonymous().await;
        for name in namespaces {
            app.namespace_at(name, SecurityLevel::Privileged).await;
        }
        app.router()
    }

    /// POST `body` and return the status and the violation codes.
    async fn create_codes(body: serde_json::Value) -> (StatusCode, Vec<String>) {
        create_codes_in(new_test_app().await, body).await
    }

    /// [`create_codes`] against `app`.
    async fn create_codes_in(
        app: axum::Router,
        body: serde_json::Value,
    ) -> (StatusCode, Vec<String>) {
        let token = login(app.clone(), "admin", "changeme").await;
        let server = TestServer::new(app);
        let response: TestResponse = server
            .post("/deployments")
            .add_header("Authorization", format!("Bearer {}", token))
            .json(&body)
            .await;
        let status = response.status_code();
        let body: serde_json::Value = response.json();
        let codes = body["violations"]
            .as_array()
            .unwrap_or(&vec![])
            .iter()
            .map(|v| v["code"].as_str().unwrap_or("").to_string())
            .collect();
        (status, codes)
    }

    #[tokio::test]
    async fn host_mode_accepts_a_single_replica_and_refuses_two() {
        let manifest = |replicas: u32| {
            json!({
                "runtime": "docker",
                "name": "haproxy",
                "namespace": "edge",
                "image": "haproxy:2.9",
                "network": { "mode": "host" },
                "replicas": replicas
            })
        };

        let (status, codes) =
            create_codes_in(app_privileged_in(&["edge"]).await, manifest(1)).await;
        assert_eq!(status, StatusCode::CREATED, "{codes:?}");

        let (status, codes) =
            create_codes_in(app_privileged_in(&["edge"]).await, manifest(2)).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
        assert_eq!(codes, ["deployment.replicas.host_network_conflict"]);
    }

    #[tokio::test]
    async fn host_mode_accepts_an_autoscale_max_of_one_and_refuses_two() {
        let manifest = |max: u32| {
            json!({
                "runtime": "docker",
                "name": "haproxy",
                "namespace": "edge",
                "image": "haproxy:2.9",
                "network": { "mode": "host" },
                "autoscale": { "min": 1, "max": max, "target_cpu": 70 }
            })
        };

        let (status, codes) =
            create_codes_in(app_privileged_in(&["edge"]).await, manifest(1)).await;
        assert_eq!(status, StatusCode::CREATED, "{codes:?}");

        let (status, codes) =
            create_codes_in(app_privileged_in(&["edge"]).await, manifest(2)).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
        assert_eq!(codes, ["deployment.autoscale.host_network_conflict"]);
    }

    #[tokio::test]
    async fn an_unsatisfiable_autoscale_policy_is_refused() {
        for autoscale in [
            json!({ "min": 0, "max": 3, "target_cpu": 70 }),
            json!({ "min": 3, "max": 2, "target_cpu": 70 }),
            json!({ "min": 1, "max": 3, "target_cpu": 100 }),
        ] {
            let (status, codes) = create_codes(json!({
                "runtime": "docker",
                "name": "web",
                "namespace": "ring",
                "image": "nginx:latest",
                "autoscale": autoscale
            }))
            .await;
            assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{autoscale}");
            assert_eq!(codes, ["deployment.autoscale.invalid"], "{autoscale}");
        }
    }

    #[tokio::test]
    async fn a_secret_volume_needs_a_source() {
        for source in [None, Some("")] {
            let mut volume = json!({
                "type": "secret",
                "destination": "/run/secrets/db",
                "driver": "local",
                "permission": "ro"
            });
            if let Some(source) = source {
                volume["source"] = json!(source);
            }
            let (status, codes) = create_codes(json!({
                "runtime": "docker",
                "name": "web",
                "namespace": "ring",
                "image": "nginx:latest",
                "volumes": [volume]
            }))
            .await;
            assert_eq!(
                status,
                StatusCode::UNPROCESSABLE_ENTITY,
                "source {source:?}: {codes:?}"
            );
        }
    }

    #[tokio::test]
    async fn replicas_default_to_one() {
        let app = new_test_app().await;
        let token = login(app.clone(), "admin", "changeme").await;
        let server = TestServer::new(app);

        let response: TestResponse = server
            .post("/deployments")
            .add_header("Authorization", format!("Bearer {}", token))
            .json(&json!({
                "runtime": "docker",
                "name": "web",
                "namespace": "ring",
                "image": "nginx:latest"
            }))
            .await;

        assert_eq!(response.status_code(), StatusCode::CREATED);
        let body: serde_json::Value = response.json();
        assert_eq!(body["replicas"], 1, "{body}");
    }

    #[tokio::test]
    async fn pat_limited_to_another_namespace_cannot_deploy_in_it() {
        let mut app = TestApp::admin().await;
        // Existing, so the refusal cannot come from the `namespaces:write`
        // check that guards creating it on the fly.
        app.namespace("tenant-b").await;
        app.act_as_pat(&["deployments:write"], &["tenant-a"]).await;
        app.post("/deployments")
            .json(&json!({
                "runtime": "docker",
                "namespace": "tenant-b",
                "name": "web",
                "image": "nginx:alpine"
            }))
            .await
            .assert_status_forbidden();

        let created: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM deployment WHERE namespace = 'tenant-b'")
                .fetch_one(&app.pool)
                .await
                .unwrap();
        assert_eq!(created, 0, "a refused deploy must not write");
    }

    /// A deployment reaching the host three ways: a privileged container,
    /// the host's network and a bind mount of the Docker socket.
    fn reaching_the_host(namespace: &str) -> serde_json::Value {
        json!({
            "runtime": "docker",
            "name": "agent",
            "namespace": namespace,
            "image": "alpine:3",
            "config": { "user": { "privileged": true } },
            "network": { "mode": "host" },
            "volumes": [{
                "type": "bind",
                "source": "/var/run/docker.sock",
                "destination": "/var/run/docker.sock",
                "driver": "local",
                "permission": "rw"
            }]
        })
    }

    #[tokio::test]
    async fn a_new_namespace_refuses_what_reaches_the_host() {
        let (pool, app) = new_test_app_with_pool().await;
        let (status, codes) = create_codes_in(app, reaching_the_host("tenant-a")).await;

        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
        assert_eq!(
            codes,
            [
                "deployment.config.user.privileged.forbidden",
                "deployment.network.mode.forbidden",
                "deployment.volumes.bind.forbidden",
            ]
        );
        // Refused before anything is stored, the namespace included.
        let namespace = crate::models::namespace::find_by_name(&pool, "tenant-a")
            .await
            .unwrap();
        assert!(namespace.is_none());
    }

    #[tokio::test]
    async fn a_privileged_namespace_admits_what_reaches_the_host() {
        let app = app_privileged_in(&["tenant-a"]).await;
        let (status, codes) = create_codes_in(app, reaching_the_host("tenant-a")).await;
        assert_eq!(status, StatusCode::CREATED, "{codes:?}");
    }

    #[tokio::test]
    async fn a_restricted_namespace_requires_a_non_root_user() {
        let app = TestApp::admin().await;
        app.namespace_at("tenant-a", SecurityLevel::Restricted)
            .await;
        let manifest = |user: serde_json::Value| {
            json!({
                "runtime": "docker",
                "name": "web",
                "namespace": "tenant-a",
                "image": "nginx:1.27",
                "config": { "user": user }
            })
        };

        let as_root = app
            .post("/deployments")
            .json(&manifest(json!({ "id": 0 })))
            .await;
        as_root.assert_status(StatusCode::UNPROCESSABLE_ENTITY);
        assert_eq!(
            as_root.json::<serde_json::Value>()["violations"][0]["code"],
            "deployment.config.user.id.root_forbidden"
        );

        app.post("/deployments")
            .json(&manifest(json!({ "id": 1000 })))
            .await
            .assert_status(StatusCode::CREATED);
    }

    #[tokio::test]
    async fn a_bind_under_an_allowed_host_path_is_admitted() {
        let mut configuration = crate::config::config::Config::default();
        configuration.server.admission.allowed_host_paths =
            vec!["/mnt/zerofs".to_string().try_into().unwrap()];
        let (_, app) = crate::api::server::tests::new_test_app_with_config(configuration).await;
        let manifest = |source: &str| {
            json!({
                "runtime": "docker",
                "name": "files",
                "namespace": "tenant-a",
                "image": "nginx:1.27",
                "volumes": [{
                    "type": "bind", "source": source, "destination": "/data",
                    "driver": "local", "permission": "rw"
                }]
            })
        };

        let (status, codes) =
            create_codes_in(app.clone(), manifest("/mnt/zerofs/acme/files")).await;
        assert_eq!(status, StatusCode::CREATED, "{codes:?}");

        let (status, codes) =
            create_codes_in(app, manifest("/mnt/zerofs/../../var/run/docker.sock")).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
        assert_eq!(codes, ["deployment.volumes.bind.forbidden"]);
    }

    /// A redeploy whose new row cannot be stored leaves the running deployment
    /// as it was, instead of deleted with nothing in its place.
    #[tokio::test]
    async fn a_failed_redeploy_keeps_the_deployment_it_was_replacing() {
        let (pool, app) = new_test_app_with_pool().await;
        let token = login(app.clone(), "admin", "changeme").await;
        let server = TestServer::new(app);
        let body = json!({"runtime": "docker", "name": "web", "namespace": "atomic", "image": "nginx:1.0"});
        let response = server
            .post("/deployments")
            .add_header("Authorization", format!("Bearer {}", token))
            .json(&body)
            .await;
        assert_eq!(response.status_code(), StatusCode::CREATED);
        let first_id = response.json::<serde_json::Value>()["id"]
            .as_str()
            .unwrap()
            .to_string();
        sqlx::query("UPDATE deployment SET status = 'running' WHERE id = ?")
            .bind(&first_id)
            .execute(&pool)
            .await
            .unwrap();
        sqlx::query(
            "CREATE TRIGGER refuse_insert BEFORE INSERT ON deployment \
             BEGIN SELECT RAISE(ABORT, 'injected'); END;",
        )
        .execute(&pool)
        .await
        .unwrap();

        let response = server
            .post("/deployments?force=true")
            .add_header("Authorization", format!("Bearer {}", token))
            .json(&body)
            .await;

        assert_ne!(response.status_code(), StatusCode::CREATED);
        let rows: Vec<(String, String)> = sqlx::query_as(
            "SELECT id, status FROM deployment WHERE namespace = 'atomic' AND name = 'web'",
        )
        .fetch_all(&pool)
        .await
        .unwrap();
        assert_eq!(rows, vec![(first_id, "running".to_string())]);
    }

    /// Two rolling redeploys of the same name sent at once cannot both take
    /// the same deployment as their parent.
    #[tokio::test]
    async fn concurrent_redeploys_leave_one_active_child() {
        use std::future::IntoFuture;
        let (pool, app) = new_test_app_with_pool().await;
        let token = login(app.clone(), "admin", "changeme").await;
        let server = TestServer::new(app);
        let body = |image: &str| {
            json!({"runtime": "docker", "name": "web", "namespace": "racing", "image": image,
                "health_checks": [{"type": "tcp", "port": 80, "interval": "10s", "timeout": "5s", "on_failure": "restart"}]})
        };
        let response = server
            .post("/deployments")
            .add_header("Authorization", format!("Bearer {}", token))
            .json(&body("nginx:1"))
            .await;
        assert_eq!(response.status_code(), StatusCode::CREATED);
        let first_id = response.json::<serde_json::Value>()["id"]
            .as_str()
            .unwrap()
            .to_string();
        sqlx::query("UPDATE deployment SET status = 'running' WHERE id = ?")
            .bind(&first_id)
            .execute(&pool)
            .await
            .unwrap();

        let a = server
            .post("/deployments")
            .add_header("Authorization", format!("Bearer {}", token))
            .json(&body("nginx:2"))
            .into_future();
        let b = server
            .post("/deployments")
            .add_header("Authorization", format!("Bearer {}", token))
            .json(&body("nginx:3"))
            .into_future();
        let (ra, rb) = tokio::join!(a, b);
        assert_eq!(ra.status_code(), StatusCode::CREATED);
        assert_eq!(rb.status_code(), StatusCode::CREATED);

        let children: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM deployment WHERE namespace = 'racing' AND name = 'web' \
             AND parent_id = ? AND status <> 'deleted'",
        )
        .bind(&first_id)
        .fetch_one(&pool)
        .await
        .unwrap();
        assert!(children <= 1, "{children} active children share one parent");
        let active: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM deployment WHERE namespace = 'racing' AND name = 'web' \
             AND status <> 'deleted'",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        assert!(active <= 2, "{active} active deployments for one name");
    }

    async fn post_deployment(
        server: &TestServer,
        token: &str,
        body: serde_json::Value,
    ) -> axum_test::TestResponse {
        server
            .post("/deployments")
            .add_header("Authorization", format!("Bearer {}", token))
            .json(&body)
            .await
    }

    fn violation_codes(response: &axum_test::TestResponse) -> Vec<String> {
        response.json::<serde_json::Value>()["violations"]
            .as_array()
            .map(|v| {
                v.iter()
                    .filter_map(|v| v["code"].as_str().map(str::to_string))
                    .collect()
            })
            .unwrap_or_default()
    }

    #[tokio::test]
    async fn a_replica_count_past_the_cap_is_refused() {
        let (_pool, app) = new_test_app_with_pool().await;
        let token = login(app.clone(), "admin", "changeme").await;
        let server = TestServer::new(app);

        let response = post_deployment(
            &server,
            &token,
            json!({"runtime": "docker", "name": "huge", "namespace": "caps", "image": "nginx", "replicas": 4294967295u64}),
        )
        .await;

        assert_eq!(response.status_code(), StatusCode::UNPROCESSABLE_ENTITY);
        assert!(violation_codes(&response).contains(&"deployment.replicas.too_many".to_string()));
    }

    fn tcp_check(timeout: &str) -> serde_json::Value {
        json!({"type": "tcp", "port": 80, "interval": "10s", "timeout": timeout, "on_failure": "alert"})
    }

    #[tokio::test]
    async fn health_checks_that_could_hold_the_scheduler_are_refused() {
        let (_pool, app) = new_test_app_with_pool().await;
        let token = login(app.clone(), "admin", "changeme").await;
        let server = TestServer::new(app);
        let with = |checks: Vec<serde_json::Value>| {
            json!({"runtime": "docker", "name": "web", "namespace": "probes", "image": "nginx",
                "health_checks": checks})
        };

        for (checks, code) in [
            (
                vec![tcp_check("1m")],
                "deployment.health_checks.timeout.invalid",
            ),
            (
                vec![tcp_check("0s")],
                "deployment.health_checks.timeout.invalid",
            ),
            (
                vec![tcp_check("61s")],
                "deployment.health_checks.timeouts_too_long",
            ),
            (
                vec![tcp_check("30s"), tcp_check("31s")],
                "deployment.health_checks.timeouts_too_long",
            ),
            (
                vec![tcp_check("1s"); 17],
                "deployment.health_checks.too_many",
            ),
        ] {
            let response = post_deployment(&server, &token, with(checks)).await;
            assert_eq!(response.status_code(), StatusCode::UNPROCESSABLE_ENTITY);
            assert!(
                violation_codes(&response).contains(&code.to_string()),
                "{code}: {}",
                response.text()
            );
        }

        let response = post_deployment(
            &server,
            &token,
            with(vec![
                tcp_check("30s"),
                tcp_check("29500ms"),
                tcp_check("500ms"),
            ]),
        )
        .await;
        assert_eq!(
            response.status_code(),
            StatusCode::CREATED,
            "{}",
            response.text()
        );
    }

    #[tokio::test]
    async fn names_the_runtimes_cannot_use_are_refused() {
        let (_pool, app) = new_test_app_with_pool().await;
        let token = login(app.clone(), "admin", "changeme").await;
        let server = TestServer::new(app);

        for (name, namespace, code) in [
            ("a/b c", "names", "deployment.name.invalid"),
            ("名前", "names", "deployment.name.invalid"),
            ("", "names", "deployment.name.invalid"),
            (&*"x".repeat(300), "names", "deployment.name.invalid"),
            ("web", "Ünï/../côde", "deployment.namespace.invalid"),
            ("web", "", "deployment.namespace.invalid"),
        ] {
            let response = post_deployment(
                &server,
                &token,
                json!({"runtime": "docker", "name": name, "namespace": namespace, "image": "nginx"}),
            )
            .await;
            assert_eq!(
                response.status_code(),
                StatusCode::UNPROCESSABLE_ENTITY,
                "{name:?} in {namespace:?}"
            );
            assert!(
                violation_codes(&response).contains(&code.to_string()),
                "{name:?}"
            );
        }

        // What Docker accepts stays accepted.
        let response = post_deployment(
            &server,
            &token,
            json!({"runtime": "docker", "name": "Web_1.api-v2", "namespace": "names", "image": "nginx"}),
        )
        .await;
        assert_eq!(response.status_code(), StatusCode::CREATED);
    }

    #[tokio::test]
    async fn a_host_port_another_deployment_publishes_is_refused() {
        let (_pool, app) = new_test_app_with_pool().await;
        let token = login(app.clone(), "admin", "changeme").await;
        let server = TestServer::new(app);
        let web = |name: &str, namespace: &str, host_ip: Option<&str>| {
            let mut port = json!({"published": 18080, "target": 80});
            if let Some(ip) = host_ip {
                port["host_ip"] = json!(ip);
            }
            json!({"runtime": "docker", "name": name, "namespace": namespace, "image": "nginx", "ports": [port]})
        };

        assert_eq!(
            post_deployment(&server, &token, web("web-a", "ports-a", None))
                .await
                .status_code(),
            StatusCode::CREATED
        );

        // Another deployment, even in another namespace: refused.
        let response = post_deployment(&server, &token, web("web-b", "ports-b", None)).await;
        assert_eq!(response.status_code(), StatusCode::UNPROCESSABLE_ENTITY);
        assert!(
            violation_codes(&response).contains(&"deployment.ports.published.in_use".to_string())
        );

        // A specific address overlaps 0.0.0.0.
        let response =
            post_deployment(&server, &token, web("web-c", "ports-b", Some("127.0.0.1"))).await;
        assert_eq!(response.status_code(), StatusCode::UNPROCESSABLE_ENTITY);

        // Redeploying the deployment that holds it is fine.
        assert_eq!(
            post_deployment(&server, &token, web("web-a", "ports-a", None))
                .await
                .status_code(),
            StatusCode::CREATED
        );
    }

    #[tokio::test]
    async fn the_same_port_on_two_distinct_addresses_is_allowed() {
        let (_pool, app) = new_test_app_with_pool().await;
        let token = login(app.clone(), "admin", "changeme").await;
        let server = TestServer::new(app);
        let on = |name: &str, ip: &str| {
            json!({"runtime": "docker", "name": name, "namespace": "two-ips", "image": "nginx",
                "ports": [{"published": 18081, "target": 80, "host_ip": ip}]})
        };
        assert_eq!(
            post_deployment(&server, &token, on("lo", "127.0.0.1"))
                .await
                .status_code(),
            StatusCode::CREATED
        );
        assert_eq!(
            post_deployment(&server, &token, on("lo2", "127.0.0.2"))
                .await
                .status_code(),
            StatusCode::CREATED
        );
    }

    #[tokio::test]
    async fn published_ports_are_accepted_on_containerd() {
        let (_pool, app) = new_test_app_with_pool().await;
        let token = login(app.clone(), "admin", "changeme").await;
        let server = TestServer::new(app);

        let response = server
            .post("/deployments")
            .add_header("Authorization", format!("Bearer {}", token))
            .json(
                &json!({"runtime": "containerd", "name": "web", "namespace": "ctrd",
                "image": "docker.io/library/nginx:alpine",
                "ports": [{"published": 8080, "target": 80}]}),
            )
            .await;

        assert_eq!(
            response.status_code(),
            StatusCode::CREATED,
            "{}",
            response.text()
        );
    }

    /// A test app with the `ring` namespace at the `privileged` level: a
    /// persistent disk reaches a host file, which lower levels refuse outside
    /// the allowed host paths.
    async fn persistent_app() -> (sqlx::SqlitePool, axum::Router) {
        let app = TestApp::anonymous().await;
        app.namespace_at("ring", SecurityLevel::Privileged).await;
        (app.pool.clone(), app.router())
    }

    async fn persistent_disk_response(
        server: &TestServer,
        token: &str,
        body: serde_json::Value,
    ) -> (StatusCode, Vec<String>, serde_json::Value) {
        let response: TestResponse = server
            .post("/deployments")
            .add_header("Authorization", format!("Bearer {}", token))
            .json(&body)
            .await;
        let status = response.status_code();
        let body: serde_json::Value = serde_json::from_str(&response.text()).unwrap_or_default();
        let codes = body["violations"]
            .as_array()
            .map(|v| {
                v.iter()
                    .map(|x| x["code"].as_str().unwrap_or_default().to_string())
                    .collect()
            })
            .unwrap_or_default();
        (status, codes, body)
    }

    fn persistent_vm(name: &str, image: &str) -> serde_json::Value {
        json!({
            "runtime": "cloud-hypervisor",
            "name": name,
            "namespace": "ring",
            "image": image,
            "config": { "persistent_disk": true }
        })
    }

    #[tokio::test]
    async fn create_accepts_a_persistent_disk_on_the_vm_runtimes_and_returns_it() {
        let (_, app) = persistent_app().await;
        let token = login(app.clone(), "admin", "changeme").await;
        let server = TestServer::new(app);

        let (status, codes, body) =
            persistent_disk_response(&server, &token, persistent_vm("vm", "/tmp/vm.raw")).await;
        assert_eq!(status, StatusCode::CREATED, "{codes:?}");
        assert_eq!(body["config"]["persistent_disk"], true);

        // Firecracker reads the image to rule out a squashfs: it exists.
        let dir = std::env::temp_dir().join(format!("ring-pdisk-fc-{}", Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let image = dir.join("fc.ext4");
        std::fs::write(&image, b"an ext4 image").unwrap();
        let mut firecracker = persistent_vm("fc", image.to_str().unwrap());
        firecracker["runtime"] = json!("firecracker");
        let (status, codes, _) = persistent_disk_response(&server, &token, firecracker).await;
        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(status, StatusCode::CREATED, "{codes:?}");
    }

    #[tokio::test]
    async fn create_rejects_a_persistent_disk_on_a_container_runtime() {
        let (_, app) = persistent_app().await;
        let token = login(app.clone(), "admin", "changeme").await;
        let server = TestServer::new(app);

        let mut body = persistent_vm("web", "nginx:1.25");
        body["runtime"] = json!("docker");
        let (status, codes, _) = persistent_disk_response(&server, &token, body).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
        assert!(
            codes.contains(&"deployment.config.persistent_disk.runtime_unsupported".to_string()),
            "{codes:?}"
        );
    }

    #[tokio::test]
    async fn create_rejects_a_persistent_disk_shared_by_replicas_or_autoscaled() {
        let (_, app) = persistent_app().await;
        let token = login(app.clone(), "admin", "changeme").await;
        let server = TestServer::new(app);

        let mut body = persistent_vm("vm", "/tmp/vm.raw");
        body["replicas"] = json!(2);
        body["autoscale"] = json!({"min": 1, "max": 3, "target_cpu": 70});
        let (status, codes, _) = persistent_disk_response(&server, &token, body).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
        assert!(
            codes.contains(&"deployment.replicas.persistent_disk_conflict".to_string()),
            "{codes:?}"
        );
        assert!(
            codes.contains(&"deployment.autoscale.persistent_disk_conflict".to_string()),
            "{codes:?}"
        );
    }

    #[tokio::test]
    async fn create_rejects_a_persistent_disk_another_deployment_boots_on() {
        let (_, app) = persistent_app().await;
        let token = login(app.clone(), "admin", "changeme").await;
        let server = TestServer::new(app);

        let (status, _, _) =
            persistent_disk_response(&server, &token, persistent_vm("first", "/tmp/shared.raw"))
                .await;
        assert_eq!(status, StatusCode::CREATED);

        let (status, codes, _) =
            persistent_disk_response(&server, &token, persistent_vm("second", "/tmp/shared.raw"))
                .await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
        assert!(
            codes.contains(&"deployment.image.persistent_disk_in_use".to_string()),
            "{codes:?}"
        );

        // Redeploying the holder itself is not a conflict.
        let (status, codes, _) =
            persistent_disk_response(&server, &token, persistent_vm("first", "/tmp/shared.raw"))
                .await;
        assert_eq!(status, StatusCode::CREATED, "{codes:?}");
    }

    #[tokio::test]
    async fn turning_persistent_disk_off_still_recreates_instead_of_rolling() {
        let (pool, app) = persistent_app().await;
        let token = login(app.clone(), "admin", "changeme").await;
        let server = TestServer::new(app);

        let mut body = persistent_vm("db", "/tmp/db-off.raw");
        body["health_checks"] = json!([{"type": "tcp", "port": 5432, "interval": "10s", "timeout": "5s", "on_failure": "restart"}]);
        let (status, codes, first) = persistent_disk_response(&server, &token, body.clone()).await;
        assert_eq!(status, StatusCode::CREATED, "{codes:?}");
        sqlx::query("UPDATE deployment SET status = 'running' WHERE id = ?")
            .bind(first["id"].as_str().unwrap())
            .execute(&pool)
            .await
            .unwrap();

        // The new version copies the image again: it must not boot while the
        // old VM still writes the disk.
        body["config"] = json!({});
        let (status, codes, second) = persistent_disk_response(&server, &token, body).await;
        assert_eq!(status, StatusCode::CREATED, "{codes:?}");
        assert!(second["parent_id"].is_null(), "must not roll: {second}");
    }

    #[tokio::test]
    async fn create_rejects_a_private_copy_of_a_disk_another_vm_boots_on() {
        let (_, app) = persistent_app().await;
        let token = login(app.clone(), "admin", "changeme").await;
        let server = TestServer::new(app);

        let (status, _, _) =
            persistent_disk_response(&server, &token, persistent_vm("db", "/tmp/live.raw")).await;
        assert_eq!(status, StatusCode::CREATED);

        // Copying the disk while the other VM writes it gives an inconsistent copy.
        let mut copy = persistent_vm("reader", "/tmp/live.raw");
        copy["config"] = json!({});
        let (status, codes, _) = persistent_disk_response(&server, &token, copy).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
        assert!(
            codes.contains(&"deployment.image.persistent_disk_in_use".to_string()),
            "{codes:?}"
        );
    }

    #[tokio::test]
    async fn create_rejects_another_name_for_a_disk_in_use() {
        let dir = std::env::temp_dir().join(format!("ring-pdisk-api-{}", Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let disk = dir.join("disk.raw");
        let alias = dir.join("alias.raw");
        std::fs::write(&disk, b"guest data").unwrap();
        std::fs::hard_link(&disk, &alias).unwrap();

        let (_, app) = persistent_app().await;
        let token = login(app.clone(), "admin", "changeme").await;
        let server = TestServer::new(app);
        let (status, _, _) = persistent_disk_response(
            &server,
            &token,
            persistent_vm("first", disk.to_str().unwrap()),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED);
        let (status, codes, _) = persistent_disk_response(
            &server,
            &token,
            persistent_vm("second", alias.to_str().unwrap()),
        )
        .await;
        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
        assert!(
            codes.contains(&"deployment.image.persistent_disk_in_use".to_string()),
            "{codes:?}"
        );
    }

    #[tokio::test]
    async fn create_rejects_a_squashfs_persistent_disk_on_firecracker() {
        let dir = std::env::temp_dir().join(format!("ring-pdisk-sqfs-{}", Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let image = dir.join("rootfs.squashfs");
        std::fs::write(&image, b"hsqs and the rest of a squashfs").unwrap();

        let (_, app) = persistent_app().await;
        let token = login(app.clone(), "admin", "changeme").await;
        let server = TestServer::new(app);
        let mut body = persistent_vm("fc", image.to_str().unwrap());
        body["runtime"] = json!("firecracker");
        let (status, codes, _) = persistent_disk_response(&server, &token, body).await;
        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
        assert!(
            codes.contains(&"deployment.image.persistent_disk_read_only".to_string()),
            "{codes:?}"
        );
    }

    /// The image of a namespace that may not use it is never read: the caller
    /// learns it is refused, not what the file holds.
    #[tokio::test]
    async fn an_image_a_namespace_may_not_use_is_not_probed() {
        let dir = std::env::temp_dir().join(format!("ring-sqfs-probe-{}", Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let image = dir.join("rootfs.squashfs");
        std::fs::write(&image, b"hsqs and the rest of a squashfs").unwrap();

        // `ring` is at the baseline level, and the image under no allowed path.
        let app = TestApp::anonymous().await;
        app.namespace_at("ring", SecurityLevel::Baseline).await;
        let app = app.router();
        let token = login(app.clone(), "admin", "changeme").await;
        let server = TestServer::new(app);
        let mut body = persistent_vm("fc", image.to_str().unwrap());
        body["runtime"] = json!("firecracker");
        body["config"]["cloud_init"] = json!({ "hostname": "fc" });
        let (status, codes, _) = persistent_disk_response(&server, &token, body).await;
        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
        assert_eq!(codes, vec!["deployment.image.forbidden".to_string()]);
    }

    #[tokio::test]
    async fn create_rejects_a_vm_image_outside_the_allowed_host_paths_of_a_baseline_namespace() {
        let app = new_test_app().await;
        let token = login(app.clone(), "admin", "changeme").await;
        let server = TestServer::new(app);
        let (status, codes, _) =
            persistent_disk_response(&server, &token, persistent_vm("vm", "/etc/shadow")).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
        assert!(
            codes.contains(&"deployment.image.forbidden".to_string()),
            "{codes:?}"
        );
    }

    #[tokio::test]
    async fn persistent_disk_forces_recreate_instead_of_rolling() {
        let (pool, app) = persistent_app().await;
        let token = login(app.clone(), "admin", "changeme").await;
        let server = TestServer::new(app);

        // Health checks and a single active deployment: rolling would apply,
        // but both VMs would boot on the same disk.
        let mut body = persistent_vm("db", "/tmp/db.raw");
        body["health_checks"] = json!([{"type": "tcp", "port": 5432, "interval": "10s", "timeout": "5s", "on_failure": "restart"}]);
        let (status, codes, first) = persistent_disk_response(&server, &token, body.clone()).await;
        assert_eq!(status, StatusCode::CREATED, "{codes:?}");
        let first_id = first["id"].as_str().unwrap().to_string();
        sqlx::query("UPDATE deployment SET status = 'running' WHERE id = ?")
            .bind(&first_id)
            .execute(&pool)
            .await
            .unwrap();

        let (status, codes, second) = persistent_disk_response(&server, &token, body).await;
        assert_eq!(status, StatusCode::CREATED, "{codes:?}");
        assert!(second["parent_id"].is_null(), "must not roll: {second}");

        let parent: serde_json::Value = server
            .get(&format!("/deployments/{}", first_id))
            .add_header("Authorization", format!("Bearer {}", token))
            .await
            .json();
        assert_eq!(parent["status"], "deleted");

        let event: (String,) = sqlx::query_as(
            "SELECT message FROM deployment_event WHERE deployment_id = ? AND reason = 'force_replace'",
        )
        .bind(second["id"].as_str().unwrap())
        .fetch_one(&pool)
        .await
        .expect("recreate event must be logged");
        assert!(
            event.0.contains("persistent disk"),
            "got message: {}",
            event.0
        );
    }

    fn vm_with_cloud_init(cloud_init: serde_json::Value) -> serde_json::Value {
        json!({
            "runtime": "cloud-hypervisor",
            "name": "vm",
            "namespace": "ring",
            "image": "/tmp/vm.raw",
            "config": { "cloud_init": cloud_init }
        })
    }

    const KEY: &str = "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIAsDohm682D6XIE6s8v9PslUB0zZRZ0hkPAf9DKgm+Nd admin@laptop";

    #[tokio::test]
    async fn create_accepts_cloud_init_access_on_a_vm_and_returns_it() {
        let app = app_privileged_in(&["ring"]).await;
        let token = login(app.clone(), "admin", "changeme").await;
        let server = TestServer::new(app);
        let cloud_init = json!({
            "hostname": "db-1.internal",
            "ssh_authorized_keys": [KEY],
            "users": [{ "name": "deploy", "ssh_authorized_keys": [KEY], "sudo": true }],
            "user_data": "#cloud-config\npackages: [htop]\n"
        });
        let (status, codes, body) =
            persistent_disk_response(&server, &token, vm_with_cloud_init(cloud_init.clone())).await;
        assert_eq!(status, StatusCode::CREATED, "{codes:?}");
        assert_eq!(body["config"]["cloud_init"], cloud_init);
    }

    /// The probe reads only the file admission allowed: a link swapped to a
    /// squashfs since admission is not read, gives its format away in no
    /// violation, and is still refused, so that a redeploy never replaces a
    /// working deployment with one that cannot boot.
    #[test]
    fn the_image_probe_reads_only_what_admission_allowed() {
        use crate::models::security_level::AdmittedImage;
        let dir = std::env::temp_dir().join(format!("ring-probe-{}", Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("allowed.ext4"), b"ext4").unwrap();
        std::fs::write(dir.join("other.squashfs"), b"hsqs").unwrap();
        let link = dir.join("vm.img");
        std::os::unix::fs::symlink(dir.join("other.squashfs"), &link).unwrap();
        let deployment: deployments::Deployment = serde_json::from_value(json!({
            "id": "d", "created_at": "", "updated_at": null, "status": "pending",
            "reason": null, "message": null, "restart_count": 0,
            "namespace": "ns", "name": "vm", "image": link.to_string_lossy(),
            "config": { "cloud_init": { "hostname": "vm" } },
            "runtime": "firecracker", "kind": "worker", "replicas": 1,
            "command": [], "labels": {}, "environment": {}, "volumes": "[]"
        }))
        .unwrap();

        let allowed = AdmittedImage::At(dir.join("allowed.ext4").canonicalize().unwrap());
        let mut violations = ViolationList::new();
        validate_image_content(&deployment, &allowed, &mut violations);
        let codes: Vec<_> = violations
            .violations
            .iter()
            .map(|v| v.code.clone())
            .collect();
        assert_eq!(codes, vec!["deployment.image.unavailable".to_string()]);

        let mut violations = ViolationList::new();
        validate_image_content(&deployment, &AdmittedImage::Any, &mut violations);
        assert!(
            !violations.is_empty(),
            "the squashfs is refused when it may be read"
        );
        std::fs::remove_dir_all(&dir).ok();
    }

    /// An image shorter than the squashfs magic number is simply not a
    /// squashfs: its header was read whole, and it is not refused as
    /// unavailable.
    #[test]
    fn an_image_shorter_than_the_magic_number_is_not_a_squashfs() {
        use crate::models::security_level::AdmittedImage;
        let dir = std::env::temp_dir().join(format!("ring-probe-{}", Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let image = dir.join("tiny.img");
        std::fs::write(&image, b"hs").unwrap();
        let deployment: deployments::Deployment = serde_json::from_value(json!({
            "id": "d", "created_at": "", "updated_at": null, "status": "pending",
            "reason": null, "message": null, "restart_count": 0,
            "namespace": "ns", "name": "vm", "image": image.to_string_lossy(),
            "config": { "cloud_init": { "hostname": "vm" } },
            "runtime": "firecracker", "kind": "worker", "replicas": 1,
            "command": [], "labels": {}, "environment": {}, "volumes": "[]"
        }))
        .unwrap();

        let mut violations = ViolationList::new();
        validate_image_content(&deployment, &AdmittedImage::Any, &mut violations);
        assert!(violations.is_empty());
        std::fs::remove_dir_all(&dir).ok();
    }

    fn vm_with_environment_units(units: serde_json::Value) -> serde_json::Value {
        json!({
            "runtime": "cloud-hypervisor",
            "name": "vm",
            "namespace": "ring",
            "image": "/tmp/vm.raw",
            "config": { "environment_units": units }
        })
    }

    #[tokio::test]
    async fn create_accepts_environment_units_on_a_vm_and_returns_them() {
        let app = app_privileged_in(&["ring"]).await;
        let token = login(app.clone(), "admin", "changeme").await;
        let server = TestServer::new(app);
        let units = json!(["app.service", "worker@1.service"]);
        let (status, codes, body) =
            persistent_disk_response(&server, &token, vm_with_environment_units(units.clone()))
                .await;
        assert_eq!(status, StatusCode::CREATED, "{codes:?}");
        assert_eq!(body["config"]["environment_units"], units);
    }

    #[tokio::test]
    async fn create_rejects_invalid_environment_units() {
        let app = app_privileged_in(&["ring"]).await;
        let token = login(app.clone(), "admin", "changeme").await;
        let server = TestServer::new(app);
        let mut container = vm_with_environment_units(json!(["app.service"]));
        container["runtime"] = json!("docker");
        container["image"] = json!("nginx:1.25");
        let cases = [
            (
                vm_with_environment_units(json!(["../../etc/app.service"])),
                "deployment.config.environment_units.invalid",
            ),
            (
                vm_with_environment_units(json!(["app.socket"])),
                "deployment.config.environment_units.invalid",
            ),
            (
                vm_with_environment_units(json!(["worker@.service"])),
                "deployment.config.environment_units.invalid",
            ),
            (
                vm_with_environment_units(json!(["worker-.service"])),
                "deployment.config.environment_units.invalid",
            ),
            (
                vm_with_environment_units(json!(["worker-@blue.service"])),
                "deployment.config.environment_units.invalid",
            ),
            (
                vm_with_environment_units(json!([format!("{}.service", "a".repeat(246))])),
                "deployment.config.environment_units.invalid",
            ),
            (
                vm_with_environment_units(json!(["app.service", "app.service"])),
                "deployment.config.environment_units.duplicate",
            ),
            (
                vm_with_environment_units(json!(
                    (0..33).map(|i| format!("s{i}.service")).collect::<Vec<_>>()
                )),
                "deployment.config.environment_units.too_many",
            ),
            (
                container,
                "deployment.config.environment_units.runtime_unsupported",
            ),
        ];
        for (body, code) in cases {
            let (status, codes, _) = persistent_disk_response(&server, &token, body).await;
            assert_eq!(
                status,
                StatusCode::UNPROCESSABLE_ENTITY,
                "{code}: {codes:?}"
            );
            assert!(codes.contains(&code.to_string()), "{code}: {codes:?}");
        }
    }

    #[tokio::test]
    async fn create_rejects_cloud_init_on_a_container_runtime() {
        let mut body = vm_with_cloud_init(json!({ "ssh_authorized_keys": [KEY] }));
        body["runtime"] = json!("docker");
        body["image"] = json!("nginx:1.25");
        let (status, codes) = create_codes(body).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
        assert!(
            codes.contains(&"deployment.config.cloud_init.runtime_unsupported".to_string()),
            "{codes:?}"
        );
    }

    #[tokio::test]
    async fn create_rejects_invalid_cloud_init_values() {
        let cases = [
            (
                json!({ "hostname": "bad_host!" }),
                "deployment.config.cloud_init.hostname.invalid",
            ),
            (
                json!({ "ssh_authorized_keys": [format!("{KEY}\nruncmd: [reboot]")] }),
                "deployment.config.cloud_init.ssh_authorized_keys.invalid",
            ),
            (
                json!({ "ssh_authorized_keys": ["not a key"] }),
                "deployment.config.cloud_init.ssh_authorized_keys.invalid",
            ),
            (
                json!({ "users": [{ "name": "root" }] }),
                "deployment.config.cloud_init.users.name.reserved",
            ),
            (
                json!({ "users": [{ "name": "default" }] }),
                "deployment.config.cloud_init.users.name.reserved",
            ),
            (
                json!({ "user_data": "#cloud-config\nmerge_how: replace\nruncmd: []\n" }),
                "deployment.config.cloud_init.user_data.merge_forbidden",
            ),
            (
                // Declared ed25519, encoded rsa.
                json!({ "ssh_authorized_keys": ["ssh-ed25519 AAAAB3NzaC1yc2EAAAADAQABAAABAQ== x"] }),
                "deployment.config.cloud_init.ssh_authorized_keys.invalid",
            ),
            (
                json!({ "ssh_authorized_keys": [format!("{KEY} tab\there")] }),
                "deployment.config.cloud_init.ssh_authorized_keys.invalid",
            ),
            (
                json!({ "users": [{ "name": "Bad User" }] }),
                "deployment.config.cloud_init.users.name.invalid",
            ),
            (
                json!({ "users": [{ "name": "deploy" }, { "name": "deploy" }] }),
                "deployment.config.cloud_init.users.name.duplicate",
            ),
            (
                json!({ "user_data": "packages: [htop]" }),
                "deployment.config.cloud_init.user_data.invalid",
            ),
            (
                json!({ "user_data": "#cloud-config\n- a list" }),
                "deployment.config.cloud_init.user_data.invalid",
            ),
            (
                json!({ "user_data": format!("#cloud-config\nx: \"{}\"", "a".repeat(17 * 1024)) }),
                "deployment.config.cloud_init.user_data.too_large",
            ),
        ];
        for (cloud_init, code) in cases {
            let (status, codes) = create_codes(vm_with_cloud_init(cloud_init.clone())).await;
            assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{cloud_init}");
            assert!(codes.contains(&code.to_string()), "{cloud_init}: {codes:?}");
        }
    }

    #[tokio::test]
    async fn create_rejects_a_named_volume_whose_name_climbs_out_of_its_directory() {
        for source in ["../../../etc", "a/b", "..", "UPPER"] {
            let (status, codes) = create_codes(json!({
                "runtime": "cloud-hypervisor",
                "name": "vm",
                "namespace": "ring",
                "image": "/tmp/vm.raw",
                "volumes": [{
                    "type": "volume", "source": source, "destination": "/data",
                    "driver": "local", "permission": "rw"
                }]
            }))
            .await;
            assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{source}");
            assert!(
                codes.iter().any(|c| c.contains("invalid_volume_name")),
                "{source}: {codes:?}"
            );
        }
    }

    #[tokio::test]
    async fn create_rejects_a_relative_or_control_character_destination() {
        for destination in ["data", "/data\nruncmd: [reboot]", "/da\u{0}ta"] {
            let (status, codes) = create_codes(json!({
                "runtime": "docker",
                "name": "app",
                "namespace": "ring",
                "image": "nginx:1.25",
                "volumes": [{
                    "type": "volume", "source": "data", "destination": destination,
                    "driver": "local", "permission": "rw"
                }]
            }))
            .await;
            assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{destination:?}");
            assert!(
                codes.iter().any(|c| c.contains("invalid_destination")),
                "{destination:?}: {codes:?}"
            );
        }
    }
}
