//! The disk a VM boots on in place: its boot volume (`config.boot_volume`).
//!
//! A VM normally boots on a private copy of its image, kept in the socket
//! directory as `<instance>.<ext>` and removed with the instance. A boot
//! volume takes the place of that copy as a symbolic link to the volume: every
//! path that finds, names or cleans up an instance by that file keeps working,
//! and removing the instance removes the link, never the disk it points to.
//!
//! The links double as the record of which instance holds which disk: two VMs
//! writing one disk would corrupt it, so an instance only gets the disk when no
//! other link in the socket directory points at it. Disks are compared by what
//! they are (device and inode, or device number for a block device), not by
//! path, so a hard link or a second name for a device is still the same disk.
//!
//! A link names a path, and the VMM writes the file it opened: renamed, and
//! another file put at its old path, the disk would no longer be found through
//! the link. Each instance also records the identity of the disk it opened in
//! `<instance>.disk-id`, which is what holders are compared by.

use crate::hypervisor::error::RuntimeError;
use crate::hypervisor::image::VmImage;
use std::os::unix::fs::{FileTypeExt, MetadataExt};
use std::path::Path;
use std::sync::{Mutex, MutexGuard};

/// Serialize persistent attachments with host disk mutations.
pub(crate) fn lock() -> std::io::Result<MutexGuard<'static, ()>> {
    static MUTATIONS: Mutex<()> = Mutex::new(());
    MUTATIONS
        .lock()
        .map_err(|_| std::io::Error::other("persistent disk lock poisoned"))
}

pub(crate) fn in_use(dir: &Path, id: DiskId, extension: &str) -> Result<bool, RuntimeError> {
    Ok(holder(dir, id, extension, Path::new(""))?.is_some())
}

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

impl DiskId {
    fn record(&self) -> String {
        match self {
            DiskId::File { dev, ino } => format!("file {dev} {ino}"),
            DiskId::Block { rdev } => format!("block {rdev}"),
        }
    }

    fn parse(record: &str) -> Option<Self> {
        let mut words = record.split_whitespace();
        let id = match (words.next()?, words.next()?.parse().ok()?) {
            ("file", dev) => DiskId::File {
                dev,
                ino: words.next()?.parse().ok()?,
            },
            ("block", rdev) => DiskId::Block { rdev },
            _ => return None,
        };
        words.next().is_none().then_some(id)
    }
}

/// The suffix of the file recording which disk an instance opened.
const RECORD_SUFFIX: &str = ".disk-id";

/// `<instance>.disk-id`, for the instance whose disk is `instance_disk`.
pub(crate) fn record_path(instance_disk: &Path, extension: &str) -> std::path::PathBuf {
    let name = instance_disk
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    let instance = name.strip_suffix(extension).unwrap_or(&name);
    instance_disk.with_file_name(format!("{instance}{RECORD_SUFFIX}"))
}

/// Link `instance_disk` (the instance's disk path in the socket directory,
/// ending in `extension`, such as `.raw`) to `image`, the disk the VM boots on
/// in place, opened and checked (see [`VmImage`]). The link records which
/// instance holds the disk; the VMM itself boots on the open disk, not through
/// the link.
///
/// Fails with [`RuntimeError::DiskInUse`] while another instance's link points
/// at the same disk, and with [`RuntimeError::ImageNotFound`] when the disk
/// lies directly in the socket directory, where Ring keeps (and deletes) its
/// own per-instance files. Boot volumes live below it, in `volumes/`.
pub(crate) fn attach(
    image: &VmImage,
    instance_disk: &Path,
    extension: &str,
) -> Result<(), RuntimeError> {
    let dir = instance_disk.parent().unwrap_or(Path::new("."));
    let _guard = lock().map_err(RuntimeError::Io)?;
    let (target, id) = (image.real_path(), image.disk_id());
    if disk_id(target).map_err(RuntimeError::Io)? != id {
        return Err(RuntimeError::VmStartFailed(format!(
            "persistent disk '{}' changed before attachment",
            target.display()
        )));
    }
    // Another instance's private copy lives there and goes with it.
    if let Ok(socket_dir) = std::fs::canonicalize(dir)
        && target.parent() == Some(socket_dir.as_path())
    {
        return Err(RuntimeError::ImageNotFound(format!(
            "{}: a persistent disk cannot be in Ring's socket directory '{}'",
            target.display(),
            socket_dir.display()
        )));
    }

    // A link this instance already holds (a start retried after the link was
    // made) is reused as long as it still points at the same disk.
    let record = record_path(instance_disk, extension);
    if let Ok(meta) = std::fs::symlink_metadata(instance_disk) {
        if meta.file_type().is_symlink() && disk_id(instance_disk).ok() == Some(id) {
            return write_record(&record, id);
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

    // The record first: a link is never without the identity it stands for.
    write_record(&record, id)?;
    std::os::unix::fs::symlink(target, instance_disk).map_err(RuntimeError::Io)
}

/// Write `record` whole or not at all: a record cut short by a crash would
/// refuse every attachment in the directory (see [`holder`]).
fn write_record(record: &Path, id: DiskId) -> Result<(), RuntimeError> {
    let mut temporary = record.as_os_str().to_os_string();
    temporary.push(".tmp");
    std::fs::write(&temporary, id.record())
        .and_then(|()| std::fs::rename(&temporary, record))
        .map_err(|e| {
            let _ = std::fs::remove_file(&temporary);
            RuntimeError::Io(e)
        })
}

/// The instance in `dir` holding the disk `id`, other than `own`: one whose
/// record names `id` while its link is there, or, without a record (an
/// instance attached by an earlier Ring), one whose link reaches `id`.
///
/// Whatever cannot be inspected (an entry, a record that cannot be read or
/// parsed) may be a holder of this disk, so it refuses the attachment, naming
/// what is in the way.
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
    let unknown = |what: &Path, why: &dyn std::fmt::Display| {
        RuntimeError::VmStartFailed(format!(
            "cannot tell whether '{}' holds the disk, so it is not attached: {why}",
            what.display()
        ))
    };
    for entry in entries {
        let entry = entry.map_err(|e| unknown(dir, &e))?;
        let path = entry.path();
        if path == own {
            continue;
        }
        let name = entry.file_name();
        let Some(instance) = name.to_str().and_then(|n| n.strip_suffix(extension)) else {
            continue;
        };
        let file_type = entry.file_type().map_err(|e| unknown(&path, &e))?;
        if !file_type.is_symlink() {
            continue;
        }
        let record = record_path(&path, extension);
        let held = match std::fs::read_to_string(&record) {
            Ok(content) => Some(
                DiskId::parse(&content)
                    .ok_or_else(|| unknown(&record, &"the record is malformed"))?,
            ),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => disk_id(&path).ok(),
            Err(e) => return Err(unknown(&record, &e)),
        };
        if held == Some(id) {
            return Ok(Some(instance.to_string()));
        }
    }
    Ok(None)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::models::security_level::AdmittedImage;
    use std::path::PathBuf;

    fn attach_path(disk: &Path, link: &Path, extension: &str) -> Result<(), RuntimeError> {
        let image = VmImage::open(&disk.to_string_lossy(), &AdmittedImage::Any)?;
        attach(&image, link, extension)
    }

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
        attach_path(&disk, &s.link("a"), ".raw").unwrap();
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
        attach_path(&disk, &s.link("a"), ".raw").unwrap();
        std::fs::remove_file(s.link("a")).unwrap();
        assert_eq!(std::fs::read(&disk).unwrap(), b"guest data");
    }

    #[test]
    fn a_disk_held_by_another_instance_is_refused_until_it_is_released() {
        let s = Scratch::new();
        let disk = s.disk("vm.raw");
        attach_path(&disk, &s.link("old"), ".raw").unwrap();

        match attach_path(&disk, &s.link("new"), ".raw") {
            Err(RuntimeError::DiskInUse(_, holder)) => assert_eq!(holder, "old"),
            other => panic!("expected DiskInUse, got {other:?}"),
        }
        assert!(std::fs::symlink_metadata(s.link("new")).is_err());

        std::fs::remove_file(s.link("old")).unwrap();
        attach_path(&disk, &s.link("new"), ".raw").unwrap();
    }

    /// The disk a VMM opened was renamed, and another file put at its old
    /// path: the holder's link now leads to that file, but the disk it holds
    /// is still the renamed one.
    #[test]
    fn a_held_disk_renamed_away_is_still_in_use() {
        let s = Scratch::new();
        let disk = s.disk("vm.raw");
        attach_path(&disk, &s.link("old"), ".raw").unwrap();
        let renamed = s.0.join("renamed.raw");
        std::fs::rename(&disk, &renamed).unwrap();
        s.disk("vm.raw");

        assert!(matches!(
            attach_path(&renamed, &s.link("new"), ".raw"),
            Err(RuntimeError::DiskInUse(..))
        ));
        // The file now at the old path is no one's.
        attach_path(&disk, &s.link("other"), ".raw").unwrap();
    }

    #[test]
    fn the_same_disk_reached_through_another_path_is_still_in_use() {
        let s = Scratch::new();
        let disk = s.disk("vm.raw");
        let alias = s.0.join("alias.raw");
        std::os::unix::fs::symlink(&disk, &alias).unwrap();
        attach_path(&disk, &s.link("old"), ".raw").unwrap();
        assert!(matches!(
            attach_path(&alias, &s.link("new"), ".raw"),
            Err(RuntimeError::DiskInUse(..))
        ));
    }

    #[test]
    fn a_hard_link_to_a_held_disk_is_still_in_use() {
        let s = Scratch::new();
        let disk = s.disk("vm.raw");
        let hard = s.0.join("hard.raw");
        std::fs::hard_link(&disk, &hard).unwrap();
        attach_path(&disk, &s.link("old"), ".raw").unwrap();
        assert!(matches!(
            attach_path(&hard, &s.link("new"), ".raw"),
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
            attach_path(&copy, &s.link("a"), ".raw"),
            Err(RuntimeError::ImageNotFound(_))
        ));
    }

    #[test]
    fn other_disks_and_files_do_not_count_as_holders() {
        let s = Scratch::new();
        let disk = s.disk("vm.raw");
        let other = s.disk("other.raw");
        attach_path(&other, &s.link("b"), ".raw").unwrap();
        // A private copy (a plain file) of the same bytes is not a holder.
        std::fs::write(s.link("copy"), b"guest data").unwrap();
        attach_path(&disk, &s.link("a"), ".raw").unwrap();
    }

    /// A holder whose record is empty, truncated or unreadable may hold any
    /// disk: nothing is attached until the record is fixed, and the error
    /// names it.
    #[test]
    fn a_holder_with_a_bad_record_refuses_the_attachment() {
        let s = Scratch::new();
        let disk = s.disk("vm.raw");
        attach_path(&disk, &s.link("old"), ".raw").unwrap();
        let record = record_path(&s.link("old"), ".raw");
        for bad in ["", "file 12", "file x y", "file 1 2 3", "tape 4"] {
            std::fs::write(&record, bad).unwrap();
            match attach_path(&disk, &s.link("new"), ".raw") {
                Err(RuntimeError::VmStartFailed(why)) => {
                    assert!(why.contains(&*record.to_string_lossy()), "{why}")
                }
                other => panic!("expected a refusal for {bad:?}, got {other:?}"),
            }
            assert!(std::fs::symlink_metadata(s.link("new")).is_err());
        }
        std::fs::remove_file(&record).unwrap();
        std::fs::create_dir(&record).unwrap();
        assert!(matches!(
            attach_path(&disk, &s.link("new"), ".raw"),
            Err(RuntimeError::VmStartFailed(why)) if why.contains(&*record.to_string_lossy())
        ));
    }

    #[test]
    fn a_retried_start_reuses_its_own_link() {
        let s = Scratch::new();
        let disk = s.disk("vm.raw");
        attach_path(&disk, &s.link("a"), ".raw").unwrap();
        attach_path(&disk, &s.link("a"), ".raw").unwrap();
    }

    #[test]
    fn a_missing_disk_or_a_directory_is_not_found() {
        let s = Scratch::new();
        assert!(matches!(
            attach_path(&s.0.join("nope.raw"), &s.link("a"), ".raw"),
            Err(RuntimeError::ImageNotFound(_))
        ));
        assert!(matches!(
            attach_path(&s.0, &s.link("a"), ".raw"),
            Err(RuntimeError::ImageNotFound(_))
        ));
    }
}
