//! The image a VM boots on, opened once.
//!
//! Admission checks the image's real path; the runtime then reads the image to
//! probe it, copies it, or hands it to the VMM. Each of those used to open it
//! again by path: a link swapped in between the check and an open made Ring
//! copy, or boot on, a file the check never saw. The image is now opened once,
//! the file opened is checked against what admission allowed, and everything
//! after goes through that open file: the probe and the copy read it, and a
//! VMM booting on the image itself (a persistent disk, a squashfs root) gets it
//! as an inherited descriptor, `/proc/self/fd/<n>`, which it keeps for as long
//! as it runs, guest reboots included.

use crate::hypervisor::error::RuntimeError;
use crate::hypervisor::persistent_disk::DiskId;
use crate::models::security_level::AdmittedImage;
use std::os::fd::AsRawFd as _;
use std::os::unix::fs::{FileExt as _, FileTypeExt as _, MetadataExt as _, OpenOptionsExt as _};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

pub(crate) struct VmImage {
    file: std::fs::File,
    real: PathBuf,
    id: DiskId,
}

impl VmImage {
    /// Open the image of a VM, as admission allowed it (`admitted`).
    ///
    /// Refused when the image is missing, is not a regular file or a block
    /// device (a FIFO would block the copy, a character device feed it
    /// endless data), or when the file opened is not the one admission
    /// allowed.
    pub(crate) fn open(image: &str, admitted: &AdmittedImage) -> Result<Self, RuntimeError> {
        let refused = |why: &str| RuntimeError::ImageNotAdmitted(format!("{image}: {why}"));
        match admitted {
            AdmittedImage::Undecided => return Err(refused("no admission decision")),
            AdmittedImage::Refused => {
                return Err(refused("not under the allowed image paths"));
            }
            AdmittedImage::Any | AdmittedImage::At(_) => {}
        }

        // Non-blocking, so opening a FIFO does not wait for a writer: it is
        // refused below, once open.
        let file = std::fs::OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NONBLOCK | libc::O_NOCTTY)
            .open(image)
            .map_err(|e| RuntimeError::ImageNotFound(format!("{image}: {e}")))?;
        let meta = file.metadata().map_err(RuntimeError::Io)?;
        let id = if meta.file_type().is_block_device() {
            DiskId::Block { rdev: meta.rdev() }
        } else if meta.is_file() {
            DiskId::File {
                dev: meta.dev(),
                ino: meta.ino(),
            }
        } else {
            return Err(RuntimeError::ImageNotFound(format!(
                "{image}: a VM image must be a regular file or a block device"
            )));
        };
        // Where the file opened really lies, links resolved at open time.
        let real = std::fs::read_link(format!("/proc/self/fd/{}", file.as_raw_fd()))
            .map_err(RuntimeError::Io)?;
        if let AdmittedImage::At(allowed) = admitted
            && &real != allowed
        {
            return Err(refused(&format!(
                "it now leads to {}, not to {} that admission allowed",
                real.display(),
                allowed.display()
            )));
        }
        Ok(Self { file, real, id })
    }

    /// The real path of the file opened.
    pub(crate) fn real_path(&self) -> &Path {
        &self.real
    }

    /// What the disk is, whatever path reaches it.
    pub(crate) fn disk_id(&self) -> DiskId {
        self.id
    }

    /// Whether the image is a squashfs, from its magic number. An image
    /// shorter than the magic number is not one. Fails when the magic
    /// number cannot be read: an I/O error, or a file cut short under the
    /// read, says nothing of what the image is.
    pub(crate) fn is_squashfs(&self) -> std::io::Result<bool> {
        let mut magic = [0u8; 4];
        match self.file.read_exact_at(&mut magic, 0) {
            Ok(()) => Ok(&magic == b"hsqs"),
            Err(e) if e.kind() == std::io::ErrorKind::UnexpectedEof => {
                if file_size(&self.file)? < magic.len() as u64 {
                    Ok(false)
                } else {
                    Err(e)
                }
            }
            Err(e) => Err(e),
        }
    }

    /// The path under which a process started with [`Self::pass_to`] opens
    /// the image.
    pub(crate) fn inherited_path(&self) -> String {
        format!("/proc/self/fd/{}", self.file.as_raw_fd())
    }

    /// Let the process `command` starts inherit the open image, under
    /// [`Self::inherited_path`]. Only that process: the descriptor stays
    /// close-on-exec in Ring, for every other process it starts.
    pub(crate) fn pass_to(&self, command: &mut tokio::process::Command) {
        let fd = self.file.as_raw_fd();
        // SAFETY: runs in the child between fork and exec, where only
        // async-signal-safe calls are allowed; fcntl is one. It changes the
        // child's descriptor table only.
        unsafe {
            command.pre_exec(move || {
                if libc::fcntl(fd, libc::F_SETFD, 0) == -1 {
                    return Err(std::io::Error::last_os_error());
                }
                Ok(())
            });
        }
    }

    /// Copy the image to `destination`, a new file, keeping it sparse: holes
    /// stay holes, and so do blocks of zeroes. The copy stops when the future
    /// is dropped (the start was cut short).
    ///
    /// The copy is written to `<destination>.partial`, then linked to
    /// `destination` once complete: a destination that already exists (another
    /// instance's disk) is never written nor removed, and a partial copy never
    /// carries the name of an instance's disk, which would read as an instance
    /// that ended. Only the partial file is removed on a failure, by the worker
    /// that created it, cut short or not.
    pub(crate) async fn copy_to(&self, destination: &Path) -> Result<(), RuntimeError> {
        let source = self.file.try_clone().map_err(RuntimeError::Io)?;
        let partial = partial_path(destination);
        let state = Arc::new(CopyState::default());
        /// While armed, stops the worker when the copy is dropped, and
        /// removes the partial file if the worker created it: a queued worker
        /// has not, and the file at that name may be another copy's.
        struct CancelOnDrop {
            state: Arc<CopyState>,
            partial: PathBuf,
            armed: bool,
        }
        impl Drop for CancelOnDrop {
            fn drop(&mut self) {
                if self.armed {
                    self.state.cancel(&self.partial);
                }
            }
        }
        let mut cancel = CancelOnDrop {
            state: Arc::clone(&state),
            partial: partial.clone(),
            armed: true,
        };

        let worker_partial = partial.clone();
        let copied =
            tokio::task::spawn_blocking(move || sparse_copy(&source, &worker_partial, &state))
                .await;
        // The worker is done: it removed what it created if it failed, and a
        // partial file it completed is this future's until it is linked.
        cancel.armed = false;
        let copied =
            copied.map_err(|e| RuntimeError::Other(format!("the image copy panicked: {e}")))?;
        let failed = |e: std::io::Error| {
            RuntimeError::VmStartFailed(format!(
                "could not copy the image {} to {}: {e}",
                self.real.display(),
                destination.display()
            ))
        };
        copied.map_err(failed)?;
        let linked = std::fs::hard_link(&partial, destination);
        let _ = std::fs::remove_file(&partial);
        linked.map_err(failed)
    }
}

/// Shared by a copy's future and its worker, so that the partial file is
/// removed once, by whichever gives up first, and only once this copy created
/// it.
#[derive(Default)]
struct CopyState {
    cancelled: AtomicBool,
    /// Whether the partial file exists and is this copy's: set by the worker
    /// as it creates it, cleared by whoever removes it. While it is set,
    /// nobody else can create a file at that name.
    created: std::sync::Mutex<bool>,
}

impl CopyState {
    fn is_cancelled(&self) -> bool {
        self.cancelled.load(Ordering::SeqCst)
    }

    fn created(&self) -> std::sync::MutexGuard<'_, bool> {
        self.created.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Stop the worker, and remove the partial file if this copy created it.
    fn cancel(&self, partial: &Path) {
        self.cancelled.store(true, Ordering::SeqCst);
        self.remove_created(partial);
    }

    fn remove_created(&self, partial: &Path) {
        let mut created = self.created();
        if *created {
            let _ = std::fs::remove_file(partial);
            *created = false;
        }
    }
}

/// Where [`VmImage::copy_to`] writes a copy until it is complete.
pub(crate) fn partial_path(destination: &Path) -> PathBuf {
    let mut path = destination.as_os_str().to_os_string();
    path.push(".partial");
    PathBuf::from(path)
}

const COPY_CHUNK: usize = 1024 * 1024;

/// Copy `source` to the new file `destination`, writing only the non-zero
/// blocks of the source's data extents. Nothing is created once the copy is
/// cancelled, and a file this created is removed on any failure, cancellation
/// included: the caller may be gone, and nobody else would.
fn sparse_copy(
    source: &std::fs::File,
    destination: &Path,
    state: &CopyState,
) -> std::io::Result<()> {
    let interrupted =
        || std::io::Error::new(std::io::ErrorKind::Interrupted, "the start was cut short");
    let out = {
        // Checked and created under the lock, so that a copy cancelled
        // meanwhile knows whether there is a file of its own to remove.
        let mut created = state.created();
        if state.is_cancelled() {
            return Err(interrupted());
        }
        let out = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(destination)?;
        *created = true;
        out
    };
    let written = write_sparse(source, &out, &state.cancelled).and_then(|()| {
        // Cut short as the copy ended: the caller will not link it.
        if state.is_cancelled() {
            Err(interrupted())
        } else {
            Ok(())
        }
    });
    if written.is_err() {
        state.remove_created(destination);
    }
    written
}

fn write_sparse(
    source: &std::fs::File,
    out: &std::fs::File,
    cancelled: &AtomicBool,
) -> std::io::Result<()> {
    let size = file_size(source)?;
    let fd = source.as_raw_fd();
    let mut buffer = vec![0u8; COPY_CHUNK];
    let mut offset: u64 = 0;
    while offset < size {
        // The next data extent. Where the source cannot tell (a block
        // device, a filesystem without SEEK_DATA), the rest of the file.
        let start = match seek(fd, offset, libc::SEEK_DATA) {
            Ok(start) => start,
            // No data past `offset`.
            Err(e) if e.raw_os_error() == Some(libc::ENXIO) => break,
            Err(_) => offset,
        };
        if start >= size {
            break;
        }
        let end = seek(fd, start, libc::SEEK_HOLE).map_or(size, |hole| hole.min(size));
        let mut position = start;
        while position < end {
            if cancelled.load(Ordering::SeqCst) {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::Interrupted,
                    "the start was cut short",
                ));
            }
            let length = ((end - position) as usize).min(COPY_CHUNK);
            let chunk = &mut buffer[..length];
            source.read_exact_at(chunk, position)?;
            if chunk.iter().any(|&b| b != 0) {
                out.write_all_at(chunk, position)?;
            }
            position += length as u64;
        }
        offset = end;
    }
    // Holes up to the end, whatever was written last.
    out.set_len(size)?;
    out.sync_all()
}

fn file_size(file: &std::fs::File) -> std::io::Result<u64> {
    let meta = file.metadata()?;
    if meta.file_type().is_block_device() {
        // A block device reports no size in its metadata.
        seek(file.as_raw_fd(), 0, libc::SEEK_END)
    } else {
        Ok(meta.len())
    }
}

fn seek(fd: i32, offset: u64, whence: i32) -> std::io::Result<u64> {
    // SAFETY: lseek on a descriptor owned by a live `File`.
    let at = unsafe { libc::lseek(fd, offset as libc::off_t, whence) };
    if at < 0 {
        Err(std::io::Error::last_os_error())
    } else {
        Ok(at as u64)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Scratch(PathBuf);

    impl Scratch {
        fn new() -> Self {
            let dir = std::env::temp_dir().join(format!("ring-vm-image-{}", uuid::Uuid::new_v4()));
            std::fs::create_dir_all(&dir).unwrap();
            Scratch(dir.canonicalize().unwrap())
        }
        fn path(&self, name: &str) -> PathBuf {
            self.0.join(name)
        }
        fn file(&self, name: &str, content: &[u8]) -> String {
            std::fs::write(self.path(name), content).unwrap();
            self.path(name).to_string_lossy().into_owned()
        }
    }

    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn only_what_admission_allowed_is_opened() {
        let s = Scratch::new();
        let image = s.file("vm.raw", b"disk");
        assert!(VmImage::open(&image, &AdmittedImage::Any).is_ok());
        assert!(VmImage::open(&image, &AdmittedImage::At(s.path("vm.raw"))).is_ok());
        for admitted in [AdmittedImage::Undecided, AdmittedImage::Refused] {
            assert!(matches!(
                VmImage::open(&image, &admitted),
                Err(RuntimeError::ImageNotAdmitted(_))
            ));
        }
    }

    /// Admission saw the link lead to an allowed image; it was swapped for one
    /// leading elsewhere before the runtime opened it.
    #[test]
    fn a_link_swapped_after_admission_is_refused() {
        let s = Scratch::new();
        s.file("allowed.raw", b"tenant a");
        s.file("other.raw", b"tenant b");
        let link = s.path("vm.raw");
        std::os::unix::fs::symlink(s.path("allowed.raw"), &link).unwrap();
        let admitted = AdmittedImage::At(std::fs::canonicalize(&link).unwrap());

        std::fs::remove_file(&link).unwrap();
        std::os::unix::fs::symlink(s.path("other.raw"), &link).unwrap();

        let err = VmImage::open(&link.to_string_lossy(), &admitted)
            .err()
            .unwrap();
        assert!(matches!(err, RuntimeError::ImageNotAdmitted(_)), "{err:?}");
    }

    #[test]
    fn a_fifo_is_refused_without_blocking() {
        let s = Scratch::new();
        let fifo = s.path("image.fifo");
        let path = std::ffi::CString::new(fifo.to_string_lossy().as_bytes()).unwrap();
        // SAFETY: a valid C string for the duration of the call.
        assert_eq!(unsafe { libc::mkfifo(path.as_ptr(), 0o600) }, 0);
        let err = VmImage::open(&fifo.to_string_lossy(), &AdmittedImage::Any)
            .err()
            .unwrap();
        assert!(matches!(err, RuntimeError::ImageNotFound(_)), "{err:?}");
        assert!(matches!(
            VmImage::open(&s.path("absent").to_string_lossy(), &AdmittedImage::Any),
            Err(RuntimeError::ImageNotFound(_))
        ));
    }

    #[test]
    fn the_squashfs_probe_reads_the_open_file() {
        let s = Scratch::new();
        let squashfs = s.file("root.squashfs", b"hsqs and the rest");
        let ext4 = s.file("root.ext4", b"not a squashfs");
        let tiny = s.file("tiny", b"hs");
        let probe = |path: &str| {
            VmImage::open(path, &AdmittedImage::Any)
                .unwrap()
                .is_squashfs()
        };
        assert!(probe(&squashfs).unwrap());
        assert!(!probe(&ext4).unwrap());
        assert!(!probe(&tiny).unwrap());
    }

    /// A header that cannot be read is an error, not an image that is not a
    /// squashfs: here a directory, which opens but cannot be read.
    #[test]
    fn an_unreadable_header_fails_the_probe() {
        let s = Scratch::new();
        let dir = s.path("dir");
        std::fs::create_dir(&dir).unwrap();
        let image = VmImage {
            file: std::fs::File::open(&dir).unwrap(),
            real: dir.clone(),
            id: crate::hypervisor::persistent_disk::disk_id(&dir).unwrap(),
        };
        assert!(image.is_squashfs().is_err());
    }

    #[tokio::test]
    async fn the_copy_is_identical_and_stays_sparse() {
        let s = Scratch::new();
        let source = s.path("vm.raw");
        {
            let f = std::fs::File::create(&source).unwrap();
            f.set_len(64 * 1024 * 1024).unwrap();
            f.write_all_at(b"boot sector", 0).unwrap();
            f.write_all_at(b"data", 40 * 1024 * 1024).unwrap();
            // A block of zeroes written for real.
            f.write_all_at(&vec![0u8; 2 * COPY_CHUNK], 8 * 1024 * 1024)
                .unwrap();
        }
        let image = VmImage::open(&source.to_string_lossy(), &AdmittedImage::Any).unwrap();
        let copy = s.path("copy.raw");
        image.copy_to(&copy).await.unwrap();

        assert_eq!(
            std::fs::read(&copy).unwrap(),
            std::fs::read(&source).unwrap()
        );
        let allocated = std::fs::metadata(&copy).unwrap().blocks() * 512;
        assert!(allocated < 4 * 1024 * 1024, "{allocated} bytes allocated");
        assert!(!partial_path(&copy).exists());
    }

    /// The destination is another instance's disk when it exists: a copy
    /// over it fails and leaves it as it was.
    #[tokio::test]
    async fn a_copy_never_touches_an_existing_destination() {
        let s = Scratch::new();
        let image = VmImage::open(&s.file("vm.raw", b"image"), &AdmittedImage::Any).unwrap();
        let existing = s.path("other-instance.raw");
        std::fs::write(&existing, b"another instance's disk").unwrap();

        assert!(image.copy_to(&existing).await.is_err());
        assert_eq!(
            std::fs::read(&existing).unwrap(),
            b"another instance's disk"
        );
        assert!(!partial_path(&existing).exists());
    }

    /// A worker that runs after the copy was dropped creates nothing; one
    /// cut short midway removes what it wrote, under a name no instance's
    /// disk has.
    #[test]
    fn a_cancelled_copy_leaves_nothing() {
        let s = Scratch::new();
        let image = VmImage::open(&s.file("vm.raw", &[1u8; 4096]), &AdmittedImage::Any).unwrap();
        let destination = s.path("copy.raw.partial");
        let state = CopyState::default();
        state.cancel(&destination);
        assert!(sparse_copy(&image.file, &destination, &state).is_err());
        assert!(!destination.exists());
    }

    /// A copy dropped while its worker is still queued created no partial
    /// file: the one at that name is another copy's, and stays.
    #[test]
    fn a_copy_dropped_before_its_worker_runs_leaves_another_copys_partial() {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .max_blocking_threads(1)
            .build()
            .unwrap();
        let s = Scratch::new();
        let image = VmImage::open(&s.file("vm.raw", b"image"), &AdmittedImage::Any).unwrap();
        let copy = s.path("copy.raw");
        std::fs::write(partial_path(&copy), b"another copy's partial").unwrap();

        runtime.block_on(async {
            // Hold the only blocking thread, so the copy's worker stays queued.
            let (release, held) = std::sync::mpsc::channel::<()>();
            let blocker = tokio::task::spawn_blocking(move || held.recv());
            let mut copying = Box::pin(image.copy_to(&copy));
            assert!(futures::poll!(copying.as_mut()).is_pending());
            drop(copying);
            release.send(()).unwrap();
            blocker.await.unwrap().unwrap();
        });
        drop(runtime);

        assert_eq!(
            std::fs::read(partial_path(&copy)).unwrap(),
            b"another copy's partial"
        );
        assert!(!copy.exists());
    }

    /// A copy dropped before its worker ran: the worker, run later, leaves no
    /// file behind for the next observation to find.
    #[tokio::test(flavor = "multi_thread", worker_threads = 1)]
    async fn a_copy_dropped_before_its_worker_runs_leaves_nothing() {
        let s = Scratch::new();
        let source = s.path("vm.raw");
        std::fs::File::create(&source)
            .unwrap()
            .set_len(256 * 1024 * 1024)
            .unwrap();
        std::fs::File::options()
            .write(true)
            .open(&source)
            .unwrap()
            .write_all_at(&vec![1u8; 64 * 1024 * 1024], 0)
            .unwrap();
        let image = VmImage::open(&source.to_string_lossy(), &AdmittedImage::Any).unwrap();
        let copy = s.path("copy.raw");
        let cut =
            tokio::time::timeout(std::time::Duration::from_millis(1), image.copy_to(&copy)).await;
        assert!(cut.is_err(), "the copy was meant to be cut short");
        // Let any worker still running see the cancellation and clean up.
        for _ in 0..200 {
            if !partial_path(&copy).exists() {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        std::thread::sleep(std::time::Duration::from_millis(200));
        assert!(!copy.exists());
        assert!(!partial_path(&copy).exists());
    }

    /// A process given the image opens it through the inherited descriptor,
    /// whatever the path leads to since.
    #[tokio::test]
    async fn the_vmm_reads_the_file_that_was_checked() {
        let s = Scratch::new();
        let image = s.file("vm.raw", b"checked");
        let opened = VmImage::open(&image, &AdmittedImage::Any).unwrap();
        std::fs::remove_file(&image).unwrap();
        s.file("vm.raw", b"swapped");

        let mut command = tokio::process::Command::new("cat");
        command.arg(opened.inherited_path());
        opened.pass_to(&mut command);
        let out = command.output().await.unwrap();
        assert_eq!(
            out.stdout,
            b"checked",
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );

        // Another process started by Ring does not get it.
        let out = tokio::process::Command::new("cat")
            .arg(opened.inherited_path())
            .output()
            .await
            .unwrap();
        assert!(!out.status.success());
    }
}
