use crate::api::dto::deployment::DeploymentVolume;
use serde::{Deserialize, Serialize};
use sqlx::SqlitePool;
use std::collections::HashMap;
use std::fmt;
use std::str::FromStr;
use std::time::Duration;

/// Where a deployment is in its lifecycle.
///
/// Serialized as snake_case, on the wire and in the `deployment.status` column.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, utoipa::ToSchema)]
#[serde(rename_all = "snake_case")]
pub(crate) enum DeploymentStatus {
    /// Accepted, nothing started yet.
    Pending,
    /// Instances are starting, or held by the readiness gate.
    Progressing,
    /// The desired instances are up, and ready if readiness checks are declared.
    Running,
    /// The last attempt failed: waiting for the next one, on the backoff curve.
    BackingOff,
    /// A job that finished successfully. Terminal.
    Completed,
    /// A job past its `backoff_limit`, or a worker under
    /// `on_exhaustion = "fail"` past its `max_attempts`. Terminal.
    Failed,
    /// Marked for teardown.
    Deleted,
}

impl DeploymentStatus {
    /// Every variant, in declaration order. Used to emit a metric series per
    /// status even when its count is zero: a Prometheus series that vanishes
    /// between scrapes breaks the alerts written against it.
    pub(crate) const fn all() -> [DeploymentStatus; 7] {
        [
            Self::Pending,
            Self::Progressing,
            Self::Running,
            Self::BackingOff,
            Self::Completed,
            Self::Failed,
            Self::Deleted,
        ]
    }

    pub(crate) const fn as_str(self) -> &'static str {
        match self {
            Self::Pending => "pending",
            Self::Progressing => "progressing",
            Self::Running => "running",
            Self::BackingOff => "backing_off",
            Self::Completed => "completed",
            Self::Failed => "failed",
            Self::Deleted => "deleted",
        }
    }

    /// Whether the scheduler still reconciles a deployment in this status. Only
    /// a finished job and a deployment that gave up are left alone.
    pub(crate) const fn is_reconciled(self) -> bool {
        !matches!(self, Self::Completed | Self::Failed)
    }
}

impl fmt::Display for DeploymentStatus {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for DeploymentStatus {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::all()
            .into_iter()
            .find(|status| status.as_str() == s)
            .ok_or_else(|| format!("Unknown deployment status: {}", s))
    }
}

/// Why a deployment is backing off or failed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, utoipa::ToSchema)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Reason {
    /// Its instances keep ending.
    CrashLoop,
    /// A run of a job exited non-zero, or was killed by its health check.
    RunFailed,
    /// Its image cannot be pulled.
    ImagePull,
    /// The runtime rejects its spec, or its program cannot run.
    SpecRejected,
    /// A config it mounts is missing.
    ConfigMissing,
    /// The host does not have the memory it asks for.
    InsufficientResources,
    /// Its network could not be set up.
    Network,
    /// A file it needs could not be written.
    FileSystem,
    /// Its readiness checks never turned green before the deadline.
    ReadinessTimeout,
    /// Any other failure; `message` says which.
    Error,
}

impl Reason {
    /// Every variant, in declaration order.
    pub(crate) const fn all() -> [Reason; 10] {
        [
            Self::CrashLoop,
            Self::RunFailed,
            Self::ImagePull,
            Self::SpecRejected,
            Self::ConfigMissing,
            Self::InsufficientResources,
            Self::Network,
            Self::FileSystem,
            Self::ReadinessTimeout,
            Self::Error,
        ]
    }

    pub(crate) const fn as_str(self) -> &'static str {
        match self {
            Self::CrashLoop => "crash_loop",
            Self::RunFailed => "run_failed",
            Self::ImagePull => "image_pull",
            Self::SpecRejected => "spec_rejected",
            Self::ConfigMissing => "config_missing",
            Self::InsufficientResources => "insufficient_resources",
            Self::Network => "network",
            Self::FileSystem => "file_system",
            Self::ReadinessTimeout => "readiness_timeout",
            Self::Error => "error",
        }
    }
}

impl fmt::Display for Reason {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for Reason {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::all()
            .into_iter()
            .find(|reason| reason.as_str() == s)
            .ok_or_else(|| format!("Unknown deployment reason: {}", s))
    }
}

#[cfg(test)]
mod status_reason_tests {
    use super::{DeploymentStatus, Reason};
    use std::str::FromStr;

    /// Display, FromStr and serde must agree on every variant: the column, the
    /// filters and the JSON API all go through one of them.
    #[test]
    fn every_status_round_trips() {
        for status in DeploymentStatus::all() {
            let txt = status.to_string();
            assert_eq!(DeploymentStatus::from_str(&txt), Ok(status));
            assert_eq!(
                serde_json::to_string(&status).unwrap(),
                format!("\"{txt}\"")
            );
        }
    }

    #[test]
    fn every_reason_round_trips() {
        for reason in Reason::all() {
            let txt = reason.to_string();
            assert_eq!(Reason::from_str(&txt), Ok(reason));
            assert_eq!(
                serde_json::to_string(&reason).unwrap(),
                format!("\"{txt}\"")
            );
        }
    }

    #[test]
    fn finished_deployments_are_not_reconciled() {
        let left_alone: Vec<DeploymentStatus> = DeploymentStatus::all()
            .into_iter()
            .filter(|p| !p.is_reconciled())
            .collect();
        assert_eq!(
            left_alone,
            [DeploymentStatus::Completed, DeploymentStatus::Failed]
        );
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, utoipa::ToSchema)]
pub(crate) struct UserConfig {
    pub id: Option<u32>,
    pub group: Option<u32>,
    pub privileged: Option<bool>,
}

#[derive(Serialize, Deserialize, Clone, Debug, utoipa::ToSchema)]
pub(crate) struct DeploymentConfig {
    #[serde(default = "default_image_pull_policy")]
    pub(crate) image_pull_policy: String,
    pub(crate) server: Option<String>,
    pub(crate) username: Option<String>,
    /// Write-only: stored to pull the image, never returned.
    #[schema(write_only)]
    pub(crate) password: Option<String>,
    pub(crate) user: Option<UserConfig>,
    /// Resolve registry credentials from the host's Docker config
    /// (`~/.docker/config.json`) instead of inline `server`, `username` and
    /// `password`. The server must also allow it with `use_host_registry_auth`.
    /// Omitted from responses when `false`.
    // Skipped when `false` so existing config payloads keep their
    // byte-for-byte shape (no DB migration, no API surface change).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub(crate) use_host_auth: bool,
    /// Name of a `Secret` of the same namespace holding registry credentials
    /// as a Docker `config.json` (`dockerconfigjson`). Ring reads it when it
    /// pulls the image, so the credentials never appear in the manifest or the
    /// API. Excludes inline credentials and `use_host_auth`.
    // The scheduler decrypts it and fills `server`/`username`/`password`
    // before the runtime pulls, so they are not in the database either.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) image_pull_secret: Option<String>,
    /// Seconds an instance is given to exit after the stop signal before it is
    /// killed. Absent leaves the runtime's default (10s), which a database
    /// flushing to disk can exceed: killed mid-shutdown, it restarts on a data
    /// directory that was not closed cleanly.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) stop_timeout: Option<u32>,
    /// Age after which Ring replaces an instance, one at a time, e.g. `"24h"`.
    /// For processes that leak without ever failing a health check. Absent,
    /// instances run until they stop on their own.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) restart_interval: Option<String>,
    /// VM runtimes only: the `block` volume of the namespace the VM boots on,
    /// instead of a private copy of `image`. The first boot fills the volume
    /// with `image`, grown to the volume's `size`; every later one boots on
    /// the volume as the guest left it, so its writes survive a stop, a crash
    /// or a redeploy. One instance at a time can use the volume.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) boot_volume: Option<String>,
    /// The setting `boot_volume` replaced, read only to refuse it: a
    /// deployment stored with it would otherwise boot on a private copy of its
    /// image and lose what the guest writes. Never written nor documented.
    #[serde(default, skip_serializing)]
    #[schema(ignore)]
    pub(crate) persistent_disk: Option<serde_json::Value>,
    /// VM runtimes only: what cloud-init sets up in the guest besides the
    /// environment, mounts and network Ring configures (hostname, users, SSH
    /// keys, a cloud-config of the user's own).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) cloud_init: Option<CloudInitConfig>,
    /// VM runtimes only: the systemd services of the guest that get the
    /// deployment's environment, secrets included, e.g. `["app.service"]`.
    /// Other services get none of it, so an unprivileged daemon of the image
    /// does not read the secrets from its own environment.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(crate) environment_units: Vec<String>,
}

/// Most services `config.environment_units` may name.
pub(crate) const MAX_ENVIRONMENT_UNITS: usize = 32;

/// Whether `name` is a systemd service unit name, which Ring turns into the
/// directory `/etc/systemd/system/<name>.d/` of the guest: ASCII letters,
/// digits and `:_.@-\\`, ending in `.service`, at most 253 bytes so `<name>.d`
/// is a valid file name. A template (`x@.service`), a stem ending in `-`
/// (`x-.service`) or an instance whose template part ends in `-`
/// (`x-@a.service`) is refused: systemd applies their drop-ins to every
/// instance of the template, or to every service whose name starts with `x-`,
/// which would hand the environment to services nobody listed.
pub(crate) fn is_service_unit(name: &str) -> bool {
    let Some(stem) = name.strip_suffix(".service") else {
        return false;
    };
    name.len() <= 253
        && !stem.is_empty()
        && !stem.starts_with(['.', '-'])
        && !stem.ends_with(['@', '-'])
        && !stem
            .split_once('@')
            .is_some_and(|(prefix, _)| prefix.ends_with('-'))
        && stem
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b":_.@-\\".contains(&b))
}

/// `config.cloud_init` of a VM deployment.
#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq, utoipa::ToSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct CloudInitConfig {
    /// The guest's hostname. Defaults to the instance id.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) hostname: Option<String>,
    /// Public keys allowed to log in as the image's default user (`ubuntu`,
    /// `debian`, ...).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(crate) ssh_authorized_keys: Vec<String>,
    /// Users to create, next to the image's default user.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(crate) users: Vec<CloudInitUser>,
    /// A `#cloud-config` document merged after the one Ring generates: it can
    /// add list entries and keys Ring does not set, not override Ring's.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) user_data: Option<String>,
}

/// A user cloud-init creates in the guest. Its password is locked: it logs in
/// with its SSH keys.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, utoipa::ToSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct CloudInitUser {
    pub(crate) name: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(crate) ssh_authorized_keys: Vec<String>,
    /// Passwordless sudo.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub(crate) sudo: bool,
}

/// Shortest `restart_interval` accepted: anything tighter is a restart loop
/// rather than a maintenance schedule.
pub(crate) const MIN_RESTART_INTERVAL: Duration = Duration::from_secs(5 * 60);

/// Longest interval accepted. Past it a delay is no longer something to wait
/// for, and a retry scheduled that far out would not fit a date.
pub(crate) const MAX_INTERVAL: Duration = Duration::from_secs(365 * 24 * 60 * 60);

/// Parse an interval written as a sequence of `<number><unit>` with the units
/// `s`, `m`, `h` and `d`, e.g. `"30m"`, `"24h"` or `"1h30m"`, up to
/// `MAX_INTERVAL`.
pub(crate) fn parse_interval(value: &str) -> Result<Duration, String> {
    let invalid = || {
        format!(
            "'{}' is not a valid interval (expected e.g. \"30m\", \"24h\" or \"1h30m\")",
            value
        )
    };

    let mut total = Duration::ZERO;
    let mut digits = String::new();
    for c in value.chars() {
        if c.is_ascii_digit() {
            digits.push(c);
            continue;
        }
        let unit = match c {
            's' => 1,
            'm' => 60,
            'h' => 60 * 60,
            'd' => 24 * 60 * 60,
            _ => return Err(invalid()),
        };
        let amount: u64 = digits.parse().map_err(|_| invalid())?;
        digits.clear();
        total = amount
            .checked_mul(unit)
            .and_then(|secs| total.checked_add(Duration::from_secs(secs)))
            .ok_or_else(invalid)?;
    }
    if !digits.is_empty() || total.is_zero() {
        return Err(invalid());
    }
    if total > MAX_INTERVAL {
        return Err(format!(
            "'{}' is longer than the 365d an interval may last",
            value
        ));
    }
    Ok(total)
}

/// Transport protocol for a published port. TCP is the default, preserving the
/// shape of manifests written before UDP forwarding existed.
#[derive(
    Serialize, Deserialize, Debug, Clone, Copy, PartialEq, Eq, Hash, Default, utoipa::ToSchema,
)]
#[serde(rename_all = "lowercase")]
pub(crate) enum PortProtocol {
    #[default]
    Tcp,
    Udp,
}

impl PortProtocol {
    pub(crate) fn as_str(&self) -> &'static str {
        match self {
            PortProtocol::Tcp => "tcp",
            PortProtocol::Udp => "udp",
        }
    }
}

#[derive(Serialize, Deserialize, Debug, Clone, utoipa::ToSchema)]
pub(crate) struct DeploymentPort {
    pub(crate) published: u16,
    pub(crate) target: u16,
    /// Host interface to bind the published port on. Defaults to `0.0.0.0`
    /// (all interfaces) when omitted, preserving prior behavior. Set to
    /// `127.0.0.1` to expose the port on loopback only.
    #[serde(default)]
    pub(crate) host_ip: Option<String>,
    /// Transport protocol (`tcp` by default, or `udp`).
    #[serde(default)]
    pub(crate) protocol: PortProtocol,
}

#[derive(Serialize, Deserialize, Debug, Clone, Copy, PartialEq, Eq, Default, utoipa::ToSchema)]
#[serde(rename_all = "lowercase")]
pub(crate) enum NetworkMode {
    #[default]
    Bridge,
    Host,
}

impl NetworkMode {
    pub(crate) fn as_str(&self) -> &'static str {
        match self {
            Self::Bridge => "bridge",
            Self::Host => "host",
        }
    }
}

impl std::str::FromStr for NetworkMode {
    type Err = String;

    fn from_str(s: &str) -> std::result::Result<Self, Self::Err> {
        match s {
            "bridge" => Ok(Self::Bridge),
            "host" => Ok(Self::Host),
            other => Err(format!("Unknown network mode: {}", other)),
        }
    }
}

#[derive(Serialize, Deserialize, Debug, Clone, Default, utoipa::ToSchema)]
pub(crate) struct NetworkConfig {
    #[serde(default)]
    pub(crate) mode: NetworkMode,
}

pub(crate) fn default_image_pull_policy() -> String {
    "Always".to_string()
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, utoipa::ToSchema)]
#[serde(untagged)]
pub(crate) enum EnvValue {
    Plain(String),
    SecretRef {
        #[serde(rename = "secretRef")]
        secret_ref: String,
    },
}

#[derive(Serialize, Deserialize, Debug, Clone, Default, utoipa::ToSchema)]
pub(crate) struct ResourceSpec {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) cpu: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) memory: Option<String>,
}

#[derive(Serialize, Deserialize, Debug, Clone, Default, utoipa::ToSchema)]
pub(crate) struct Resource {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) limits: Option<ResourceSpec>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) requests: Option<ResourceSpec>,
}

/// Horizontal autoscaling policy for a deployment.
///
/// Only CPU for now. Memory is deliberately left out: long-running runtimes
/// (JVM, Node) commonly hold on to memory they no longer use, so a memory-based
/// rule scales up and never back down, and `memory_limit_bytes` is 0 when no
/// limit is configured, which makes a percentage meaningless. Adding
/// `target_memory` later is a backward-compatible addition to this struct.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, utoipa::ToSchema)]
pub(crate) struct Autoscale {
    /// Never scale below this. Must be >= 1: scaling to zero is a different
    /// feature (it needs a wake-up path, which Ring has no way to trigger).
    pub(crate) min: u32,
    /// Never scale above this. The ceiling matters on a single node, where
    /// instances share one machine's CPU.
    pub(crate) max: u32,
    /// Average CPU percentage across the deployment's instances that the
    /// autoscaler aims to hold, e.g. 70.
    pub(crate) target_cpu: f64,
}

impl Autoscale {
    /// Reject policies that cannot be satisfied. Returns the reason so the API
    /// can report it verbatim.
    pub(crate) fn validate(&self) -> Result<(), String> {
        if self.min < 1 {
            return Err("autoscale.min must be at least 1".to_string());
        }
        if self.max < self.min {
            return Err(format!(
                "autoscale.max ({}) must be greater than or equal to autoscale.min ({})",
                self.max, self.min
            ));
        }
        if !(self.target_cpu.is_finite() && self.target_cpu > 0.0 && self.target_cpu < 100.0) {
            return Err("autoscale.target_cpu must be between 0 and 100 (exclusive)".to_string());
        }
        Ok(())
    }

    /// Clamp a replica count into the policy's bounds.
    pub(crate) fn clamp(&self, replicas: u32) -> u32 {
        replicas.clamp(self.min, self.max)
    }
}

pub(crate) fn parse_cpu_string(s: &str) -> Result<i64, String> {
    let s = s.trim();

    if let Some(stripped) = s.strip_suffix('m') {
        let millis: f64 = stripped
            .parse()
            .map_err(|_| format!("Invalid CPU millicores value: {}", s))?;
        return Ok((millis * 1_000_000.0) as i64);
    }

    let cores: f64 = s.parse().map_err(|_| format!("Invalid CPU value: {}", s))?;
    Ok((cores * 1_000_000_000.0) as i64)
}

pub(crate) fn parse_memory_string(s: &str) -> Result<i64, String> {
    let s = s.trim();

    if let Ok(bytes) = s.parse::<i64>() {
        return Ok(bytes);
    }

    let (suffix, multiplier): (&str, i64) = if s.ends_with("Ti") {
        ("Ti", 1024i64 * 1024 * 1024 * 1024)
    } else if s.ends_with("Gi") {
        ("Gi", 1024i64 * 1024 * 1024)
    } else if s.ends_with("Mi") {
        ("Mi", 1024i64 * 1024)
    } else if s.ends_with("Ki") {
        ("Ki", 1024i64)
    } else if s.ends_with('T') {
        ("T", 1_000_000_000_000i64)
    } else if s.ends_with('G') {
        ("G", 1_000_000_000i64)
    } else if s.ends_with('M') {
        ("M", 1_000_000i64)
    } else if s.ends_with('K') {
        ("K", 1_000i64)
    } else {
        return Err(format!("Invalid memory format: {}", s));
    };

    let num_str = &s[..s.len() - suffix.len()];
    let value: f64 = num_str
        .parse()
        .map_err(|_| format!("Invalid numeric value in memory string: {}", s))?;

    Ok((value * multiplier as f64) as i64)
}

/// The `restart` block of a manifest: how this deployment is restarted, key by
/// key over the server's `[server.restart]`. Durations take `s`, `m`, `h` and
/// `d` units, like the server section.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq, Default, utoipa::ToSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct RestartSpec {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) base: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) cap: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) stable_after: Option<String>,
    /// Workers only: `"backoff"` or `"fail"`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) on_exhaustion: Option<String>,
    /// Workers only, read when `on_exhaustion` is `"fail"`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) max_attempts: Option<u32>,
    /// Jobs only: how many times a run that exited non-zero is run again.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) backoff_limit: Option<u32>,
}

impl RestartSpec {
    /// The policy for this deployment: `server` with this block's keys over
    /// it, validated as a whole.
    pub(crate) fn resolve(
        &self,
        server: &crate::scheduler::restart::RestartPolicy,
    ) -> Result<crate::scheduler::restart::RestartPolicy, String> {
        let duration = |key: &str, value: &Option<String>| {
            value
                .as_deref()
                .map(|v| parse_interval(v).map_err(|e| format!("restart.{key}: {e}")))
                .transpose()
        };
        let overrides = crate::scheduler::restart::RestartOverride {
            base: duration("base", &self.base)?,
            cap: duration("cap", &self.cap)?,
            stable_after: duration("stable_after", &self.stable_after)?,
            on_exhaustion: self
                .on_exhaustion
                .as_deref()
                .map(|v| v.parse().map_err(|e| format!("restart.on_exhaustion: {e}")))
                .transpose()?,
            max_attempts: self.max_attempts,
        };
        server.with_override(&overrides).map_err(|e| e.to_string())
    }
}

#[derive(Serialize, Deserialize, Debug, Clone)]
pub(crate) struct Deployment {
    pub(crate) id: String,
    pub(crate) created_at: String,
    pub(crate) updated_at: Option<String>,
    pub(crate) status: DeploymentStatus,
    /// Why the deployment is in its status: set when backing off or failed.
    pub(crate) reason: Option<Reason>,
    /// Human-readable detail for `reason`.
    pub(crate) message: Option<String>,
    pub(crate) restart_count: u32,
    pub(crate) namespace: String,
    pub(crate) name: String,
    pub(crate) image: String,
    pub(crate) config: Option<DeploymentConfig>,
    pub(crate) runtime: String,
    pub(crate) kind: String,
    pub(crate) replicas: u32,
    pub(crate) command: Vec<String>,
    #[serde(skip_serializing_if = "Vec::is_empty", default)]
    pub(crate) instances: Vec<String>,
    pub(crate) labels: HashMap<String, String>,
    pub(crate) environment: HashMap<String, EnvValue>,
    pub(crate) volumes: String,
    #[serde(skip_serializing_if = "Vec::is_empty", default)]
    pub(crate) health_checks: Vec<crate::models::health_check::HealthCheck>,
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub(crate) resources: Option<Resource>,
    /// Autoscaling policy, `None` when the deployment holds a fixed count.
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub(crate) autoscale: Option<Autoscale>,
    /// The autoscaler's current decision. `None` until it has made one, in
    /// which case [`Deployment::target_replicas`] falls back to `replicas`.
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub(crate) desired_replicas: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub(crate) image_digest: Option<String>,
    #[serde(skip_serializing_if = "Vec::is_empty", default)]
    pub(crate) ports: Vec<DeploymentPort>,
    #[serde(skip_serializing_if = "Vec::is_empty", default)]
    #[serde(skip_deserializing)]
    pub(crate) pending_events: Vec<crate::models::deployment_event::DeploymentEvent>,
    /// Ended instances of a finished job to retire once its status is stored:
    /// retired first, a crash before the write would leave nothing saying the
    /// job ran, and it would be run again. Never stored.
    #[serde(skip)]
    pub(crate) pending_retire: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub(crate) parent_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub(crate) network: Option<NetworkConfig>,
    /// The manifest's `restart` block, `None` when it has none.
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub(crate) restart: Option<RestartSpec>,
    /// Why some instances are not running while others serve: the last crash
    /// or refused start that left the deployment in its status. `None` once it has all
    /// its instances, and while backing off or failed (`reason` says why).
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub(crate) waiting: Option<Waiting>,
    /// What admission lets a VM boot on, set by the scheduler before a start.
    /// Never stored nor returned.
    #[serde(skip)]
    pub(crate) admitted_image: crate::models::security_level::AdmittedImage,
    /// The size in bytes of the boot volume (`config.boot_volume`), as its
    /// volume declares it, set by the scheduler before a start. `None` keeps
    /// the size of the image the volume is filled with. Never stored nor
    /// returned.
    #[serde(skip)]
    pub(crate) boot_volume_size: Option<u64>,
}

/// The last crash or refused start of a deployment that still has instances
/// serving.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
pub(crate) struct Waiting {
    pub(crate) reason: Reason,
    pub(crate) message: String,
}

/// The status of a deployment with its reason: what a change is announced on.
/// The message is left out, since its wording varies without the state
/// changing.
pub(crate) type Condition = (DeploymentStatus, Option<Reason>);

/// Where a deployment stood before a change: its condition and the message
/// that went with it, to describe the failure it is leaving, and the columns
/// [`update`] writes, to skip a write that would change nothing.
#[derive(Clone, Debug)]
pub(crate) struct Snapshot {
    pub(crate) condition: Condition,
    pub(crate) message: Option<String>,
    pub(crate) stored: Stored,
}

/// The columns [`update`] writes, and nothing else: comparing two of them says
/// whether the write would change the row.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Stored {
    pub(crate) status: DeploymentStatus,
    pub(crate) reason: Option<Reason>,
    pub(crate) message: Option<String>,
    pub(crate) image_digest: Option<String>,
    pub(crate) parent_id: Option<String>,
    pub(crate) waiting: Option<Waiting>,
}

impl Deployment {
    /// The volume the VM boots on, `config.boot_volume`, if it has one.
    pub(crate) fn boot_volume(&self) -> Option<&str> {
        self.config.as_ref().and_then(|c| c.boot_volume.as_deref())
    }

    /// Move to `status`, which carries no reason.
    pub(crate) fn set_status(&mut self, status: DeploymentStatus) {
        self.status = status;
        self.reason = None;
        self.message = None;
        // Only a deployment with instances to start can be waiting for one:
        // a deleted (a health check stopping it), completed or pending one
        // must not carry an earlier refusal along.
        if !matches!(
            status,
            DeploymentStatus::Running | DeploymentStatus::Progressing
        ) {
            self.waiting = None;
        }
    }

    /// The last attempt failed for `reason`: wait for the next one.
    pub(crate) fn back_off(&mut self, reason: Reason, message: impl Into<String>) {
        self.waiting = None;
        self.status = DeploymentStatus::BackingOff;
        self.reason = Some(reason);
        self.message = Some(message.into());
    }

    /// Give up for good, for `reason`.
    pub(crate) fn fail(&mut self, reason: Reason, message: impl Into<String>) {
        self.waiting = None;
        self.status = DeploymentStatus::Failed;
        self.reason = Some(reason);
        self.message = Some(message.into());
    }

    pub(crate) fn condition(&self) -> Condition {
        (self.status, self.reason)
    }

    pub(crate) fn snapshot(&self) -> Snapshot {
        Snapshot {
            condition: self.condition(),
            message: self.message.clone(),
            stored: self.stored(),
        }
    }

    pub(crate) fn stored(&self) -> Stored {
        Stored {
            status: self.status,
            reason: self.reason,
            message: self.message.clone(),
            image_digest: self.image_digest.clone(),
            parent_id: self.parent_id.clone(),
            waiting: self.waiting.clone(),
        }
    }
}

impl Deployment {
    /// The restart policy for this deployment, or the server's when its
    /// `restart` block no longer validates (it did when it was applied).
    pub(crate) fn restart_policy(
        &self,
        server: &crate::scheduler::restart::RestartPolicy,
    ) -> crate::scheduler::restart::RestartPolicy {
        match &self.restart {
            Some(spec) => spec.resolve(server).unwrap_or_else(|e| {
                warn!(
                    "Invalid restart block on deployment {}: {} — using the server policy",
                    self.id, e
                );
                *server
            }),
            None => *server,
        }
    }

    /// How this deployment is run, for the restart policy.
    pub(crate) fn workload_kind(&self) -> crate::scheduler::restart::WorkloadKind {
        use crate::scheduler::restart::{DEFAULT_BACKOFF_LIMIT, WorkloadKind};
        if self.kind == "job" {
            WorkloadKind::Job {
                backoff_limit: self
                    .restart
                    .as_ref()
                    .and_then(|r| r.backoff_limit)
                    .unwrap_or(DEFAULT_BACKOFF_LIMIT),
            }
        } else {
            WorkloadKind::Worker
        }
    }
}

impl Deployment {
    pub fn emit_event(
        &mut self,
        level: &str,
        message: String,
        component: &str,
        reason: Option<&str>,
    ) {
        let event = crate::models::deployment_event::DeploymentEvent::new(
            self.id.clone(),
            level,
            message,
            component,
            reason,
        );
        self.pending_events.push(event);
    }

    /// How many instances this deployment should currently be running.
    ///
    /// This is what the runtimes reconcile against, NOT `replicas`. When the
    /// deployment is autoscaled, the autoscaler's decision wins; otherwise the
    /// declared count does. `replicas` therefore keeps meaning "what the
    /// manifest asked for" and stays untouched by the scheduler.
    ///
    /// The decision is re-clamped here rather than trusted: a policy edited to
    /// a narrower range (say max lowered from 10 to 4) must take effect on the
    /// next tick, not once the autoscaler happens to write a new value.
    pub(crate) fn target_replicas(&self) -> u32 {
        match (&self.autoscale, self.desired_replicas) {
            (Some(policy), Some(desired)) => policy.clamp(desired),
            (Some(policy), None) => policy.clamp(self.replicas),
            (None, _) => self.replicas,
        }
    }
}

#[derive(sqlx::FromRow)]
struct DeploymentRow {
    id: String,
    created_at: String,
    updated_at: Option<String>,
    status: String,
    reason: Option<String>,
    message: Option<String>,
    restart_count: i32,
    namespace: String,
    name: String,
    image: String,
    command: String,
    config: Option<String>,
    runtime: String,
    kind: String,
    replicas: i32,
    labels: String,
    environment: String,
    volumes: String,
    health_checks: Option<String>,
    resources: Option<String>,
    autoscale: Option<String>,
    desired_replicas: Option<i32>,
    image_digest: Option<String>,
    parent_id: Option<String>,
    ports: Option<String>,
    network_mode: Option<String>,
    restart: Option<String>,
    waiting_reason: Option<String>,
    waiting_message: Option<String>,
}

fn parse_environment(json_str: &str, deployment_id: &str) -> HashMap<String, EnvValue> {
    // Try new format first (HashMap<String, EnvValue>)
    if let Ok(env) = serde_json::from_str::<HashMap<String, EnvValue>>(json_str) {
        return env;
    }

    // Fallback to old format (HashMap<String, String>) for backwards compatibility
    match serde_json::from_str::<HashMap<String, String>>(json_str) {
        Ok(old_format) => old_format
            .into_iter()
            .map(|(k, v)| (k, EnvValue::Plain(v)))
            .collect(),
        Err(e) => {
            warn!(
                "Failed to deserialize environment for deployment {}: {}",
                deployment_id, e
            );
            HashMap::new()
        }
    }
}

impl From<DeploymentRow> for Deployment {
    fn from(row: DeploymentRow) -> Self {
        let id = row.id;
        Deployment {
            admitted_image: Default::default(),
            boot_volume_size: None,
            id: id.clone(),
            created_at: row.created_at,
            updated_at: row.updated_at,
            // An unknown status is reconciled: losing a deployment from the
            // loop would be worse than one extra pass.
            status: row.status.parse().unwrap_or(DeploymentStatus::Progressing),
            reason: row.reason.and_then(|r| r.parse().ok()),
            message: row.message,
            restart_count: row.restart_count as u32,
            namespace: row.namespace,
            name: row.name,
            image: row.image,
            config: row.config.and_then(|c| serde_json::from_str(&c).ok()),
            runtime: row.runtime,
            kind: row.kind,
            replicas: row.replicas as u32,
            command: serde_json::from_str(&row.command).unwrap_or_else(|e| {
                warn!("Failed to deserialize command for deployment {}: {}", id, e);
                Vec::new()
            }),
            instances: vec![],
            labels: serde_json::from_str(&row.labels).unwrap_or_else(|e| {
                warn!("Failed to deserialize labels for deployment {}: {}", id, e);
                HashMap::new()
            }),
            environment: parse_environment(&row.environment, &id),
            volumes: row.volumes,
            health_checks: row
                .health_checks
                .filter(|s| !s.is_empty())
                .map(|s| {
                    serde_json::from_str(&s).unwrap_or_else(|e| {
                        warn!(
                            "Failed to deserialize health_checks for deployment {}: {}",
                            id, e
                        );
                        Vec::new()
                    })
                })
                .unwrap_or_default(),
            resources: row
                .resources
                .filter(|s| !s.is_empty())
                .and_then(|s| serde_json::from_str(&s).ok()),
            autoscale: row
                .autoscale
                .filter(|s| !s.is_empty())
                .and_then(|s| {
                    serde_json::from_str(&s)
                        .map_err(|e| {
                            warn!(
                                "Failed to deserialize autoscale for deployment {}: {} — treating it as not autoscaled",
                                id, e
                            );
                            e
                        })
                        .ok()
                }),
            desired_replicas: row.desired_replicas.and_then(|n| u32::try_from(n).ok()),
            image_digest: row.image_digest,
            ports: row
                .ports
                .filter(|s| !s.is_empty())
                .map(|s| {
                    serde_json::from_str(&s).unwrap_or_else(|e| {
                        warn!("Failed to deserialize ports for deployment {}: {}", id, e);
                        Vec::new()
                    })
                })
                .unwrap_or_default(),
            pending_events: vec![],
            pending_retire: vec![],
            waiting: row
                .waiting_reason
                .and_then(|r| r.parse().ok())
                .map(|reason| Waiting {
                    reason,
                    message: row.waiting_message.clone().unwrap_or_default(),
                }),
            restart: row
                .restart
                .filter(|s| !s.is_empty())
                .and_then(|s| serde_json::from_str(&s).ok()),
            parent_id: row.parent_id,
            network: row.network_mode.as_deref().and_then(|s| {
                NetworkMode::from_str(s)
                    .map(|mode| NetworkConfig { mode })
                    .map_err(|e| {
                        warn!(
                            "Failed to parse network_mode '{}' for deployment {}: {}",
                            s, id, e
                        );
                        e
                    })
                    .ok()
            }),
        }
    }
}

const SELECT_COLUMNS: &str = "
    id, created_at, updated_at, status, reason, message, restart_count,
    namespace, name, image, command, config, runtime, kind,
    replicas, labels, environment, volumes, health_checks, resources, autoscale, desired_replicas, image_digest, parent_id, ports, network_mode, restart,
    waiting_reason, waiting_message
";

/// Which deployments [`find_all`] returns. A field left `None` puts no
/// constraint; `Some` keeps the deployments matching one of its values, so an
/// empty list keeps none. The default returns every deployment, deleted ones
/// included.
#[derive(Debug, Clone, Default)]
pub(crate) struct DeploymentFilter {
    pub(crate) namespaces: Option<Vec<String>>,
    pub(crate) statuses: Option<Vec<DeploymentStatus>>,
    pub(crate) reasons: Option<Vec<Reason>>,
    pub(crate) kinds: Option<Vec<String>>,
    /// Leave out deleted deployments. Unlike a list of every other status,
    /// this keeps a row whose stored status this build does not know, which
    /// reads as `progressing`.
    pub(crate) hide_deleted: bool,
}

pub(crate) async fn find_all(
    pool: &SqlitePool,
    filter: &DeploymentFilter,
) -> Result<Vec<Deployment>, sqlx::Error> {
    let mut conditions = crate::models::query::Conditions::new();
    conditions.any_of("namespace", filter.namespaces.as_deref());
    conditions.any_of("status", filter.statuses.as_deref());
    conditions.any_of("reason", filter.reasons.as_deref());
    conditions.any_of("kind", filter.kinds.as_deref());
    if filter.hide_deleted {
        conditions.none_of("status", &[DeploymentStatus::Deleted]);
    }
    let query = conditions.apply(&format!("SELECT {} FROM deployment", SELECT_COLUMNS));
    // Oldest first, stated rather than left to the query planner. The scheduler
    // reconciles deployments in the order returned here, and a replaced
    // deployment must have its containers removed before its successor's are
    // created: both may mount the same volume, and a database started on a data
    // directory its predecessor still holds can corrupt it. Without an explicit
    // order that only held because a full table scan happens to yield rows in
    // insertion order — an index on `status` would have reversed it.
    let query = format!("{query} ORDER BY rowid");

    let mut q = sqlx::query_as::<_, DeploymentRow>(sqlx::AssertSqlSafe(query));
    for val in conditions.values() {
        q = q.bind(val);
    }

    let rows = q.fetch_all(pool).await?;
    Ok(rows.into_iter().map(Deployment::from).collect())
}

/// The namespaces with at least one deployment that is not deleted.
pub(crate) async fn active_namespaces(
    pool: &SqlitePool,
) -> Result<std::collections::HashSet<String>, sqlx::Error> {
    let namespaces: Vec<String> =
        sqlx::query_scalar("SELECT DISTINCT namespace FROM deployment WHERE status <> 'deleted'")
            .fetch_all(pool)
            .await?;
    Ok(namespaces.into_iter().collect())
}

pub(crate) async fn find_active_by_namespace_name<'e, E>(
    executor: E,
    namespace: &str,
    name: &str,
) -> Result<Vec<Deployment>, sqlx::Error>
where
    E: sqlx::SqliteExecutor<'e>,
{
    let sql = format!(
        "SELECT {} FROM deployment WHERE namespace = ? AND name = ? AND status <> 'deleted' ORDER BY created_at DESC",
        SELECT_COLUMNS
    );

    let rows = sqlx::query_as::<_, DeploymentRow>(sqlx::AssertSqlSafe(sql))
        .bind(namespace)
        .bind(name)
        .fetch_all(executor)
        .await?;

    Ok(rows.into_iter().map(Deployment::from).collect())
}

/// The ids of every deployment of `runtime` the database still holds,
/// deleted ones included: a runtime matching what it finds on the host to the
/// deployments it may belong to.
pub(crate) async fn ids_by_runtime(
    pool: &SqlitePool,
    runtime: &str,
) -> Result<Vec<String>, sqlx::Error> {
    sqlx::query_scalar("SELECT id FROM deployment WHERE runtime = ? ORDER BY rowid")
        .bind(runtime)
        .fetch_all(pool)
        .await
}

pub(crate) async fn find(pool: &SqlitePool, id: &str) -> Result<Option<Deployment>, sqlx::Error> {
    let sql = format!("SELECT {} FROM deployment WHERE id = ?", SELECT_COLUMNS);

    let row = sqlx::query_as::<_, DeploymentRow>(sqlx::AssertSqlSafe(sql))
        .bind(id)
        .fetch_optional(pool)
        .await?;

    Ok(row.map(Deployment::from))
}

pub(crate) async fn create<'e, E>(
    executor: E,
    deployment: &Deployment,
) -> Result<Deployment, sqlx::Error>
where
    E: sqlx::SqliteExecutor<'e>,
{
    let labels = serde_json::to_string(&deployment.labels).unwrap_or_else(|_| "[]".to_string());
    let environment =
        serde_json::to_string(&deployment.environment).unwrap_or_else(|_| "{}".to_string());
    let config_json = match &deployment.config {
        Some(config) => serde_json::to_string(config).unwrap_or_else(|_| "{}".to_string()),
        None => "{}".to_string(),
    };
    let command_json =
        serde_json::to_string(&deployment.command).unwrap_or_else(|_| "[]".to_string());
    let health_checks_json =
        serde_json::to_string(&deployment.health_checks).unwrap_or_else(|_| "[]".to_string());

    let resources_json = deployment
        .resources
        .as_ref()
        .map(|r| serde_json::to_string(r).unwrap_or_else(|_| "null".to_string()));
    let autoscale_json = deployment
        .autoscale
        .as_ref()
        .map(|a| serde_json::to_string(a).unwrap_or_else(|_| "null".to_string()));
    let ports_json = serde_json::to_string(&deployment.ports).unwrap_or_else(|_| "[]".to_string());

    let network_mode = deployment
        .network
        .as_ref()
        .map(|n| n.mode.as_str().to_string());
    let restart_json = deployment
        .restart
        .as_ref()
        .map(|r| serde_json::to_string(r).unwrap_or_else(|_| "null".to_string()));

    sqlx::query(
        "INSERT INTO deployment (
            id, created_at, status, reason, message, restart_count, namespace, name, image,
            command, config, runtime, kind, replicas, labels, environment, volumes, health_checks, resources, autoscale, desired_replicas, image_digest, parent_id, ports, network_mode, restart
        ) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)"
    )
    .bind(&deployment.id)
    .bind(&deployment.created_at)
    .bind(deployment.status.as_str())
    .bind(deployment.reason.map(Reason::as_str))
    .bind(&deployment.message)
    .bind(deployment.restart_count as i32)
    .bind(&deployment.namespace)
    .bind(&deployment.name)
    .bind(&deployment.image)
    .bind(&command_json)
    .bind(&config_json)
    .bind(&deployment.runtime)
    .bind(&deployment.kind)
    .bind(deployment.replicas as i32)
    .bind(&labels)
    .bind(&environment)
    .bind(&deployment.volumes)
    .bind(&health_checks_json)
    .bind(&resources_json)
    .bind(&autoscale_json)
    .bind(deployment.desired_replicas.map(|n| n as i32))
    .bind(&deployment.image_digest)
    .bind(&deployment.parent_id)
    .bind(&ports_json)
    .bind(&network_mode)
    .bind(&restart_json)
    .execute(executor)
    .await?;

    Ok(deployment.clone())
}

/// Write back the scheduler's view of a deployment: its status, reason,
/// message, image digest and rolling parent. Returns whether the write applied.
///
/// `deleted` is terminal, and the guard on it is what makes it so. The
/// scheduler writes back a deployment it loaded at the start of its cycle; a
/// `DELETE` landing in between would otherwise be overwritten by the stale
/// status, and the deployment would keep running after the API answered that
/// it was deleted. A write refused this way returns `false`, so the caller
/// does not announce a status the deployment never took.
pub(crate) async fn update(
    pool: &SqlitePool,
    deployment: &Deployment,
) -> Result<bool, sqlx::Error> {
    // Bound from `Stored`, so a column written here is one the scheduler
    // compares before deciding to write.
    let stored = deployment.stored();
    let status = stored.status.as_str();
    let result = sqlx::query(
        "UPDATE deployment SET status = ?, reason = ?, message = ?, updated_at = datetime('now'), \
         image_digest = ?, parent_id = ?, waiting_reason = ?, waiting_message = ? \
         WHERE id = ? AND (status <> 'deleted' OR ? = 'deleted')",
    )
    .bind(status)
    .bind(stored.reason.map(Reason::as_str))
    .bind(&stored.message)
    .bind(&stored.image_digest)
    .bind(&stored.parent_id)
    .bind(stored.waiting.as_ref().map(|w| w.reason.as_str()))
    .bind(stored.waiting.as_ref().map(|w| w.message.as_str()))
    .bind(&deployment.id)
    .bind(status)
    .execute(pool)
    .await?;

    Ok(result.rows_affected() > 0)
}

/// Mark a deployment deleted, and nothing else.
///
/// For callers that only want to delete: writing back a whole loaded copy, as
/// [`update`] does, would also overwrite the image digest and rolling parent
/// with whatever that copy held, undoing a change the scheduler made since.
pub(crate) async fn mark_deleted<'e, E>(executor: E, id: &str) -> Result<(), sqlx::Error>
where
    E: sqlx::SqliteExecutor<'e>,
{
    sqlx::query(
        "UPDATE deployment SET status = 'deleted', reason = NULL, message = NULL, \
         waiting_reason = NULL, waiting_message = NULL, updated_at = datetime('now') WHERE id = ?",
    )
    .bind(id)
    .execute(executor)
    .await?;

    Ok(())
}

/// Atomically add `delta` to a deployment's `restart_count` in the database and
/// return the new value. Uses a read-modify-write *in SQL*
/// (`restart_count = restart_count + ?`) so a concurrent writer's increment is
/// never clobbered by a stale full-row `update` (last-writer-wins). The crash
/// counter is the one field two code paths can touch in the same window, so it
/// gets its own targeted statement instead of riding the blind row write.
pub(crate) async fn increment_restart_count(
    pool: &SqlitePool,
    id: &str,
    delta: u32,
) -> Result<u32, sqlx::Error> {
    sqlx::query(
        "UPDATE deployment SET restart_count = restart_count + ?, updated_at = datetime('now') WHERE id = ?",
    )
    .bind(delta as i32)
    .bind(id)
    .execute(pool)
    .await?;

    let row: (i32,) = sqlx::query_as("SELECT restart_count FROM deployment WHERE id = ?")
        .bind(id)
        .fetch_one(pool)
        .await?;

    Ok(row.0 as u32)
}

/// Atomically reset a deployment's `restart_count` to 0 (the crash budget
/// refill from the healthy-window logic). Targeted like
/// [`increment_restart_count`] so it can't lose a concurrent increment to a
/// stale full-row write.
pub(crate) async fn reset_restart_count(pool: &SqlitePool, id: &str) -> Result<(), sqlx::Error> {
    sqlx::query(
        "UPDATE deployment SET restart_count = 0, updated_at = datetime('now') WHERE id = ?",
    )
    .bind(id)
    .execute(pool)
    .await?;

    Ok(())
}

/// Persist the autoscaler's decision.
///
/// Deliberately does not touch `replicas`: that column holds what the manifest
/// declared, and overwriting it would make `ring apply` and the autoscaler
/// fight over the same value.
/// Returns `false` when no row matched — the deployment was deleted or replaced
/// between the moment the scheduler listed it and the moment the decision was
/// written. The caller must then leave its in-memory copy alone rather than
/// reconcile a count that was never persisted.
pub(crate) async fn set_desired_replicas(
    pool: &SqlitePool,
    id: &str,
    desired: u32,
) -> Result<bool, sqlx::Error> {
    let affected = sqlx::query(
        "UPDATE deployment SET desired_replicas = ?, updated_at = datetime('now') WHERE id = ?",
    )
    .bind(desired as i32)
    .bind(id)
    .execute(pool)
    .await?
    .rows_affected();

    Ok(affected > 0)
}

pub(crate) async fn find_referencing_secret(
    pool: &SqlitePool,
    namespace: &str,
    secret_name: &str,
) -> Result<Vec<Deployment>, sqlx::Error> {
    // A secret is referenced from three places stored in three columns, so the
    // live deployments of the namespace are parsed and checked one by one rather
    // than matched with a `LIKE` on one column.
    let sql = format!(
        "SELECT {} FROM deployment WHERE namespace = ? AND status NOT IN ('deleted', 'completed', 'failed')",
        SELECT_COLUMNS
    );

    let rows = sqlx::query_as::<_, DeploymentRow>(sqlx::AssertSqlSafe(sql))
        .bind(namespace)
        .fetch_all(pool)
        .await?;

    Ok(rows
        .into_iter()
        .map(Deployment::from)
        .filter(|deployment| deployment_references_secret(deployment, secret_name))
        .collect())
}

/// True when `deployment` uses the secret `secret_name`: as a `secretRef`
/// environment value, as the source of a `type == "secret"` volume, or as its
/// `image_pull_secret`.
fn deployment_references_secret(deployment: &Deployment, secret_name: &str) -> bool {
    let in_environment = deployment.environment.values().any(
        |value| matches!(value, EnvValue::SecretRef { secret_ref } if secret_ref == secret_name),
    );
    let in_volumes = serde_json::from_str::<Vec<DeploymentVolume>>(&deployment.volumes)
        .map(|mounts| {
            mounts.iter().any(|mount| {
                mount.r#type == "secret" && mount.source.as_deref() == Some(secret_name)
            })
        })
        .unwrap_or(false);
    let as_image_pull_secret = deployment
        .config
        .as_ref()
        .and_then(|config| config.image_pull_secret.as_deref())
        == Some(secret_name);

    in_environment || in_volumes || as_image_pull_secret
}

/// Count deployments grouped by `(namespace, status, reason)`, restricted to
/// the given statuses. One row per non-empty bucket, ordered by namespace, status
/// and reason; a deployment without a reason has an empty one. `statuses` must be
/// non-empty.
pub(crate) async fn count_by_namespace_status_reason(
    pool: &SqlitePool,
    statuses: &[DeploymentStatus],
) -> Result<Vec<(String, String, String, i64)>, sqlx::Error> {
    let placeholders = vec!["?"; statuses.len()].join(", ");
    let sql = format!(
        "SELECT namespace, status, COALESCE(reason, ''), COUNT(*) FROM deployment \
         WHERE status IN ({placeholders}) \
         GROUP BY namespace, status, reason ORDER BY namespace, status, reason"
    );
    let mut query = sqlx::query_as::<_, (String, String, String, i64)>(sqlx::AssertSqlSafe(sql));
    for status in statuses {
        query = query.bind(status.as_str());
    }
    query.fetch_all(pool).await
}

/// True when `volumes_json` (a deployment's `volumes` column) contains a mount
/// of `type == "volume"` whose `source` is `volume_name`. Distinguishes a real
/// named-volume reference from a bind/config/secret that merely shares the name,
/// which a bare SQL `LIKE` on `source` cannot. A column that fails to parse is
/// treated as "no reference" — it can't be a structured volume mount.
fn deployment_mounts_named_volume(volumes_json: &str, volume_name: &str) -> bool {
    serde_json::from_str::<Vec<DeploymentVolume>>(volumes_json)
        .map(|mounts| {
            mounts.iter().any(|mount| {
                mount.r#type == "volume" && mount.source.as_deref() == Some(volume_name)
            })
        })
        .unwrap_or(false)
}

pub(crate) async fn find_referencing_volume(
    pool: &SqlitePool,
    namespace: &str,
    volume_name: &str,
) -> Result<Vec<Deployment>, sqlx::Error> {
    // A named volume appears in a deployment's `volumes JSON` as
    // {"type":"volume","source":"<name>",...}. The SQL `LIKE` is only a cheap
    // pre-filter: `source` is shared by every mount type (bind/config/secret),
    // so a `LIKE '%"source":"<name>"%'` match could be a bind or a secret with
    // the same name, not the named volume we're guarding. We confirm each
    // candidate by deserializing its `volumes` column and checking for a mount
    // that is actually `type == "volume"` with this source. Scoped to live
    // deployments — deleting a volume a stopped/failed deployment once used is
    // fine.
    // A VM booting on the volume (`config.boot_volume`) references it too.
    let pattern = format!("%\"source\":\"{}\"%", volume_name);
    let boot_pattern = format!("%\"boot_volume\":\"{}\"%", volume_name);
    let sql = format!(
        "SELECT {} FROM deployment WHERE namespace = ? AND (volumes LIKE ? OR config LIKE ?) AND status NOT IN ('deleted', 'completed', 'failed')",
        SELECT_COLUMNS
    );

    let rows = sqlx::query_as::<_, DeploymentRow>(sqlx::AssertSqlSafe(sql))
        .bind(namespace)
        .bind(&pattern)
        .bind(&boot_pattern)
        .fetch_all(pool)
        .await?;

    let referencing = rows
        .into_iter()
        .map(Deployment::from)
        .filter(|deployment| {
            deployment_mounts_named_volume(&deployment.volumes, volume_name)
                || deployment.boot_volume() == Some(volume_name)
        })
        .collect();

    Ok(referencing)
}

/// Active deployments of `namespace` that mount the config `config_name`.
///
/// Like [`find_referencing_volume`], the SQL `LIKE` only pre-filters on the
/// shared `source` field; each candidate is confirmed by parsing its volumes
/// for a `type == "config"` mount of this source. Newest first, so the first
/// deployment of a namespace/name is the current one.
pub(crate) async fn find_referencing_config(
    pool: &SqlitePool,
    namespace: &str,
    config_name: &str,
) -> Result<Vec<Deployment>, sqlx::Error> {
    let pattern = format!("%\"source\":\"{}\"%", config_name);
    let sql = format!(
        "SELECT {} FROM deployment WHERE namespace = ? AND volumes LIKE ? AND status NOT IN ('deleted', 'completed', 'failed') ORDER BY created_at DESC",
        SELECT_COLUMNS
    );

    let rows = sqlx::query_as::<_, DeploymentRow>(sqlx::AssertSqlSafe(sql))
        .bind(namespace)
        .bind(&pattern)
        .fetch_all(pool)
        .await?;

    let referencing = rows
        .into_iter()
        .map(Deployment::from)
        .filter(|deployment| {
            serde_json::from_str::<Vec<DeploymentVolume>>(&deployment.volumes)
                .map(|mounts| {
                    mounts.iter().any(|mount| {
                        mount.r#type == "config" && mount.source.as_deref() == Some(config_name)
                    })
                })
                .unwrap_or(false)
        })
        .collect();

    Ok(referencing)
}

pub(crate) async fn delete_batch(
    pool: &SqlitePool,
    deleted: Vec<String>,
) -> Result<(), sqlx::Error> {
    for id in deleted {
        sqlx::query("DELETE FROM deployment WHERE id = ?")
            .bind(&id)
            .execute(pool)
            .await?;
    }

    Ok(())
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use sqlx::sqlite::SqlitePoolOptions;

    fn autoscale_policy() -> Autoscale {
        Autoscale {
            min: 2,
            max: 8,
            target_cpu: 70.0,
        }
    }

    #[test]
    fn restart_block_overrides_the_server_policy_key_by_key() {
        use crate::scheduler::restart::{OnExhaustion, RestartPolicy};
        let spec = RestartSpec {
            cap: Some("30s".to_string()),
            on_exhaustion: Some("fail".to_string()),
            ..Default::default()
        };
        let server = RestartPolicy::default();
        assert_eq!(
            spec.resolve(&server),
            Ok(RestartPolicy {
                cap: Duration::from_secs(30),
                on_exhaustion: OnExhaustion::Fail,
                ..server
            })
        );
    }

    #[test]
    fn restart_block_is_checked_against_the_server_values() {
        let spec = RestartSpec {
            cap: Some("5s".to_string()),
            ..Default::default()
        };
        assert!(
            spec.resolve(&crate::scheduler::restart::RestartPolicy::default())
                .is_err()
        );
    }

    #[test]
    fn a_job_is_not_run_again_unless_its_manifest_says_so() {
        use crate::scheduler::restart::WorkloadKind;
        let mut job = worker("j", 0);
        job.kind = "job".to_string();
        assert_eq!(job.workload_kind(), WorkloadKind::Job { backoff_limit: 0 });
        job.restart = Some(RestartSpec {
            backoff_limit: Some(3),
            ..Default::default()
        });
        assert_eq!(job.workload_kind(), WorkloadKind::Job { backoff_limit: 3 });
        assert_eq!(worker("w", 0).workload_kind(), WorkloadKind::Worker);
    }

    #[test]
    fn restart_block_rejects_unknown_keys() {
        assert!(serde_json::from_str::<RestartSpec>(r#"{"backof_limit": 3}"#).is_err());
    }

    #[test]
    fn a_deployment_without_a_policy_is_never_autoscaled() {
        // The opt-in guarantee, at the one place every runtime reads. A
        // deployment with no `autoscale` block must reconcile against exactly
        // what its manifest declared, even if a stale `desired_replicas` sits
        // in its row — otherwise Ring would silently override a count that
        // something upstream (Kemeter, a CI job, a human) is managing.
        let mut d = worker("d1", 0);
        d.replicas = 3;
        d.autoscale = None;
        d.desired_replicas = Some(7);

        assert_eq!(d.target_replicas(), 3);
    }

    #[test]
    fn an_autoscaled_deployment_follows_the_decision() {
        let mut d = worker("d1", 0);
        d.replicas = 3;
        d.autoscale = Some(autoscale_policy());
        d.desired_replicas = Some(5);

        assert_eq!(d.target_replicas(), 5);
    }

    #[test]
    fn an_autoscaled_deployment_starts_from_its_declared_count() {
        // Before the first decision there is nothing to follow, so the manifest
        // value stands (clamped into the policy's range).
        let mut d = worker("d1", 0);
        d.replicas = 3;
        d.autoscale = Some(autoscale_policy());
        d.desired_replicas = None;

        assert_eq!(d.target_replicas(), 3);
    }

    #[test]
    fn a_narrowed_policy_reclamps_an_older_decision() {
        // max lowered to 4 while a decision of 9 is still on the row: the new
        // bound wins immediately, without waiting for the autoscaler to write.
        let mut d = worker("d1", 0);
        d.replicas = 3;
        d.autoscale = Some(Autoscale {
            min: 1,
            max: 4,
            target_cpu: 70.0,
        });
        d.desired_replicas = Some(9);

        assert_eq!(d.target_replicas(), 4);
    }

    #[test]
    fn a_rollout_child_inherits_the_parents_capacity() {
        // A redeploy under load must not drop back to the manifest count: the
        // child starts from where the autoscaler had got the parent to.
        let mut parent = worker("parent", 0);
        parent.replicas = 2;
        parent.autoscale = Some(autoscale_policy());
        parent.desired_replicas = Some(8);

        let mut child = worker("child", 0);
        child.replicas = 2;
        child.autoscale = Some(autoscale_policy());
        child.parent_id = Some(parent.id.clone());
        child.desired_replicas = parent.desired_replicas;

        assert_eq!(child.target_replicas(), 8);
    }

    #[test]
    fn an_inherited_count_is_reclamped_by_a_changed_policy() {
        // The same apply that redeploys may also narrow the policy. The child
        // must follow the NEW bounds, not the capacity it inherited.
        let mut child = worker("child", 0);
        child.replicas = 2;
        child.autoscale = Some(Autoscale {
            min: 1,
            max: 4,
            target_cpu: 70.0,
        });
        child.desired_replicas = Some(8); // inherited from the parent

        assert_eq!(child.target_replicas(), 4);
    }

    #[test]
    fn autoscale_policies_reject_impossible_ranges() {
        assert!(autoscale_policy().validate().is_ok());
        // Scaling to zero needs a wake-up path Ring has no way to trigger.
        assert!(
            Autoscale {
                min: 0,
                max: 5,
                target_cpu: 70.0
            }
            .validate()
            .is_err()
        );
        assert!(
            Autoscale {
                min: 5,
                max: 2,
                target_cpu: 70.0
            }
            .validate()
            .is_err()
        );
        for bad in [0.0, 100.0, -1.0, f64::NAN] {
            assert!(
                Autoscale {
                    min: 1,
                    max: 5,
                    target_cpu: bad
                }
                .validate()
                .is_err(),
                "target_cpu {bad} must be rejected"
            );
        }
    }

    async fn test_pool() -> SqlitePool {
        let pool = SqlitePoolOptions::new()
            .max_connections(1)
            .connect("sqlite::memory:")
            .await
            .unwrap();
        sqlx::migrate!("./migrations").run(&pool).await.unwrap();
        pool
    }

    pub(crate) fn worker(id: &str, restart_count: u32) -> Deployment {
        Deployment {
            admitted_image: Default::default(),
            boot_volume_size: None,
            id: id.to_string(),
            created_at: chrono::Utc::now().to_string(),
            updated_at: None,
            status: DeploymentStatus::Running,
            reason: None,
            message: None,
            restart_count,
            namespace: "test".to_string(),
            name: format!("w-{id}"),
            image: "busybox".to_string(),
            config: None,
            runtime: "docker".to_string(),
            kind: "worker".to_string(),
            replicas: 1,
            command: vec![],
            instances: vec![],
            labels: HashMap::new(),
            environment: HashMap::new(),
            volumes: "[]".to_string(),
            health_checks: vec![],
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

    async fn count_in_db(pool: &SqlitePool, id: &str) -> u32 {
        let row: (i32,) = sqlx::query_as("SELECT restart_count FROM deployment WHERE id = ?")
            .bind(id)
            .fetch_one(pool)
            .await
            .unwrap();
        row.0 as u32
    }

    /// A database with the migrations before `version` applied, and none
    /// after: what a server upgraded to `version` starts from.
    async fn pool_before(version: i64) -> SqlitePool {
        let pool = SqlitePoolOptions::new()
            .max_connections(1)
            .connect("sqlite::memory:")
            .await
            .unwrap();
        for migration in sqlx::migrate!("./migrations")
            .iter()
            .filter(|m| m.version < version)
        {
            sqlx::raw_sql(migration.sql.clone())
                .execute(&pool)
                .await
                .unwrap();
        }
        pool
    }

    async fn run_migration(pool: &SqlitePool, version: i64) {
        let migrator = sqlx::migrate!("./migrations");
        let migration = migrator.iter().find(|m| m.version == version).unwrap();
        sqlx::raw_sql(migration.sql.clone())
            .execute(pool)
            .await
            .unwrap();
    }

    /// Earlier versions left workers that exited 0 in `completed`, out of
    /// reconciliation for good. The migration must put them back under
    /// reconciliation with a fresh restart budget, and leave completed jobs
    /// alone — a job is the only kind that can legitimately be completed.
    #[tokio::test]
    async fn migration_resumes_completed_workers_but_not_jobs() {
        let pool = pool_before(20220101000026).await;
        for (id, kind) in [("w1", "worker"), ("j1", "job")] {
            sqlx::query(
                "INSERT INTO deployment (id, created_at, status, namespace, runtime, kind, name, restart_count) \
                 VALUES (?, '2024-01-01', 'completed', 'prod', 'docker', ?, ?, 3)",
            )
            .bind(id)
            .bind(kind)
            .bind(format!("d-{id}"))
            .execute(&pool)
            .await
            .unwrap();
        }

        run_migration(&pool, 20220101000026).await;

        let status = |id: &'static str| {
            let pool = pool.clone();
            async move {
                let row: (String,) = sqlx::query_as("SELECT status FROM deployment WHERE id = ?")
                    .bind(id)
                    .fetch_one(&pool)
                    .await
                    .unwrap();
                row.0
            }
        };
        assert_eq!(status("w1").await, "running");
        assert_eq!(count_in_db(&pool, "w1").await, 0);
        assert_eq!(status("j1").await, "completed");
        assert_eq!(count_in_db(&pool, "j1").await, 3);
    }

    /// Every former status lands on its status and reason; every deployment
    /// landing in `backing_off` starts over, so the workers abandoned before the
    /// upgrade are retried on the first tick.
    #[tokio::test]
    async fn migration_splits_status_into_status_and_reason() {
        let pool = pool_before(20220101000029).await;
        let rows = [
            ("a", "worker", "running"),
            ("b", "worker", "creating"),
            ("c", "worker", "crash_loop_back_off"),
            ("d", "worker", "config_error"),
            ("e", "worker", "failed"),
            ("f", "job", "failed"),
            ("g", "job", "completed"),
            ("h", "worker", "insufficient_resources"),
        ];
        for (id, kind, status) in rows {
            sqlx::query(
                "INSERT INTO deployment (id, created_at, status, namespace, runtime, kind, name, \
                 restart_count, next_attempt_at) \
                 VALUES (?, '2024-01-01', ?, 'prod', 'docker', ?, ?, 5, '2099-01-01T00:00:00Z')",
            )
            .bind(id)
            .bind(status)
            .bind(kind)
            .bind(format!("d-{id}"))
            .execute(&pool)
            .await
            .unwrap();
        }
        sqlx::query(
            "INSERT INTO webhook (id, created_at, url, events) \
             VALUES ('w', '2024-01-01', 'https://x', '[\"deployment.status_changed\"]')",
        )
        .execute(&pool)
        .await
        .unwrap();

        run_migration(&pool, 20220101000029).await;

        type Row = (String, String, Option<String>, i64, Option<String>);
        let got: Vec<Row> = sqlx::query_as(
            "SELECT id, status, reason, restart_count, next_attempt_at FROM deployment ORDER BY id",
        )
        .fetch_all(&pool)
        .await
        .unwrap();
        let backing_off = |reason: &str| ("backing_off".to_string(), Some(reason.to_string()));
        let expected = [
            ("running".to_string(), None),
            ("progressing".to_string(), None),
            backing_off("crash_loop"),
            backing_off("config_missing"),
            backing_off("readiness_timeout"),
            ("failed".to_string(), Some("run_failed".to_string())),
            ("completed".to_string(), None),
            backing_off("insufficient_resources"),
        ];
        for ((id, status, reason, restart_count, next_attempt_at), (want_status, want_reason)) in
            got.into_iter().zip(expected)
        {
            assert_eq!((&status, &reason), (&want_status, &want_reason), "{id}");
            if status == "backing_off" {
                assert_eq!(restart_count, 0, "{id} starts over");
                assert_eq!(next_attempt_at, None, "{id} is retried at once");
            } else {
                assert_eq!(restart_count, 5, "{id} keeps its counter");
            }
        }

        let events: (String,) = sqlx::query_as("SELECT events FROM webhook WHERE id = 'w'")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(
            events.0, "[\"deployment.status_changed\"]",
            "the event keeps its name, so subscriptions are left as they are"
        );
    }

    async fn ids_of(pool: &SqlitePool, filter: &DeploymentFilter) -> Vec<String> {
        find_all(pool, filter)
            .await
            .unwrap()
            .into_iter()
            .map(|d| d.id)
            .collect()
    }

    /// Two deployments in `a` (one deleted, one running, failing on a crash
    /// loop) and a running job in `b`.
    async fn filter_fixture() -> SqlitePool {
        let pool = test_pool().await;
        let mut gone = worker("a-gone", 0);
        gone.namespace = "a".to_string();
        gone.name = "gone".to_string();
        gone.set_status(DeploymentStatus::Deleted);
        create(&pool, &gone).await.unwrap();

        let mut web = worker("a-web", 0);
        web.namespace = "a".to_string();
        web.name = "web".to_string();
        web.set_status(DeploymentStatus::Running);
        create(&pool, &web).await.unwrap();
        sqlx::query("UPDATE deployment SET reason = 'crash_loop' WHERE id = 'a-web'")
            .execute(&pool)
            .await
            .unwrap();

        let mut job = worker("b-job", 0);
        job.namespace = "b".to_string();
        job.name = "job".to_string();
        job.kind = "job".to_string();
        job.set_status(DeploymentStatus::Running);
        create(&pool, &job).await.unwrap();
        pool
    }

    #[tokio::test]
    async fn the_default_filter_returns_every_deployment_deleted_included() {
        let pool = filter_fixture().await;
        assert_eq!(
            ids_of(&pool, &DeploymentFilter::default()).await,
            ["a-gone", "a-web", "b-job"]
        );
    }

    #[tokio::test]
    async fn hide_deleted_keeps_every_other_row_even_an_unknown_status() {
        let pool = filter_fixture().await;
        sqlx::query("UPDATE deployment SET status = 'from_the_future' WHERE id = 'b-job'")
            .execute(&pool)
            .await
            .unwrap();
        let filter = DeploymentFilter {
            hide_deleted: true,
            ..Default::default()
        };
        assert_eq!(ids_of(&pool, &filter).await, ["a-web", "b-job"]);
    }

    #[tokio::test]
    async fn an_empty_filter_returns_no_deployment_rather_than_all() {
        let pool = filter_fixture().await;
        for filter in [
            DeploymentFilter {
                namespaces: Some(vec![]),
                ..Default::default()
            },
            DeploymentFilter {
                statuses: Some(vec![]),
                ..Default::default()
            },
            DeploymentFilter {
                reasons: Some(vec![]),
                ..Default::default()
            },
            DeploymentFilter {
                kinds: Some(vec![]),
                ..Default::default()
            },
        ] {
            assert!(ids_of(&pool, &filter).await.is_empty(), "{filter:?}");
        }
    }

    #[tokio::test]
    async fn each_field_filters_its_column_and_they_combine() {
        let pool = filter_fixture().await;
        assert_eq!(
            ids_of(
                &pool,
                &DeploymentFilter {
                    namespaces: Some(vec!["a".into()]),
                    ..Default::default()
                }
            )
            .await,
            ["a-gone", "a-web"]
        );
        assert_eq!(
            ids_of(
                &pool,
                &DeploymentFilter {
                    reasons: Some(vec![Reason::CrashLoop]),
                    ..Default::default()
                }
            )
            .await,
            ["a-web"]
        );
        assert_eq!(
            ids_of(
                &pool,
                &DeploymentFilter {
                    kinds: Some(vec!["job".into()]),
                    ..Default::default()
                }
            )
            .await,
            ["b-job"]
        );
        assert_eq!(
            ids_of(
                &pool,
                &DeploymentFilter {
                    namespaces: Some(vec!["a".into(), "b".into()]),
                    statuses: Some(vec![DeploymentStatus::Running]),
                    ..Default::default()
                }
            )
            .await,
            ["a-web", "b-job"]
        );
    }

    /// A replaced deployment is `deleted`, its successor `progressing`. An
    /// index on `status` makes the planner walk rows in status order, which puts
    /// the successor first; the explicit order must win over it.
    #[tokio::test]
    async fn find_all_returns_a_replaced_deployment_before_its_successor() {
        let pool = test_pool().await;
        sqlx::query("CREATE INDEX deployment_status ON deployment(status)")
            .execute(&pool)
            .await
            .unwrap();

        let mut replaced = worker("old", 0);
        replaced.name = "db".to_string();
        replaced.set_status(DeploymentStatus::Deleted);
        create(&pool, &replaced).await.unwrap();

        let mut successor = worker("new", 0);
        successor.name = "db".to_string();
        successor.set_status(DeploymentStatus::Progressing);
        create(&pool, &successor).await.unwrap();

        let filter = DeploymentFilter {
            statuses: Some(
                DeploymentStatus::all()
                    .into_iter()
                    .filter(|p| p.is_reconciled())
                    .collect(),
            ),
            ..Default::default()
        };
        let ids: Vec<String> = find_all(&pool, &filter)
            .await
            .unwrap()
            .into_iter()
            .map(|d| d.id)
            .collect();

        assert_eq!(ids, vec!["old", "new"]);
    }

    #[test]
    fn parse_interval_reads_compound_durations() {
        assert_eq!(parse_interval("30m"), Ok(Duration::from_secs(30 * 60)));
        assert_eq!(parse_interval("24h"), Ok(Duration::from_secs(24 * 3600)));
        assert_eq!(
            parse_interval("1h30m"),
            Ok(Duration::from_secs(3600 + 30 * 60))
        );
        assert_eq!(parse_interval("2d"), Ok(Duration::from_secs(2 * 86400)));
        assert_eq!(parse_interval("90s"), Ok(Duration::from_secs(90)));
    }

    #[test]
    fn parse_interval_rejects_what_it_cannot_read() {
        for bad in ["", "h", "10", "5x", "0m", "1h30", "-5m", "1.5h"] {
            assert!(parse_interval(bad).is_err(), "{bad:?} should be rejected");
        }
    }

    #[test]
    fn parse_interval_rejects_what_outlasts_a_year() {
        assert_eq!(parse_interval("365d"), Ok(MAX_INTERVAL));
        for long in ["366d", "365d1s", "100000000d"] {
            assert!(parse_interval(long).is_err(), "{long:?} should be rejected");
        }
    }

    #[tokio::test]
    async fn a_namespace_with_only_deleted_deployments_is_not_active() {
        let pool = test_pool().await;
        let mut kept = worker("kept", 0);
        kept.namespace = "in-use".to_string();
        create(&pool, &kept).await.unwrap();
        let mut gone = worker("gone", 0);
        gone.namespace = "abandoned".to_string();
        gone.set_status(DeploymentStatus::Deleted);
        create(&pool, &gone).await.unwrap();

        let active = active_namespaces(&pool).await.unwrap();

        assert_eq!(
            active,
            std::collections::HashSet::from(["in-use".to_string()])
        );
    }

    #[tokio::test]
    async fn a_stale_write_cannot_bring_a_deleted_deployment_back() {
        let pool = test_pool().await;
        let loaded = worker("d1", 0);
        create(&pool, &loaded).await.unwrap();

        // The API deletes the deployment while the scheduler holds a copy it
        // loaded as running...
        let mut deleted = loaded.clone();
        deleted.set_status(DeploymentStatus::Deleted);
        update(&pool, &deleted).await.unwrap();

        // ...and then writes that copy back, which is refused.
        assert!(!update(&pool, &loaded).await.unwrap());

        let stored = find(&pool, "d1").await.unwrap().unwrap();
        assert_eq!(stored.status, DeploymentStatus::Deleted);
    }

    #[tokio::test]
    async fn mark_deleted_leaves_the_scheduler_fields_alone() {
        let pool = test_pool().await;
        let mut deployment = worker("d1", 0);
        deployment.parent_id = Some("parent".to_string());
        create(&pool, &deployment).await.unwrap();

        // The scheduler finishes the rollout and clears the parent...
        deployment.parent_id = None;
        assert!(update(&pool, &deployment).await.unwrap());

        // ...while the API deletes from a copy that still had it.
        mark_deleted(&pool, "d1").await.unwrap();

        let stored = find(&pool, "d1").await.unwrap().unwrap();
        assert_eq!(stored.status, DeploymentStatus::Deleted);
        assert_eq!(stored.parent_id, None);
    }

    #[test]
    fn waiting_only_survives_statuses_that_start_instances() {
        let refused = Some(Waiting {
            reason: Reason::InsufficientResources,
            message: String::new(),
        });
        for status in [DeploymentStatus::Running, DeploymentStatus::Progressing] {
            let mut d = worker("d1", 0);
            d.waiting = refused.clone();
            d.set_status(status);
            assert_eq!(d.waiting, refused, "{status} keeps it");
        }
        // A health check stopping it marks it deleted this way.
        for status in [
            DeploymentStatus::Deleted,
            DeploymentStatus::Completed,
            DeploymentStatus::Pending,
        ] {
            let mut d = worker("d1", 0);
            d.waiting = refused.clone();
            d.set_status(status);
            assert_eq!(d.waiting, None, "{status} clears it");
        }
    }

    #[tokio::test]
    async fn waiting_is_stored_and_cleared() {
        let pool = test_pool().await;
        let mut deployment = worker("d1", 0);
        create(&pool, &deployment).await.unwrap();

        deployment.waiting = Some(Waiting {
            reason: Reason::InsufficientResources,
            message: "needs 300 MiB".to_string(),
        });
        update(&pool, &deployment).await.unwrap();
        let stored = find(&pool, "d1").await.unwrap().unwrap();
        assert_eq!(stored.waiting, deployment.waiting);

        mark_deleted(&pool, "d1").await.unwrap();
        let stored = find(&pool, "d1").await.unwrap().unwrap();
        assert_eq!(stored.waiting, None);
    }

    #[tokio::test]
    async fn a_deleted_deployment_can_still_be_written_as_deleted() {
        let pool = test_pool().await;
        let mut deployment = worker("d1", 0);
        deployment.set_status(DeploymentStatus::Deleted);
        create(&pool, &deployment).await.unwrap();

        deployment.parent_id = Some("parent".to_string());
        update(&pool, &deployment).await.unwrap();

        let stored = find(&pool, "d1").await.unwrap().unwrap();
        assert_eq!(stored.parent_id.as_deref(), Some("parent"));
    }

    #[tokio::test]
    async fn increment_returns_new_value_and_persists() {
        let pool = test_pool().await;
        create(&pool, &worker("d1", 0)).await.unwrap();

        assert_eq!(
            increment_restart_count(&pool, "d1", 1).await.unwrap(),
            1,
            "increment returns the post-increment value"
        );
        assert_eq!(count_in_db(&pool, "d1").await, 1);

        assert_eq!(increment_restart_count(&pool, "d1", 2).await.unwrap(), 3);
        assert_eq!(count_in_db(&pool, "d1").await, 3);
    }

    #[tokio::test]
    async fn reset_zeroes_the_counter() {
        let pool = test_pool().await;
        create(&pool, &worker("d1", 4)).await.unwrap();
        reset_restart_count(&pool, "d1").await.unwrap();
        assert_eq!(count_in_db(&pool, "d1").await, 0);
    }

    /// The core race the atomic fns guard against: a stale full-row `update`
    /// (which no longer carries restart_count) interleaved with an increment must
    /// NOT clobber the counter. Simulate it by loading a deployment, having a
    /// second path increment the counter, then writing the stale row back — the
    /// increment must survive.
    #[tokio::test]
    async fn stale_update_does_not_clobber_increment() {
        let pool = test_pool().await;
        create(&pool, &worker("d1", 0)).await.unwrap();

        // Path A loads the row (restart_count == 0 in memory).
        let stale = find(&pool, "d1").await.unwrap().unwrap();
        assert_eq!(stale.restart_count, 0);

        // Path B increments the counter atomically in the DB.
        increment_restart_count(&pool, "d1", 1).await.unwrap();
        assert_eq!(count_in_db(&pool, "d1").await, 1);

        // Path A now writes its stale row back through the blind full-row update.
        // Because `update` no longer carries restart_count, the increment stands.
        update(&pool, &stale).await.unwrap();
        assert_eq!(
            count_in_db(&pool, "d1").await,
            1,
            "the concurrent increment must not be lost to a stale full-row write"
        );
    }

    #[test]
    fn mounts_named_volume_matches_volume_type() {
        let json = r#"[{"type":"volume","source":"db-data","destination":"/data","driver":"local","permission":"rw"}]"#;
        assert!(deployment_mounts_named_volume(json, "db-data"));
    }

    #[test]
    fn mounts_named_volume_ignores_same_name_other_types() {
        // A bind, config or secret sharing the name must NOT count as a named
        // volume reference — a bare SQL LIKE on `source` would falsely match.
        let bind = r#"[{"type":"bind","source":"db-data","destination":"/data","driver":"local","permission":"rw"}]"#;
        let secret = r#"[{"type":"secret","source":"db-data","destination":"/run/secrets/db-data","driver":"local","permission":"ro"}]"#;
        assert!(!deployment_mounts_named_volume(bind, "db-data"));
        assert!(!deployment_mounts_named_volume(secret, "db-data"));
    }

    #[test]
    fn mounts_named_volume_handles_mixed_and_unparseable() {
        let mixed = r#"[{"type":"bind","source":"db-data","destination":"/x","driver":"local","permission":"rw"},{"type":"volume","source":"db-data","destination":"/data","driver":"local","permission":"rw"}]"#;
        assert!(deployment_mounts_named_volume(mixed, "db-data"));
        // Unparseable column can't be a structured volume mount → no reference.
        assert!(!deployment_mounts_named_volume("not json", "db-data"));
    }

    #[test]
    fn test_parse_memory_string_binary_suffixes() {
        assert_eq!(parse_memory_string("1Ki").unwrap(), 1024);
        assert_eq!(parse_memory_string("1Mi").unwrap(), 1024 * 1024);
        assert_eq!(parse_memory_string("512Mi").unwrap(), 512 * 1024 * 1024);
        assert_eq!(parse_memory_string("1Gi").unwrap(), 1024 * 1024 * 1024);
        assert_eq!(parse_memory_string("2Gi").unwrap(), 2 * 1024 * 1024 * 1024);
        assert_eq!(
            parse_memory_string("1Ti").unwrap(),
            1024i64 * 1024 * 1024 * 1024
        );
    }

    #[test]
    fn test_parse_memory_string_decimal_suffixes() {
        assert_eq!(parse_memory_string("1K").unwrap(), 1_000);
        assert_eq!(parse_memory_string("1M").unwrap(), 1_000_000);
        assert_eq!(parse_memory_string("1G").unwrap(), 1_000_000_000);
        assert_eq!(parse_memory_string("1T").unwrap(), 1_000_000_000_000);
    }

    #[test]
    fn test_parse_memory_string_raw_bytes() {
        assert_eq!(parse_memory_string("536870912").unwrap(), 536870912);
        assert_eq!(parse_memory_string("0").unwrap(), 0);
    }

    #[test]
    fn test_parse_memory_string_fractional() {
        assert_eq!(parse_memory_string("0.5Gi").unwrap(), 536870912);
        assert_eq!(
            parse_memory_string("1.5Mi").unwrap(),
            (1.5 * 1024.0 * 1024.0) as i64
        );
    }

    #[test]
    fn test_parse_memory_string_invalid() {
        assert!(parse_memory_string("abc").is_err());
        assert!(parse_memory_string("Mi").is_err());
        assert!(parse_memory_string("").is_err());
    }

    #[test]
    fn network_mode_default_is_bridge() {
        assert_eq!(NetworkMode::default(), NetworkMode::Bridge);
    }

    #[test]
    fn network_config_default_mode_is_bridge() {
        let cfg: NetworkConfig = serde_json::from_str("{}").unwrap();
        assert_eq!(cfg.mode, NetworkMode::Bridge);
    }

    #[test]
    fn network_config_deserializes_host_mode() {
        let cfg: NetworkConfig = serde_json::from_str(r#"{"mode":"host"}"#).unwrap();
        assert_eq!(cfg.mode, NetworkMode::Host);
    }

    #[test]
    fn network_config_deserializes_bridge_mode() {
        let cfg: NetworkConfig = serde_json::from_str(r#"{"mode":"bridge"}"#).unwrap();
        assert_eq!(cfg.mode, NetworkMode::Bridge);
    }

    #[test]
    fn network_mode_rejects_unknown_value() {
        let parsed: Result<NetworkConfig, _> = serde_json::from_str(r#"{"mode":"macvlan"}"#);
        assert!(parsed.is_err());
    }

    #[test]
    fn network_mode_as_str_round_trips() {
        for mode in [NetworkMode::Bridge, NetworkMode::Host] {
            assert_eq!(NetworkMode::from_str(mode.as_str()).unwrap(), mode);
        }
    }
}
