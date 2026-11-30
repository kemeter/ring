use thiserror::Error;

#[derive(Debug, Error)]
pub enum RuntimeError {
    #[error("image not found: {0}")]
    ImageNotFound(String),
    #[error("image pull failed: {0}")]
    ImagePullFailed(String),
    /// Not a failure: the image is being pulled in the background, and the
    /// start is tried again on a later pass. Never counted as a failed start.
    #[error("image {0} is being pulled")]
    ImagePulling(String),
    #[error("instance creation failed: {0}")]
    InstanceCreationFailed(String),
    // Part of the runtime error contract; not constructed on every code path yet.
    #[allow(dead_code)]
    #[error("config not found: {0}")]
    ConfigNotFound(String),
    #[allow(dead_code)]
    #[error("config key not found: {0}")]
    ConfigKeyNotFound(String),
    #[error("network creation failed: {0}")]
    NetworkCreationFailed(String),
    #[error("stats fetch failed: {0}")]
    StatsFetchFailed(String),
    /// Permanent: VM firmware/kernel file not found at the configured path.
    /// Retrying won't help — the operator must fix `firmware_path`.
    #[error("firmware not found: {0}")]
    FirmwareNotFound(String),
    /// Transient: the VM process failed to start or boot (seccomp kill, KVM
    /// access, transient API socket error). Worth retrying.
    #[error("VM start failed: {0}")]
    VmStartFailed(String),
    /// A published host port is already bound by another process. Matches
    /// the Docker daemon's "port is already allocated" rejection: surface the
    /// conflict to the user immediately instead of booting a VM whose ports
    /// would silently never be reachable.
    #[error("port {0} is already allocated")]
    PortAlreadyInUse(u16),
    /// A persistent disk is still attached to another instance, typically the
    /// one a redeploy replaces and that has not finished stopping. Two VMs on
    /// one disk would corrupt it, so the start waits for the next pass.
    #[error("disk {0} is in use by instance {1}")]
    DiskInUse(String, String),
    /// Permanent until the operator acts: the guest network could not be
    /// isolated (Ring lacks CAP_NET_ADMIN), and the runtime does not allow
    /// guests without isolation.
    #[error("guest network isolation unavailable: {0}")]
    GuestIsolationUnavailable(String),
    /// The image the runtime opened is not one admission allowed: it changed
    /// since the check (a link swapped), or no check was made. The scheduler
    /// checks again before the next start.
    #[error("image not admitted: {0}")]
    ImageNotAdmitted(String),
    /// Permanent (best-effort): the host doesn't have enough free memory to
    /// honour the deployment's requested/limited memory at boot time. Retrying
    /// on the next scheduler tick won't help — the memory isn't coming back on
    /// its own — so this maps to a terminal status rather than a crash loop.
    /// The string carries the actionable "need X, have Y" detail.
    #[error("insufficient resources: {0}")]
    InsufficientResources(String),
    #[error("runtime error: {0}")]
    Other(String),
    #[error(transparent)]
    Io(#[from] std::io::Error),
    #[error(transparent)]
    Json(#[from] serde_json::Error),
}
