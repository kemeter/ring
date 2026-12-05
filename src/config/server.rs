//! Daemon-side configuration: everything the Ring *server* does, as opposed to
//! how a CLI *reaches* a server (that's the per-context client config in
//! [`crate::config::config`]). Parsed from the top-level `[server]` table of
//! `config.toml`, which lives outside `[contexts.*]` — a context describes one
//! client→server connection and has no business deciding which runtimes that
//! server enables.
//!
//! The split (client `[contexts.*]` vs daemon `[server]`) mirrors Nomad's
//! `client {}` / `server {}` stanzas: one tool, both roles, one file.

use serde::Deserialize;

/// Top-level `[server]` table. Shared by the whole file (a host runs one daemon,
/// whatever client contexts point at it).
#[derive(Deserialize, Debug, Clone, Default)]
pub(crate) struct ServerConfig {
    /// Address the API listens on, with the port of the current context's
    /// `api.port`. Unset means loopback only: the API speaks plain HTTP, so
    /// exposing it takes a TLS reverse proxy in front, or an explicit choice.
    #[serde(default)]
    pub(crate) bind: Option<String>,
    #[serde(default)]
    pub(crate) scheduler: Scheduler,
    #[serde(default)]
    pub(crate) runtime: RuntimesConfig,
    #[serde(default)]
    pub(crate) dashboard: DashboardConfig,
    #[serde(default)]
    pub(crate) telemetry: TelemetryConfig,
    #[serde(default)]
    pub(crate) exec: ExecConfig,
    #[serde(default)]
    pub(crate) restart: RestartConfig,
    #[serde(default)]
    pub(crate) admission: AdmissionConfig,
    #[serde(default)]
    pub(crate) disks: DisksConfig,
}

/// Host-owned directories used by the VM disk API.
#[derive(Deserialize, Debug, Clone, Default)]
#[serde(deny_unknown_fields)]
pub(crate) struct DisksConfig {
    pub(crate) root: Option<std::path::PathBuf>,
    pub(crate) base_images: Option<std::path::PathBuf>,
}

/// Loopback: reachable from this host only.
pub(crate) const DEFAULT_BIND: &str = "127.0.0.1";

impl ServerConfig {
    /// Address the API listens on: `[server] bind`, else loopback.
    pub(crate) fn bind_host(&self) -> &str {
        self.bind
            .as_deref()
            .map(str::trim)
            .filter(|b| !b.is_empty())
            .unwrap_or(DEFAULT_BIND)
    }
}

/// `[server.admission]`: what a deployment may ask of the host.
#[derive(Deserialize, Debug, Clone, Default)]
pub(crate) struct AdmissionConfig {
    /// The security level of a namespace that has none of its own. Defaults to
    /// `baseline`, which refuses privileged containers, host networking and
    /// bind mounts of host paths.
    #[serde(default, rename = "default")]
    pub(crate) default_level: crate::models::security_level::SecurityLevel,
    /// Host directories a bind volume may mount below at every level, for
    /// storage the platform manages itself. Empty unless set.
    #[serde(default)]
    pub(crate) allowed_host_paths: Vec<crate::models::security_level::HostPathPrefix>,
    /// Host directories a VM's image may come from below the `privileged`
    /// level. Kept apart from `allowed_host_paths`, so allowing an image
    /// directory never lets a container bind it. Empty unless set.
    #[serde(default)]
    pub(crate) allowed_image_paths: Vec<crate::models::security_level::HostPathPrefix>,
}

/// `[server.restart]`: how the scheduler restarts failed workloads. See
/// `documentation/design/restart-policy.md`. Durations accept `s`, `m`, `h`
/// and `d` units (`"10s"`, `"5m"`, `"1h30m"`).
#[derive(Deserialize, Debug, Clone)]
pub(crate) struct RestartConfig {
    /// Upper bound of the delay before the first retry.
    #[serde(default = "default_restart_base")]
    pub(crate) base: String,
    /// Upper bound of the delay between two retries, however many failed.
    #[serde(default = "default_restart_cap")]
    pub(crate) cap: String,
    /// Uninterrupted running time after which the attempt counter resets.
    #[serde(default = "default_restart_stable_after")]
    pub(crate) stable_after: String,
    /// What a worker does once its failures would exceed `max_attempts`:
    /// `"backoff"` keeps retrying at `cap`, `"fail"` marks it failed.
    #[serde(default = "default_restart_on_exhaustion")]
    pub(crate) on_exhaustion: String,
    /// Only read when `on_exhaustion = "fail"`.
    #[serde(default = "default_restart_max_attempts")]
    pub(crate) max_attempts: u32,
}

fn default_restart_base() -> String {
    "10s".to_string()
}

fn default_restart_cap() -> String {
    "5m".to_string()
}

fn default_restart_stable_after() -> String {
    "10m".to_string()
}

fn default_restart_on_exhaustion() -> String {
    "backoff".to_string()
}

fn default_restart_max_attempts() -> u32 {
    crate::scheduler::restart::DEFAULT_MAX_ATTEMPTS
}

impl Default for RestartConfig {
    fn default() -> Self {
        RestartConfig {
            base: default_restart_base(),
            cap: default_restart_cap(),
            stable_after: default_restart_stable_after(),
            on_exhaustion: default_restart_on_exhaustion(),
            max_attempts: default_restart_max_attempts(),
        }
    }
}

impl RestartConfig {
    /// The validated policy this section describes.
    pub(crate) fn policy(&self) -> Result<crate::scheduler::restart::RestartPolicy, String> {
        use crate::models::deployments::parse_interval;
        use crate::scheduler::restart::{OnExhaustion, RestartPolicy};

        let duration = |key: &str, value: &str| {
            parse_interval(value).map_err(|e| format!("[server.restart] {key}: {e}"))
        };
        let on_exhaustion: OnExhaustion = self
            .on_exhaustion
            .parse()
            .map_err(|e| format!("[server.restart] on_exhaustion: {e}"))?;
        let policy = RestartPolicy {
            base: duration("base", &self.base)?,
            cap: duration("cap", &self.cap)?,
            stable_after: duration("stable_after", &self.stable_after)?,
            on_exhaustion,
            max_attempts: self.max_attempts,
        };
        policy
            .validate()
            .map_err(|e| format!("[server.restart] {e}"))?;
        Ok(policy)
    }
}

/// Bounds on interactive `exec` sessions.
///
/// Every field here exists because Docker gives us no way to kill an exec
/// once it is running: there is no delete endpoint, and dropping the
/// hijacked connection leaves the process alive in the container. The only
/// leverage we have is refusing to start a session, and stopping to relay it.
/// So the limits are enforced on our side of the wire, and a session that
/// outlives them is disconnected rather than killed.
#[derive(Deserialize, Debug, Clone)]
pub(crate) struct ExecConfig {
    /// Whether `exec` is reachable at all. Off by default: handing out a
    /// shell inside a workload is a capability an operator opts into, not
    /// something that appears because Ring was upgraded.
    #[serde(default)]
    pub(crate) enabled: bool,
    /// Hard ceiling on a single session, in seconds. Reached, the session is
    /// disconnected whatever it is doing.
    #[serde(default = "default_exec_max_duration")]
    pub(crate) max_duration_seconds: u64,
    /// Disconnect after this many seconds with no traffic in either
    /// direction. Catches the common leak: a client that vanished without
    /// closing, leaving a shell waiting on a prompt nobody will ever type at.
    #[serde(default = "default_exec_idle_timeout")]
    pub(crate) idle_timeout_seconds: u64,
    /// Maximum concurrent sessions across the daemon. A shell is far more
    /// expensive than a request, and each one pins a task plus a connection
    /// to the runtime.
    #[serde(default = "default_exec_max_sessions")]
    pub(crate) max_concurrent_sessions: usize,
}

fn default_exec_max_duration() -> u64 {
    // Long enough for real debugging, short enough that a forgotten tab does
    // not hold a shell open overnight.
    4 * 3600
}

fn default_exec_idle_timeout() -> u64 {
    15 * 60
}

fn default_exec_max_sessions() -> usize {
    16
}

impl Default for ExecConfig {
    fn default() -> Self {
        ExecConfig {
            enabled: false,
            max_duration_seconds: default_exec_max_duration(),
            idle_timeout_seconds: default_exec_idle_timeout(),
            max_concurrent_sessions: default_exec_max_sessions(),
        }
    }
}

#[derive(Deserialize, Debug, Clone)]
pub(crate) struct Scheduler {
    #[serde(default = "default_scheduler_interval")]
    pub(crate) interval: u64,
}

fn default_scheduler_interval() -> u64 {
    10
}

impl Default for Scheduler {
    fn default() -> Self {
        Scheduler { interval: 10 }
    }
}

/// Container runtimes. All opt-in: a runtime is only registered when its
/// `enabled` flag is `true`. See `commands::server` for the opt-in + fail-fast
/// registration logic.
#[derive(Deserialize, Debug, Clone, Default)]
pub(crate) struct RuntimesConfig {
    #[serde(default)]
    pub(crate) docker: DockerConfig,
    #[serde(default)]
    pub(crate) podman: PodmanConfig,
    #[serde(default)]
    pub(crate) containerd: ContainerdConfig,
    #[serde(default)]
    pub(crate) cloud_hypervisor: CloudHypervisorConfig,
    #[serde(default)]
    pub(crate) firecracker: FirecrackerConfig,
}

#[derive(Deserialize, Debug, Clone)]
pub(crate) struct DockerConfig {
    /// Whether to register the Docker runtime. Off by default: runtimes are
    /// opt-in. When `true` and the daemon doesn't answer at startup, Ring fails
    /// fast (a requested-but-unreachable runtime is a config error).
    #[serde(default)]
    pub(crate) enabled: bool,
    /// Docker host URL. Examples:
    /// - "unix:///var/run/docker.sock" (default)
    /// - "tcp://192.168.1.100:2375"
    /// - "tcp://192.168.1.100:2376" (with TLS)
    #[serde(default = "default_docker_host")]
    pub(crate) host: String,
    /// Authorize deployments to pull with credentials resolved from the host's
    /// Docker config instead of inlining them. Off by default. A deployment must
    /// *also* set `config.use_host_auth` to activate it: the server authorizes,
    /// the manifest activates.
    #[serde(default)]
    pub(crate) use_host_registry_auth: bool,
    /// Explicit path to the host registry config (Docker `config.json` schema).
    /// When unset, the standard Docker resolution applies (`$DOCKER_CONFIG` then
    /// `~/.docker/config.json`). Set this when the Ring daemon runs as a
    /// different user than the one that ran `docker login`, or to point at a
    /// Podman `containers/auth.json`.
    #[serde(default)]
    pub(crate) host_registry_config: Option<String>,
    /// Size (bytes) at which a container's log file rotates. Defaults to
    /// 10 MiB. Set to 0 to leave container logs to the daemon's own settings.
    /// Applied only when the daemon logs to files (`json-file`, `local`).
    #[serde(default)]
    pub(crate) max_log_bytes: Option<u64>,
    /// How many log files each container keeps, the live one included.
    /// Defaults to 3.
    #[serde(default)]
    pub(crate) max_log_files: Option<u32>,
}

fn default_docker_host() -> String {
    "unix:///var/run/docker.sock".to_string()
}

impl Default for DockerConfig {
    fn default() -> Self {
        DockerConfig {
            enabled: false,
            host: default_docker_host(),
            use_host_registry_auth: false,
            host_registry_config: None,
            max_log_bytes: None,
            max_log_files: None,
        }
    }
}

#[derive(Deserialize, Debug, Clone)]
pub(crate) struct PodmanConfig {
    /// Whether to register the Podman runtime. Off by default (runtimes are
    /// opt-in). Podman exposes a Docker-compatible API via `podman system
    /// service`, so Ring drives it with the same `bollard` client. When `true`
    /// and the socket doesn't answer at startup, Ring fails fast.
    #[serde(default)]
    pub(crate) enabled: bool,
    /// Podman API socket. Defaults to the rootless-first resolution
    /// (`RING_PODMAN_HOST` → `DOCKER_HOST` → `unix:///run/user/$UID/podman/podman.sock`
    /// → `unix:///run/podman/podman.sock`). Override here to pin a specific socket.
    #[serde(default = "default_podman_host")]
    pub(crate) host: String,
    /// Authorize host-resolved registry credentials. See
    /// [`DockerConfig::use_host_registry_auth`]. Podman's `login` writes to
    /// `containers/auth.json` (same schema as Docker's `config.json`); point at
    /// it with `host_registry_config` when it isn't picked up by the default
    /// Docker resolution.
    #[serde(default)]
    pub(crate) use_host_registry_auth: bool,
    /// Explicit path to the host registry config. See
    /// [`DockerConfig::host_registry_config`].
    #[serde(default)]
    pub(crate) host_registry_config: Option<String>,
    /// Size (bytes) at which a container's log file rotates. Defaults to
    /// 10 MiB. Set to 0 to leave container logs to the daemon's own settings.
    /// Applied only when the daemon logs to files (`json-file`, `local`).
    #[serde(default)]
    pub(crate) max_log_bytes: Option<u64>,
    /// How many log files each container keeps, the live one included.
    /// Defaults to 3.
    #[serde(default)]
    pub(crate) max_log_files: Option<u32>,
}

fn default_podman_host() -> String {
    crate::runtime::podman::resolve_socket_host()
}

impl Default for PodmanConfig {
    fn default() -> Self {
        PodmanConfig {
            enabled: false,
            host: default_podman_host(),
            use_host_registry_auth: false,
            host_registry_config: None,
            max_log_bytes: None,
            max_log_files: None,
        }
    }
}

#[derive(Deserialize, Debug, Clone)]
pub(crate) struct ContainerdConfig {
    /// Whether to register the containerd runtime. Off by default (runtimes
    /// are opt-in). Unlike Podman, containerd speaks its own native gRPC API,
    /// so Ring drives it directly with no Docker daemon in between. When `true`
    /// and the socket doesn't answer at startup, Ring fails fast.
    #[serde(default)]
    pub(crate) enabled: bool,
    /// Path to the containerd gRPC Unix socket. Defaults to the stock location
    /// used by `containerd`, k3s and RKE2.
    #[serde(default = "default_containerd_socket")]
    pub(crate) socket: String,
    /// containerd metadata namespace under which Ring creates its images,
    /// snapshots, containers and tasks. This is containerd's own partition
    /// concept (akin to `k8s.io`, `moby`, `default`) and is unrelated to a Ring
    /// deployment namespace — keeping Ring's objects under their own namespace
    /// avoids colliding with Kubernetes or Docker on a shared host.
    #[serde(default = "default_containerd_namespace")]
    pub(crate) namespace: String,
    /// Authorize host-resolved registry credentials. See
    /// [`DockerConfig::use_host_registry_auth`]. containerd has no `login` of
    /// its own; tools like `nerdctl` write to `~/.docker/config.json`, which is
    /// the default this resolves.
    #[serde(default)]
    pub(crate) use_host_registry_auth: bool,
    /// Explicit path to the host registry config. See
    /// [`DockerConfig::host_registry_config`].
    #[serde(default)]
    pub(crate) host_registry_config: Option<String>,
    /// Size (bytes) at which an instance's log file is rotated. Defaults to
    /// 10 MiB. Set to 0 to disable rotation.
    #[serde(default)]
    pub(crate) max_log_bytes: Option<u64>,
    /// How many log files each instance keeps, the live one included.
    /// Defaults to 3.
    #[serde(default)]
    pub(crate) max_log_files: Option<u32>,
}

fn default_containerd_socket() -> String {
    "/run/containerd/containerd.sock".to_string()
}

fn default_containerd_namespace() -> String {
    "ring".to_string()
}

impl Default for ContainerdConfig {
    fn default() -> Self {
        ContainerdConfig {
            enabled: false,
            socket: default_containerd_socket(),
            namespace: default_containerd_namespace(),
            use_host_registry_auth: false,
            host_registry_config: None,
            max_log_bytes: None,
            max_log_files: None,
        }
    }
}

/// User-facing configuration for the Cloud Hypervisor runtime. Parsed from the
/// `[server.runtime.cloud_hypervisor]` section of `config.toml`.
///
/// All fields are optional; when unset, `CloudHypervisorRuntimeConfig::default`
/// falls back to `$RING_CONFIG_DIR/cloud-hypervisor/...`.
#[derive(Deserialize, Debug, Clone, Default)]
pub(crate) struct CloudHypervisorConfig {
    /// Whether to register the Cloud Hypervisor runtime. Off by default
    /// (runtimes are opt-in). When `true` and the `cloud-hypervisor` binary
    /// can't be resolved at startup, Ring fails fast.
    #[serde(default)]
    pub(crate) enabled: bool,
    pub(crate) binary_path: Option<String>,
    pub(crate) firmware_path: Option<String>,
    pub(crate) socket_dir: Option<String>,
    /// Forwarded to `cloud-hypervisor --seccomp <value>`. Accepts `true`
    /// (default), `false` or `log`. Set to `false` on hosts where the kernel
    /// uses syscalls not whitelisted by CH (otherwise VMs die with SIGSYS).
    pub(crate) seccomp: Option<String>,
    /// Maximum size (bytes) for a per-VM console log before rotation kicks
    /// in. Defaults to 10 MiB. Set to 0 to disable rotation entirely.
    pub(crate) max_console_log_bytes: Option<u64>,
    /// How many rotated console log backups to keep alongside the live file
    /// (`.console.log.1`, `.console.log.2`, ...). Defaults to 3.
    pub(crate) max_console_log_backups: Option<u32>,
    /// Filesystem of the cloud-init seed: `vfat` (default), which stock
    /// cloud-init reads, or `ext4` for guest kernels without vfat.
    pub(crate) cidata_format: Option<crate::hypervisor::cloud_init::CidataFormat>,
    /// Start a VM with a network even when its isolation from the other
    /// guests and the host could not be set up (Ring without CAP_NET_ADMIN).
    /// Off by default; for development hosts only.
    pub(crate) allow_unisolated_guests: Option<bool>,
}

/// User-facing configuration for the Firecracker runtime. Parsed from the
/// `[server.runtime.firecracker]` section of `config.toml`.
///
/// All fields are optional; when unset, `FirecrackerRuntimeConfig::default`
/// falls back to `$RING_CONFIG_DIR/firecracker/...`.
#[derive(Deserialize, Debug, Clone, Default)]
pub(crate) struct FirecrackerConfig {
    /// Whether to register the Firecracker runtime. Off by default (runtimes
    /// are opt-in). When `true` and the `firecracker` binary can't be resolved
    /// at startup, Ring fails fast.
    #[serde(default)]
    pub(crate) enabled: bool,
    pub(crate) binary_path: Option<String>,
    /// Path to the uncompressed kernel image (`vmlinux`). Firecracker boots a
    /// kernel directly — there is no firmware step like Cloud Hypervisor.
    pub(crate) kernel_path: Option<String>,
    pub(crate) socket_dir: Option<String>,
    /// Kernel command line passed to every microVM.
    pub(crate) boot_args: Option<String>,
    /// Maximum size (bytes) for a per-VM console log before rotation kicks
    /// in. Defaults to 10 MiB. Set to 0 to disable rotation entirely.
    pub(crate) max_console_log_bytes: Option<u64>,
    /// How many rotated console log backups to keep alongside the live file
    /// (`.console.log.1`, `.console.log.2`, ...). Defaults to 3.
    pub(crate) max_console_log_backups: Option<u32>,
    /// Path to the `ring-init` binary, booted as the initramfs of a microVM
    /// whose image is a squashfs. Defaults to `<config dir>/firecracker/ring-init`.
    pub(crate) init_path: Option<String>,
    /// Size (MiB) of the writable layer each microVM gets over a squashfs
    /// image. The file is sparse: only what the guest writes takes disk space.
    /// Defaults to 1024.
    pub(crate) overlay_size_mib: Option<u64>,
    /// Filesystem of the cloud-init seed of an ext4 microVM: `ext4` (default),
    /// which minimal kernels without vfat can mount, or `vfat`, the one stock
    /// cloud-init reads.
    pub(crate) cidata_format: Option<crate::hypervisor::cloud_init::CidataFormat>,
    /// Start a microVM even when its isolation from the other guests and the
    /// host could not be set up (Ring without CAP_NET_ADMIN). Off by default;
    /// for development hosts only.
    pub(crate) allow_unisolated_guests: Option<bool>,
}

/// User-facing configuration for the embedded web dashboard. Off by default
/// to keep the server surface minimal until an operator opts in.
#[derive(Deserialize, Debug, Clone)]
pub(crate) struct DashboardConfig {
    /// When true, `ring server start` spawns the dashboard on
    /// `listen_address`. When false (the default), the dashboard is not
    /// served by this Ring instance — operators can still run
    /// `ring dashboard` locally against any API.
    #[serde(default)]
    pub(crate) enabled: bool,
    /// `host:port` for the dashboard to bind to. Distinct from the API
    /// port to keep concerns separated.
    #[serde(default = "default_dashboard_listen_address")]
    pub(crate) listen_address: String,
}

fn default_dashboard_listen_address() -> String {
    "127.0.0.1:3031".to_string()
}

impl Default for DashboardConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            listen_address: default_dashboard_listen_address(),
        }
    }
}

/// `[server.telemetry]` — OpenTelemetry export. One sub-block per signal so the
/// table can grow without breaking existing configs. Each signal is independent
/// and opt-in: `traces` (spans), `metrics` (per-deployment runtime gauges), and
/// `logs` (server log events) can each be enabled on their own, and with all
/// three disabled (the default) no exporter is built and Ring runs exactly as
/// before.
#[derive(Deserialize, Debug, Clone, Default)]
pub(crate) struct TelemetryConfig {
    #[serde(default)]
    pub(crate) traces: TracesConfig,
    #[serde(default)]
    pub(crate) metrics: MetricsConfig,
    #[serde(default)]
    pub(crate) logs: LogsConfig,
}

/// `[server.telemetry.traces]` — OTLP/gRPC span export. Opt-in: with `enabled`
/// false (the default) no exporter is built and Ring runs exactly as before.
///
/// Standard `OTEL_*` environment variables override the TOML values so a
/// deployment can point Ring at its collector without editing the file:
/// `OTEL_EXPORTER_OTLP_ENDPOINT` overrides `endpoint`, `OTEL_SERVICE_NAME`
/// overrides `service_name`. Resolution order is env > TOML > built-in default.
#[derive(Deserialize, Debug, Clone)]
pub(crate) struct TracesConfig {
    #[serde(default)]
    pub(crate) enabled: bool,
    /// OTLP/gRPC collector endpoint, e.g. `http://collector:4317`.
    #[serde(default = "default_traces_endpoint")]
    pub(crate) endpoint: String,
    /// `service.name` resource attribute reported to the collector.
    #[serde(default = "default_traces_service_name")]
    pub(crate) service_name: String,
    /// Sampler: `parent_based_always_on` (default) follows an upstream decision
    /// and samples roots; `always_on`, `always_off`, or `ratio:<0..1>` (e.g.
    /// `ratio:0.1` for 10%, wrapped in parent-based).
    #[serde(default = "default_traces_sampler")]
    pub(crate) sampler: String,
}

fn default_traces_endpoint() -> String {
    "http://127.0.0.1:4317".to_string()
}

fn default_traces_service_name() -> String {
    "ring-server".to_string()
}

fn default_traces_sampler() -> String {
    "parent_based_always_on".to_string()
}

impl Default for TracesConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            endpoint: default_traces_endpoint(),
            service_name: default_traces_service_name(),
            sampler: default_traces_sampler(),
        }
    }
}

impl TracesConfig {
    /// Effective collector endpoint: `OTEL_EXPORTER_OTLP_ENDPOINT` (or the
    /// traces-specific `OTEL_EXPORTER_OTLP_TRACES_ENDPOINT`, which wins per the
    /// OTLP spec) overrides the configured value.
    pub(crate) fn resolved_endpoint(&self) -> String {
        std::env::var("OTEL_EXPORTER_OTLP_TRACES_ENDPOINT")
            .or_else(|_| std::env::var("OTEL_EXPORTER_OTLP_ENDPOINT"))
            .unwrap_or_else(|_| self.endpoint.clone())
    }

    /// Effective `service.name`: `OTEL_SERVICE_NAME` overrides the configured
    /// value.
    pub(crate) fn resolved_service_name(&self) -> String {
        std::env::var("OTEL_SERVICE_NAME").unwrap_or_else(|_| self.service_name.clone())
    }
}

/// `[server.telemetry.metrics]` — OTLP/gRPC metric export (push). Opt-in: with
/// `enabled` false (the default) no meter provider is built. When on, an
/// `SdkMeterProvider` periodically exports the same per-deployment runtime
/// gauges the Prometheus `/metrics` endpoint already serves (CPU, memory,
/// network, disk, PIDs, instance count), read from the background stats cache
/// so no extra runtime round-trip is added.
///
/// `OTEL_EXPORTER_OTLP_METRICS_ENDPOINT` then `OTEL_EXPORTER_OTLP_ENDPOINT`
/// override `endpoint`; `OTEL_SERVICE_NAME` overrides `service_name`.
#[derive(Deserialize, Debug, Clone)]
pub(crate) struct MetricsConfig {
    #[serde(default)]
    pub(crate) enabled: bool,
    /// OTLP/gRPC collector endpoint, e.g. `http://collector:4317`.
    #[serde(default = "default_metrics_endpoint")]
    pub(crate) endpoint: String,
    /// `service.name` resource attribute reported to the collector.
    #[serde(default = "default_metrics_service_name")]
    pub(crate) service_name: String,
    /// Push interval in seconds. The meter provider reads the stats snapshot and
    /// exports on this cadence; the values are at most one stats-cache refresh
    /// stale regardless (the cache refreshes on the scheduler interval).
    #[serde(default = "default_metrics_interval_seconds")]
    pub(crate) interval_seconds: u64,
}

fn default_metrics_endpoint() -> String {
    "http://127.0.0.1:4317".to_string()
}

fn default_metrics_service_name() -> String {
    "ring-server".to_string()
}

fn default_metrics_interval_seconds() -> u64 {
    15
}

impl Default for MetricsConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            endpoint: default_metrics_endpoint(),
            service_name: default_metrics_service_name(),
            interval_seconds: default_metrics_interval_seconds(),
        }
    }
}

impl MetricsConfig {
    /// Effective collector endpoint: the metrics-specific
    /// `OTEL_EXPORTER_OTLP_METRICS_ENDPOINT` wins, then the shared
    /// `OTEL_EXPORTER_OTLP_ENDPOINT`, then the configured value.
    pub(crate) fn resolved_endpoint(&self) -> String {
        std::env::var("OTEL_EXPORTER_OTLP_METRICS_ENDPOINT")
            .or_else(|_| std::env::var("OTEL_EXPORTER_OTLP_ENDPOINT"))
            .unwrap_or_else(|_| self.endpoint.clone())
    }

    /// Effective `service.name`: `OTEL_SERVICE_NAME` overrides the configured
    /// value.
    pub(crate) fn resolved_service_name(&self) -> String {
        std::env::var("OTEL_SERVICE_NAME").unwrap_or_else(|_| self.service_name.clone())
    }

    /// Push interval, floored at 1s so a misconfigured `0` cannot spin.
    pub(crate) fn resolved_interval_seconds(&self) -> u64 {
        self.interval_seconds.max(1)
    }
}

/// `[server.telemetry.logs]` — OTLP/gRPC log export (push). Opt-in: with
/// `enabled` false (the default) no logger provider is built and logs go only
/// to the console. When on, `tracing` events are bridged to an
/// `SdkLoggerProvider` and exported over OTLP, in addition to the console.
///
/// `OTEL_EXPORTER_OTLP_LOGS_ENDPOINT` then `OTEL_EXPORTER_OTLP_ENDPOINT`
/// override `endpoint`; `OTEL_SERVICE_NAME` overrides `service_name`.
#[derive(Deserialize, Debug, Clone)]
pub(crate) struct LogsConfig {
    #[serde(default)]
    pub(crate) enabled: bool,
    /// OTLP/gRPC collector endpoint, e.g. `http://collector:4317`.
    #[serde(default = "default_logs_endpoint")]
    pub(crate) endpoint: String,
    /// `service.name` resource attribute reported to the collector.
    #[serde(default = "default_logs_service_name")]
    pub(crate) service_name: String,
}

fn default_logs_endpoint() -> String {
    "http://127.0.0.1:4317".to_string()
}

fn default_logs_service_name() -> String {
    "ring-server".to_string()
}

impl Default for LogsConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            endpoint: default_logs_endpoint(),
            service_name: default_logs_service_name(),
        }
    }
}

impl LogsConfig {
    /// Effective collector endpoint: the logs-specific
    /// `OTEL_EXPORTER_OTLP_LOGS_ENDPOINT` wins, then the shared
    /// `OTEL_EXPORTER_OTLP_ENDPOINT`, then the configured value.
    pub(crate) fn resolved_endpoint(&self) -> String {
        std::env::var("OTEL_EXPORTER_OTLP_LOGS_ENDPOINT")
            .or_else(|_| std::env::var("OTEL_EXPORTER_OTLP_ENDPOINT"))
            .unwrap_or_else(|_| self.endpoint.clone())
    }

    /// Effective `service.name`: `OTEL_SERVICE_NAME` overrides the configured
    /// value.
    pub(crate) fn resolved_service_name(&self) -> String {
        std::env::var("OTEL_SERVICE_NAME").unwrap_or_else(|_| self.service_name.clone())
    }
}

#[cfg(test)]
mod telemetry_tests {
    use super::*;

    #[test]
    fn traces_disabled_by_default() {
        let c = TracesConfig::default();
        assert!(!c.enabled);
        assert_eq!(c.endpoint, "http://127.0.0.1:4317");
        assert_eq!(c.service_name, "ring-server");
        assert_eq!(c.sampler, "parent_based_always_on");
    }

    #[test]
    fn telemetry_absent_from_toml_yields_disabled_signals() {
        // A `[server]` table with no telemetry block must not enable anything.
        let cfg: ServerConfig = toml::from_str("").unwrap();
        assert!(!cfg.telemetry.traces.enabled);
        assert!(!cfg.telemetry.metrics.enabled);
        assert!(!cfg.telemetry.logs.enabled);
    }

    #[test]
    fn metrics_disabled_by_default() {
        let c = MetricsConfig::default();
        assert!(!c.enabled);
        assert_eq!(c.endpoint, "http://127.0.0.1:4317");
        assert_eq!(c.service_name, "ring-server");
        assert_eq!(c.interval_seconds, 15);
    }

    #[test]
    fn logs_disabled_by_default() {
        let c = LogsConfig::default();
        assert!(!c.enabled);
        assert_eq!(c.endpoint, "http://127.0.0.1:4317");
        assert_eq!(c.service_name, "ring-server");
    }

    #[test]
    fn metrics_and_logs_blocks_parse_from_toml() {
        let cfg: ServerConfig = toml::from_str(
            r#"
            [telemetry.metrics]
            enabled = true
            endpoint = "http://collector:4317"
            interval_seconds = 30

            [telemetry.logs]
            enabled = true
            endpoint = "http://collector:4318"
            "#,
        )
        .unwrap();
        assert!(cfg.telemetry.metrics.enabled);
        assert_eq!(cfg.telemetry.metrics.endpoint, "http://collector:4317");
        assert_eq!(cfg.telemetry.metrics.interval_seconds, 30);
        assert!(cfg.telemetry.logs.enabled);
        assert_eq!(cfg.telemetry.logs.endpoint, "http://collector:4318");
    }

    #[test]
    fn metrics_interval_zero_is_floored_to_one() {
        let c = MetricsConfig {
            interval_seconds: 0,
            ..Default::default()
        };
        assert_eq!(c.resolved_interval_seconds(), 1);
    }

    #[test]
    fn signals_are_independent() {
        // Enabling metrics alone must leave traces and logs off.
        let cfg: ServerConfig = toml::from_str(
            r#"
            [telemetry.metrics]
            enabled = true
            "#,
        )
        .unwrap();
        assert!(cfg.telemetry.metrics.enabled);
        assert!(!cfg.telemetry.traces.enabled);
        assert!(!cfg.telemetry.logs.enabled);
    }

    #[test]
    fn traces_block_parses_from_toml() {
        let cfg: ServerConfig = toml::from_str(
            r#"
            [telemetry.traces]
            enabled = true
            endpoint = "http://collector:4317"
            service_name = "ring-prod"
            sampler = "ratio:0.25"
            "#,
        )
        .unwrap();
        assert!(cfg.telemetry.traces.enabled);
        assert_eq!(cfg.telemetry.traces.endpoint, "http://collector:4317");
        assert_eq!(cfg.telemetry.traces.service_name, "ring-prod");
        assert_eq!(cfg.telemetry.traces.sampler, "ratio:0.25");
    }
}

#[cfg(test)]
mod restart_tests {
    use super::*;
    use crate::scheduler::restart::{OnExhaustion, RestartPolicy};
    use std::time::Duration;

    #[test]
    fn absent_section_yields_the_default_policy() {
        let cfg: ServerConfig = toml::from_str("").unwrap();
        assert_eq!(cfg.restart.policy(), Ok(RestartPolicy::default()));
    }

    #[test]
    fn section_overrides_parse() {
        let cfg: ServerConfig = toml::from_str(
            r#"
            [restart]
            base = "5s"
            cap = "1h"
            stable_after = "30m"
            on_exhaustion = "fail"
            max_attempts = 3
            "#,
        )
        .unwrap();
        assert_eq!(
            cfg.restart.policy(),
            Ok(RestartPolicy {
                base: Duration::from_secs(5),
                cap: Duration::from_secs(3600),
                stable_after: Duration::from_secs(1800),
                on_exhaustion: OnExhaustion::Fail,
                max_attempts: 3,
            })
        );
    }

    #[test]
    fn invalid_values_are_rejected() {
        for toml in [
            "[restart]\nbase = \"soon\"",
            "[restart]\non_exhaustion = \"never\"",
            "[restart]\nbase = \"10m\"\ncap = \"1m\"",
            "[restart]\nmax_attempts = 0",
        ] {
            let cfg: ServerConfig = toml::from_str(toml).unwrap();
            assert!(cfg.restart.policy().is_err(), "accepted: {toml}");
        }
    }
}

#[cfg(test)]
mod bind_tests {
    use super::*;

    fn parse(toml_str: &str) -> ServerConfig {
        toml::from_str(toml_str).expect("test TOML must parse")
    }

    #[test]
    fn the_api_listens_on_loopback_by_default() {
        assert_eq!(parse("").bind_host(), "127.0.0.1");
        assert_eq!(ServerConfig::default().bind_host(), "127.0.0.1");
        assert_eq!(parse("bind = \"  \"").bind_host(), "127.0.0.1");
    }

    #[test]
    fn bind_sets_the_listen_address() {
        assert_eq!(parse("bind = \"0.0.0.0\"").bind_host(), "0.0.0.0");
    }
}

#[cfg(test)]
mod admission_tests {
    use super::*;
    use crate::models::security_level::SecurityLevel;

    #[test]
    fn namespaces_default_to_baseline() {
        let cfg: ServerConfig = toml::from_str("").unwrap();
        assert_eq!(cfg.admission.default_level, SecurityLevel::Baseline);
    }

    #[test]
    fn the_default_level_is_configurable() {
        let cfg: ServerConfig = toml::from_str("[admission]\ndefault = \"privileged\"").unwrap();
        assert_eq!(cfg.admission.default_level, SecurityLevel::Privileged);
    }

    #[test]
    fn an_unknown_level_is_refused() {
        assert!(toml::from_str::<ServerConfig>("[admission]\ndefault = \"root\"").is_err());
    }

    #[test]
    fn allowed_host_paths_are_checked_on_load() {
        let cfg: ServerConfig =
            toml::from_str("[admission]\nallowed_host_paths = [\"/mnt/zerofs\"]").unwrap();
        assert_eq!(cfg.admission.allowed_host_paths.len(), 1);
        assert!(
            toml::from_str::<ServerConfig>("[admission]\nallowed_host_paths = [\"/\"]").is_err()
        );
        assert!(
            toml::from_str::<ServerConfig>("[admission]\nallowed_host_paths = [\"/mnt/../etc\"]")
                .is_err()
        );
    }
}
