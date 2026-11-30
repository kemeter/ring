//! Persistent disks for the VM runtimes (`config.persistent_disk`).
//!
//! A VM normally boots on a private copy of its image, kept in the socket
//! directory as `<instance>.<ext>` and removed with the instance. A persistent
//! disk takes the place of that copy as a symbolic link to the image: every
//! path that finds, names or cleans up an instance by that file keeps working,
//! and removing the instance removes the link, never the disk it points to.
//!
//! The links double as the record of which instance holds which disk: two VMs
//! writing one disk would corrupt it, so an instance only gets the disk when no
//! other link in the socket directory points at it. Disks are compared by what
//! they are (device and inode, or device number for a block device), not by
//! path, so a hard link or a second name for a device is still the same disk.

use crate::hypervisor::error::RuntimeError;
use std::os::unix::fs::{FileTypeExt, MetadataExt};
use std::path::{Path, PathBuf};

/// What a disk is, whatever path reaches it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum DiskId {
    /// A regular file: its filesystem device and inode.
    File { dev: u64, ino: u64 },
    /// A block device: its device number.
    Block { rdev: u64 },
}

/// The identity of the disk at `path`, following links.
pub(crate) fn disk_id(path: &Path) -> std::io::Result<DiskId> {
    let meta = std::fs::metadata(path)?;
    Ok(if meta.file_type().is_block_device() {
        DiskId::Block { rdev: meta.rdev() }
    } else {
        DiskId::File {
            dev: meta.dev(),
            ino: meta.ino(),
        }
    })
}

/// Refuse an image a VM cannot boot on before anything reads it: only a
/// regular file or a block device. A FIFO, a socket or a character device
/// would block the copy (and the scheduler pass with it) or feed it endless
/// data.
pub(crate) fn check_bootable(image: &Path) -> Result<(), RuntimeError> {
    let file_type = std::fs::metadata(image)
        .map_err(|e| RuntimeError::ImageNotFound(format!("{}: {e}", image.display())))?
        .file_type();
    if file_type.is_file() || file_type.is_block_device() {
        Ok(())
    } else {
        Err(RuntimeError::ImageNotFound(format!(
            "{}: a VM image must be a regular file or a block device",
            image.display()
        )))
    }
}

/// Link `instance_disk` (the instance's disk path in the socket directory,
/// ending in `extension`, such as `.raw`) to `disk`, the deployment's image.
///
/// Fails with [`RuntimeError::DiskInUse`] while another instance's link points
/// at the same disk, and with [`RuntimeError::ImageNotFound`] when the disk is
/// missing, is not a regular file or block device, or lies in the socket
/// directory, where Ring keeps (and deletes) its own per-instance files.
pub(crate) fn attach(
    disk: &Path,
    instance_disk: &Path,
    extension: &str,
) -> Result<(), RuntimeError> {
    let dir = instance_disk.parent().unwrap_or(Path::new("."));
    let (target, id) = resolve(disk, dir)?;

    // A link this instance already holds (a start retried after the link was
    // made) is reused as long as it still points at the same disk.
    if let Ok(meta) = std::fs::symlink_metadata(instance_disk) {
        if meta.file_type().is_symlink() && disk_id(instance_disk).ok() == Some(id) {
            return Ok(());
        }
        return Err(RuntimeError::VmStartFailed(format!(
            "'{}' already exists and is not a link to '{}'",
            instance_disk.display(),
            target.display()
        )));
    }

    if let Some(holder) = holder(dir, id, extension, instance_disk)? {
        return Err(RuntimeError::DiskInUse(
            target.display().to_string(),
            holder,
        ));
    }

    std::os::unix::fs::symlink(&target, instance_disk).map_err(RuntimeError::Io)
}

/// The disk's real path and identity, refusing what a VM cannot boot on and
/// what Ring manages itself.
fn resolve(disk: &Path, socket_dir: &Path) -> Result<(PathBuf, DiskId), RuntimeError> {
    let target = std::fs::canonicalize(disk)
        .map_err(|e| RuntimeError::ImageNotFound(format!("{}: {e}", disk.display())))?;
    let file_type = std::fs::metadata(&target)
        .map_err(RuntimeError::Io)?
        .file_type();
    if !(file_type.is_file() || file_type.is_block_device()) {
        return Err(RuntimeError::ImageNotFound(format!(
            "{}: a persistent disk must be a regular file or a block device",
            disk.display()
        )));
    }
    // Another instance's private copy lives there and goes with it.
    if let Ok(socket_dir) = std::fs::canonicalize(socket_dir)
        && target.starts_with(&socket_dir)
    {
        return Err(RuntimeError::ImageNotFound(format!(
            "{}: a persistent disk cannot be in Ring's socket directory '{}'",
            disk.display(),
            socket_dir.display()
        )));
    }
    let id = disk_id(&target).map_err(RuntimeError::Io)?;
    Ok((target, id))
}

/// The instance whose link in `dir` reaches the disk `id`, other than `own`.
fn holder(
    dir: &Path,
    id: DiskId,
    extension: &str,
    own: &Path,
) -> Result<Option<String>, RuntimeError> {
    let entries = match std::fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(RuntimeError::Io(e)),
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path == own {
            continue;
        }
        let name = entry.file_name();
        let Some(instance) = name.to_str().and_then(|n| n.strip_suffix(extension)) else {
            continue;
        };
        let is_link = entry.file_type().is_ok_and(|t| t.is_symlink());
        if is_link && disk_id(&path).ok() == Some(id) {
            return Ok(Some(instance.to_string()));
        }
    }
    Ok(None)
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Scratch(PathBuf);

    impl Scratch {
        fn new() -> Self {
            let dir = std::env::temp_dir().join(format!("ring-pdisk-{}", uuid::Uuid::new_v4()));
            std::fs::create_dir_all(dir.join("sockets")).unwrap();
            Scratch(dir)
        }
        fn disk(&self, name: &str) -> PathBuf {
            let path = self.0.join(name);
            std::fs::write(&path, b"guest data").unwrap();
            path
        }
        fn link(&self, instance: &str) -> PathBuf {
            self.0.join("sockets").join(format!("{instance}.raw"))
        }
    }

    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn links_the_instance_disk_to_the_image() {
        let s = Scratch::new();
        let disk = s.disk("vm.raw");
        attach(&disk, &s.link("a"), ".raw").unwrap();
        assert_eq!(std::fs::read(s.link("a")).unwrap(), b"guest data");
        assert!(
            std::fs::symlink_metadata(s.link("a"))
                .unwrap()
                .file_type()
                .is_symlink()
        );
    }

    #[test]
    fn removing_the_instance_disk_keeps_the_image() {
        let s = Scratch::new();
        let disk = s.disk("vm.raw");
        attach(&disk, &s.link("a"), ".raw").unwrap();
        std::fs::remove_file(s.link("a")).unwrap();
        assert_eq!(std::fs::read(&disk).unwrap(), b"guest data");
    }

    #[test]
    fn a_disk_held_by_another_instance_is_refused_until_it_is_released() {
        let s = Scratch::new();
        let disk = s.disk("vm.raw");
        attach(&disk, &s.link("old"), ".raw").unwrap();

        match attach(&disk, &s.link("new"), ".raw") {
            Err(RuntimeError::DiskInUse(_, holder)) => assert_eq!(holder, "old"),
            other => panic!("expected DiskInUse, got {other:?}"),
        }
        assert!(std::fs::symlink_metadata(s.link("new")).is_err());

        std::fs::remove_file(s.link("old")).unwrap();
        attach(&disk, &s.link("new"), ".raw").unwrap();
    }

    #[test]
    fn the_same_disk_reached_through_another_path_is_still_in_use() {
        let s = Scratch::new();
        let disk = s.disk("vm.raw");
        let alias = s.0.join("alias.raw");
        std::os::unix::fs::symlink(&disk, &alias).unwrap();
        attach(&disk, &s.link("old"), ".raw").unwrap();
        assert!(matches!(
            attach(&alias, &s.link("new"), ".raw"),
            Err(RuntimeError::DiskInUse(..))
        ));
    }

    #[test]
    fn a_hard_link_to_a_held_disk_is_still_in_use() {
        let s = Scratch::new();
        let disk = s.disk("vm.raw");
        let hard = s.0.join("hard.raw");
        std::fs::hard_link(&disk, &hard).unwrap();
        attach(&disk, &s.link("old"), ".raw").unwrap();
        assert!(matches!(
            attach(&hard, &s.link("new"), ".raw"),
            Err(RuntimeError::DiskInUse(..))
        ));
    }

    #[test]
    fn a_disk_in_the_socket_directory_is_refused() {
        let s = Scratch::new();
        // Another instance's private copy, which goes with that instance.
        let copy = s.0.join("sockets").join("other.raw");
        std::fs::write(&copy, b"someone else's disk").unwrap();
        assert!(matches!(
            attach(&copy, &s.link("a"), ".raw"),
            Err(RuntimeError::ImageNotFound(_))
        ));
    }

    #[test]
    fn other_disks_and_files_do_not_count_as_holders() {
        let s = Scratch::new();
        let disk = s.disk("vm.raw");
        let other = s.disk("other.raw");
        attach(&other, &s.link("b"), ".raw").unwrap();
        // A private copy (a plain file) of the same bytes is not a holder.
        std::fs::write(s.link("copy"), b"guest data").unwrap();
        attach(&disk, &s.link("a"), ".raw").unwrap();
    }

    #[test]
    fn a_retried_start_reuses_its_own_link() {
        let s = Scratch::new();
        let disk = s.disk("vm.raw");
        attach(&disk, &s.link("a"), ".raw").unwrap();
        attach(&disk, &s.link("a"), ".raw").unwrap();
    }

    #[test]
    fn a_missing_disk_or_a_directory_is_not_found() {
        let s = Scratch::new();
        assert!(matches!(
            attach(&s.0.join("nope.raw"), &s.link("a"), ".raw"),
            Err(RuntimeError::ImageNotFound(_))
        ));
        assert!(matches!(
            attach(&s.0, &s.link("a"), ".raw"),
            Err(RuntimeError::ImageNotFound(_))
        ));
    }

    #[test]
    fn a_fifo_is_not_a_bootable_image() {
        let s = Scratch::new();
        let fifo = s.0.join("image.fifo");
        let made = std::process::Command::new("mkfifo").arg(&fifo).status();
        if !made.is_ok_and(|st| st.success()) {
            eprintln!("skipping: mkfifo unavailable");
            return;
        }
        assert!(matches!(
            check_bootable(&fifo),
            Err(RuntimeError::ImageNotFound(_))
        ));
        assert!(matches!(
            check_bootable(&s.0),
            Err(RuntimeError::ImageNotFound(_))
        ));
        assert!(check_bootable(&s.disk("vm.raw")).is_ok());
    }
}
