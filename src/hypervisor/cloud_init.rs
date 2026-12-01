//! cloud-init NoCloud datasource generation for VM runtimes.
//!
//! Shared by every KVM-backed runtime (Cloud Hypervisor and Firecracker): the
//! format (NoCloud) and the ISO output are standard, so each VM runtime attaches
//! the same `cidata.iso` as an extra drive. The implementation has zero
//! runtime-specific code — callers pass a `Deployment`, the virtio-fs mounts to
//! perform in-guest, and an optional static network config.
//!
//! Builds a small disk image (kept as `cidata.iso` for callers) that the guest
//! mounts at boot via cloud-init's NoCloud datasource. It contains:
//!
//! - `meta-data`  — minimal, just the instance-id (required by the spec)
//! - `user-data`  — cloud-config YAML that writes `/etc/ring/env` and a
//!   systemd drop-in so every service inherits the variables
//!
//! The disk is attached read-only as a second drive in `VmConfig.disks`. The
//! guest must have cloud-init installed (true for every standard cloud image:
//! Ubuntu Cloud, Fedora Cloud, Debian Cloud, Cirros, ...).
//!
//! The image is labelled `CIDATA`. cloud-init's NoCloud datasource only reads a
//! `vfat` or `iso9660` filesystem with that label, so Cloud Hypervisor builds a
//! FAT image by default: its guests boot through EFI and always have `vfat`.
//! Some minimal guest kernels (the Firecracker CI vmlinux) ship neither vfat nor
//! iso9660, only ext4; their init reads the ext4 `CIDATA` image Firecracker
//! builds. [`CidataFormat`] picks between the two.

use crate::hypervisor::error::RuntimeError;
use crate::models::deployments::{CloudInitConfig, Deployment, EnvValue, is_service_unit};
use serde::Deserialize;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use tokio::process::Command;

/// The filesystem of the cidata image.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Deserialize)]
#[serde(rename_all = "lowercase")]
pub(crate) enum CidataFormat {
    /// FAT, built in-process. The one stock cloud-init reads (with iso9660).
    #[default]
    Vfat,
    /// ext4, built with `mke2fs -d`, for guest kernels without vfat.
    Ext4,
}

/// How the guest reaches a mount's backing storage.
///
/// Cloud Hypervisor shares host directories over **virtio-fs** (the `tag` is the
/// virtiofsd mount tag). Firecracker has no virtio-fs, so it attaches each
/// volume as a **virtio-block** device and the guest mounts the resulting
/// `/dev/vdX` as an ext4 filesystem. The cloud-init renderer emits the right
/// fstab/`mount` directives for either.
pub(crate) enum MountTransport {
    /// `source` is a virtiofs tag, mounted with `-t virtiofs`.
    Virtiofs,
    /// `source` is a block device path (e.g. `/dev/vdb`), mounted with `-t ext4`.
    Block,
}

/// One mount the guest needs to perform at boot. The host side (virtiofsd +
/// socket for virtio-fs, or the attached block device for virtio-block) is set
/// up before calling [`build_cidata_iso`]; this struct only carries what
/// cloud-init needs to mount it inside the VM.
pub(crate) struct GuestMount {
    /// The mount source as the guest sees it: a virtiofs tag, or a block device
    /// path like `/dev/vdb`.
    pub source: String,
    pub destination: String,
    pub read_only: bool,
    pub transport: MountTransport,
}

impl GuestMount {
    /// A virtio-fs mount (Cloud Hypervisor): `tag` is the virtiofsd mount tag.
    pub fn virtiofs(tag: String, destination: String, read_only: bool) -> Self {
        Self {
            source: tag,
            destination,
            read_only,
            transport: MountTransport::Virtiofs,
        }
    }

    /// A virtio-block mount (Firecracker): `device` is the guest block device
    /// path (e.g. `/dev/vdb`), mounted as ext4.
    pub fn block(device: String, destination: String, read_only: bool) -> Self {
        Self {
            source: device,
            destination,
            read_only,
            transport: MountTransport::Block,
        }
    }
}

/// Static network config Ring asks the guest to apply on its primary NIC.
/// All values come from `hypervisor::host_net::InstanceNet`, propagated through
/// the runtime layer so cloud-init can write a netplan/networkd dropin.
pub(crate) struct GuestNet {
    pub guest_ip: String,
    pub host_ip: String,
    pub prefix_len: u8,
    #[allow(dead_code)] // Rendered into the NoCloud network config; not read back.
    pub mac: String,
}

/// Build a NoCloud cidata ISO from the deployment's environment map,
/// virtio-fs mounts and (optionally) a static network configuration,
/// returning its path. The caller is responsible for cleaning the file up
/// when the VM stops.
pub(crate) async fn build_cidata_iso(
    instance_id: &str,
    deployment: &Deployment,
    mounts: &[GuestMount],
    net: Option<&GuestNet>,
    output_dir: &Path,
    format: CidataFormat,
) -> Result<PathBuf, RuntimeError> {
    // Filter to plain values. Any unresolved SecretRef at this stage is a
    // scheduler bug — secrets must already be resolved before reaching the
    // runtime (same contract as the Docker runtime).
    let mut envs: Vec<(String, String)> = Vec::with_capacity(deployment.environment.len());
    for (key, value) in &deployment.environment {
        match value {
            EnvValue::Plain(v) => envs.push((key.clone(), v.clone())),
            EnvValue::SecretRef { .. } => {
                return Err(RuntimeError::Other(format!(
                    "unresolved secretRef for '{}' reached the VM runtime",
                    key
                )));
            }
        }
    }

    let access = deployment
        .config
        .as_ref()
        .and_then(|c| c.cloud_init.as_ref());
    let units = deployment
        .config
        .as_ref()
        .map(|c| valid_environment_units(&deployment.id, &c.environment_units))
        .unwrap_or_default();
    let mut user_data = render_user_data(&envs, &units, mounts, net);
    if let Some(access) = access {
        user_data.push_str(&render_access(access));
        if let Some(own) = &access.user_data {
            user_data = render_multipart(&user_data, own);
        }
    }
    let meta_data = render_meta_data(instance_id, access.and_then(|a| a.hostname.as_deref()));

    // The file keeps the `.cidata.iso` name callers reference, whatever its
    // filesystem.
    let img_path = output_dir.join(format!("{}.cidata.iso", instance_id));
    if img_path.exists() {
        let _ = tokio::fs::remove_file(&img_path).await;
    }
    // Built under a temporary name and renamed once complete, so a build cut
    // short (the scheduler gave up on the start) never leaves an image that
    // looks finished; its leftovers go with the instance, see
    // [`remove_seed_leftovers`].
    let building = output_dir.join(format!("{}{}", instance_id, SEED_BUILDING_SUFFIX));
    // The user-data carries the environment in clear, secrets included: the
    // image is created private, and the builders keep its mode.
    create_private(&building).map_err(RuntimeError::Io)?;

    match format {
        CidataFormat::Vfat => {
            let path = building.clone();
            let built = tokio::task::spawn_blocking(move || {
                build_vfat_cidata(
                    &path,
                    &[
                        ("user-data", user_data.as_bytes()),
                        ("meta-data", meta_data.as_bytes()),
                    ],
                )
            })
            .await
            .map_err(|e| RuntimeError::Other(format!("cidata build task failed: {e}")))
            .and_then(|r| {
                r.map_err(|e| RuntimeError::Other(format!("cannot build the vfat cidata: {e}")))
            });
            if let Err(e) = built {
                let _ = tokio::fs::remove_file(&building).await;
                return Err(e);
            }
        }
        CidataFormat::Ext4 => {
            // mke2fs seeds the filesystem from a directory.
            let staging = output_dir.join(format!("{}.cidata", instance_id));
            if staging.exists() {
                let _ = tokio::fs::remove_dir_all(&staging).await;
            }
            tokio::fs::create_dir_all(&staging)
                .await
                .map_err(RuntimeError::Io)?;
            // Only the user Ring runs as may read the staged files either.
            tokio::fs::set_permissions(&staging, std::fs::Permissions::from_mode(0o700))
                .await
                .map_err(RuntimeError::Io)?;
            let payload = user_data.len() + meta_data.len();
            let staged = async {
                tokio::fs::write(staging.join("user-data"), user_data).await?;
                tokio::fs::write(staging.join("meta-data"), meta_data).await
            }
            .await
            .map_err(RuntimeError::Io);
            let img_str = building.to_str().ok_or_else(|| {
                RuntimeError::Other(format!("non-UTF-8 cidata path: {:?}", building))
            });
            let result = match (staged, img_str) {
                (Ok(()), Ok(img_str)) => build_ext4_cidata(img_str, &staging, payload).await,
                (Err(e), _) | (_, Err(e)) => Err(e),
            };
            let _ = tokio::fs::remove_dir_all(&staging).await;
            if let Err(e) = result {
                let _ = tokio::fs::remove_file(&building).await;
                return Err(e);
            }
        }
    }

    tokio::fs::rename(&building, &img_path)
        .await
        .map_err(RuntimeError::Io)?;
    Ok(img_path)
}

/// Suffix of a seed image while it is being built.
const SEED_BUILDING_SUFFIX: &str = ".cidata.iso.building";

/// The files a seed build of `instance_id` may leave in `output_dir` when it is
/// cut short: the image under construction, the ext4 staging directory (which
/// holds the user-data in clear) and mke2fs' configuration. Removed with the
/// instance, by each VM runtime's cleanup.
pub(crate) fn remove_seed_leftovers(output_dir: &Path, instance_id: &str) {
    let _ = std::fs::remove_file(output_dir.join(format!("{instance_id}{SEED_BUILDING_SUFFIX}")));
    let _ = std::fs::remove_dir_all(output_dir.join(format!("{instance_id}.cidata")));
    let _ = std::fs::remove_file(output_dir.join(format!("{instance_id}.mke2fs.conf")));
}

/// Size of a cidata image holding `payload` bytes of files: at least 1 MiB,
/// and twice the payload plus 512 KiB of room for the filesystem itself.
fn cidata_image_bytes(payload: usize) -> u64 {
    (2 * payload as u64 + 512 * 1024).max(1024 * 1024)
}

/// Fill `img` (an existing, empty file) with a FAT filesystem labelled `CIDATA`
/// holding `files` at its root. Built in-process: no mount, no root, no tool on
/// the host.
fn build_vfat_cidata(img: &Path, files: &[(&str, &[u8])]) -> std::io::Result<()> {
    use std::io::Write;

    let mut disk = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(img)?;
    disk.set_len(cidata_image_bytes(files.iter().map(|(_, c)| c.len()).sum()))?;
    fatfs::format_volume(
        &mut disk,
        fatfs::FormatVolumeOptions::new()
            .fat_type(fatfs::FatType::Fat12)
            .volume_label(*b"CIDATA     "),
    )?;
    let fs = fatfs::FileSystem::new(&mut disk, fatfs::FsOptions::new())?;
    {
        let root = fs.root_dir();
        for (name, content) in files {
            let mut file = root.create_file(name)?;
            file.truncate()?;
            file.write_all(content)?;
        }
    }
    fs.unmount()?;
    disk.sync_all()
}

/// Create an empty file only its owner can read and write (0600), whatever
/// the umask.
pub(crate) fn create_private(path: &Path) -> std::io::Result<std::fs::File> {
    use std::os::unix::fs::OpenOptionsExt;

    std::fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o600)
        .open(path)
}

/// Create an ext4 image labelled `CIDATA` containing the staged user-data and
/// meta-data, using `mke2fs -d`: no mounting, no root. For guest kernels that
/// have ext4 (their root filesystem) but neither vfat nor iso9660.
async fn build_ext4_cidata(
    img_str: &str,
    staging: &Path,
    payload: usize,
) -> Result<(), RuntimeError> {
    let staging_str = staging
        .to_str()
        .ok_or_else(|| RuntimeError::Other(format!("non-UTF-8 staging path: {:?}", staging)))?;

    // Ship a pinned mke2fs.conf next to the staging dir. Some hosts carry an
    // /etc/mke2fs.conf newer than their mke2fs binary, defining ext4 features
    // (orphan_file, metadata_csum_seed) the binary rejects with a misleading
    // "Invalid filesystem option set". Pointing MKE2FS_CONFIG at our own file
    // makes the build reproducible and avoids that mismatch.
    let conf_path = staging.with_extension("mke2fs.conf");
    let conf = "[defaults]\n\
        \tbase_features = sparse_super,large_file,filetype,resize_inode,dir_index,ext_attr\n\
        \tdefault_mntopts = acl,user_xattr\n\
        \tblocksize = 1024\n\
        \tinode_size = 256\n\
        [fs_types]\n\
        \text4 = {\n\
        \t\tfeatures = has_journal,extent,huge_file,flex_bg,metadata_csum,64bit,dir_nlink,extra_isize\n\
        \t}\n";
    tokio::fs::write(&conf_path, conf)
        .await
        .map_err(RuntimeError::Io)?;

    // -d seeds the fs from the staging dir at creation (userspace, no mount).
    // 1 MiB holds the two small text files comfortably. -L sets the CIDATA label
    // NoCloud probes for. -F since the target is a regular file, -q for quiet.
    let mkfs = Command::new("mke2fs")
        .env("MKE2FS_CONFIG", &conf_path)
        .args([
            "-q",
            "-F",
            "-t",
            "ext4",
            "-L",
            "CIDATA",
            "-d",
            staging_str,
            img_str,
            &format!("{}k", cidata_image_bytes(payload) / 1024),
        ])
        .output()
        .await
        .map_err(|e| {
            RuntimeError::Other(format!("mke2fs not available: {} (install e2fsprogs)", e))
        })?;
    let _ = tokio::fs::remove_file(&conf_path).await;
    if !mkfs.status.success() {
        return Err(RuntimeError::Other(format!(
            "mke2fs cidata failed: {}",
            String::from_utf8_lossy(&mkfs.stderr).trim()
        )));
    }

    Ok(())
}

/// Whether a VM needs a cloud-init seed: when there is something to configure
/// (environment, mounts, a static network), and always on a persistent disk,
/// where the files a previous boot wrote (`/etc/ring/env`, the profile script)
/// are still there and must be rewritten, emptied if the manifest no longer
/// sets anything, so a removed variable or secret does not live on.
pub(crate) fn seed_needed(
    deployment: &crate::models::deployments::Deployment,
    has_mounts: bool,
    has_network: bool,
) -> bool {
    !deployment.environment.is_empty()
        || has_mounts
        || has_network
        || deployment
            .config
            .as_ref()
            .is_some_and(|c| c.persistent_disk || c.cloud_init.is_some())
}

fn render_meta_data(instance_id: &str, hostname: Option<&str>) -> String {
    // instance-id is the only mandatory NoCloud field; a new one per instance
    // makes cloud-init apply the seed again. local-hostname is the deployment's
    // hostname, or the instance id so `hostname` inside the VM matches it.
    // Written as JSON, which is valid YAML: a hostname such as `yes` or `123`
    // stays a string, and CirrOS' reader expects JSON.
    let mut meta = serde_json::Map::new();
    meta.insert("instance-id".to_string(), instance_id.into());
    meta.insert(
        "local-hostname".to_string(),
        hostname.unwrap_or(instance_id).into(),
    );
    format!("{}\n", serde_json::Value::Object(meta))
}

/// Marks the keys Ring hands cloud-init, as the last word of their comment, so
/// the next boot can take them back.
const MANAGED_KEY_MARKER: &str = "ring-managed-key";

/// Run by cloud-init once per instance, before it sets users, keys and files
/// up: removes the keys, sudo rules and service environment Ring gave a
/// previous instance, so cloud-init then sets only the current ones. A key,
/// user, sudo right or service removed from the deployment is revoked at the
/// next boot of a persistent disk, while keys added by hand in the guest are
/// left alone. Once per instance and not at every boot: cloud-init sets users
/// and files up once per instance, so a reboot from inside the guest would
/// otherwise lose them until the next instance.
const RESET_COMMAND: &str = "for f in /root/.ssh/authorized_keys /home/*/.ssh/authorized_keys; do [ -f \"$f\" ] && sed -i '/ ring-managed-key$/d' \"$f\"; done; rm -f /etc/sudoers.d/90-cloud-init-users";

/// Where the drop-ins Ring writes live in the guest.
const UNITS_DIR: &str = "/etc/systemd/system";

/// The services whose drop-in the reset removed, one per line, for
/// [`restart_command`] to restart in the same boot.
const REVOKED_LIST: &str = "/run/ring/revoked-units";

/// The part of the reset that revokes the service environment: records the
/// services that had a drop-in, removes every drop-in (the one an earlier Ring
/// gave every service included), then has systemd reload, so a service
/// started from now on no longer gets the environment. Systemd read the
/// drop-ins when the guest booted, before cloud-init ran: without the reload,
/// it would keep handing the old environment to every service it starts.
fn revoke_dropins_command() -> String {
    format!(
        "mkdir -p {revoked_dir}; : > {REVOKED_LIST}; \
for d in {UNITS_DIR}/*.service.d; do [ -f \"$d/ring-env.conf\" ] && basename \"$d\" .d >> {REVOKED_LIST}; done; \
rm -f {UNITS_DIR}/service.d/ring-env.conf {UNITS_DIR}/*.service.d/ring-env.conf; \
if command -v systemctl >/dev/null; then systemctl daemon-reload || true; fi",
        revoked_dir = REVOKED_LIST.rsplit_once('/').map_or("/run", |(dir, _)| dir),
    )
}

/// The `bootcmd` entry running [`RESET_COMMAND`] and the revocation once per
/// instance, through cloud-init's own `cloud-init-per`.
fn reset_bootcmd() -> String {
    format!(
        "[cloud-init-per, instance, ring-reset, sh, -c, {}]",
        yaml_string(&format!("{RESET_COMMAND}; {}", revoke_dropins_command()))
    )
}

/// The first `runcmd` entry, once per instance at the end of the boot: has
/// systemd read the drop-ins cloud-init wrote, then restarts the services
/// that may run with the wrong environment. A listed service that started
/// before its drop-in was read has none, and a service whose drop-in was
/// revoked kept it: a reload changes no running process. Only running services
/// are restarted (`try-restart`), without waiting for them (`--no-block`), so
/// a service ordered after cloud-init cannot hold the boot.
fn restart_command(units: &[String]) -> String {
    let listed: String = units
        .iter()
        .map(|unit| format!(" {}", shell_quote(unit)))
        .collect();
    format!(
        "command -v systemctl >/dev/null || exit 0; systemctl daemon-reload; \
{{ printf '%s\\n'{listed}; cat {REVOKED_LIST} 2>/dev/null; }} | sort -u | \
while read -r unit; do [ -n \"$unit\" ] && systemctl --no-block try-restart -- \"$unit\"; done; true"
    )
}

/// A public key as handed to cloud-init: its comment ends with the marker.
fn managed_key(key: &str) -> String {
    format!("{} {MANAGED_KEY_MARKER}", key.trim_end())
}

/// A YAML scalar for `value`: a JSON string, which is valid YAML and leaves no
/// room for a value to break out of its field.
fn yaml_string(value: &str) -> String {
    serde_json::to_string(value).expect("a string always serialises")
}

/// The top-level keys of `config.cloud_init` that go into Ring's cloud-config:
/// hostname, keys for the image's default user, and extra users. Appended to
/// what [`render_user_data`] writes, whose keys it does not repeat.
fn render_access(access: &CloudInitConfig) -> String {
    let mut out = String::new();
    if let Some(hostname) = &access.hostname {
        out.push_str(&format!(
            "hostname: {}\npreserve_hostname: false\n",
            yaml_string(hostname)
        ));
    }
    if !access.ssh_authorized_keys.is_empty() {
        out.push_str("ssh_authorized_keys:\n");
        for key in &access.ssh_authorized_keys {
            out.push_str(&format!("  - {}\n", yaml_string(&managed_key(key))));
        }
    }
    if !access.users.is_empty() {
        // `default` keeps the image's own user next to the new ones.
        out.push_str("users:\n  - default\n");
        for user in &access.users {
            out.push_str(&format!(
                "  - name: {}\n    lock_passwd: true\n    shell: /bin/bash\n",
                yaml_string(&user.name)
            ));
            if user.sudo {
                out.push_str("    sudo: \"ALL=(ALL) NOPASSWD:ALL\"\n");
            }
            if !user.ssh_authorized_keys.is_empty() {
                out.push_str("    ssh_authorized_keys:\n");
                for key in &user.ssh_authorized_keys {
                    out.push_str(&format!("      - {}\n", yaml_string(&managed_key(key))));
                }
            }
        }
    }
    out
}

/// How cloud-init merges the deployment's own cloud-config into Ring's: lists
/// are appended (packages, runcmd, write_files, users) and keys Ring sets are
/// kept, so the deployment adds to the guest's setup without undoing it.
const USER_DATA_MERGE: &str = "list(append)+dict(no_replace,recurse_list)+str()";

/// Ring's cloud-config then the deployment's, as a MIME multipart user-data,
/// which cloud-init merges part by part.
fn render_multipart(ring: &str, own: &str) -> String {
    let boundary = format!("==ring-{}==", uuid::Uuid::new_v4().simple());
    // Base64 parts: cloud-init decodes a raw part with a non-ASCII character
    // (an accented key comment) wrongly, and would drop it whole.
    let part = |name: &str, extra: &str, body: &str| {
        format!(
            "--{boundary}\n\
Content-Type: text/cloud-config; charset=\"utf-8\"\n\
Content-Transfer-Encoding: base64\n\
Content-Disposition: attachment; filename=\"{name}\"\n\
{extra}\n\
{encoded}\n",
            encoded = base64_encode(body),
        )
    };
    format!(
        "Content-Type: multipart/mixed; boundary=\"{boundary}\"\n\
MIME-Version: 1.0\n\
\n\
{ring_part}{own_part}--{boundary}--\n",
        ring_part = part("ring.cfg", "", ring),
        own_part = part(
            "user-data.cfg",
            &format!("Merge-Type: {USER_DATA_MERGE}\n"),
            own
        ),
    )
}

/// The services of `units` the API would accept today. A deployment stored
/// before a rule was tightened can hold a name the API now refuses, such as
/// one whose drop-in reaches services nobody listed: that name is dropped,
/// with a warning, rather than rendered into the guest.
fn valid_environment_units(deployment_id: &str, units: &[String]) -> Vec<String> {
    units
        .iter()
        .filter(|unit| {
            let valid = is_service_unit(unit);
            if !valid {
                tracing::warn!(
                    "deployment {deployment_id}: ignoring the environment unit {unit:?}, which Ring no longer accepts"
                );
            }
            valid
        })
        .cloned()
        .collect()
}

fn render_user_data(
    envs: &[(String, String)],
    units: &[String],
    mounts: &[GuestMount],
    net: Option<&GuestNet>,
) -> String {
    // Two-pronged delivery to cover both worlds:
    //   1. /etc/ring/env in KEY=value form, read through a systemd drop-in
    //      (`EnvironmentFile=`) by the services `config.environment_units`
    //      names, and by them only: a service gets the secrets in its own
    //      environment, whatever user it runs as.
    //   2. /etc/profile.d/ring-env.sh so interactive shells / scripts started
    //      manually (e.g. `ssh user@vm` then run a binary) also see them.
    //
    // Values are quoted to survive whitespace, '#', '=' and other surprises.
    // They live only in /etc/ring/env (0600): the world-readable profile script
    // loads that file when the shell may read it, so a guest user without
    // root does not get the values, secrets included.
    let mut env_file = String::new();
    for (k, v) in envs {
        env_file.push_str(&format!("{}={}\n", k, shell_quote(v)));
    }
    let profile_script = "# Auto-generated by Ring, do not edit.\n\
        if [ -r /etc/ring/env ]; then set -a; . /etc/ring/env; set +a; fi\n";

    let dropin = "[Service]\nEnvironmentFile=-/etc/ring/env\n";

    // YAML-escape the file contents by base64-encoding them. cloud-init
    // supports `encoding: b64` for write_files, which removes any indentation
    // / quoting hazard.
    let env_b64 = base64_encode(&env_file);
    let profile_b64 = base64_encode(profile_script);
    let dropin_b64 = base64_encode(dropin);
    let mut dropins = String::new();
    for unit in units {
        dropins.push_str(&format!(
            "  - path: {}\n    permissions: '0644'\n    encoding: b64\n    content: \"{dropin_b64}\"\n",
            yaml_string(&format!("/etc/systemd/system/{unit}.d/ring-env.conf")),
        ));
    }

    // cloud-init's `mounts:` module owns fstab; entries become persistent
    // mounts honoured at every boot. We also emit explicit `mount` commands
    // in `runcmd` so the share is available *immediately* after first boot
    // (cloud-init runs `mounts` before `runcmd`, but the order isn't a
    // contract we want to lean on for "is the dir there yet").
    let mut mounts_block = String::new();
    let mut runcmd_lines = format!("  - [sh, -c, {}]\n", yaml_string(&restart_command(units)));

    // Static network configuration on the primary NIC. We avoid declarative
    // formats (netplan, NetworkManager keyfiles, systemd-networkd dropins)
    // because each Linux distro ships a different one — the only thing
    // every modern guest reliably ships is `ip` from iproute2. We assume
    // the kernel exposes the NIC under a predictable name; on Cloud
    // Hypervisor's virtio-net the name is `enp0s3` on Ubuntu/Debian, `eth0`
    // on Cirros and older minimal images. Try both.
    if let Some(n) = net {
        runcmd_lines.push_str(&format!(
            "  - [\"sh\", \"-c\", \"for i in enp0s3 ens3 eth0; do ip link show \\\"$i\\\" >/dev/null 2>&1 && IFACE=\\\"$i\\\" && break; done; ip addr add {guest}/{plen} dev \\\"$IFACE\\\"; ip link set \\\"$IFACE\\\" up; ip route add default via {host}\"]\n",
            guest = n.guest_ip,
            host = n.host_ip,
            plen = n.prefix_len,
        ));
    }

    if !mounts.is_empty() {
        mounts_block.push_str("mounts:\n");
        for m in mounts {
            let opts = if m.read_only { "ro" } else { "defaults" };
            let fstype = match m.transport {
                MountTransport::Virtiofs => "virtiofs",
                MountTransport::Block => "ext4",
            };
            // [device, mountpoint, fstype, opts, dump, fsck_pass]
            // Each value is a JSON string: a quote or a backslash in a
            // destination cannot break out of its field.
            let (src, dest) = (yaml_string(&m.source), yaml_string(&m.destination));
            mounts_block.push_str(&format!(
                "  - [{src}, {dest}, \"{fstype}\", \"{opts}\", \"0\", \"0\"]\n",
            ));
            runcmd_lines.push_str(&format!(
                "  - [mkdir, -p, {dest}]\n  - [mount, -t, {fstype}, -o, \"{opts}\", {src}, {dest}]\n",
            ));
        }
    }

    format!(
        "#cloud-config
bootcmd:
  - {reset}
write_files:
  - path: /etc/ring/env
    permissions: '0600'
    encoding: b64
    content: \"{env_b64}\"
  - path: /etc/profile.d/ring-env.sh
    permissions: '0644'
    encoding: b64
    content: \"{profile_b64}\"
{dropins}{mounts_block}runcmd:
{runcmd_lines}",
        reset = reset_bootcmd(),
    )
}

/// Single-quote a value for use in `KEY='value'` lines, escaping inner single
/// quotes the bash way: `'\''`.
fn shell_quote(v: &str) -> String {
    let mut out = String::with_capacity(v.len() + 2);
    out.push('\'');
    for ch in v.chars() {
        if ch == '\'' {
            out.push_str("'\\''");
        } else {
            out.push(ch);
        }
    }
    out.push('\'');
    out
}

/// Tiny standalone base64 encoder so the runtime stays free of an extra
/// crate just for this. Uses the standard alphabet with padding.
fn base64_encode(input: &str) -> String {
    const ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let bytes = input.as_bytes();
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    let mut i = 0;
    while i + 3 <= bytes.len() {
        let b = ((bytes[i] as u32) << 16) | ((bytes[i + 1] as u32) << 8) | (bytes[i + 2] as u32);
        out.push(ALPHABET[((b >> 18) & 0x3f) as usize] as char);
        out.push(ALPHABET[((b >> 12) & 0x3f) as usize] as char);
        out.push(ALPHABET[((b >> 6) & 0x3f) as usize] as char);
        out.push(ALPHABET[(b & 0x3f) as usize] as char);
        i += 3;
    }
    let rem = bytes.len() - i;
    if rem == 1 {
        let b = (bytes[i] as u32) << 16;
        out.push(ALPHABET[((b >> 18) & 0x3f) as usize] as char);
        out.push(ALPHABET[((b >> 12) & 0x3f) as usize] as char);
        out.push('=');
        out.push('=');
    } else if rem == 2 {
        let b = ((bytes[i] as u32) << 16) | ((bytes[i + 1] as u32) << 8);
        out.push(ALPHABET[((b >> 18) & 0x3f) as usize] as char);
        out.push(ALPHABET[((b >> 12) & 0x3f) as usize] as char);
        out.push(ALPHABET[((b >> 6) & 0x3f) as usize] as char);
        out.push('=');
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shell_quote_plain() {
        assert_eq!(shell_quote("simple"), "'simple'");
    }

    #[test]
    fn shell_quote_with_quote() {
        assert_eq!(shell_quote("it's"), "'it'\\''s'");
    }

    #[test]
    fn base64_known_vectors() {
        assert_eq!(base64_encode(""), "");
        assert_eq!(base64_encode("f"), "Zg==");
        assert_eq!(base64_encode("fo"), "Zm8=");
        assert_eq!(base64_encode("foo"), "Zm9v");
        assert_eq!(base64_encode("foob"), "Zm9vYg==");
        assert_eq!(base64_encode("fooba"), "Zm9vYmE=");
        assert_eq!(base64_encode("foobar"), "Zm9vYmFy");
    }

    /// A unit stored before the rule refused it never reaches the guest.
    #[test]
    fn a_stored_unit_the_api_now_refuses_is_dropped() {
        let stored = vec![
            "app.service".to_string(),
            "worker-@blue.service".to_string(),
            "worker@.service".to_string(),
        ];
        assert_eq!(
            valid_environment_units("d1", &stored),
            vec!["app.service".to_string()]
        );
    }

    #[test]
    fn user_data_contains_b64_env_payload() {
        let envs = vec![("FOO".to_string(), "bar".to_string())];
        let yaml = render_user_data(&envs, &[], &[], None);
        assert!(yaml.starts_with("#cloud-config"));
        assert!(yaml.contains("/etc/ring/env"));
        assert!(!yaml.contains("EnvironmentFile=-/etc/ring/env")); // dropin is base64'd
        // The plain "FOO='bar'" string must be base64-encoded inside the YAML.
        let expected = base64_encode("FOO='bar'\n");
        assert!(yaml.contains(&expected), "payload not in yaml: {}", yaml);
    }

    #[test]
    fn a_mount_destination_cannot_break_out_of_its_field() {
        let hostile = "/data\"]\nruncmd: [[reboot]]\n#";
        let mounts = vec![GuestMount::virtiofs(
            "vol-0".to_string(),
            hostile.to_string(),
            false,
        )];
        let doc = render_user_data(&[], &[], &mounts, None);
        let yaml: serde_norway::Value = serde_norway::from_str(&doc).expect("valid YAML");
        assert_eq!(yaml["mounts"][0][1], hostile);
        let runcmd = yaml["runcmd"].as_sequence().unwrap();
        assert!(runcmd.iter().all(|c| c[0] != "reboot"), "{doc}");
    }

    #[test]
    fn the_world_readable_profile_holds_no_value() {
        use base64::Engine as _;
        let envs = vec![("DB_PASSWORD".to_string(), "s3cret".to_string())];
        let doc = render_user_data(&envs, &[], &[], None);
        let yaml: serde_norway::Value = serde_norway::from_str(&doc).unwrap();
        let files = yaml["write_files"].as_sequence().unwrap();
        let content = |path: &str| {
            let file = files.iter().find(|f| f["path"] == path).unwrap();
            let bytes = base64::engine::general_purpose::STANDARD
                .decode(file["content"].as_str().unwrap())
                .unwrap();
            (
                file["permissions"].as_str().unwrap().to_string(),
                String::from_utf8(bytes).unwrap(),
            )
        };
        let (mode, env) = content("/etc/ring/env");
        assert_eq!(mode, "0600");
        assert!(env.contains("s3cret"));
        let (mode, profile) = content("/etc/profile.d/ring-env.sh");
        assert_eq!(mode, "0644");
        assert!(!profile.contains("s3cret"), "{profile}");
        assert!(profile.contains("[ -r /etc/ring/env ]"), "{profile}");
    }

    #[test]
    fn user_data_emits_mounts_and_runcmd_for_virtiofs() {
        let mounts = vec![
            GuestMount::virtiofs("bind-0".to_string(), "/data".to_string(), false),
            GuestMount::virtiofs("cfg-1".to_string(), "/etc/app".to_string(), true),
        ];
        let yaml = render_user_data(&[], &[], &mounts, None);
        // fstab entries via cloud-init `mounts:` module
        assert!(yaml.contains("mounts:"));
        assert!(yaml.contains("\"bind-0\", \"/data\", \"virtiofs\", \"defaults\""));
        assert!(yaml.contains("\"cfg-1\", \"/etc/app\", \"virtiofs\", \"ro\""));
        // Immediate mount via runcmd
        assert!(yaml.contains("[mkdir, -p, \"/data\"]"));
        assert!(yaml.contains("[mount, -t, virtiofs, -o, \"defaults\", \"bind-0\", \"/data\"]"));
        assert!(yaml.contains("[mount, -t, virtiofs, -o, \"ro\", \"cfg-1\", \"/etc/app\"]"));
    }

    #[test]
    fn user_data_omits_mounts_block_when_empty() {
        let yaml = render_user_data(&[], &[], &[], None);
        assert!(!yaml.contains("mounts:"));
        assert!(!yaml.contains("virtiofs"));
    }

    #[test]
    fn user_data_emits_network_config_when_provided() {
        let net = GuestNet {
            guest_ip: "10.42.5.6".to_string(),
            host_ip: "10.42.5.5".to_string(),
            prefix_len: 30,
            mac: "02:11:22:33:44:55".to_string(),
        };
        let yaml = render_user_data(&[], &[], &[], Some(&net));
        assert!(yaml.contains("ip addr add 10.42.5.6/30"));
        assert!(yaml.contains("ip route add default via 10.42.5.5"));
        // The probe loop tries enp0s3 / ens3 / eth0 in turn.
        assert!(yaml.contains("enp0s3"));
        assert!(yaml.contains("eth0"));
    }

    #[test]
    fn user_data_omits_network_runcmd_when_no_net() {
        let yaml = render_user_data(&[], &[], &[], None);
        assert!(!yaml.contains("ip addr add"));
        assert!(!yaml.contains("ip route add default"));
    }

    #[test]
    fn create_private_is_owner_only() {
        let path = std::env::temp_dir().join(format!("ring-private-{}", uuid::Uuid::new_v4()));
        create_private(&path).unwrap();
        let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
        let _ = std::fs::remove_file(&path);
        assert_eq!(mode, 0o600);
    }

    #[test]
    fn meta_data_includes_instance_id() {
        let md = render_meta_data("ch-deadbeef", None);
        assert!(md.contains("\"instance-id\":\"ch-deadbeef\""));
        assert!(md.contains("\"local-hostname\":\"ch-deadbeef\""));
    }

    fn ext4_tools_or_skip(test: &str) -> bool {
        if std::process::Command::new("mke2fs")
            .arg("--help")
            .output()
            .is_err()
        {
            eprintln!("skipping {}: mke2fs not installed (e2fsprogs)", test);
            return true;
        }
        false
    }

    #[test]
    fn a_persistent_disk_is_always_seeded_so_removed_variables_are_cleared() {
        let plain = empty_deployment("plain");
        assert!(!seed_needed(&plain, false, false));

        let mut persistent = empty_deployment("persistent");
        persistent.config = Some(crate::models::deployments::DeploymentConfig {
            persistent_disk: true,
            ..serde_json::from_str("{}").unwrap()
        });
        assert!(seed_needed(&persistent, false, false));

        // Seeded with no variable, the env file is written empty.
        let yaml = render_user_data(&[], &[], &[], None);
        assert!(yaml.contains("/etc/ring/env"), "{yaml}");
    }

    fn empty_deployment(id: &str) -> crate::models::deployments::Deployment {
        crate::models::deployments::Deployment {
            admitted_image: Default::default(),
            id: id.to_string(),
            created_at: String::new(),
            updated_at: None,
            status: crate::models::deployments::DeploymentStatus::Progressing,
            reason: None,
            message: None,
            restart_count: 0,
            namespace: "default".to_string(),
            name: "test".to_string(),
            image: "ubuntu.raw".to_string(),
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
        }
    }

    #[tokio::test]
    async fn build_cidata_iso_with_mounts_writes_real_iso() {
        if ext4_tools_or_skip("build_cidata_iso_with_mounts_writes_real_iso") {
            return;
        }

        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir =
            std::env::temp_dir().join(format!("ring-cidata-{}-{}", std::process::id(), nanos));
        tokio::fs::create_dir_all(&dir).await.unwrap();

        let dep = empty_deployment("ch-cidata-test");
        let mounts = vec![GuestMount::virtiofs(
            "bind-0".to_string(),
            "/data".to_string(),
            false,
        )];

        let iso = build_cidata_iso(
            "ch-cidata-test",
            &dep,
            &mounts,
            None,
            &dir,
            CidataFormat::Ext4,
        )
        .await
        .expect("e2fsprogs should produce a cidata image");

        let meta = tokio::fs::metadata(&iso).await.unwrap();
        assert!(meta.is_file(), "cidata should be a file");
        assert!(meta.len() > 0, "cidata should not be empty");
        // The ext4 format, for guest kernels without vfat. The ext4 superblock starts
        // at byte 1024; its magic 0xEF53 (little-endian) sits at offset 0x38
        // within it (file offset 0x438), and the 16-byte volume label
        // (s_volume_name) at offset 0x78 (file offset 0x478).
        let bytes = tokio::fs::read(&iso).await.unwrap();
        assert!(bytes.len() > 0x488, "image too small to hold a superblock");
        assert_eq!(
            &bytes[0x438..0x43a],
            &[0x53, 0xef],
            "missing ext4 superblock magic"
        );
        // The volume label must be CIDATA so cloud-init's NoCloud datasource
        // picks it up. Trim the NUL padding from the 16-byte field.
        let label_bytes = &bytes[0x478..0x478 + 16];
        let label = std::str::from_utf8(label_bytes)
            .unwrap()
            .trim_end_matches('\0');
        assert_eq!(label, "CIDATA");

        tokio::fs::remove_dir_all(&dir).await.ok();
    }

    #[tokio::test]
    async fn build_cidata_iso_skips_when_nothing_to_emit() {
        if ext4_tools_or_skip("build_cidata_iso_skips_when_nothing_to_emit") {
            return;
        }
        // No env, no mounts: build_cidata_iso still produces an ISO (callers
        // decide whether to invoke it). What matters is that the function
        // doesn't crash on an empty input.
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "ring-cidata-empty-{}-{}",
            std::process::id(),
            nanos
        ));
        tokio::fs::create_dir_all(&dir).await.unwrap();

        let dep = empty_deployment("ch-cidata-empty");
        let iso = build_cidata_iso("ch-cidata-empty", &dep, &[], None, &dir, CidataFormat::Ext4)
            .await
            .expect("empty cidata should still build");
        assert!(iso.exists());

        tokio::fs::remove_dir_all(&dir).await.ok();
    }

    #[tokio::test]
    async fn the_default_cidata_is_a_private_vfat_image_cloud_init_can_read() {
        let dir = std::env::temp_dir().join(format!("ring-cidata-vfat-{}", uuid::Uuid::new_v4()));
        tokio::fs::create_dir_all(&dir).await.unwrap();
        let mut dep = empty_deployment("ch-cidata-vfat");
        dep.environment
            .insert("GREETING".to_string(), EnvValue::Plain("hello".to_string()));

        let iso = build_cidata_iso(
            "ch-cidata-vfat",
            &dep,
            &[],
            None,
            &dir,
            CidataFormat::default(),
        )
        .await
        .expect("the vfat cidata builds without any host tool");

        let mode = std::fs::metadata(&iso).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600, "the seed holds the environment in clear");

        // Read it back as a FAT filesystem: label and both files.
        {
            use std::io::Read;
            let disk = std::fs::File::open(&iso).unwrap();
            let fs = fatfs::FileSystem::new(disk, fatfs::FsOptions::new()).unwrap();
            assert_eq!(fs.volume_label().trim_end(), "CIDATA");
            let root = fs.root_dir();
            let mut user_data = String::new();
            root.open_file("user-data")
                .unwrap()
                .read_to_string(&mut user_data)
                .unwrap();
            assert!(user_data.starts_with("#cloud-config"), "{user_data}");
            let mut meta_data = String::new();
            root.open_file("meta-data")
                .unwrap()
                .read_to_string(&mut meta_data)
                .unwrap();
            assert!(
                meta_data.contains("\"instance-id\":\"ch-cidata-vfat\""),
                "{meta_data}"
            );
        }

        // cloud-init finds its seed with blkid: TYPE=vfat and LABEL=CIDATA.
        if let Ok(out) = std::process::Command::new("blkid")
            .args(["-p", "-o", "export"])
            .arg(&iso)
            .output()
            && out.status.success()
        {
            let probe = String::from_utf8_lossy(&out.stdout);
            assert!(probe.contains("TYPE=vfat"), "{probe}");
            assert!(probe.contains("LABEL=CIDATA"), "{probe}");
        }

        tokio::fs::remove_dir_all(&dir).await.ok();
    }

    #[test]
    fn the_cidata_format_reads_from_config() {
        #[derive(serde::Deserialize)]
        struct Section {
            cidata_format: CidataFormat,
        }
        let parse = |v: &str| {
            toml::from_str::<Section>(&format!("cidata_format = \"{v}\"")).map(|s| s.cidata_format)
        };
        assert_eq!(parse("vfat").unwrap(), CidataFormat::Vfat);
        assert_eq!(parse("ext4").unwrap(), CidataFormat::Ext4);
        assert!(parse("iso9660").is_err());
        assert_eq!(CidataFormat::default(), CidataFormat::Vfat);
    }

    fn access() -> CloudInitConfig {
        CloudInitConfig {
            hostname: Some("db-1".to_string()),
            ssh_authorized_keys: vec![
                "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIAsDohm682D6XIE6s8v9PslUB0zZRZ0hkPAf9DKgm+Nd admin@laptop".to_string(),
            ],
            users: vec![crate::models::deployments::CloudInitUser {
                name: "deploy".to_string(),
                ssh_authorized_keys: vec!["ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIAsDohm682D6XIE6s8v9PslUB0zZRZ0hkPAf9DKgm+Nd ci".to_string()],
                sudo: true,
            }],
            user_data: None,
        }
    }

    #[test]
    fn access_settings_extend_rings_cloud_config_as_valid_yaml() {
        let mut doc = render_user_data(&[("A".to_string(), "1".to_string())], &[], &[], None);
        doc.push_str(&render_access(&access()));

        let yaml: serde_norway::Value = serde_norway::from_str(&doc).expect("valid YAML");
        assert_eq!(yaml["hostname"], "db-1");
        // Marked, so the next boot can take the key back.
        assert_eq!(
            yaml["ssh_authorized_keys"][0],
            "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIAsDohm682D6XIE6s8v9PslUB0zZRZ0hkPAf9DKgm+Nd admin@laptop ring-managed-key"
        );
        // The image's own user is kept next to the new one.
        assert_eq!(yaml["users"][0], "default");
        assert_eq!(yaml["users"][1]["name"], "deploy");
        assert_eq!(yaml["users"][1]["sudo"], "ALL=(ALL) NOPASSWD:ALL");
        assert_eq!(yaml["users"][1]["lock_passwd"], true);
        assert_eq!(
            yaml["users"][1]["ssh_authorized_keys"][0],
            "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIAsDohm682D6XIE6s8v9PslUB0zZRZ0hkPAf9DKgm+Nd ci ring-managed-key"
        );
        // Ring's own keys are still there.
        assert!(yaml["write_files"].is_sequence());
        assert!(yaml["runcmd"].is_sequence());
    }

    #[test]
    fn a_value_cannot_break_out_of_its_field() {
        let hostile = CloudInitConfig {
            hostname: Some("x\nruncmd: [reboot]".to_string()),
            ..Default::default()
        };
        let doc = format!("#cloud-config\n{}", render_access(&hostile));
        let yaml: serde_norway::Value = serde_norway::from_str(&doc).expect("valid YAML");
        assert_eq!(yaml["hostname"], "x\nruncmd: [reboot]");
        assert!(yaml.get("runcmd").is_none(), "{doc}");
    }

    #[test]
    fn user_data_is_a_second_mime_part_merged_without_overriding_ring() {
        use base64::Engine as _;
        let own = "#cloud-config\npackages: [htop]\nwrite_files: [{path: /etc/caf\u{e9}, content: \u{e9}t\u{e9}}]\n";
        let doc = render_multipart("#cloud-config\nruncmd: []\n", own);
        let boundary = doc
            .lines()
            .next()
            .and_then(|l| l.split("boundary=\"").nth(1))
            .and_then(|b| b.strip_suffix('"'))
            .expect("a boundary");
        let parts: Vec<&str> = doc.split(&format!("--{boundary}")).collect();
        // Preamble, two parts, then the closing `--`.
        assert_eq!(parts.len(), 4, "{doc}");
        assert!(parts[3].starts_with("--"), "{doc}");
        let decode = |part: &str| {
            let (headers, body) = part.split_once("\n\n").expect("headers then body");
            assert!(
                headers.contains("Content-Transfer-Encoding: base64"),
                "{headers}"
            );
            let bytes = base64::engine::general_purpose::STANDARD
                .decode(body.trim())
                .unwrap();
            (headers.to_string(), String::from_utf8(bytes).unwrap())
        };
        let (ring_headers, ring_body) = decode(parts[1]);
        assert!(!ring_headers.contains("Merge-Type"));
        assert_eq!(ring_body, "#cloud-config\nruncmd: []\n");
        // The deployment's part keeps its accents, and says how to merge.
        let (own_headers, own_body) = decode(parts[2]);
        assert!(own_headers.contains(&format!("Merge-Type: {USER_DATA_MERGE}")));
        assert_eq!(own_body, own);
    }

    #[test]
    fn meta_data_is_json_and_carries_the_hostname_when_set() {
        let parse = |md: String| serde_json::from_str::<serde_json::Value>(&md).unwrap();
        let md = parse(render_meta_data("ch-1", Some("db-1")));
        assert_eq!(md["instance-id"], "ch-1");
        assert_eq!(md["local-hostname"], "db-1");
        assert_eq!(
            parse(render_meta_data("ch-1", None))["local-hostname"],
            "ch-1"
        );
        // A hostname YAML would read as a boolean or a number stays a string.
        for host in ["yes", "123", "2024-01-01"] {
            let md = render_meta_data("ch-1", Some(host));
            let yaml: serde_norway::Value = serde_norway::from_str(&md).unwrap();
            assert_eq!(
                yaml["local-hostname"],
                serde_norway::Value::String(host.to_string()),
                "{md}"
            );
        }
    }

    #[test]
    fn cloud_init_settings_alone_need_a_seed() {
        let mut dep = empty_deployment("keys-only");
        assert!(!seed_needed(&dep, false, false));
        dep.config = Some(crate::models::deployments::DeploymentConfig {
            cloud_init: Some(access()),
            ..serde_json::from_str("{}").unwrap()
        });
        assert!(seed_needed(&dep, false, false));
    }

    #[tokio::test]
    async fn the_seed_carries_keys_hostname_and_user_data() {
        use std::io::Read;
        let dir = std::env::temp_dir().join(format!("ring-cidata-keys-{}", uuid::Uuid::new_v4()));
        tokio::fs::create_dir_all(&dir).await.unwrap();
        let mut dep = empty_deployment("ch-keys");
        dep.config = Some(crate::models::deployments::DeploymentConfig {
            cloud_init: Some(CloudInitConfig {
                user_data: Some("#cloud-config\npackages: [htop]\n".to_string()),
                ..access()
            }),
            ..serde_json::from_str("{}").unwrap()
        });

        let iso = build_cidata_iso("ch-keys", &dep, &[], None, &dir, CidataFormat::Vfat)
            .await
            .unwrap();
        let fs =
            fatfs::FileSystem::new(std::fs::File::open(&iso).unwrap(), fatfs::FsOptions::new())
                .unwrap();
        let read = |name: &str| {
            let mut out = String::new();
            fs.root_dir()
                .open_file(name)
                .unwrap()
                .read_to_string(&mut out)
                .unwrap();
            out
        };
        let user_data = read("user-data");
        assert!(
            user_data.starts_with("Content-Type: multipart/mixed"),
            "{user_data}"
        );
        assert!(user_data.contains("Merge-Type"), "{user_data}");
        assert!(read("meta-data").contains("\"local-hostname\":\"db-1\""));

        drop(fs);
        tokio::fs::remove_dir_all(&dir).await.ok();
    }

    #[test]
    fn every_seed_revokes_what_the_previous_instance_was_given_once_per_instance() {
        // Even without any cloud_init: removing it must revoke everything.
        let doc = render_user_data(&[], &[], &[], None);
        let yaml: serde_norway::Value = serde_norway::from_str(&doc).unwrap();
        let entry: Vec<&str> = yaml["bootcmd"][0]
            .as_sequence()
            .expect("an argv")
            .iter()
            .map(|arg| arg.as_str().unwrap())
            .collect();
        // Once per instance: a reboot from inside the guest keeps the keys
        // and files cloud-init set up once for this instance.
        assert_eq!(
            entry[..5],
            ["cloud-init-per", "instance", "ring-reset", "sh", "-c"]
        );
        let reset = entry[5];
        assert!(reset.contains(MANAGED_KEY_MARKER), "{reset}");
        assert!(reset.contains("/home/*/.ssh/authorized_keys"), "{reset}");
        assert!(
            reset.contains("/etc/sudoers.d/90-cloud-init-users"),
            "{reset}"
        );
        assert!(
            reset.contains("/etc/systemd/system/service.d/ring-env.conf"),
            "the drop-in earlier versions gave every service: {reset}"
        );
        assert!(
            reset.contains("/etc/systemd/system/*.service.d/ring-env.conf"),
            "{reset}"
        );
    }

    #[test]
    fn only_the_listed_services_get_the_environment() {
        let units = vec!["app.service".to_string(), "worker@1.service".to_string()];
        let dropins = |units: &[String]| -> Vec<String> {
            let doc = render_user_data(&[("K".to_string(), "v".to_string())], units, &[], None);
            let yaml: serde_norway::Value = serde_norway::from_str(&doc).unwrap();
            yaml["write_files"]
                .as_sequence()
                .unwrap()
                .iter()
                .map(|f| f["path"].as_str().unwrap().to_string())
                .filter(|path| path.starts_with("/etc/systemd/"))
                .collect()
        };
        assert_eq!(
            dropins(&units),
            [
                "/etc/systemd/system/app.service.d/ring-env.conf",
                "/etc/systemd/system/worker@1.service.d/ring-env.conf"
            ]
        );
        assert!(dropins(&[]).is_empty());
    }

    /// A scratch guest for the revocation and restart scripts: the units
    /// directory and the revoked list under it, and a `systemctl` that logs
    /// its arguments.
    struct FakeGuest(std::path::PathBuf);

    impl FakeGuest {
        fn new() -> Self {
            let dir = std::env::temp_dir().join(format!("ring-guest-{}", uuid::Uuid::new_v4()));
            std::fs::create_dir_all(dir.join("units")).unwrap();
            std::fs::create_dir_all(dir.join("bin")).unwrap();
            let systemctl = dir.join("bin/systemctl");
            crate::fixtures::write_executable(
                &systemctl,
                &format!(
                    "#!/bin/sh\necho \"$*\" >> {}\n",
                    dir.join("calls").display()
                ),
            );
            FakeGuest(dir)
        }

        /// Run `script` with the guest's paths in place of the real ones.
        fn run(&self, script: &str) -> Vec<String> {
            let script = script
                .replace(UNITS_DIR, &self.0.join("units").to_string_lossy())
                .replace(REVOKED_LIST, &self.0.join("run/revoked").to_string_lossy())
                .replace("/run/ring", &self.0.join("run").to_string_lossy());
            let path = format!(
                "{}:{}",
                self.0.join("bin").display(),
                std::env::var("PATH").unwrap_or_default()
            );
            let status = std::process::Command::new("sh")
                .arg("-c")
                .arg(&script)
                .env("PATH", path)
                .status()
                .unwrap();
            assert!(status.success(), "{script}");
            std::fs::read_to_string(self.0.join("calls"))
                .unwrap_or_default()
                .lines()
                .map(str::to_string)
                .collect()
        }

        fn dropin(&self, unit: &str) -> std::path::PathBuf {
            self.0.join("units").join(format!("{unit}.d/ring-env.conf"))
        }
    }

    impl Drop for FakeGuest {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    /// The services that had a drop-in lose it and are recorded for a
    /// restart, and systemd reloads at once: it read the drop-ins at boot.
    #[test]
    fn the_revocation_records_the_services_and_reloads_systemd() {
        let guest = FakeGuest::new();
        for unit in ["old.service", "app.service", "service"] {
            std::fs::create_dir_all(guest.dropin(unit).parent().unwrap()).unwrap();
            std::fs::write(guest.dropin(unit), "[Service]\n").unwrap();
        }

        let calls = guest.run(&revoke_dropins_command());

        for unit in ["old.service", "app.service", "service"] {
            assert!(!guest.dropin(unit).exists(), "{unit} kept its drop-in");
        }
        let mut revoked: Vec<String> = std::fs::read_to_string(guest.0.join("run/revoked"))
            .unwrap()
            .lines()
            .map(str::to_string)
            .collect();
        revoked.sort();
        assert_eq!(revoked, ["app.service", "old.service"]);
        assert_eq!(calls, ["daemon-reload"]);
    }

    /// At the end of the boot, systemd reads the new drop-ins, then every
    /// listed or revoked service that already runs is restarted once.
    #[test]
    fn the_listed_and_revoked_services_are_restarted_after_a_reload() {
        let guest = FakeGuest::new();
        std::fs::create_dir_all(guest.0.join("run")).unwrap();
        std::fs::write(guest.0.join("run/revoked"), "old.service\napp.service\n").unwrap();
        let units = vec!["app.service".to_string(), "worker@1.service".to_string()];

        let calls = guest.run(&restart_command(&units));

        assert_eq!(calls[0], "daemon-reload");
        let mut restarted = calls[1..].to_vec();
        restarted.sort();
        assert_eq!(
            restarted,
            [
                "--no-block try-restart -- app.service",
                "--no-block try-restart -- old.service",
                "--no-block try-restart -- worker@1.service",
            ]
        );
    }

    /// The rendered user-data runs the revocation in `bootcmd`, before
    /// cloud-init writes the drop-ins, and the restart first in `runcmd`.
    #[test]
    fn the_user_data_revokes_early_and_restarts_after_writing_the_dropins() {
        let units = vec!["app.service".to_string()];
        let doc = render_user_data(&[("K".to_string(), "v".to_string())], &units, &[], None);
        let yaml: serde_norway::Value = serde_norway::from_str(&doc).unwrap();
        let bootcmd = yaml["bootcmd"][0][5].as_str().unwrap();
        assert!(bootcmd.ends_with(&revoke_dropins_command()), "{bootcmd}");
        let runcmd = yaml["runcmd"][0].as_sequence().unwrap();
        assert_eq!(runcmd[0].as_str(), Some("sh"));
        assert_eq!(runcmd[2].as_str(), Some(restart_command(&units).as_str()));
    }

    #[test]
    fn an_empty_environment_still_writes_string_contents() {
        let doc = render_user_data(&[], &[], &[], None);
        let yaml: serde_norway::Value = serde_norway::from_str(&doc).unwrap();
        for file in yaml["write_files"].as_sequence().unwrap() {
            assert!(file["content"].is_string(), "{doc}");
        }
    }

    #[test]
    fn the_image_grows_with_its_content() {
        assert_eq!(cidata_image_bytes(100), 1024 * 1024);
        assert!(cidata_image_bytes(2 * 1024 * 1024) >= 4 * 1024 * 1024);
    }

    #[tokio::test]
    async fn a_built_seed_leaves_nothing_but_the_image() {
        let dir = std::env::temp_dir().join(format!("ring-cidata-left-{}", uuid::Uuid::new_v4()));
        tokio::fs::create_dir_all(&dir).await.unwrap();
        let dep = empty_deployment("ch-left");
        build_cidata_iso("ch-left", &dep, &[], None, &dir, CidataFormat::Vfat)
            .await
            .unwrap();
        let mut names: Vec<String> = std::fs::read_dir(&dir)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        names.sort();
        assert_eq!(names, ["ch-left.cidata.iso"]);
        tokio::fs::remove_dir_all(&dir).await.ok();
    }

    #[test]
    fn a_seed_build_cut_short_is_cleaned_up_with_its_instance() {
        let dir = std::env::temp_dir().join(format!("ring-cidata-cut-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(dir.join("ch-cut.cidata")).unwrap();
        std::fs::write(dir.join("ch-cut.cidata/user-data"), "SECRET=1").unwrap();
        std::fs::write(dir.join("ch-cut.cidata.iso.building"), "half").unwrap();
        std::fs::write(dir.join("ch-cut.mke2fs.conf"), "conf").unwrap();
        std::fs::write(dir.join("other.cidata.iso.building"), "someone else's").unwrap();

        remove_seed_leftovers(&dir, "ch-cut");

        let names: Vec<String> = std::fs::read_dir(&dir)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(names, ["other.cidata.iso.building"]);
        std::fs::remove_dir_all(&dir).ok();
    }
}
