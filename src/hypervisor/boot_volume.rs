//! Boot volumes for the VM runtimes (`config.boot_volume`).
//!
//! A VM normally boots on a private copy of its image, removed with the
//! instance. A VM with a boot volume boots on a `block` volume of its namespace
//! instead: a disk file Ring keeps at
//! `<socket_dir>/block-volumes/<namespace>/<name><extension>`. The first boot
//! fills it with a copy of the deployment's image, grown to the volume's size;
//! later boots find it as the guest left it, and never read the image again.
//!
//! The instance holds the volume through the link [`persistent_disk::attach`]
//! makes, which also keeps a second VM off it, and keeps [`remove`] from
//! deleting the volume under it.

use crate::hypervisor::error::RuntimeError;
use crate::hypervisor::image::VmImage;
use crate::hypervisor::lifecycle_trait::VolumeRemoval;
use crate::hypervisor::persistent_disk;
use crate::models::deployments::Deployment;
use crate::models::security_level::AdmittedImage;
use std::path::{Path, PathBuf};

/// The longest name of a `block` volume. Its disk file adds an extension and
/// the suffixes of a copy in progress, and must stay within the 255 bytes a
/// file name can have.
pub(crate) const NAME_MAX: usize = 200;

/// Whether `name` can name a `block` volume: a volume name short enough for
/// its disk file.
pub(crate) fn is_name(name: &str) -> bool {
    name.len() <= NAME_MAX && crate::models::volume::is_volume_name(name)
}

/// Where the boot volume `name` of `namespace` lives, under a runtime's
/// `socket_dir`. Apart from the named volumes the runtime mounts (in
/// `volumes/`), so a volume a VM boots on is never a file another VM mounts,
/// and no other volume's name reaches its path.
pub(crate) fn path(socket_dir: &Path, namespace: &str, name: &str, extension: &str) -> PathBuf {
    socket_dir
        .join("block-volumes")
        .join(namespace)
        .join(format!("{name}{extension}"))
}

/// Open the boot volume of `deployment`, filling it from the deployment's
/// image first when it does not exist yet.
///
/// The image is opened as admission allowed it, and only to fill a new volume:
/// a volume that exists boots whatever became of the image since.
pub(crate) async fn open(
    deployment: &Deployment,
    socket_dir: &Path,
    extension: &str,
) -> Result<VmImage, RuntimeError> {
    let name = deployment.boot_volume().ok_or_else(|| {
        RuntimeError::Other(format!("deployment {} has no boot volume", deployment.id))
    })?;
    // Both name a directory or a file under the socket directory: one that
    // could climb out of it is never used, whatever the API let through.
    for part in [deployment.namespace.as_str(), name] {
        if !crate::models::volume::is_path_component(part) || part.len() > NAME_MAX {
            return Err(RuntimeError::VmStartFailed(format!(
                "boot volume '{name}' of namespace '{}' does not name a path component",
                deployment.namespace
            )));
        }
    }
    let volume = path(socket_dir, &deployment.namespace, name, extension);
    if std::fs::symlink_metadata(&volume).is_err() {
        fill(deployment, &volume).await?;
    }
    VmImage::open(&volume.to_string_lossy(), &AdmittedImage::Any)
}

/// Delete the disk of the volume `name` of `namespace` under a runtime's
/// `socket_dir`, unless an instance still boots on it.
pub(crate) fn remove(
    socket_dir: &Path,
    namespace: &str,
    name: &str,
    extension: &str,
) -> Result<VolumeRemoval, String> {
    // Neither could name a disk of this directory.
    if !crate::models::volume::is_path_component(namespace)
        || !crate::models::volume::is_path_component(name)
    {
        return Ok(VolumeRemoval::Absent);
    }
    let volume = path(socket_dir, namespace, name, extension);
    let staging = staging_path(&volume);
    let _ = std::fs::remove_file(&staging);
    let _ = std::fs::remove_file(crate::hypervisor::image::partial_path(&staging));
    let id = match persistent_disk::disk_id(&volume) {
        Ok(id) => id,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(VolumeRemoval::Absent),
        Err(e) => return Err(format!("cannot read {}: {e}", volume.display())),
    };
    // Held while checking and removing, so no instance attaches in between.
    let _guard = persistent_disk::lock().map_err(|e| e.to_string())?;
    if persistent_disk::in_use(socket_dir, id, extension).map_err(|e| e.to_string())? {
        return Ok(VolumeRemoval::InUse);
    }
    std::fs::remove_file(&volume)
        .map_err(|e| format!("cannot remove {}: {e}", volume.display()))?;
    Ok(VolumeRemoval::Removed)
}

/// Where a volume is copied and grown before it gets its name.
fn staging_path(volume: &Path) -> PathBuf {
    let mut path = volume.as_os_str().to_os_string();
    path.push(".filling");
    PathBuf::from(path)
}

/// Create `volume` as a copy of the deployment's image, grown to the size the
/// volume declares.
///
/// The copy is made and grown under another name, synced, and only then
/// linked to the volume's name: a fill that fails or is cut short never
/// leaves a volume that later boots would take as filled.
async fn fill(deployment: &Deployment, volume: &Path) -> Result<(), RuntimeError> {
    let image = VmImage::open(&deployment.image, &deployment.admitted_image)?;
    if let Some(dir) = volume.parent() {
        crate::runtime::config_files::create_private_dir(dir).map_err(RuntimeError::Io)?;
    }
    // What a fill a crash cut short left would refuse every later one. Only
    // one VM uses a volume, so no other fill owns it.
    let staging = staging_path(volume);
    let _ = std::fs::remove_file(&staging);
    let _ = std::fs::remove_file(crate::hypervisor::image::partial_path(&staging));

    image.copy_to(&staging).await?;
    let grown = (|| {
        let file = std::fs::OpenOptions::new().write(true).open(&staging)?;
        if let Some(size) = deployment.boot_volume_size
            && size > file.metadata()?.len()
        {
            file.set_len(size)?;
        }
        file.sync_all()
    })();
    // Never replaces a file: a volume another start filled meanwhile is kept,
    // and booted on.
    let published = grown.and_then(|()| match std::fs::hard_link(&staging, volume) {
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => Ok(()),
        linked => linked,
    });
    let _ = std::fs::remove_file(&staging);
    published.map_err(|e| {
        RuntimeError::VmStartFailed(format!(
            "could not fill boot volume {}: {e}",
            volume.display()
        ))
    })?;
    if let Some(dir) = volume.parent() {
        std::fs::File::open(dir)
            .and_then(|dir| dir.sync_all())
            .map_err(RuntimeError::Io)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Scratch(PathBuf);

    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn deployment(image: &Path, size: Option<u64>) -> Deployment {
        let mut deployment = crate::models::deployments::tests::worker("vm", 0);
        deployment.runtime = "cloud-hypervisor".into();
        deployment.namespace = "kaptain".into();
        deployment.image = image.to_string_lossy().into_owned();
        deployment.admitted_image = AdmittedImage::Any;
        deployment.config =
            Some(serde_json::from_value(serde_json::json!({ "boot_volume": "guest" })).unwrap());
        deployment.boot_volume_size = size;
        deployment
    }

    fn scratch() -> Scratch {
        let dir = std::env::temp_dir().join(format!("ring-boot-volume-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(dir.join("sockets")).unwrap();
        std::fs::write(dir.join("base.raw"), b"guest data").unwrap();
        Scratch(dir)
    }

    #[tokio::test]
    async fn the_first_boot_fills_the_volume_from_the_image_grown_to_its_size() {
        let s = scratch();
        let sockets = s.0.join("sockets");
        let vm = deployment(&s.0.join("base.raw"), Some(4096));
        let opened = open(&vm, &sockets, ".raw").await.unwrap();

        let volume = path(&sockets, "kaptain", "guest", ".raw");
        assert_eq!(opened.real_path(), volume);
        let bytes = std::fs::read(&volume).unwrap();
        assert_eq!(bytes.len(), 4096);
        assert_eq!(&bytes[..10], b"guest data");
    }

    #[tokio::test]
    async fn a_fill_cut_short_is_neither_booted_on_nor_in_the_way() {
        let s = scratch();
        let sockets = s.0.join("sockets");
        let volume = path(&sockets, "kaptain", "guest", ".raw");
        std::fs::create_dir_all(volume.parent().unwrap()).unwrap();
        // What a crash during a fill left: a copy not grown, under another name.
        std::fs::write(staging_path(&volume), b"half").unwrap();
        std::fs::write(
            crate::hypervisor::image::partial_path(&staging_path(&volume)),
            b"ha",
        )
        .unwrap();

        let vm = deployment(&s.0.join("base.raw"), Some(4096));
        open(&vm, &sockets, ".raw").await.unwrap();
        assert_eq!(std::fs::metadata(&volume).unwrap().len(), 4096);
        assert!(!staging_path(&volume).exists());
    }

    #[test]
    fn a_boot_volume_lives_apart_from_the_named_volumes_a_vm_mounts() {
        let sockets = Path::new("/run/ring");
        assert_eq!(
            path(sockets, "kaptain", "data", ".raw"),
            Path::new("/run/ring/block-volumes/kaptain/data.raw")
        );
        assert!(is_name(&"a".repeat(NAME_MAX)));
        assert!(!is_name(&"a".repeat(NAME_MAX + 1)));
    }

    #[tokio::test]
    async fn a_volume_that_exists_is_booted_as_it_is_without_the_image() {
        let s = scratch();
        let sockets = s.0.join("sockets");
        let vm = deployment(&s.0.join("base.raw"), None);
        open(&vm, &sockets, ".raw").await.unwrap();
        let volume = path(&sockets, "kaptain", "guest", ".raw");
        std::fs::write(&volume, b"written by the guest").unwrap();
        std::fs::remove_file(s.0.join("base.raw")).unwrap();

        open(&vm, &sockets, ".raw").await.unwrap();
        assert_eq!(std::fs::read(&volume).unwrap(), b"written by the guest");
    }

    #[tokio::test]
    async fn a_new_volume_without_its_image_is_not_created() {
        let s = scratch();
        let sockets = s.0.join("sockets");
        let vm = deployment(&s.0.join("missing.raw"), None);
        assert!(matches!(
            open(&vm, &sockets, ".raw").await,
            Err(RuntimeError::ImageNotFound(_))
        ));
        assert!(!path(&sockets, "kaptain", "guest", ".raw").exists());
    }

    #[tokio::test]
    async fn a_volume_is_removed_only_once_no_instance_boots_on_it() {
        let s = scratch();
        let sockets = s.0.join("sockets");
        let vm = deployment(&s.0.join("base.raw"), None);
        let opened = open(&vm, &sockets, ".raw").await.unwrap();
        let link = sockets.join("instance.raw");
        persistent_disk::attach(&opened, &link, ".raw").unwrap();

        assert_eq!(
            remove(&sockets, "kaptain", "guest", ".raw"),
            Ok(VolumeRemoval::InUse)
        );
        std::fs::remove_file(&link).unwrap();
        assert_eq!(
            remove(&sockets, "kaptain", "guest", ".raw"),
            Ok(VolumeRemoval::Removed)
        );
        assert!(!path(&sockets, "kaptain", "guest", ".raw").exists());
        assert_eq!(
            remove(&sockets, "kaptain", "guest", ".raw"),
            Ok(VolumeRemoval::Absent)
        );
        // The image it was filled from is left alone.
        assert!(s.0.join("base.raw").exists());
    }

    #[tokio::test]
    async fn a_name_that_climbs_out_of_the_volume_directory_is_refused() {
        let s = scratch();
        let mut vm = deployment(&s.0.join("base.raw"), None);
        vm.config.as_mut().unwrap().boot_volume = Some("..".into());
        assert!(matches!(
            open(&vm, &s.0.join("sockets"), ".raw").await,
            Err(RuntimeError::VmStartFailed(_))
        ));
    }
}
