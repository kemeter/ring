use super::client::{
    CloudHypervisorClient, ConsoleConfig, CpuConfig, DiskConfig, FsConfig, MemoryConfig, NetConfig,
    PayloadConfig, VmConfig,
};
use crate::config::config::get_config_dir;
use crate::config::server::CloudHypervisorConfig;
use crate::hypervisor::error::RuntimeError;
use crate::hypervisor::host_net::cid_for_instance;
use crate::hypervisor::image::VmImage;
use crate::hypervisor::instance_driver::{InstanceDriver, Observation};
use crate::hypervisor::lifecycle_trait::{Log, RuntimeLifecycle, classify_log, extract_date};
use crate::hypervisor::port_forwarder::{self, PortForwarder};
use crate::hypervisor::virtiofs::{self, VirtiofsMount};
use crate::hypervisor::vm_exits::{self, VmExits, Watched};
use crate::models::deployments::Deployment;
use crate::models::health_check::HealthCheckStatus;
use crate::models::restart_state::{LOGS_TAIL_LINES, Termination, logs_tail};
use crate::models::volume::ResolvedMount;
use crate::runtime::docker::tiny_id;
use async_trait::async_trait;
use chrono::{DateTime, Utc};
use futures::stream::{self, StreamExt};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Mutex;
use tokio::io::AsyncReadExt;
use tokio::process::Command;

/// Resolved runtime configuration for Cloud Hypervisor.
///
/// Built from the user-facing `config::config::CloudHypervisorConfig` with
/// defaults filled in. Paths here are always absolute and ready to use.
pub(crate) struct CloudHypervisorRuntimeConfig {
    /// Path to the cloud-hypervisor binary.
    pub binary_path: String,
    /// Path to the firmware (hypervisor-fw).
    pub firmware_path: String,
    /// Directory for VM API sockets and instance disk images.
    pub socket_dir: String,
    /// Forwarded to `cloud-hypervisor --seccomp <value>` when set. None means
    /// CH applies its own default (kill on violation).
    pub seccomp: Option<String>,
    /// Size threshold (bytes) past which the rotation task shifts
    /// `<id>.console.log` to `.1`, `.1` to `.2`, etc. 0 disables rotation.
    pub max_console_log_bytes: u64,
    /// How many rotated backups to keep alongside the live console log.
    pub max_console_log_backups: u32,
    /// Filesystem of the cloud-init seed attached to each VM.
    pub cidata_format: crate::hypervisor::cloud_init::CidataFormat,
    /// Start a VM with a network even without guest isolation.
    pub allow_unisolated_guests: bool,
}

impl Default for CloudHypervisorRuntimeConfig {
    fn default() -> Self {
        let base_dir = get_config_dir();
        Self {
            binary_path: "cloud-hypervisor".to_string(),
            firmware_path: format!("{}/cloud-hypervisor/vmlinux", base_dir),
            socket_dir: format!("{}/cloud-hypervisor/sockets", base_dir),
            seccomp: None,
            max_console_log_bytes: 10 * 1024 * 1024,
            max_console_log_backups: 3,
            cidata_format: Default::default(),
            allow_unisolated_guests: false,
        }
    }
}

impl CloudHypervisorRuntimeConfig {
    /// Whether the cloud-hypervisor binary is actually present, so the runtime
    /// can be registered only when it can run. Mirrors the Docker `ping()` gate:
    /// no point advertising a runtime that fails on the first deployment.
    ///
    /// An absolute/relative path must exist on disk; a bare name (the default,
    /// `cloud-hypervisor`) is looked up across `PATH`.
    pub(crate) fn is_available(&self) -> bool {
        let binary = &self.binary_path;
        if binary.contains('/') {
            return std::path::Path::new(binary).exists();
        }
        std::env::var_os("PATH")
            .map(|paths| std::env::split_paths(&paths).any(|dir| dir.join(binary).exists()))
            .unwrap_or(false)
    }

    /// Merge a user-facing config section with the defaults. Any field left
    /// unset in `user` falls back to `CloudHypervisorRuntimeConfig::default`.
    pub(crate) fn from_user_config(user: &CloudHypervisorConfig) -> Self {
        let defaults = Self::default();
        Self {
            binary_path: user.binary_path.clone().unwrap_or(defaults.binary_path),
            firmware_path: user.firmware_path.clone().unwrap_or(defaults.firmware_path),
            socket_dir: user.socket_dir.clone().unwrap_or(defaults.socket_dir),
            seccomp: user.seccomp.clone(),
            max_console_log_bytes: user
                .max_console_log_bytes
                .unwrap_or(defaults.max_console_log_bytes),
            max_console_log_backups: user
                .max_console_log_backups
                .unwrap_or(defaults.max_console_log_backups),
            cidata_format: user.cidata_format.unwrap_or(defaults.cidata_format),
            allow_unisolated_guests: user
                .allow_unisolated_guests
                .unwrap_or(defaults.allow_unisolated_guests),
        }
    }
}

/// The instance a file of the socket directory belongs to, and what the file
/// is: `ch-1234-abcd.virtiofs-0.sock` is `("ch-1234-abcd", ".virtiofs-0.sock")`.
/// Instance ids hold no dot, so everything from the first dot on names the
/// file's role.
fn split_instance_file(name: &str) -> Option<(&str, &str)> {
    let dot = name.find('.')?;
    (dot > 0).then(|| name.split_at(dot))
}

/// The suffix of the files [`write_new_file`] stages content in.
const STAGING_SUFFIX: &str = ".tmp";

/// A staging file of its own for one [`write_new_file`] of `path`:
/// `<path>.<uuid>.tmp`.
fn new_file_staging(path: &Path) -> PathBuf {
    let mut staging = path.as_os_str().to_os_string();
    staging.push(format!(
        ".{}{STAGING_SUFFIX}",
        uuid::Uuid::new_v4().simple()
    ));
    PathBuf::from(staging)
}

/// Remove what [`write_new_file`] of `path` left after a crash: its staging
/// files, and the fixed `<path>.tmp` an earlier Ring staged in.
async fn remove_new_file_leftovers(path: &Path) {
    let (Some(dir), Some(name)) = (path.parent(), path.file_name().and_then(|n| n.to_str())) else {
        return;
    };
    let _ = tokio::fs::remove_file(dir.join(format!("{name}{STAGING_SUFFIX}"))).await;
    let Ok(mut entries) = tokio::fs::read_dir(dir).await else {
        return;
    };
    let prefix = format!("{name}.");
    while let Ok(Some(entry)) = entries.next_entry().await {
        let file = entry.file_name();
        let Some(file) = file.to_str() else {
            continue;
        };
        if file
            .strip_prefix(&prefix)
            .and_then(|rest| rest.strip_suffix(STAGING_SUFFIX))
            .is_some_and(|id| uuid::Uuid::try_parse(id).is_ok())
        {
            let _ = tokio::fs::remove_file(entry.path()).await;
        }
    }
}

/// Create `path` holding `content`, whole or not at all, and never over an
/// existing file (`AlreadyExists`): the content is written and synced under
/// another name first, then linked to `path`, so a crash never leaves it
/// empty or cut short. The staging file is created anew under a name of its
/// own, never opened as it exists: one a crash left linked to a published
/// file would otherwise write through to it, and two writers would share it.
/// Fails when the directory cannot be synced, as the new name may then not
/// last.
fn write_new_file(path: &Path, content: &[u8]) -> std::io::Result<()> {
    use std::io::Write as _;
    use std::os::unix::fs::OpenOptionsExt as _;
    let staging = new_file_staging(path);
    let created = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&staging);
    let written = created
        .and_then(|mut file| {
            let written = file.write_all(content).and_then(|()| file.sync_all());
            if written.is_err() {
                let _ = std::fs::remove_file(&staging);
            }
            written
        })
        .and_then(|()| {
            let linked = std::fs::hard_link(&staging, path);
            let _ = std::fs::remove_file(&staging);
            linked
        });
    written?;
    // The new name lasts once the directory is synced too.
    if let Some(dir) = path.parent() {
        std::fs::File::open(dir).and_then(|dir| dir.sync_all())?;
    }
    Ok(())
}

/// Disks are always raw images, said explicitly: left to autodetection, Cloud
/// Hypervisor would open a QCOW2 image, and the backing file it names,
/// wherever that lies on the host.
const RAW_IMAGE: &str = "Raw";

pub struct CloudHypervisorLifecycle {
    config: CloudHypervisorRuntimeConfig,
    /// Live virtiofsd processes, keyed by VM instance id. The daemon stays
    /// up as long as the VM is running; dropping the entry kills the daemon
    /// and unlinks its socket. Wrapped in a sync `Mutex` because it is only
    /// touched briefly to insert/remove — never across `.await`.
    virtiofs_mounts: Mutex<HashMap<String, Vec<VirtiofsMount>>>,
    /// Live socat port-forwarders, keyed by VM instance id. Same lifetime
    /// rules as `virtiofs_mounts`: dropping the entry kills the socat.
    port_forwarders: Mutex<HashMap<String, Vec<PortForwarder>>>,
    /// PID + memory limit (bytes) per instance. PID is captured at spawn so
    /// stats lookups can read /proc/<pid>/* without shelling out to pgrep;
    /// the memory limit is what we passed to CH at boot so stats can report
    /// `usage_percent` without a second round-trip to the CH API socket.
    /// Removed on stop. Absence means the VM is gone (or was never tracked
    /// by this process — e.g. inherited across a ring-server restart).
    pids: Mutex<HashMap<String, InstanceProcessInfo>>,
    /// How each cloud-hypervisor process this server spawned exited.
    exits: VmExits,
    /// Starts under way, to tell one cut short from an instance.
    starts: crate::hypervisor::starts::Starts,
    /// Whether an adoption pass of the instances started before owner files
    /// completed (see [`Self::adopt_ownerless_instances`]).
    adopted: std::sync::atomic::AtomicBool,
    /// One adoption pass at a time.
    adoption: tokio::sync::Mutex<()>,
}

#[derive(Clone, Copy, Debug)]
pub(crate) struct InstanceProcessInfo {
    pub pid: u32,
    pub memory_limit_bytes: u64,
}

impl CloudHypervisorLifecycle {
    pub fn new(config: CloudHypervisorRuntimeConfig) -> Self {
        Self {
            config,
            virtiofs_mounts: Mutex::new(HashMap::new()),
            port_forwarders: Mutex::new(HashMap::new()),
            pids: Mutex::new(HashMap::new()),
            exits: VmExits::default(),
            starts: Default::default(),
            adopted: Default::default(),
            adoption: Default::default(),
        }
    }

    /// Spawn a background task that walks the socket directory every 60s and
    /// rotates any `*.console.log` past the configured size threshold. Returns
    /// the handle so the caller (typically `ring-server`) can abort it on
    /// shutdown. No-op (returns a stub task) when rotation is disabled.
    pub fn spawn_console_log_rotator(&self) -> tokio::task::JoinHandle<()> {
        let dir = std::path::PathBuf::from(&self.config.socket_dir);
        let max_bytes = self.config.max_console_log_bytes;
        let max_backups = self.config.max_console_log_backups;
        tokio::spawn(async move {
            if max_bytes == 0 {
                tracing::info!("CH console log rotation disabled (max_console_log_bytes = 0)");
                return;
            }
            tracing::info!(
                "CH console log rotator armed: dir={:?} max_bytes={} max_backups={}",
                dir,
                max_bytes,
                max_backups
            );
            let mut ticker = tokio::time::interval(tokio::time::Duration::from_secs(60));
            // Skip the initial tick so we don't run a sweep before the
            // socket_dir has been populated.
            ticker.tick().await;
            loop {
                ticker.tick().await;
                tracing::debug!("CH console log rotator: sweeping {:?}", dir);
                crate::hypervisor::console_logs::rotate_all_in_dir(&dir, max_bytes, max_backups)
                    .await;
            }
        })
    }

    fn instance_share_dir(&self, instance_id: &str) -> PathBuf {
        PathBuf::from(&self.config.socket_dir).join(format!("{}.shares", instance_id))
    }

    fn virtiofs_socket_path(&self, instance_id: &str, idx: usize) -> PathBuf {
        PathBuf::from(&self.config.socket_dir)
            .join(format!("{}.virtiofs-{}.sock", instance_id, idx))
    }

    fn named_volume_dir(&self, namespace: &str, name: &str) -> PathBuf {
        PathBuf::from(&self.config.socket_dir)
            .join("volumes")
            .join(namespace)
            .join(name)
    }

    fn socket_path(&self, instance_id: &str) -> PathBuf {
        PathBuf::from(&self.config.socket_dir).join(format!("{}.sock", instance_id))
    }

    fn instance_image_path(&self, instance_id: &str) -> PathBuf {
        PathBuf::from(&self.config.socket_dir).join(format!("{}.raw", instance_id))
    }

    fn cidata_iso_path(&self, instance_id: &str) -> PathBuf {
        PathBuf::from(&self.config.socket_dir).join(format!("{}.cidata.iso", instance_id))
    }

    fn console_log_path(&self, instance_id: &str) -> PathBuf {
        PathBuf::from(&self.config.socket_dir).join(format!("{}.console.log", instance_id))
    }

    fn deployment_prefix(deployment_id: &str) -> String {
        format!("ch-{}-", &deployment_id[..8.min(deployment_id.len())])
    }

    /// `<instance>.owner`, holding the full id of the deployment the instance
    /// belongs to. An instance id only carries the first 8 characters of it,
    /// to keep socket paths short, and two deployments can share those.
    fn owner_path(&self, instance_id: &str) -> PathBuf {
        PathBuf::from(&self.config.socket_dir).join(format!("{}.owner", instance_id))
    }

    /// `<instance>.owner-ambiguous`, listing the deployments an instance
    /// started before owner files could belong to, when there were several.
    /// Kept so the instance is never given to one of them later, once the
    /// others are purged from the database: only an operator decides.
    fn ambiguity_path(&self, instance_id: &str) -> PathBuf {
        PathBuf::from(&self.config.socket_dir).join(format!("{}.owner-ambiguous", instance_id))
    }

    /// The deployment an instance belongs to, as its owner file says, trimmed
    /// of surrounding whitespace (an operator's editor adds a newline). None
    /// for an instance without one (started before owner files); an error
    /// when the file cannot be read or is empty, which says nothing of whose
    /// it is.
    async fn owner_of(&self, instance_id: &str) -> std::io::Result<Option<String>> {
        let path = self.owner_path(instance_id);
        match tokio::fs::read_to_string(&path).await {
            Ok(owner) if owner.trim().is_empty() => Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                format!("{} names no deployment", path.display()),
            )),
            Ok(owner) => Ok(Some(owner.trim().to_string())),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(e),
        }
    }

    /// Write the owner file of a new instance, before anything else of it
    /// exists, so no file of the instance is ever without an owner. Fails if
    /// the instance already has one. The file appears whole or not at all: a
    /// partial id, after a crash, would name no deployment.
    fn claim(&self, instance_id: &str, deployment_id: &str) -> std::io::Result<()> {
        crate::runtime::config_files::create_private_dir(Path::new(&self.config.socket_dir))?;
        write_new_file(&self.owner_path(instance_id), deployment_id.as_bytes())
    }

    /// Whether an instance belongs to a deployment: its owner file names the
    /// deployment. Never by the id prefix alone, which another deployment can
    /// share. An instance started before owner files gets one at startup (see
    /// [`Self::adopt_ownerless_instances`]).
    async fn belongs_to(&self, instance_id: &str, deployment_id: &str) -> std::io::Result<bool> {
        Ok(self.owner_of(instance_id).await?.as_deref() == Some(deployment_id))
    }

    /// [`Self::adopt_ownerless_instances`], with the deployments of the
    /// database. Whether the pass completed.
    pub(crate) async fn adopt_ownerless_instances_from(&self, pool: &sqlx::SqlitePool) -> bool {
        match crate::models::deployments::ids_by_runtime(pool, "cloud-hypervisor").await {
            Ok(ids) => self.adopt_ownerless_instances(&ids).await,
            Err(e) => {
                warn!("cannot load the Cloud Hypervisor deployments: {}", e);
                false
            }
        }
    }

    /// Give an owner file to each instance started by a Ring without them,
    /// before the first reconcile pass: the deployment it belongs to is the
    /// only one, among `deployment_ids` (every Cloud Hypervisor deployment
    /// the database holds, deleted ones included), whose id starts with the 8
    /// characters its instance id carries. An instance two deployments could
    /// own is left alone for good, with a warning and a record of the
    /// candidates (see [`Self::ambiguity_path`]): guessing would hand a VM to
    /// the wrong deployment, which could stop it or count it as its replica.
    ///
    /// Returns whether the pass completed. Until one does, an instance without
    /// an owner fails the observation of the deployments of its prefix (see
    /// [`Self::instance_ids`]), which would otherwise start a duplicate of it.
    pub(crate) async fn adopt_ownerless_instances(&self, deployment_ids: &[String]) -> bool {
        let _pass = self.adoption.lock().await;
        let complete = self.adoption_pass(deployment_ids).await;
        if complete {
            self.adopted
                .store(true, std::sync::atomic::Ordering::SeqCst);
        }
        complete
    }

    async fn adoption_pass(&self, deployment_ids: &[String]) -> bool {
        let mut complete = true;
        let mut ids: Vec<String> = Vec::new();
        let mut entries = match tokio::fs::read_dir(&self.config.socket_dir).await {
            Ok(entries) => entries,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return true,
            Err(e) => {
                warn!("cannot list {}: {}", self.config.socket_dir, e);
                return false;
            }
        };
        loop {
            let entry = match entries.next_entry().await {
                Ok(Some(entry)) => entry,
                Ok(None) => break,
                Err(e) => {
                    warn!("cannot list {}: {}", self.config.socket_dir, e);
                    return false;
                }
            };
            let name = entry.file_name().to_string_lossy().to_string();
            if let Some((id, _)) = split_instance_file(&name)
                && id.starts_with("ch-")
                && !ids.iter().any(|known| known == id)
            {
                ids.push(id.to_string());
            }
        }
        for instance_id in ids {
            match self.owner_of(&instance_id).await {
                Ok(None) => {}
                Ok(Some(_)) => continue,
                Err(e) => {
                    warn!("cannot read the owner of {}: {}", instance_id, e);
                    complete = false;
                    continue;
                }
            }
            match self.recorded_ambiguity(&instance_id).await {
                Ok(Some(candidates)) => {
                    self.warn_ambiguous(&instance_id, &candidates);
                    continue;
                }
                Ok(None) => {}
                Err(e) => {
                    warn!(
                        "cannot read {}: {}",
                        self.ambiguity_path(&instance_id).display(),
                        e
                    );
                    complete = false;
                    continue;
                }
            }
            let owners: Vec<&String> = deployment_ids
                .iter()
                .filter(|id| instance_id.starts_with(&Self::deployment_prefix(id)))
                .collect();
            match owners.as_slice() {
                [owner] => match self.claim(&instance_id, owner) {
                    Ok(()) => info!("{} recorded as an instance of {}", instance_id, owner),
                    // Claimed meanwhile: it has an owner.
                    Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
                    Err(e) => {
                        warn!("cannot record the owner of {}: {}", instance_id, e);
                        complete = false;
                    }
                },
                [] => debug!("{} belongs to no known deployment", instance_id),
                _ => {
                    let candidates: Vec<String> = owners.into_iter().cloned().collect();
                    let record = format!("{}\n", candidates.join("\n"));
                    match write_new_file(&self.ambiguity_path(&instance_id), record.as_bytes()) {
                        Ok(()) => {}
                        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
                        Err(e) => {
                            warn!(
                                "cannot record that {} has several possible owners: {}",
                                instance_id, e
                            );
                            complete = false;
                        }
                    }
                    self.warn_ambiguous(&instance_id, &candidates);
                }
            }
        }
        complete
    }

    /// The candidates recorded for an instance several deployments could own.
    async fn recorded_ambiguity(&self, instance_id: &str) -> std::io::Result<Option<Vec<String>>> {
        match tokio::fs::read_to_string(self.ambiguity_path(instance_id)).await {
            Ok(record) => Ok(Some(
                record
                    .lines()
                    .map(str::trim)
                    .filter(|line| !line.is_empty())
                    .map(str::to_string)
                    .collect(),
            )),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(e),
        }
    }

    fn warn_ambiguous(&self, instance_id: &str, candidates: &[String]) {
        warn!(
            "{} could belong to any of the deployments {:?}, which share its id prefix: \
             left alone; write the right deployment id to {} to give it to one",
            instance_id,
            candidates,
            self.owner_path(instance_id).display()
        );
    }

    /// The file name of the cloud-hypervisor binary, as a process started from
    /// it shows in its command line.
    fn binary_name(&self) -> &str {
        Path::new(&self.config.binary_path)
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or(&self.config.binary_path)
    }

    fn process_info(&self, instance_id: &str) -> Option<InstanceProcessInfo> {
        self.pids.lock().ok()?.get(instance_id).copied()
    }

    /// Scan sockets directory for instances belonging to a deployment.
    /// Returns instance IDs whose VMs are in one of the given states.
    /// An empty `accepted_states` slice matches any state (including unreachable VMs).
    async fn scan_instances(&self, deployment_id: &str, accepted_states: &[&str]) -> Vec<String> {
        let prefix = Self::deployment_prefix(deployment_id);
        let mut instances = Vec::new();

        let mut entries = match tokio::fs::read_dir(&self.config.socket_dir).await {
            Ok(e) => e,
            Err(_) => return instances,
        };

        while let Ok(Some(entry)) = entries.next_entry().await {
            let name = entry.file_name().to_string_lossy().to_string();
            // Only a VM's API socket, `<instance>.sock`: the instance's other
            // sockets (`<instance>.virtiofs-N.sock`, the vsock) do not speak
            // the Cloud Hypervisor API, and a request to them would hang.
            let instance_id = match split_instance_file(&name) {
                Some((id, ".sock")) if id.starts_with(&prefix) => id.to_string(),
                _ => continue,
            };
            match self.belongs_to(&instance_id, deployment_id).await {
                Ok(true) => {}
                Ok(false) => continue,
                Err(e) => {
                    warn!("cannot read the owner of {}: {}", instance_id, e);
                    continue;
                }
            }
            // Not a VM until its start finishes.
            if self.starts.under_way(&instance_id)
                || self
                    .starts
                    .abandoned(Path::new(&self.config.socket_dir), &instance_id)
            {
                continue;
            }
            let socket_str = match entry.path().to_str() {
                Some(s) => s.to_string(),
                None => continue,
            };

            if accepted_states.is_empty() {
                instances.push(instance_id);
                continue;
            }

            let client = CloudHypervisorClient::new(&socket_str);
            if let Ok(info) = client.info().await
                && accepted_states.contains(&info.state.as_str())
            {
                instances.push(instance_id);
            }
        }

        instances
    }

    fn path_str(path: &Path) -> Result<&str, RuntimeError> {
        path.to_str().ok_or_else(|| {
            RuntimeError::Other(format!("Path contains non-UTF-8 characters: {:?}", path))
        })
    }

    /// Prepare the host side of every requested volume and spawn the
    /// matching virtiofsd processes. Returns the live mounts plus their
    /// `FsConfig` ready to attach to a `VmConfig`.
    ///
    /// Mapping:
    /// - `Bind`    → virtiofsd directly on the user-supplied host path.
    /// - `Named`   → virtiofsd on `<socket_dir>/volumes/<namespace>/<name>`,
    ///   created on first use, persisted across deployment lifetimes.
    /// - `Content` → write the rendered file under
    ///   `<socket_dir>/<instance>.shares/cfg-<idx>/<basename>` and virtiofsd
    ///   on that directory; the guest mounts the directory at the parent of
    ///   the requested destination so the file lands at the right path.
    async fn prepare_virtiofs_mounts(
        &self,
        instance_id: &str,
        namespace: &str,
        resolved: &[ResolvedMount],
    ) -> Result<(Vec<VirtiofsMount>, Vec<FsConfig>), RuntimeError> {
        if resolved.is_empty() {
            return Ok((Vec::new(), Vec::new()));
        }

        let virtiofsd_path = virtiofs::locate_virtiofsd().ok_or_else(|| {
            RuntimeError::Other(
                "virtiofsd binary not found (install virtiofsd or set RING_VIRTIOFSD)".to_string(),
            )
        })?;

        let share_root = self.instance_share_dir(instance_id);
        if share_root.exists() {
            let _ = tokio::fs::remove_dir_all(&share_root).await;
        }
        tokio::fs::create_dir_all(&share_root)
            .await
            .map_err(RuntimeError::Io)?;

        let mut mounts: Vec<VirtiofsMount> = Vec::with_capacity(resolved.len());
        let mut fs_configs: Vec<FsConfig> = Vec::with_capacity(resolved.len());

        for (idx, m) in resolved.iter().enumerate() {
            let socket_path = self.virtiofs_socket_path(instance_id, idx);

            // Only a writable persistent (Named) volume holds data the operator
            // expects to survive a crash, so only it gets the synchronous
            // `--cache never` policy. Binds and rendered configs keep the
            // faster default cache.
            let (tag, source, destination, read_only, durable) = match m {
                ResolvedMount::Bind {
                    source,
                    destination,
                    read_only,
                } => (
                    format!("bind-{}", idx),
                    PathBuf::from(source),
                    destination.clone(),
                    *read_only,
                    false,
                ),
                ResolvedMount::Named {
                    name,
                    destination,
                    read_only,
                    driver: _,
                } => {
                    let dir = self.named_volume_dir(namespace, name);
                    tokio::fs::create_dir_all(&dir)
                        .await
                        .map_err(RuntimeError::Io)?;
                    (
                        format!("vol-{}", idx),
                        dir,
                        destination.clone(),
                        *read_only,
                        !*read_only,
                    )
                }
                ResolvedMount::Content {
                    content,
                    destination,
                    ..
                } => {
                    let dest_path = Path::new(destination);
                    let parent = dest_path
                        .parent()
                        .map(|p| p.to_string_lossy().into_owned())
                        .unwrap_or_else(|| "/".to_string());
                    let basename = dest_path
                        .file_name()
                        .ok_or_else(|| {
                            RuntimeError::Other(format!(
                                "config volume destination has no filename: {}",
                                destination
                            ))
                        })?
                        .to_string_lossy()
                        .into_owned();

                    let cfg_dir = share_root.join(format!("cfg-{}", idx));
                    tokio::fs::create_dir_all(&cfg_dir)
                        .await
                        .map_err(RuntimeError::Io)?;
                    tokio::fs::write(cfg_dir.join(&basename), content)
                        .await
                        .map_err(RuntimeError::Io)?;
                    // Mount the *parent* directory inside the guest. The file
                    // we wrote shows up at `<parent>/<basename>` == the
                    // user-supplied destination.
                    (format!("cfg-{}", idx), cfg_dir, parent, true, false)
                }
            };

            let mount = virtiofs::spawn_virtiofsd(
                &virtiofsd_path,
                &source,
                &socket_path,
                &tag,
                &destination,
                read_only,
                durable,
            )
            .await?;

            fs_configs.push(FsConfig {
                tag: mount.tag.clone(),
                socket: mount.socket_path_str()?.to_string(),
                // CH defaults from cloud-hypervisor --help.
                num_queues: 1,
                queue_size: 1024,
            });
            mounts.push(mount);
        }

        Ok((mounts, fs_configs))
    }

    /// Start the cloud-hypervisor process for a VM instance.
    ///
    /// Errors are typed so the caller can distinguish permanent failures
    /// (`FirmwareNotFound`, `ImageNotFound`) — which would loop forever if
    /// retried — from transient ones (`VmStartFailed`) that warrant a retry.
    async fn start_vm_process(
        &self,
        instance_id: &str,
        deployment: &Deployment,
        resolved_mounts: &[ResolvedMount],
    ) -> Result<(), RuntimeError> {
        // Permanent: missing firmware. The operator must fix `firmware_path`.
        let firmware = PathBuf::from(&self.config.firmware_path);
        if !firmware.exists() {
            return Err(RuntimeError::FirmwareNotFound(
                self.config.firmware_path.clone(),
            ));
        }

        let socket = self.socket_path(instance_id);
        let socket_str = Self::path_str(&socket)?;

        // Private to Ring's user: it stages the decrypted config files shared
        // with the guest.
        crate::runtime::config_files::create_private_dir(Path::new(&self.config.socket_dir))
            .map_err(RuntimeError::Io)?;

        // Opened once and checked against what admission allowed: everything
        // below reads the image through this open file, never by its path
        // again (see `VmImage`). Permanent when missing: the operator must fix
        // the deployment. A VM with a boot volume opens the volume instead,
        // once the cheap checks below passed: its image is only read to fill
        // a new volume.
        let image = match deployment.boot_volume() {
            None => Some(VmImage::open(
                &deployment.image,
                &deployment.admitted_image,
            )?),
            Some(_) => None,
        };

        // Pre-check every published port before doing any expensive work
        // (image copy, virtiofsd spawn, VM boot). Mirrors docker compose's
        // "port is already allocated" rejection: if the host can't bind the
        // port now, the VM is doomed to be unreachable on it. Failing here
        // means the scheduler counts the failure and backs off, with a clear
        // port_allocation_failed event in the deployment history.
        for p in &deployment.ports {
            let host_ip = p
                .host_ip
                .as_deref()
                .unwrap_or(port_forwarder::DEFAULT_HOST_IP);
            if !port_forwarder::host_port_available(host_ip, p.published) {
                return Err(RuntimeError::PortAlreadyInUse(p.published));
            }
        }

        // Admission control before image copy / virtiofsd / VM boot. A CH VM
        // reserves its whole memory at boot, so an over-ask fails the spawn with
        // an opaque "Cannot allocate memory". Catch it here with a clear
        // need/have message instead.
        let admission = crate::hypervisor::resources::check_host_memory(deployment)?;

        // A VM with a network is isolated from the other guests and the host's
        // networks, or not started (see `require_isolation`). Checked before
        // anything is spawned, so a refusal leaves nothing to clean up.
        if !deployment.ports.is_empty() {
            crate::hypervisor::host_nat::require_isolation(self.config.allow_unisolated_guests)?;
        }

        let instance_image = self.instance_image_path(instance_id);
        let (image, on_volume) = match image {
            Some(image) => (image, false),
            None => {
                let socket_dir = Path::new(&self.config.socket_dir);
                let volume =
                    crate::hypervisor::boot_volume::open(deployment, socket_dir, ".raw").await?;
                (volume, true)
            }
        };
        let disk_path = if on_volume {
            // The VM boots on its volume, which it inherits open. The link
            // records which instance holds the volume; teardown removes it
            // without touching the volume.
            crate::hypervisor::persistent_disk::attach(&image, &instance_image, ".raw")?;
            image.inherited_path()
        } else {
            if !instance_image.exists() {
                image.copy_to(&instance_image).await?;
            }
            Self::path_str(&instance_image)?.to_string()
        };

        // Parse resource limits
        let (vcpus, memory_mb) = parse_resources(deployment);

        // Start cloud-hypervisor process. We capture stderr so that crashes
        // (e.g. seccomp violations, missing kvm caps, bad firmware) surface in
        // the Ring log instead of being silently dropped.
        let mut command = Command::new(&self.config.binary_path);
        command.arg("--api-socket").arg(socket_str);
        if let Some(seccomp) = &self.config.seccomp {
            command.arg("--seccomp").arg(seccomp);
        }
        if on_volume {
            image.pass_to(&mut command);
        }
        let mut child = command
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|e| {
                RuntimeError::VmStartFailed(format!("Failed to start cloud-hypervisor: {}", e))
            })?;

        // The VMM holds the image now if it boots on it, and a copy is made:
        // Ring's own descriptor is not kept through the rest of the boot.
        drop(image);
        if let Some(pid) = child.id()
            && let Ok(mut map) = self.pids.lock()
        {
            map.insert(
                instance_id.to_string(),
                InstanceProcessInfo {
                    pid,
                    memory_limit_bytes: (memory_mb as u64).saturating_mul(1024 * 1024),
                },
            );
        }

        let stderr = child.stderr.take();

        // Monitor the child process in the background, and record how it ends:
        // that is how a VM whose process is gone gets its exit code.
        let child_instance_id = instance_id.to_string();
        let exits = self.exits.clone();
        exits.watch(instance_id);
        tokio::spawn(async move {
            let stderr_task = stderr.map(|mut s| {
                tokio::spawn(async move {
                    let mut buf = Vec::new();
                    let _ = s.read_to_end(&mut buf).await;
                    String::from_utf8_lossy(&buf).into_owned()
                })
            });

            let waited = child.wait().await;
            match &waited {
                Ok(status) => {
                    let stderr_output = match stderr_task {
                        Some(handle) => handle.await.unwrap_or_default(),
                        None => String::new(),
                    };
                    if status.success() {
                        debug!(
                            "cloud-hypervisor process for {} exited cleanly",
                            child_instance_id
                        );
                    } else {
                        error!(
                            "cloud-hypervisor process for {} exited with {} — stderr: {}",
                            child_instance_id,
                            status,
                            stderr_output.trim()
                        );
                    }
                }
                Err(e) => {
                    error!(
                        "Failed to wait for cloud-hypervisor process {}: {}",
                        child_instance_id, e
                    );
                }
            }
            exits.record(&child_instance_id, waited);
        });

        // Wait for the socket to be available
        for _ in 0..50 {
            if socket.exists() {
                break;
            }
            tokio::time::sleep(tokio::time::Duration::from_millis(100)).await;
        }

        if !socket.exists() {
            return Err(RuntimeError::VmStartFailed(
                "cloud-hypervisor socket not available after 5s".to_string(),
            ));
        }

        let client = CloudHypervisorClient::new(socket_str);

        // Spawn virtiofsd for every requested volume *before* the cidata ISO
        // gets built, so cloud-init learns about the mounts in the same pass.
        // The mounts are stashed in `self.virtiofs_mounts` only after the VM
        // has booted successfully — until then, an early return drops them
        // and Drop kills the daemons.
        let (live_mounts, fs_configs) = self
            .prepare_virtiofs_mounts(instance_id, &deployment.namespace, resolved_mounts)
            .await
            .map_err(|e| {
                RuntimeError::VmStartFailed(format!("Failed to set up virtio-fs: {}", e))
            })?;

        let guest_mounts: Vec<crate::hypervisor::cloud_init::GuestMount> = live_mounts
            .iter()
            .map(|m| {
                crate::hypervisor::cloud_init::GuestMount::virtiofs(
                    m.tag.clone(),
                    m.destination.clone(),
                    m.read_only,
                )
            })
            .collect();

        // If the deployment publishes any port, allocate a deterministic /30
        // for this VM and tell both CH and cloud-init what to do with it.
        // CH creates the tap and brings up its host-side IP; cloud-init
        // configures the matching guest-side IP at first boot.
        let needs_net = !deployment.ports.is_empty();
        let net_alloc = if needs_net {
            Some(
                crate::hypervisor::net_slots::slots()
                    .claim(instance_id)
                    .map_err(|e| {
                        RuntimeError::VmStartFailed(format!("could not claim a network slot: {e}"))
                    })?,
            )
        } else {
            None
        };

        // Attach a vhost-vsock device whenever the deployment declares a
        // `command` health check — that's the only consumer today. Adding a
        // vsock for every CH VM would mean an extra device per VM for no
        // benefit; gate it on demand instead.
        //
        // Known limitation: `needs_vsock` is evaluated only at boot, and CH has
        // no hot-attach path for vhost-vsock. A `command` check added to an
        // already-running deployment therefore cannot reach its VM until that
        // VM restarts. Whether it ever does is up to the check's `on_failure`:
        // `restart` heals itself after the failure threshold, but `alert` and
        // `stop` never re-run this path, so the check stays red until the
        // operator restarts the deployment. `execute_command_probe` detects
        // this case (no host-side vsock socket) and says so, rather than
        // blaming a missing `ring-agent` in the guest.
        let needs_vsock = deployment
            .health_checks
            .iter()
            .any(|hc| matches!(hc, crate::models::health_check::HealthCheck::Command { .. }));
        let vsock_cid = if needs_vsock {
            Some(cid_for_instance(instance_id))
        } else {
            None
        };
        let vsock_socket_path = vsock_cid
            .map(|_| PathBuf::from(&self.config.socket_dir).join(format!("{}.vsock", instance_id)));
        let guest_net = net_alloc
            .as_ref()
            .map(|n| crate::hypervisor::cloud_init::GuestNet {
                guest_ip: n.guest_ip.clone(),
                host_ip: n.host_ip.clone(),
                prefix_len: n.prefix_len,
                mac: n.mac.clone(),
            });

        // Build the disk list. The main rootfs is always there. A cidata ISO
        // is attached whenever there's something for cloud-init to do (env
        // vars, virtio-fs mounts, a static network config) and on every boot
        // of a boot volume (see `seed_needed`).
        let mut disks = vec![DiskConfig {
            path: disk_path,
            readonly: Some(false),
            image_type: Some(RAW_IMAGE.to_string()),
        }];
        if crate::hypervisor::cloud_init::seed_needed(
            deployment,
            !guest_mounts.is_empty(),
            guest_net.is_some(),
        ) {
            let socket_dir = PathBuf::from(&self.config.socket_dir);
            let iso_path = crate::hypervisor::cloud_init::build_cidata_iso(
                instance_id,
                deployment,
                &guest_mounts,
                guest_net.as_ref(),
                &socket_dir,
                self.config.cidata_format,
            )
            .await?;
            disks.push(DiskConfig {
                path: Self::path_str(&iso_path)?.to_string(),
                readonly: Some(true),
                image_type: Some(RAW_IMAGE.to_string()),
            });
        }

        let net_config = match &net_alloc {
            Some(n) => {
                // The tap CH is about to create lets the guest reach the host;
                // outbound NAT is what lets it reach the Internet (apt, git
                // clone, …). Same call Firecracker makes after creating its own
                // tap: idempotent, scoped to the whole guest supernet, so it is
                // a no-op after the first VM on this host. Without it a CH guest
                // resolved nothing, while an equivalent Firecracker guest did.
                let _ = crate::hypervisor::host_nat::ensure_outbound_nat();
                NetConfig {
                    tap: Some(n.tap_name.clone()),
                    ip: Some(n.host_ip.clone()),
                    mask: Some(n.netmask.clone()),
                    mac: Some(n.mac.clone()),
                }
            }
            None => NetConfig {
                tap: None,
                ip: None,
                mask: None,
                mac: None,
            },
        };

        let vm_config = VmConfig {
            payload: PayloadConfig {
                kernel: None,
                cmdline: None,
                firmware: Some(self.config.firmware_path.clone()),
                initramfs: None,
            },
            cpus: Some(CpuConfig {
                boot_vcpus: vcpus,
                max_vcpus: vcpus,
            }),
            memory: Some(MemoryConfig {
                size: (memory_mb as u64) * 1024 * 1024,
                // vhost-user (virtio-fs) requires shared guest memory.
                // Off by default to avoid the small perf hit on VMs without volumes.
                shared: !fs_configs.is_empty(),
            }),
            disks: Some(disks),
            fs: if fs_configs.is_empty() {
                None
            } else {
                Some(fs_configs)
            },
            net: Some(vec![net_config]),
            // Append serial output to a per-instance file so `ring deployment
            // logs` can read it back. CH never rotates this file; cleanup is
            // tied to the VM lifetime via stop_vm. Anything the guest writes
            // to /dev/console (cloud-init banner, kernel messages, app stdout
            // when redirected) lands here.
            serial: Some(ConsoleConfig {
                mode: "File".to_string(),
                file: Some(Self::path_str(&self.console_log_path(instance_id))?.to_string()),
            }),
            console: Some(ConsoleConfig {
                mode: "Off".to_string(),
                file: None,
            }),
            vsock: match (vsock_cid, vsock_socket_path.as_ref()) {
                (Some(cid), Some(path)) => Some(super::client::VsockConfig {
                    cid,
                    socket: Self::path_str(path)?.to_string(),
                }),
                _ => None,
            },
        };

        // From here on, any failure must clean up the half-created VM:
        // otherwise the socket and possibly a Created-state VM linger and
        // scan_instances counts them as live, which makes the scheduler
        // believe the deployment is satisfied and skip every retry. The
        // `live_mounts` are still owned locally; if we early-return below,
        // they drop here and the virtiofsd processes get killed.
        if let Err(e) = client.create_vm(&vm_config).await {
            self.stop_vm(instance_id).await;
            return Err(RuntimeError::VmStartFailed(format!(
                "Failed to create VM: {}",
                e
            )));
        }

        // `create_vm` created the tap: guard its source address before the
        // guest can send anything.
        if let Some(n) = &net_alloc
            && let Err(e) = crate::hypervisor::host_nat::guard_tap_source(&n.tap_name)
        {
            if !self.config.allow_unisolated_guests {
                self.stop_vm(instance_id).await;
                return Err(RuntimeError::GuestIsolationUnavailable(e));
            }
            warn!("{e}; starting the guest anyway (allow_unisolated_guests = true)");
        }

        if let Err(e) = client.boot_vm().await {
            self.stop_vm(instance_id).await;
            return Err(RuntimeError::VmStartFailed(format!(
                "Failed to boot VM: {}",
                e
            )));
        }

        // VM is up — hand the mounts over to the lifecycle so they outlive
        // this function. The lock window is tiny and held only across an
        // insert.
        if !live_mounts.is_empty()
            && let Ok(mut map) = self.virtiofs_mounts.lock()
        {
            map.insert(instance_id.to_string(), live_mounts);
        }

        // Spawn one socat per declared port now that the guest IP is reachable
        // (cloud-init has had time to bring eth0 up). The host-port
        // availability was pre-checked before VM boot, but a race with an
        // unrelated process binding the port in the meantime is still
        // possible — in that case we tear the VM down rather than leave it
        // running with a black-hole port. `forwarders` is a local owned
        // Vec; on early return its Drop kills any socat we already spawned.
        if let Some(net) = &net_alloc {
            let mut forwarders = Vec::with_capacity(deployment.ports.len());
            for (i, p) in deployment.ports.iter().enumerate() {
                match port_forwarder::spawn_forwarder(
                    &net.guest_ip,
                    p.published,
                    p.target,
                    p.host_ip.as_deref(),
                    p.protocol,
                    &crate::hypervisor::helper_process::record_path(
                        Path::new(&self.config.socket_dir),
                        instance_id,
                        &format!("forward-{i}"),
                    ),
                )
                .await
                {
                    Ok(fw) => forwarders.push(fw),
                    Err(e) => {
                        self.stop_vm(instance_id).await;
                        return Err(e);
                    }
                }
            }
            if !forwarders.is_empty()
                && let Ok(mut map) = self.port_forwarders.lock()
            {
                map.insert(instance_id.to_string(), forwarders);
            }
        }

        info!(
            "Cloud Hypervisor VM {} started for deployment {}",
            instance_id, deployment.id
        );

        admission.keep();
        Ok(())
    }

    /// Stop and remove a VM instance.
    async fn stop_vm(&self, instance_id: &str) -> bool {
        let socket = self.socket_path(instance_id);
        let socket_str = match socket.to_str() {
            Some(s) => s,
            None => return false,
        };
        // Found before the socket goes: an inherited VMM is only found by it.
        // A process already seen exiting is not looked for, since its pid may
        // have gone to another one since.
        let pid = match self.exits.get(instance_id) {
            Some(Watched::Exited(_)) => None,
            Some(Watched::Running) => self.process_info(instance_id).map(|info| info.pid),
            None => vm_exits::vmm_pid(self.binary_name(), socket_str),
        };

        if socket.exists() {
            let client = CloudHypervisorClient::new(socket_str);
            // Bounded: a VMM that never answers would hold the stop past the
            // pass's timeout, every pass, and never reach the kill below.
            let timeout = crate::hypervisor::vm_exits::GRACEFUL_SHUTDOWN_TIMEOUT;

            match tokio::time::timeout(timeout, client.shutdown_vm()).await {
                Ok(Ok(_)) => {}
                Ok(Err(e)) => warn!("Failed to shutdown VM {}: {}", instance_id, e),
                Err(_) => warn!("VM {} did not answer its shutdown request", instance_id),
            }

            match tokio::time::timeout(timeout, client.delete_vm()).await {
                Ok(Ok(_)) => {}
                Ok(Err(e)) => warn!("Failed to delete VM {}: {}", instance_id, e),
                Err(_) => warn!("VM {} did not answer its delete request", instance_id),
            }

            if let Err(e) = tokio::fs::remove_file(&socket).await {
                debug!("Failed to remove socket {}: {}", socket_str, e);
            }
        } else {
            debug!(
                "Socket {} absent (VM already gone); cleaning artifacts only",
                socket_str
            );
        }

        // Deleting the VM leaves the VMM process up, and when no VM was ever
        // created (a boot refused at `create_vm`) the calls above do nothing:
        // the process itself has to go, or every failed boot leaves one behind.
        if let Some(pid) = pid {
            vm_exits::kill_vmm(pid).await;
        }

        // Also kills the forwarders a crashed server spawned for this
        // instance, which would hold the published ports. One that may still
        // run keeps the instance, and its network slot, for a later pass.
        if let Err(e) = self.cleanup_instance_artifacts(instance_id).await {
            warn!(
                "cannot stop the helpers of {}, kept for a later pass: {}",
                instance_id, e
            );
            return false;
        }
        crate::hypervisor::net_slots::slots().release(instance_id);

        info!("Cloud Hypervisor VM {} stopped", instance_id);
        true
    }

    /// Remove every on-disk artifact left behind for a deployment that has
    /// no live VM (per-instance disks, console logs, share dirs, etc.).
    /// Used when CH exited on its own and we have no specific instance_id
    /// to target — typical for `kind: job` after the guest powered off.
    /// Only the deployment's own instances are touched: those its owner files
    /// name.
    async fn cleanup_orphaned_artifacts(&self, deployment_id: &str) {
        let prefix = Self::deployment_prefix(deployment_id);
        let mut entries = match tokio::fs::read_dir(&self.config.socket_dir).await {
            Ok(e) => e,
            Err(_) => return,
        };
        let mut seen_ids: std::collections::HashSet<String> = std::collections::HashSet::new();
        while let Ok(Some(entry)) = entries.next_entry().await {
            let name = entry.file_name().to_string_lossy().to_string();
            if !name.starts_with(&prefix) {
                continue;
            }
            // Every file of an instance is named `<instance>.<what>`, the
            // instance id holding no dot: a VM socket, its disk, console log
            // and rotations, seed, vsock, shares, virtio-fs sockets.
            if let Some((id, _)) = split_instance_file(&name) {
                seen_ids.insert(id.to_string());
            }
        }
        for instance_id in seen_ids {
            match self.belongs_to(&instance_id, deployment_id).await {
                Ok(true) => {
                    if let Err(e) = self.cleanup_instance_artifacts(&instance_id).await {
                        warn!(
                            "cannot stop the helpers of {}, kept for a later pass: {}",
                            instance_id, e
                        );
                    }
                }
                Ok(false) => {}
                Err(e) => warn!(
                    "cannot read the owner of {}, left in place: {}",
                    instance_id, e
                ),
            }
        }
    }

    /// Remove the on-disk and in-memory artifacts associated with a VM
    /// instance. Idempotent and missing-file-tolerant — runs as part of
    /// `stop_vm` (after the CH API shutdown) and on its own when CH has
    /// already exited (e.g. `kind: job` guest powered off and took the
    /// process down with it).
    ///
    /// Fails, removing nothing, when a helper a crashed server spawned may
    /// still run: the instance stays on disk, found by the next pass, which
    /// tries again, instead of releasing a network slot and a published port
    /// the helper still holds.
    async fn cleanup_instance_artifacts(&self, instance_id: &str) -> std::io::Result<()> {
        // The helpers a crashed server spawned (virtiofsd, socat), which no
        // guard in the maps owns: only those it recorded.
        crate::hypervisor::helper_process::kill_instance_helpers(
            Path::new(&self.config.socket_dir),
            instance_id,
            "",
        )?;
        let instance_image = self.instance_image_path(instance_id);
        if let Err(e) = tokio::fs::remove_file(&instance_image).await {
            debug!(
                "Failed to remove instance image {:?}: {}",
                instance_image, e
            );
        }

        // What a copy cut short by a crash left.
        let _ =
            tokio::fs::remove_file(crate::hypervisor::image::partial_path(&instance_image)).await;
        let _ = tokio::fs::remove_file(crate::hypervisor::persistent_disk::record_path(
            &instance_image,
            ".raw",
        ))
        .await;

        let cidata_iso = self.cidata_iso_path(instance_id);
        if let Err(e) = tokio::fs::remove_file(&cidata_iso).await {
            debug!("Failed to remove cidata ISO {:?}: {}", cidata_iso, e);
        }
        crate::hypervisor::cloud_init::remove_seed_leftovers(
            Path::new(&self.config.socket_dir),
            instance_id,
        );

        let console_log = self.console_log_path(instance_id);
        if let Err(e) = tokio::fs::remove_file(&console_log).await {
            debug!("Failed to remove console log {:?}: {}", console_log, e);
        }
        // Sweep any rotated backups (`<id>.console.log.1`, `.2`, ...). The
        // upper bound matches the largest sane `max_console_log_backups`; any
        // missing index is silently skipped.
        for idx in 1u32..=1000 {
            let backup = {
                let mut s = console_log.as_os_str().to_os_string();
                s.push(format!(".{}", idx));
                PathBuf::from(s)
            };
            if !backup.exists() {
                break;
            }
            if let Err(e) = tokio::fs::remove_file(&backup).await {
                debug!("Failed to remove rotated console log {:?}: {}", backup, e);
            }
        }

        let vsock_path =
            PathBuf::from(&self.config.socket_dir).join(format!("{}.vsock", instance_id));
        if let Err(e) = tokio::fs::remove_file(&vsock_path).await {
            debug!("Failed to remove vsock socket {:?}: {}", vsock_path, e);
        }

        if let Ok(mut map) = self.virtiofs_mounts.lock() {
            let _ = map.remove(instance_id);
        }
        if let Ok(mut map) = self.port_forwarders.lock() {
            let _ = map.remove(instance_id);
        }
        if let Ok(mut map) = self.pids.lock() {
            let _ = map.remove(instance_id);
        }

        let share_dir = self.instance_share_dir(instance_id);
        if let Err(e) = tokio::fs::remove_dir_all(&share_dir).await {
            debug!("Failed to remove share dir {:?}: {}", share_dir, e);
        }

        crate::hypervisor::starts::Starts::remove_marker(
            Path::new(&self.config.socket_dir),
            instance_id,
        );
        let _ = tokio::fs::remove_file(self.ambiguity_path(instance_id)).await;
        remove_new_file_leftovers(&self.ambiguity_path(instance_id)).await;
        remove_new_file_leftovers(&self.owner_path(instance_id)).await;
        // Last, so every other file of the instance always has an owner.
        let _ = tokio::fs::remove_file(self.owner_path(instance_id)).await;
        Ok(())
    }

    /// Instance ids of a deployment, read from disk: every instance keeps its
    /// disk image until it is removed, whether its VM still runs or not. Only
    /// the deployment's own (see [`Self::belongs_to`]). Fails when the
    /// directory or an owner file cannot be read, and on an instance of the
    /// deployment's prefix without an owner while adoption has not completed:
    /// leaving it out would read as a missing replica, and another would be
    /// started.
    async fn instance_ids(&self, deployment_id: &str) -> std::io::Result<Vec<String>> {
        // Read before the owners are: an adoption completing during the scan
        // may have claimed an instance after its owner was read as missing,
        // which leaves it out of the scan all the same.
        let adopted = self.adopted.load(std::sync::atomic::Ordering::SeqCst);
        self.instance_ids_once_adopted(deployment_id, adopted).await
    }

    /// [`Self::instance_ids`], with `adopted` telling whether adoption had
    /// completed before the scan began.
    async fn instance_ids_once_adopted(
        &self,
        deployment_id: &str,
        adopted: bool,
    ) -> std::io::Result<Vec<String>> {
        let mut ids = Vec::new();
        for id in self.prefixed_instance_ids(deployment_id).await? {
            match self.owner_of(&id).await? {
                Some(owner) if owner == deployment_id => ids.push(id),
                Some(_) => {}
                None if adopted || self.recorded_ambiguity(&id).await?.is_some() => {}
                None => {
                    return Err(std::io::Error::other(format!(
                        "{id} has no owner yet, and may be an instance of {deployment_id}: \
                         waiting for the adoption of instances started before owner files"
                    )));
                }
            }
        }
        Ok(ids)
    }

    /// Ids of the instances whose id carries the deployment's prefix, whoever
    /// they belong to. Fails when the directory cannot be listed whole.
    async fn prefixed_instance_ids(&self, deployment_id: &str) -> std::io::Result<Vec<String>> {
        let prefix = Self::deployment_prefix(deployment_id);
        let mut ids = Vec::new();
        let mut entries = match tokio::fs::read_dir(&self.config.socket_dir).await {
            Ok(entries) => entries,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(ids),
            Err(e) => return Err(e),
        };
        while let Some(entry) = entries.next_entry().await? {
            let name = entry.file_name().to_string_lossy().to_string();
            if !name.starts_with(&prefix) {
                continue;
            }
            if let Some((id, ".raw" | ".sock" | crate::hypervisor::starts::MARKER_SUFFIX)) =
                split_instance_file(&name)
                && !ids.iter().any(|known| known == id)
            {
                ids.push(id.to_string());
            }
        }
        Ok(ids)
    }

    /// Whether the VM of an instance still runs, and how it ended otherwise.
    async fn instance_state(&self, instance_id: &str) -> VmState {
        let watched = self.exits.get(instance_id);
        if let Some(Watched::Exited(exit)) = watched {
            return VmState::Ended {
                exit_code: exit.exit_code,
                finished_at: exit.finished_at,
            };
        }
        let socket = self.socket_path(instance_id);
        let info = match socket.to_str() {
            Some(path) if socket.exists() => CloudHypervisorClient::new(path).info().await.ok(),
            _ => None,
        };
        match info {
            // The guest powered off and the VMM stayed up. CH does not expose
            // the guest's exit code: a clean power-off is a success.
            Some(info) if info.state == "Shutdown" => VmState::Ended {
                exit_code: Some(0),
                finished_at: Utc::now(),
            },
            Some(_) => VmState::Alive,
            // A process this server spawned and saw no exit of still runs: its
            // API is only slow to answer.
            None if watched.is_some() => VmState::Alive,
            // Inherited from an earlier server: alive while a cloud-hypervisor
            // process holds its socket, whatever its API says.
            None if socket.to_str().is_some_and(|path| {
                socket.exists() && vm_exits::vmm_pid(self.binary_name(), path).is_some()
            }) =>
            {
                VmState::Alive
            }
            // Inherited and gone, so how it ended was not seen.
            // cloud-hypervisor removes its socket when it exits cleanly; a
            // crash leaves the socket behind.
            None => VmState::Ended {
                exit_code: (!socket.exists()).then_some(0),
                finished_at: Utc::now(),
            },
        }
    }
}

enum VmState {
    Alive,
    Ended {
        exit_code: Option<i64>,
        finished_at: DateTime<Utc>,
    },
}

#[async_trait]
impl InstanceDriver for CloudHypervisorLifecycle {
    async fn observe(&self, deployment: &Deployment) -> Result<Observation, RuntimeError> {
        // How a VM ended is forgotten once its files are gone, and only then:
        // an instance of another deployment sharing the prefix keeps its own.
        self.exits.retain_known(
            &Self::deployment_prefix(&deployment.id),
            &self
                .prefixed_instance_ids(&deployment.id)
                .await
                .map_err(RuntimeError::Io)?,
        );
        let ids = self
            .instance_ids(&deployment.id)
            .await
            .map_err(RuntimeError::Io)?;

        let socket_dir = PathBuf::from(&self.config.socket_dir);
        let mut observation = Observation::default();
        for instance_id in ids {
            // Not an instance yet.
            if self.starts.under_way(&instance_id) {
                continue;
            }
            // A start cut short (its pass timed out, or Ring stopped): what it
            // spawned goes, rather than counting as a replica or an exit.
            if self.starts.abandoned(&socket_dir, &instance_id) {
                warn!("removing {}, whose start never finished", instance_id);
                self.stop_vm(&instance_id).await;
                continue;
            }
            match self.instance_state(&instance_id).await {
                VmState::Alive => observation.running.push(instance_id),
                VmState::Ended {
                    exit_code,
                    finished_at,
                } => {
                    let path = self.console_log_path(&instance_id);
                    let tail = LOGS_TAIL_LINES.to_string();
                    let lines =
                        crate::hypervisor::console_logs::read_lines(&path, Some(&tail), None).await;
                    observation.terminated.push(Termination {
                        instance_id,
                        exit_code,
                        finished_at,
                        started: true,
                        logs_tail: logs_tail(&lines),
                    });
                }
            }
        }
        observation.terminated.sort_by_key(|t| t.finished_at);
        Ok(observation)
    }

    async fn start_instance(
        &self,
        deployment: &mut Deployment,
        resolved_mounts: &[ResolvedMount],
    ) -> Result<(), RuntimeError> {
        let instance_id = format!(
            "ch-{}-{}",
            &deployment.id[..8.min(deployment.id.len())],
            tiny_id()
        );
        self.claim(&instance_id, &deployment.id)
            .map_err(RuntimeError::Io)?;
        let start = match self
            .starts
            .begin(Path::new(&self.config.socket_dir), &instance_id)
        {
            Ok(start) => start,
            Err(e) => {
                self.stop_vm(&instance_id).await;
                return Err(RuntimeError::Io(e));
            }
        };
        match self
            .start_vm_process(&instance_id, deployment, resolved_mounts)
            .await
        {
            Ok(()) => match start.succeeded() {
                Ok(()) => {
                    deployment.instances.push(instance_id);
                    Ok(())
                }
                // The marker stays: the next pass would stop the VM as an
                // abandoned start. Stopped now, and reported as failed.
                Err(e) => {
                    self.stop_vm(&instance_id).await;
                    Err(RuntimeError::VmStartFailed(format!(
                        "{instance_id} booted, but its start marker could not be removed: {e}"
                    )))
                }
            },
            Err(e) => {
                // Whatever the failed start left behind (disk copy, socket)
                // would otherwise be reported as an instance that ended.
                self.stop_vm(&instance_id).await;
                Err(e)
            }
        }
    }

    /// `stop_vm` removes the instance's disk image before returning, so a
    /// stopped instance is never reported as a termination.
    async fn stop_instance(&self, instance_id: &str) -> bool {
        self.stop_vm(instance_id).await
    }

    async fn discard_instance(&self, instance_id: &str) {
        self.stop_vm(instance_id).await;
    }

    /// A finished job's VM goes like any other: its disk copy is too large to
    /// keep for its logs, whose end the scheduler already recorded.
    async fn retire_instance(&self, instance_id: &str) {
        self.stop_vm(instance_id).await;
    }

    async fn teardown(&self, deployment: &mut Deployment) -> Result<(), RuntimeError> {
        for instance_id in self
            .instance_ids(&deployment.id)
            .await
            .map_err(RuntimeError::Io)?
        {
            if !self.stop_vm(&instance_id).await {
                warn!("Failed to stop VM {} during deletion", instance_id);
            }
        }
        self.cleanup_orphaned_artifacts(&deployment.id).await;
        // What survived a failed stop keeps the deployment for a later pass.
        deployment.instances = self
            .instance_ids(&deployment.id)
            .await
            .map_err(RuntimeError::Io)?;
        Ok(())
    }
}

/// Translate the runtime-agnostic `status` filter of
/// [`RuntimeLifecycle::list_instances`] into the Cloud Hypervisor VM states that
/// satisfy it. `None` means "no filter" (the `all` case).
///
/// The filter vocabulary is Docker's, since that is what the trait's callers
/// speak: `all` accepts everything, `active` means running-or-coming-up, and
/// anything else is an exact state match.
///
/// `active` maps to the same trio this runtime already treats as "alive or
/// about to be" when scaling and when running a job — the counterpart of
/// Docker's running/restarting. It is deliberately wider than Docker's
/// `active`, which excludes `created`: a CH VM sits in `Created` for a moment
/// between spawn and boot, and dropping it there would make a freshly-started
/// replica briefly invisible.
///
/// This used to be hardcoded to `["Running"]` regardless of the argument, so a
/// caller asking for `all` (or for a stopped instance) silently got only the
/// running ones.
fn ch_states_for_status(status: &str) -> Option<Vec<&'static str>> {
    match status {
        "all" => None,
        "active" => Some(vec!["Running", "Created", "Booting"]),
        "running" => Some(vec!["Running"]),
        "exited" | "stopped" => Some(vec!["Shutdown"]),
        // An explicit CH state name, passed through as-is.
        "Created" => Some(vec!["Created"]),
        "Booting" => Some(vec!["Booting"]),
        "Running" => Some(vec!["Running"]),
        "Shutdown" => Some(vec!["Shutdown"]),
        "Paused" => Some(vec!["Paused"]),
        "BreakPoint" => Some(vec!["BreakPoint"]),
        // Unknown filter: match nothing rather than silently returning
        // everything, which would misreport a deployment as fully up.
        _ => Some(Vec::new()),
    }
}

fn parse_resources(deployment: &Deployment) -> (u32, u32) {
    let mut vcpus = 1u32;
    let mut memory_mb = 256u32;

    if let Some(ref resources) = deployment.resources
        && let Some(ref limits) = resources.limits
    {
        if let Some(ref cpu) = limits.cpu
            && let Ok(nano) = crate::models::deployments::parse_cpu_string(cpu)
        {
            vcpus = std::cmp::max(1, (nano / 1_000_000_000) as u32);
        }
        if let Some(ref mem) = limits.memory
            && let Ok(bytes) = crate::models::deployments::parse_memory_string(mem)
        {
            memory_mb = std::cmp::max(128, (bytes / (1024 * 1024)) as u32);
        }
    }

    (vcpus, memory_mb)
}

#[async_trait]
impl RuntimeLifecycle for CloudHypervisorLifecycle {
    /// The disk of a `block` volume, which VMs boot on. A `directory`
    /// volume's files are left in place, as they always were.
    async fn remove_volume(
        &self,
        name: &str,
        namespace: &str,
    ) -> Result<crate::hypervisor::lifecycle_trait::VolumeRemoval, String> {
        let socket_dir = Path::new(&self.config.socket_dir);
        crate::hypervisor::boot_volume::remove(socket_dir, namespace, name, ".raw")
    }

    async fn list_instances(&self, deployment_id: String, status: &str) -> Vec<String> {
        match ch_states_for_status(status) {
            Some(states) => self.scan_instances(&deployment_id, &states).await,
            // "all" — no state filter at all, which also skips one API round
            // trip per instance.
            None => self.scan_instances(&deployment_id, &[]).await,
        }
    }

    async fn remove_instance(&self, instance_id: String) -> bool {
        self.stop_vm(&instance_id).await
    }

    async fn get_logs(
        &self,
        deployment_id: &str,
        tail: Option<&str>,
        since: Option<i32>,
        instance_filter: Option<&str>,
    ) -> Vec<Log> {
        // Read every state CH knows about: a crashed VM still has a console
        // log file the operator wants to see, even after the VM is gone.
        let instances = self.scan_instances(deployment_id, &[]).await;

        let mut logs = Vec::new();
        for instance_id in instances {
            if let Some(want) = instance_filter
                && instance_id != want
            {
                continue;
            }
            let path = self.console_log_path(&instance_id);
            let lines = crate::hypervisor::console_logs::read_lines(&path, tail, since).await;
            for message in lines {
                logs.push(Log {
                    instance: instance_id.clone(),
                    level: classify_log(&message),
                    timestamp: extract_date(&message),
                    message,
                });
            }
        }
        logs
    }

    async fn stream_logs(
        &self,
        deployment_id: &str,
        tail: Option<&str>,
        since: Option<i32>,
        instance_filter: Option<&str>,
    ) -> std::pin::Pin<
        Box<
            dyn futures::Stream<Item = Result<axum::response::sse::Event, std::convert::Infallible>>
                + Send,
        >,
    > {
        let instances = self.scan_instances(deployment_id, &[]).await;
        let filtered: Vec<String> = instances
            .into_iter()
            .filter(|id| match instance_filter {
                Some(want) => id == want,
                None => true,
            })
            .collect();

        if filtered.is_empty() {
            return Box::pin(stream::empty());
        }

        let mut streams: Vec<
            std::pin::Pin<
                Box<
                    dyn futures::Stream<
                            Item = Result<axum::response::sse::Event, std::convert::Infallible>,
                        > + Send,
                >,
            >,
        > = Vec::new();

        for instance_id in filtered {
            let path = self.console_log_path(&instance_id);
            let owned_id = instance_id.clone();
            let raw = crate::hypervisor::console_logs::stream_lines(
                path,
                tail.map(|s| s.to_string()),
                since,
            )
            .await;

            let mapped = raw.map(move |line| {
                let log = Log {
                    instance: owned_id.clone(),
                    level: classify_log(&line),
                    timestamp: extract_date(&line),
                    message: line,
                };
                let json = serde_json::to_string(&log).unwrap_or_default();
                Ok(axum::response::sse::Event::default().data(json))
            });

            streams.push(Box::pin(mapped));
        }

        Box::pin(stream::select_all(streams))
    }

    /// Resolve the guest IP for `instance_id` from the slot it claimed at boot
    /// (see [`crate::hypervisor::net_slots`]).
    async fn instance_address(&self, instance_id: &str) -> Option<std::net::IpAddr> {
        crate::hypervisor::net_slots::slots()
            .lookup(instance_id)
            .guest_ip
            .parse()
            .ok()
    }

    /// Execute the probe via vsock against `ring-agent` running in the guest.
    /// The CID was assigned deterministically at boot from the instance id;
    /// recompute it here so we don't need to thread state through the probe
    /// path. The agent is responsible for shell-parsing the command — it
    /// receives the string verbatim and lets the guest's shell deal with it.
    async fn execute_command_probe(
        &self,
        instance_id: &str,
        command: &str,
    ) -> (
        crate::models::health_check::HealthCheckStatus,
        Option<String>,
    ) {
        let cid = cid_for_instance(instance_id);
        let argv = vec!["/bin/sh".to_string(), "-c".to_string(), command.to_string()];
        let timeout = std::time::Duration::from_secs(30);

        match crate::hypervisor::vsock_client::exec(cid, &argv, &[], timeout).await {
            Ok(resp) if resp.timed_out => (
                HealthCheckStatus::Timeout,
                Some(format!("command timed out: {}", command)),
            ),
            Ok(resp) if resp.exit_code == 0 => (HealthCheckStatus::Success, None),
            Ok(resp) => (
                HealthCheckStatus::Failed,
                Some(format!(
                    "exit code {}: {}",
                    resp.exit_code,
                    resp.stderr.trim()
                )),
            ),
            // A connect failure has two very different causes, and blaming the
            // guest image for both sends the operator hunting in the wrong
            // place. The host-side socket only exists when the VM was booted
            // with a vsock device, so its absence pinpoints the other cause.
            Err(crate::hypervisor::vsock_client::VsockError::Connect { cid, source }) => {
                let vsock_path =
                    PathBuf::from(&self.config.socket_dir).join(format!("{}.vsock", instance_id));
                (
                    HealthCheckStatus::Failed,
                    Some(crate::hypervisor::vsock_client::connect_failure_message(
                        "cloud-hypervisor",
                        cid,
                        &source.to_string(),
                        vsock_path.exists(),
                    )),
                )
            }
            Err(e) => (
                HealthCheckStatus::Failed,
                Some(format!("vsock probe failed: {}", e)),
            ),
        }
    }

    /// Fan out `read_instance_stats` over each running VM of the deployment.
    /// CPU% requires two samples spaced apart; we sleep a short interval
    /// between reads, so this call blocks for ~`SAMPLE_INTERVAL_MS`. Docker's
    /// `stats` API has the same shape (one-shot still costs a sampling
    /// round-trip), so this is consistent with what the operator already
    /// experiences on the Docker runtime.
    async fn get_instance_stats(
        &self,
        deployment_id: &str,
    ) -> Vec<crate::api::dto::stats::InstanceStatsOutput> {
        let instances = self.scan_instances(deployment_id, &["Running"]).await;
        let mut out = Vec::with_capacity(instances.len());
        for instance_id in instances {
            if let Some(stats) = self.read_instance_stats(&instance_id).await {
                out.push(stats);
            }
        }
        out
    }
}

/// Sampling window for CPU%: long enough for ticks to accumulate on an idle
/// VM, short enough that an HTTP `metrics` call doesn't feel laggy. Docker's
/// stream emits a frame about every second, so we mirror that.
const CPU_SAMPLE_INTERVAL_MS: u64 = 500;

impl CloudHypervisorLifecycle {
    /// Sample CPU twice with a short delay, read RSS once, and assemble the
    /// `InstanceStatsOutput`. Returns `None` if the process tracking entry
    /// is gone (VM stopped, or this server didn't spawn the VM and so has no
    /// PID for it — typical after a ring-server restart).
    async fn read_instance_stats(
        &self,
        instance_id: &str,
    ) -> Option<crate::api::dto::stats::InstanceStatsOutput> {
        let info = self.process_info(instance_id)?;

        let prev = crate::hypervisor::stats::read_cpu_sample(info.pid).await?;
        tokio::time::sleep(tokio::time::Duration::from_millis(CPU_SAMPLE_INTERVAL_MS)).await;
        let curr = crate::hypervisor::stats::read_cpu_sample(info.pid).await?;

        let interval_secs = CPU_SAMPLE_INTERVAL_MS as f64 / 1000.0;
        // SC_CLK_TCK is fixed at compile time on Linux (typically 100). Reading
        // it via libc would force a sysconf dependency; the constant is stable.
        let cpu_usage_percent =
            crate::hypervisor::stats::compute_cpu_percent(prev, curr, interval_secs, 100.0);

        let rss = crate::hypervisor::stats::read_rss_bytes(info.pid).await;
        let memory = crate::hypervisor::stats::memory_stats(rss, info.memory_limit_bytes);

        let tap_name = crate::hypervisor::net_slots::slots()
            .lookup(instance_id)
            .tap_name;
        let network = crate::hypervisor::stats::network_stats_from_tap(&tap_name).await;
        let disk_io = crate::hypervisor::stats::disk_io_stats(info.pid).await;
        let pids = crate::hypervisor::stats::pid_stats(info.pid).await;

        Some(crate::api::dto::stats::InstanceStatsOutput {
            instance_id: instance_id.to_string(),
            instance_name: instance_id.to_string(),
            cpu_usage_percent,
            memory,
            network,
            disk_io,
            pids,
            restart_count: 0,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::models::deployments::DeploymentStatus;
    use std::os::unix::process::ExitStatusExt;

    fn cfg_with_binary(binary_path: &str) -> CloudHypervisorRuntimeConfig {
        CloudHypervisorRuntimeConfig {
            binary_path: binary_path.to_string(),
            ..CloudHypervisorRuntimeConfig::default()
        }
    }

    #[test]
    fn is_available_true_for_existing_absolute_path() {
        assert!(cfg_with_binary("/bin/sh").is_available());
    }

    #[test]
    fn is_available_false_for_missing_absolute_path() {
        assert!(!cfg_with_binary("/nonexistent/cloud-hypervisor-xyz").is_available());
    }

    #[test]
    fn is_available_resolves_bare_name_via_path() {
        assert!(cfg_with_binary("sh").is_available());
        assert!(!cfg_with_binary("definitely-not-a-real-binary-xyz").is_available());
    }

    #[test]
    fn parse_resources_defaults() {
        let deployment = Deployment {
            admitted_image: Default::default(),
            boot_volume_size: None,
            id: "test".to_string(),
            created_at: String::new(),
            updated_at: None,
            status: DeploymentStatus::Progressing,
            reason: None,
            message: None,
            restart_count: 0,
            namespace: "default".to_string(),
            name: "test".to_string(),
            image: "nginx:latest".to_string(),
            config: None,
            runtime: "cloud-hypervisor".to_string(),
            kind: "worker".to_string(),
            replicas: 1,
            command: vec![],
            instances: vec![],
            labels: std::collections::HashMap::new(),
            environment: std::collections::HashMap::new(),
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
        };

        let (vcpus, memory_mb) = parse_resources(&deployment);
        assert_eq!(vcpus, 1);
        assert_eq!(memory_mb, 256);
    }

    #[test]
    fn parse_resources_with_limits() {
        let deployment = Deployment {
            admitted_image: Default::default(),
            boot_volume_size: None,
            id: "test".to_string(),
            created_at: String::new(),
            updated_at: None,
            status: DeploymentStatus::Progressing,
            reason: None,
            message: None,
            restart_count: 0,
            namespace: "default".to_string(),
            name: "test".to_string(),
            image: "nginx:latest".to_string(),
            config: None,
            runtime: "cloud-hypervisor".to_string(),
            kind: "worker".to_string(),
            replicas: 1,
            command: vec![],
            instances: vec![],
            labels: std::collections::HashMap::new(),
            environment: std::collections::HashMap::new(),
            volumes: "[]".to_string(),
            health_checks: vec![],
            autoscale: None,
            desired_replicas: None,
            resources: Some(crate::models::deployments::Resource {
                limits: Some(crate::models::deployments::ResourceSpec {
                    cpu: Some("2".to_string()),
                    memory: Some("512Mi".to_string()),
                }),
                requests: None,
            }),
            image_digest: None,
            ports: vec![],
            pending_events: vec![],
            pending_retire: vec![],
            waiting: None,
            parent_id: None,
            network: None,
            restart: None,
        };

        let (vcpus, memory_mb) = parse_resources(&deployment);
        assert_eq!(vcpus, 2);
        assert_eq!(memory_mb, 512);
    }

    #[test]
    fn deployment_prefix_format() {
        assert_eq!(
            CloudHypervisorLifecycle::deployment_prefix("abcdef12-3456-7890"),
            "ch-abcdef12-"
        );
    }

    fn lifecycle_with_socket_dir() -> (CloudHypervisorLifecycle, PathBuf) {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let socket_dir =
            std::env::temp_dir().join(format!("ring-ch-virtiofs-{}-{}", std::process::id(), nanos));
        std::fs::create_dir_all(&socket_dir).unwrap();
        lifecycle_in(&socket_dir)
    }

    /// A lifecycle on an existing socket directory, as a restarted server.
    fn lifecycle_in(socket_dir: &Path) -> (CloudHypervisorLifecycle, PathBuf) {
        let socket_dir = socket_dir.to_path_buf();
        let cfg = CloudHypervisorRuntimeConfig {
            binary_path: "cloud-hypervisor".to_string(),
            firmware_path: "/tmp/fake-fw".to_string(),
            socket_dir: socket_dir.to_string_lossy().into_owned(),
            seccomp: None,
            max_console_log_bytes: 10 * 1024 * 1024,
            max_console_log_backups: 3,
            cidata_format: Default::default(),
            allow_unisolated_guests: false,
        };
        (CloudHypervisorLifecycle::new(cfg), socket_dir)
    }

    fn skip_if_no_virtiofsd(test: &str) -> bool {
        if crate::hypervisor::virtiofs::locate_virtiofsd().is_none() {
            eprintln!(
                "skipping {}: virtiofsd not installed (apt install virtiofsd)",
                test
            );
            return true;
        }
        false
    }

    #[tokio::test]
    async fn prepare_mounts_empty_returns_nothing() {
        // Pure logic — no virtiofsd needed.
        let (lc, dir) = lifecycle_with_socket_dir();
        let (live, fs) = lc
            .prepare_virtiofs_mounts("ch-instance-empty", "default", &[])
            .await
            .unwrap();
        assert!(live.is_empty());
        assert!(fs.is_empty());
        std::fs::remove_dir_all(&dir).ok();
    }

    #[tokio::test]
    async fn prepare_mounts_bind() {
        if skip_if_no_virtiofsd("prepare_mounts_bind") {
            return;
        }
        let (lc, dir) = lifecycle_with_socket_dir();
        let bind_src = dir.join("bind-src");
        std::fs::create_dir_all(&bind_src).unwrap();
        std::fs::write(bind_src.join("payload"), b"x").unwrap();

        let mounts = vec![ResolvedMount::Bind {
            source: bind_src.to_string_lossy().into_owned(),
            destination: "/data".to_string(),
            read_only: false,
        }];

        let (live, fs) = lc
            .prepare_virtiofs_mounts("ch-instance-bind", "default", &mounts)
            .await
            .expect("bind prepare should succeed");

        assert_eq!(live.len(), 1);
        assert_eq!(fs.len(), 1);
        assert_eq!(fs[0].tag, "bind-0");
        assert_eq!(live[0].tag, "bind-0");
        assert_eq!(live[0].destination, "/data");
        assert!(!live[0].read_only);
        // Drop the live mount so the daemon dies before scratch cleanup.
        drop(live);
        std::fs::remove_dir_all(&dir).ok();
    }

    #[tokio::test]
    async fn prepare_mounts_named_creates_persistent_dir() {
        if skip_if_no_virtiofsd("prepare_mounts_named_creates_persistent_dir") {
            return;
        }
        let (lc, dir) = lifecycle_with_socket_dir();

        let mounts = vec![ResolvedMount::Named {
            name: "pgdata".to_string(),
            destination: "/var/lib/postgresql/data".to_string(),
            read_only: false,
            driver: "local".to_string(),
        }];

        let (live, fs) = lc
            .prepare_virtiofs_mounts("ch-instance-vol", "team-a", &mounts)
            .await
            .expect("named prepare should succeed");

        assert_eq!(fs[0].tag, "vol-0");
        // The named volume directory should sit under socket_dir/volumes/<ns>/<name>.
        let expected = dir.join("volumes").join("team-a").join("pgdata");
        assert!(
            expected.is_dir(),
            "named volume dir should exist at {:?}",
            expected
        );

        drop(live);
        std::fs::remove_dir_all(&dir).ok();
    }

    #[tokio::test]
    async fn prepare_mounts_content_writes_file_in_share_dir() {
        if skip_if_no_virtiofsd("prepare_mounts_content_writes_file_in_share_dir") {
            return;
        }
        let (lc, dir) = lifecycle_with_socket_dir();

        let mounts = vec![ResolvedMount::Content {
            content: "server { listen 80; }".to_string(),
            destination: "/etc/nginx/nginx.conf".to_string(),
            live_slot: None,
        }];

        let instance_id = "ch-instance-content";
        let (live, fs) = lc
            .prepare_virtiofs_mounts(instance_id, "default", &mounts)
            .await
            .expect("content prepare should succeed");

        assert_eq!(fs[0].tag, "cfg-0");
        // The destination's parent is the *guest* mountpoint; on the host,
        // the file lives inside the per-instance share staging dir.
        let staged = lc
            .instance_share_dir(instance_id)
            .join("cfg-0")
            .join("nginx.conf");
        assert!(
            staged.is_file(),
            "config file should be staged at {:?}",
            staged
        );
        let body = std::fs::read_to_string(&staged).unwrap();
        assert_eq!(body, "server { listen 80; }");
        // Guest sees the *parent* directory as the mount point so that the
        // file lands at the user-supplied destination.
        assert_eq!(live[0].destination, "/etc/nginx");
        assert!(live[0].read_only);

        drop(live);
        std::fs::remove_dir_all(&dir).ok();
    }

    fn job_deployment(status: DeploymentStatus) -> Deployment {
        Deployment {
            admitted_image: Default::default(),
            boot_volume_size: None,
            id: "job1234-5678".to_string(),
            created_at: String::new(),
            updated_at: None,
            status,
            reason: None,
            message: None,
            restart_count: 0,
            namespace: "default".to_string(),
            name: "job".to_string(),
            image: "/tmp/does-not-exist.img".to_string(),
            config: None,
            runtime: "cloud-hypervisor".to_string(),
            kind: "job".to_string(),
            replicas: 1,
            command: vec![],
            instances: vec![],
            labels: std::collections::HashMap::new(),
            environment: std::collections::HashMap::new(),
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

    /// A VMM that never serves its API: a start on it waits for its socket.
    fn silent_vmm(dir: &Path) -> String {
        let path = dir.join("silent-vmm");
        crate::fixtures::write_executable(&path, "#!/bin/sh\nexec sleep 30\n");
        path.to_string_lossy().into_owned()
    }

    /// Whether `pid` is gone, or a zombie waiting to be reaped.
    fn process_gone(pid: u32) -> bool {
        std::fs::read_to_string(format!("/proc/{pid}/stat"))
            .map(|stat| {
                stat.rsplit(')')
                    .next()
                    .unwrap_or("")
                    .trim_start()
                    .starts_with('Z')
            })
            .unwrap_or(true)
    }

    fn touch(dir: &Path, name: &str) {
        std::fs::write(dir.join(name), b"").unwrap();
    }

    fn own(dir: &Path, instance_id: &str, deployment_id: &str) {
        std::fs::write(dir.join(format!("{instance_id}.owner")), deployment_id).unwrap();
    }

    /// An adoption that completes while a scan runs may have claimed an
    /// instance the scan already read as ownerless: a scan that began before
    /// adoption completed fails, whatever the flag says once it ends.
    #[tokio::test]
    async fn a_scan_begun_before_adoption_completed_fails_on_an_ownerless_instance() {
        let (lc, dir) = lifecycle_with_socket_dir();
        touch(&dir, "ch-abcdef12-old.raw");
        lc.adopted.store(true, std::sync::atomic::Ordering::SeqCst);

        assert!(
            lc.instance_ids_once_adopted("abcdef12-aaaa", false)
                .await
                .is_err()
        );
        assert!(lc.instance_ids("abcdef12-aaaa").await.unwrap().is_empty());
        std::fs::remove_dir_all(&dir).ok();
    }

    /// A staging file an earlier crash left linked to a published owner is
    /// never opened: a losing claim cannot write through it, and the owner
    /// stays the winner's. The claim leaves no staging file of its own, and
    /// the instance's cleanup removes the leftover.
    #[tokio::test]
    async fn a_losing_claim_never_writes_through_a_leftover_staging_file() {
        let (lc, dir) = lifecycle_with_socket_dir();
        let id = "ch-abcdef12-link";
        own(&dir, id, "abcdef12-aaaa");
        let owner = lc.owner_path(id);
        let leftover = dir.join(format!("{id}.owner.tmp"));
        std::fs::hard_link(&owner, &leftover).unwrap();

        let err = lc.claim(id, "abcdef12-bbbb").unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::AlreadyExists);
        assert_eq!(std::fs::read_to_string(&owner).unwrap(), "abcdef12-aaaa");
        let staged = |dir: &Path| {
            std::fs::read_dir(dir)
                .unwrap()
                .flatten()
                .filter(|e| e.file_name().to_string_lossy().ends_with(STAGING_SUFFIX))
                .count()
        };
        assert_eq!(staged(&dir), 1, "only the leftover is left");

        std::fs::write(new_file_staging(&owner), "").unwrap();
        lc.cleanup_instance_artifacts(id).await.unwrap();
        assert_eq!(staged(&dir), 0);
        std::fs::remove_dir_all(&dir).ok();
    }

    /// Instances are read from their disk image, or their socket alone, and a
    /// sibling deployment's files are not.
    #[tokio::test]
    async fn instance_ids_come_from_disk_images_and_sockets() {
        let (lc, dir) = lifecycle_with_socket_dir();
        touch(&dir, "ch-job1234--aaaa.raw");
        touch(&dir, "ch-job1234--aaaa.sock");
        touch(&dir, "ch-job1234--aaaa.console.log");
        own(&dir, "ch-job1234--aaaa", "job1234-5678");
        touch(&dir, "ch-job1234--bbbb.sock");
        own(&dir, "ch-job1234--bbbb", "job1234-5678");
        touch(&dir, "ch-other00-cccc.raw");
        own(&dir, "ch-other00-cccc", "other000-0000");
        let mut ids = lc.instance_ids("job1234-5678").await.unwrap();
        ids.sort();
        assert_eq!(ids, vec!["ch-job1234--aaaa", "ch-job1234--bbbb"]);
        std::fs::remove_dir_all(&dir).ok();
    }

    /// Two deployments whose ids share their first 8 characters share the
    /// prefix of their instance ids: each still finds only its own instances,
    /// and a teardown of one leaves the other's files alone.
    #[tokio::test]
    async fn deployments_sharing_an_id_prefix_never_see_each_others_instances() {
        let (lc, dir) = lifecycle_with_socket_dir();
        let (a, b) = ("abcdef12-aaaa", "abcdef12-bbbb");
        touch(&dir, "ch-abcdef12-aaaa.raw");
        touch(&dir, "ch-abcdef12-aaaa.sock");
        own(&dir, "ch-abcdef12-aaaa", a);
        touch(&dir, "ch-abcdef12-bbbb.raw");
        touch(&dir, "ch-abcdef12-bbbb.console.log");
        own(&dir, "ch-abcdef12-bbbb", b);

        assert_eq!(lc.instance_ids(a).await.unwrap(), vec!["ch-abcdef12-aaaa"]);
        assert_eq!(lc.instance_ids(b).await.unwrap(), vec!["ch-abcdef12-bbbb"]);
        // Not connected to a VM: an unanswered socket is never asked.
        assert!(lc.scan_instances(b, &[]).await.is_empty());

        let mut deployment = job_deployment(DeploymentStatus::Deleted);
        deployment.id = a.to_string();
        lc.teardown(&mut deployment).await.unwrap();
        assert!(!dir.join("ch-abcdef12-aaaa.raw").exists());
        assert!(dir.join("ch-abcdef12-bbbb.raw").exists());
        assert!(dir.join("ch-abcdef12-bbbb.console.log").exists());
        assert_eq!(lc.instance_ids(b).await.unwrap(), vec!["ch-abcdef12-bbbb"]);
        std::fs::remove_dir_all(&dir).ok();
    }

    /// A helper record that cannot be read may name a forwarder still holding
    /// a published port: the stop fails, and the instance stays on disk for
    /// the teardown's next pass instead of being reported gone.
    #[tokio::test]
    async fn a_helper_that_may_still_run_keeps_its_instance() {
        let (lc, dir) = lifecycle_with_socket_dir();
        let id = "ch-abcdef12-held";
        touch(&dir, &format!("{id}.raw"));
        own(&dir, id, "abcdef12-aaaa");
        // A directory in place of the record: it cannot be read.
        std::fs::create_dir(dir.join(format!("{id}.forward-0.helper"))).unwrap();

        let mut deployment = job_deployment(DeploymentStatus::Deleted);
        deployment.id = "abcdef12-aaaa".to_string();
        lc.teardown(&mut deployment).await.unwrap();
        assert_eq!(deployment.instances, vec![id.to_string()]);
        assert!(dir.join(format!("{id}.raw")).exists());
        assert!(dir.join(format!("{id}.owner")).exists());

        std::fs::remove_dir(dir.join(format!("{id}.forward-0.helper"))).unwrap();
        lc.teardown(&mut deployment).await.unwrap();
        assert!(deployment.instances.is_empty());
        assert!(!dir.join(format!("{id}.raw")).exists());
        std::fs::remove_dir_all(&dir).ok();
    }

    /// A VMM whose API accepts a request and never answers: the stop gives up
    /// on the shutdown and delete requests in bounded time.
    #[tokio::test]
    async fn a_stop_does_not_wait_forever_on_a_silent_api() {
        let (lc, dir) = lifecycle_with_socket_dir();
        let socket = lc.socket_path("ch-abcdef12-silent");
        let listener = tokio::net::UnixListener::bind(&socket).unwrap();
        let held = tokio::spawn(async move {
            let mut connections = Vec::new();
            while let Ok((stream, _)) = listener.accept().await {
                connections.push(stream);
            }
        });

        let stopped = tokio::time::timeout(
            crate::hypervisor::vm_exits::GRACEFUL_SHUTDOWN_TIMEOUT * 2
                + std::time::Duration::from_secs(5),
            lc.stop_vm("ch-abcdef12-silent"),
        )
        .await;
        held.abort();
        assert!(stopped.is_ok(), "the stop hung on the silent API");
        assert!(!socket.exists());
        std::fs::remove_dir_all(&dir).ok();
    }

    /// After an upgrade, the deployments come from the database, which keeps
    /// no instance list, and the instances started before owner files have
    /// none. Each goes to the one deployment, deleted or not, whose id starts
    /// with its prefix; one two deployments could own goes to neither.
    #[tokio::test]
    async fn an_instance_from_before_owner_files_goes_to_the_one_deployment_of_its_prefix() {
        use sqlx::sqlite::SqlitePoolOptions;
        let pool = SqlitePoolOptions::new()
            .max_connections(1)
            .connect("sqlite::memory:")
            .await
            .unwrap();
        sqlx::migrate!("./migrations").run(&pool).await.unwrap();
        let rows = [
            ("abcdef12-aaaa", "a", DeploymentStatus::Running),
            ("12345678-aaaa", "b", DeploymentStatus::Running),
            ("12345678-bbbb", "c", DeploymentStatus::Deleted),
            ("feedf00d-aaaa", "d", DeploymentStatus::Deleted),
        ];
        for (id, name, status) in rows {
            let mut deployment = job_deployment(status);
            deployment.id = id.to_string();
            deployment.name = name.to_string();
            crate::models::deployments::create(&pool, &deployment)
                .await
                .unwrap();
        }
        let (lc, dir) = lifecycle_with_socket_dir();
        touch(&dir, "ch-abcdef12-old1.raw");
        touch(&dir, "ch-abcdef12-old1.sock");
        touch(&dir, "ch-12345678-old2.raw");
        touch(&dir, "ch-feedf00d-old3.raw");

        let ids = crate::models::deployments::ids_by_runtime(&pool, "cloud-hypervisor")
            .await
            .unwrap();
        lc.adopt_ownerless_instances(&ids).await;

        let running = crate::models::deployments::find(&pool, "abcdef12-aaaa")
            .await
            .unwrap()
            .unwrap();
        assert!(running.instances.is_empty(), "the database keeps no list");
        assert_eq!(
            lc.instance_ids(&running.id).await.unwrap(),
            ["ch-abcdef12-old1"]
        );
        // A deleted deployment still gets its own, so its teardown removes it.
        assert_eq!(
            lc.instance_ids("feedf00d-aaaa").await.unwrap(),
            ["ch-feedf00d-old3"]
        );
        // Two deployments share the prefix: neither takes it.
        assert!(!dir.join("ch-12345678-old2.owner").exists());
        assert!(lc.instance_ids("12345678-aaaa").await.unwrap().is_empty());
        assert!(lc.instance_ids("12345678-bbbb").await.unwrap().is_empty());

        // The deleted one is purged, and Ring restarts: the other is now the
        // only deployment of the prefix, and still does not take it.
        sqlx::query("DELETE FROM deployment WHERE id = '12345678-bbbb'")
            .execute(&pool)
            .await
            .unwrap();
        let (restarted, _) = lifecycle_in(&dir);
        assert!(restarted.adopt_ownerless_instances_from(&pool).await);
        assert!(!dir.join("ch-12345678-old2.owner").exists());
        assert!(
            restarted
                .instance_ids("12345678-aaaa")
                .await
                .unwrap()
                .is_empty()
        );
        assert_eq!(
            std::fs::read_to_string(dir.join("ch-12345678-old2.owner-ambiguous")).unwrap(),
            "12345678-aaaa\n12345678-bbbb\n"
        );

        // The operator gives it to one, with the newline their editor adds.
        std::fs::write(dir.join("ch-12345678-old2.owner"), "12345678-aaaa\n").unwrap();
        assert_eq!(
            restarted.instance_ids("12345678-aaaa").await.unwrap(),
            ["ch-12345678-old2"]
        );
        std::fs::remove_dir_all(&dir).ok();
    }

    /// Until an adoption pass completes, an instance without an owner may be
    /// any deployment's of its prefix: observing them fails rather than
    /// starting a duplicate, and a later pass that completes adopts it.
    #[tokio::test]
    async fn an_incomplete_adoption_fails_the_observation_until_a_pass_completes() {
        let (lc, dir) = lifecycle_with_socket_dir();
        touch(&dir, "ch-abcdef12-old1.raw");
        let mut deployment = job_deployment(DeploymentStatus::Running);
        deployment.id = "abcdef12-aaaa".to_string();
        // No pass yet: the database could not be read.
        assert!(lc.observe(&deployment).await.is_err());

        // A pass that does not complete: the owner cannot be read.
        std::fs::create_dir(dir.join("ch-abcdef12-old1.owner")).unwrap();
        assert!(
            !lc.adopt_ownerless_instances(std::slice::from_ref(&deployment.id))
                .await
        );
        // Readable again, but still ownerless while no pass completed.
        std::fs::remove_dir(dir.join("ch-abcdef12-old1.owner")).unwrap();
        assert!(lc.observe(&deployment).await.is_err());

        assert!(
            lc.adopt_ownerless_instances(std::slice::from_ref(&deployment.id))
                .await
        );
        assert_eq!(
            lc.instance_ids(&deployment.id).await.unwrap(),
            ["ch-abcdef12-old1"]
        );
        assert_eq!(
            std::fs::read_to_string(dir.join("ch-abcdef12-old1.owner")).unwrap(),
            "abcdef12-aaaa"
        );
        assert!(!dir.join("ch-abcdef12-old1.owner.tmp").exists());
        std::fs::remove_dir_all(&dir).ok();
    }

    /// A socket directory that cannot be listed fails the observation and
    /// the adoption pass, instead of reading as no instance at all.
    #[tokio::test]
    async fn an_unlistable_socket_directory_fails_the_observation() {
        let (_, dir) = lifecycle_with_socket_dir();
        let not_a_dir = dir.join("socket-dir");
        std::fs::write(&not_a_dir, b"").unwrap();
        let (lc, _) = lifecycle_in(&not_a_dir);
        let mut deployment = job_deployment(DeploymentStatus::Running);
        deployment.id = "abcdef12-aaaa".to_string();
        assert!(!lc.adopt_ownerless_instances(&[]).await);
        assert!(lc.observe(&deployment).await.is_err());
        std::fs::remove_dir_all(&dir).ok();
    }

    /// An empty owner file names no deployment: it fails the observation
    /// rather than hiding its instance.
    #[tokio::test]
    async fn an_empty_owner_fails_the_observation() {
        let (lc, dir) = lifecycle_with_socket_dir();
        touch(&dir, "ch-abcdef12-aaaa.raw");
        touch(&dir, "ch-abcdef12-aaaa.owner");
        assert!(!lc.adopt_ownerless_instances(&[]).await);
        assert!(lc.instance_ids("abcdef12-aaaa").await.is_err());
        std::fs::remove_dir_all(&dir).ok();
    }

    /// An owner file that cannot be read is not taken for "not this
    /// deployment's": observing fails, rather than reporting a replica missing.
    #[tokio::test]
    async fn an_unreadable_owner_fails_the_observation() {
        let (lc, dir) = lifecycle_with_socket_dir();
        touch(&dir, "ch-abcdef12-aaaa.raw");
        // A directory in place of the owner file: reading it fails, and not
        // with "not found".
        std::fs::create_dir(dir.join("ch-abcdef12-aaaa.owner")).unwrap();
        let mut deployment = job_deployment(DeploymentStatus::Running);
        deployment.id = "abcdef12-aaaa".to_string();

        assert!(lc.observe(&deployment).await.is_err());
        assert!(lc.instance_ids(&deployment.id).await.is_err());
        std::fs::remove_dir_all(&dir).ok();
    }

    /// A claim never overwrites another owner, and a claimed instance is not
    /// claimed again.
    #[tokio::test]
    async fn a_claim_never_replaces_an_owner() {
        let (lc, dir) = lifecycle_with_socket_dir();
        lc.claim("ch-abcdef12-aaaa", "abcdef12-aaaa").unwrap();
        assert!(lc.claim("ch-abcdef12-aaaa", "abcdef12-bbbb").is_err());
        assert_eq!(
            std::fs::read_to_string(dir.join("ch-abcdef12-aaaa.owner")).unwrap(),
            "abcdef12-aaaa"
        );
        lc.adopt_ownerless_instances(&["abcdef12-bbbb".to_string()])
            .await;
        assert_eq!(
            std::fs::read_to_string(dir.join("ch-abcdef12-aaaa.owner")).unwrap(),
            "abcdef12-aaaa"
        );
        std::fs::remove_dir_all(&dir).ok();
    }

    /// A VM whose process exited is reported as terminated with the exit code
    /// it recorded; one still watched runs. One inherited from an earlier
    /// server ended cleanly when its socket is gone, and crashed when its
    /// socket stayed behind, unanswered.
    #[tokio::test]
    async fn observe_reports_how_each_vm_ended() {
        let (lc, dir) = lifecycle_with_socket_dir();
        touch(&dir, "ch-job1234--done.raw");
        touch(&dir, "ch-job1234--live.raw");
        touch(&dir, "ch-job1234--lost.raw");
        touch(&dir, "ch-job1234--lost.sock");
        touch(&dir, "ch-job1234--gone.raw");
        for id in ["done", "live", "lost", "gone"] {
            own(&dir, &format!("ch-job1234--{id}"), "job1234-5678");
        }
        lc.exits.watch("ch-job1234--done");
        lc.exits.record(
            "ch-job1234--done",
            Ok(std::process::ExitStatus::from_raw(0)),
        );
        lc.exits.watch("ch-job1234--live");

        let observation = lc
            .observe(&job_deployment(DeploymentStatus::Running))
            .await
            .unwrap();

        assert_eq!(observation.running, vec!["ch-job1234--live"]);
        let mut ended: Vec<_> = observation
            .terminated
            .iter()
            .map(|t| (t.instance_id.as_str(), t.exit_code))
            .collect();
        ended.sort();
        assert_eq!(
            ended,
            vec![
                ("ch-job1234--done", Some(0)),
                ("ch-job1234--gone", Some(0)),
                ("ch-job1234--lost", None)
            ]
        );
        std::fs::remove_dir_all(&dir).ok();
    }

    /// A start that fails leaves nothing behind that would read as an
    /// instance that ended.
    #[tokio::test]
    async fn a_failed_start_leaves_no_instance() {
        let (lc, dir) = lifecycle_with_socket_dir();
        let mut deployment = job_deployment(DeploymentStatus::Progressing);
        let err = lc.start_instance(&mut deployment, &[]).await.unwrap_err();
        assert!(matches!(err, RuntimeError::FirmwareNotFound(_)));
        assert!(deployment.instances.is_empty());
        assert!(lc.instance_ids(&deployment.id).await.unwrap().is_empty());
        // Its owner file goes with it.
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 0);
        std::fs::remove_dir_all(&dir).ok();
    }

    /// A start cut short, as the apply timeout drops its pass, is no replica
    /// and no exit: the next observation stops the VMM it spawned and removes
    /// its files.
    #[tokio::test]
    async fn a_start_cut_short_leaves_no_replica_and_its_vmm_goes() {
        let (_, dir) = lifecycle_with_socket_dir();
        std::fs::write(dir.join("fw"), b"").unwrap();
        std::fs::write(dir.join("base.raw"), vec![0u8; 4096]).unwrap();
        let socket_dir = dir.join("sockets");
        let lc = CloudHypervisorLifecycle::new(CloudHypervisorRuntimeConfig {
            binary_path: silent_vmm(&dir),
            firmware_path: dir.join("fw").to_string_lossy().into_owned(),
            socket_dir: socket_dir.to_string_lossy().into_owned(),
            ..CloudHypervisorRuntimeConfig::default()
        });
        let mut deployment = job_deployment(DeploymentStatus::Running);
        deployment.image = dir.join("base.raw").to_string_lossy().into_owned();
        deployment.admitted_image = crate::models::security_level::AdmittedImage::Any;

        let cut = tokio::time::timeout(
            std::time::Duration::from_millis(1500),
            lc.start_instance(&mut deployment, &[]),
        )
        .await;
        assert!(cut.is_err(), "the start was meant to be cut short");
        let ids = lc.instance_ids(&deployment.id).await.unwrap();
        assert_eq!(ids.len(), 1, "{ids:?}");
        let pid = lc.process_info(&ids[0]).expect("the VMM was spawned").pid;

        let observation = lc.observe(&deployment).await.unwrap();
        assert!(observation.running.is_empty(), "{:?}", observation.running);
        assert!(observation.terminated.is_empty());
        assert!(
            process_gone(pid),
            "the VMM of the abandoned start still runs"
        );
        let left: Vec<_> = std::fs::read_dir(&socket_dir)
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect();
        assert!(left.is_empty(), "{left:?}");
        std::fs::remove_dir_all(&dir).ok();
    }

    /// The status argument used to be ignored — `list_instances` always scanned
    /// for `Running` only, so a caller asking for `all` (or for a stopped
    /// instance) silently got just the running ones.
    #[test]
    fn status_filter_maps_to_ch_states() {
        // `all` means no state filter at all, which also skips one API round
        // trip per instance.
        assert_eq!(ch_states_for_status("all"), None);
        // `active` is running-or-coming-up, mirroring Docker's
        // running/restarting intent.
        assert_eq!(
            ch_states_for_status("active"),
            Some(vec!["Running", "Created", "Booting"])
        );
        assert_eq!(ch_states_for_status("running"), Some(vec!["Running"]));
        assert_eq!(ch_states_for_status("exited"), Some(vec!["Shutdown"]));
        assert_eq!(ch_states_for_status("stopped"), Some(vec!["Shutdown"]));
    }

    /// A raw CH state name passes through, so a caller can ask for exactly one.
    #[test]
    fn explicit_ch_state_names_pass_through() {
        for state in ["Created", "Booting", "Running", "Shutdown"] {
            assert_eq!(ch_states_for_status(state), Some(vec![state]));
        }
    }

    /// An unrecognised filter must match nothing rather than fall back to
    /// everything, which would misreport a deployment as fully up.
    #[test]
    fn unknown_status_filter_matches_nothing() {
        assert_eq!(ch_states_for_status("paused"), Some(Vec::new()));
        assert_eq!(ch_states_for_status(""), Some(Vec::new()));
    }

    #[tokio::test]
    async fn prepare_mounts_three_kinds_emit_distinct_tags() {
        if skip_if_no_virtiofsd("prepare_mounts_three_kinds_emit_distinct_tags") {
            return;
        }
        let (lc, dir) = lifecycle_with_socket_dir();

        let bind_src = dir.join("bind-src");
        std::fs::create_dir_all(&bind_src).unwrap();

        let mounts = vec![
            ResolvedMount::Bind {
                source: bind_src.to_string_lossy().into_owned(),
                destination: "/host-data".to_string(),
                read_only: false,
            },
            ResolvedMount::Named {
                name: "cache".to_string(),
                destination: "/cache".to_string(),
                read_only: false,
                driver: "local".to_string(),
            },
            ResolvedMount::Content {
                content: "hello=world".to_string(),
                destination: "/etc/conf/app.env".to_string(),
                live_slot: None,
            },
        ];

        let (live, fs) = lc
            .prepare_virtiofs_mounts("ch-instance-mix", "default", &mounts)
            .await
            .expect("mixed prepare should succeed");

        assert_eq!(fs.len(), 3);
        let tags: Vec<&str> = fs.iter().map(|c| c.tag.as_str()).collect();
        assert_eq!(tags, vec!["bind-0", "vol-1", "cfg-2"]);

        drop(live);
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn only_a_vm_api_socket_names_an_instance() {
        assert_eq!(
            split_instance_file("ch-1234-abcd.sock"),
            Some(("ch-1234-abcd", ".sock"))
        );
        // A virtio-fs socket belongs to the instance but is not its API socket.
        assert_eq!(
            split_instance_file("ch-1234-abcd.virtiofs-0.sock"),
            Some(("ch-1234-abcd", ".virtiofs-0.sock"))
        );
        assert_eq!(
            split_instance_file("ch-1234-abcd.console.log.2"),
            Some(("ch-1234-abcd", ".console.log.2"))
        );
        assert_eq!(split_instance_file("volumes"), None);
        assert_eq!(split_instance_file(".hidden"), None);
    }

    #[tokio::test]
    async fn the_scan_never_talks_to_a_virtiofs_socket() {
        let (lc, dir) = lifecycle_with_socket_dir();
        // A listener that accepts and never answers, like virtiofsd.
        let path = dir.join("ch-deadbeef-1111.virtiofs-0.sock");
        let _listener = tokio::net::UnixListener::bind(&path).unwrap();

        let scanned = tokio::time::timeout(
            std::time::Duration::from_secs(5),
            lc.scan_instances("deadbeef", &[]),
        )
        .await
        .expect("the scan must not hang on a virtio-fs socket");
        assert!(scanned.is_empty(), "{scanned:?}");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
