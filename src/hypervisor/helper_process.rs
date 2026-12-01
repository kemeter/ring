//! The helper processes Ring spawns beside a VM (virtiofsd, socat), and how
//! they are stopped after a crash of the server, which no guard does.
//!
//! Each helper is recorded as it is spawned, in a file of the socket
//! directory named `<instance>.<role>.helper`, holding its pid, its start
//! time (from `/proc/<pid>/stat`) and the boot it was spawned in (from
//! `/proc/sys/kernel/random/boot_id`). Only the process at that pid that
//! started at that time, in this boot, is signalled: a pid since reused by
//! another process is left alone, and a record from an earlier boot names a
//! helper that went with it. The check and the signal go through a pidfd, so
//! the pid cannot be reused between them either: Ring needs Linux 5.3 or
//! later for it, and never falls back to a signal by pid. Nothing is ever
//! killed for its command line alone: an operator's own socat to a guest
//! would match.
//!
//! A record goes only once its helper is known gone or was signalled. When
//! that cannot be established (the record cannot be read, the kernel refuses
//! the pidfd or the signal) the record stays, and the cleanup fails, so the
//! teardown that asked for it is retried.

use std::io::Write as _;
use std::os::fd::{FromRawFd as _, OwnedFd};
use std::path::{Path, PathBuf};

/// The suffix of a helper record.
const RECORD_SUFFIX: &str = ".helper";

/// Where the kernel tells the current boot apart from earlier ones.
const BOOT_ID_PATH: &str = "/proc/sys/kernel/random/boot_id";

/// `<socket_dir>/<instance>.<role>.helper`. `role` names the helper within
/// the instance, such as `forward-tcp-8080`.
pub(crate) fn record_path(socket_dir: &Path, instance_id: &str, role: &str) -> PathBuf {
    socket_dir.join(format!("{instance_id}.{role}{RECORD_SUFFIX}"))
}

/// `<path>.helper`, the record of a helper named after one of its files
/// (virtiofsd, after its socket).
pub(crate) fn record_beside(path: &Path) -> PathBuf {
    let mut record = path.as_os_str().to_os_string();
    record.push(RECORD_SUFFIX);
    PathBuf::from(record)
}

/// Record the helper `pid`, just spawned, at `record`. Written whole or not
/// at all, so a record is never read cut short.
pub(crate) fn record(record: &Path, pid: u32) -> std::io::Result<()> {
    let pid = i32::try_from(pid).map_err(std::io::Error::other)?;
    let started = start_time(pid)?;
    let boot = boot_id()?;
    let mut staging = record.as_os_str().to_os_string();
    staging.push(".tmp");
    let staging = PathBuf::from(staging);
    let written = std::fs::File::create(&staging)
        .and_then(|mut file| file.write_all(format!("{pid} {started} {boot}\n").as_bytes()))
        .and_then(|()| std::fs::rename(&staging, record));
    if written.is_err() {
        let _ = std::fs::remove_file(&staging);
    }
    written
}

/// Kill the helper `record` names, if it is still the process that was
/// recorded, and remove the record. A record that cannot be parsed (one in
/// the format of an earlier Ring included) or that comes from an earlier
/// boot kills nothing and is removed. Fails, keeping the record, when
/// whether the helper still runs cannot be established: the record cannot
/// be read, or the kernel refuses the pidfd or the signal.
pub(crate) fn kill_recorded(record: &Path) -> std::io::Result<()> {
    let content = match std::fs::read_to_string(record) {
        Ok(content) => content,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(context(record, e)),
    };
    match parse(&content) {
        Some((pid, started, boot)) => {
            if boot == boot_id().map_err(|e| context(record, e))? {
                signal_if(pid, |pid| match start_time(pid) {
                    Ok(time) => Ok(time == started),
                    Err(e) if is_gone(&e) => Ok(false),
                    Err(e) => Err(e),
                })
                .map_err(|e| context(record, e))?;
            }
        }
        None => warn!(
            "{} is not a helper record: nothing killed",
            record.display()
        ),
    }
    match std::fs::remove_file(record) {
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(context(record, e)),
        _ => Ok(()),
    }
}

/// Kill the recorded helpers of an instance whose role starts with
/// `role_prefix` (every one with an empty prefix): those a crashed server
/// spawned, which no guard kills. Every record is tried; fails when the
/// directory cannot be listed whole or a record had to be kept (see
/// [`kill_recorded`]), so a helper that may still run is not forgotten.
pub(crate) fn kill_instance_helpers(
    socket_dir: &Path,
    instance_id: &str,
    role_prefix: &str,
) -> std::io::Result<()> {
    let entries = match std::fs::read_dir(socket_dir) {
        Ok(entries) => entries,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(context(socket_dir, e)),
    };
    // Instance ids hold no dot: `<instance>.` names this instance's files
    // and no other's.
    let prefix = format!("{instance_id}.{role_prefix}");
    let mut failures = Vec::new();
    for entry in entries {
        let entry = match entry {
            Ok(entry) => entry,
            Err(e) => {
                failures.push(context(socket_dir, e).to_string());
                continue;
            }
        };
        let name = entry.file_name();
        let Some(name) = name.to_str() else {
            continue;
        };
        if name.starts_with(&prefix)
            && name.ends_with(RECORD_SUFFIX)
            && let Err(e) = kill_recorded(&entry.path())
        {
            failures.push(e.to_string());
        }
    }
    if failures.is_empty() {
        Ok(())
    } else {
        Err(std::io::Error::other(failures.join("; ")))
    }
}

/// SIGKILL the process `pid` if `is_it` holds for it once it is pinned by a
/// pidfd: the pid cannot then name another process before the signal.
/// `Ok(true)` once signalled, `Ok(false)` when the process is gone or is not
/// the one. Fails when the kernel refuses the pidfd or the signal, or `is_it`
/// cannot tell: nothing is then known of the process. A kernel without pidfd
/// (before Linux 5.3) is such a failure, as a signal by pid could reach a
/// process that took the pid after the check.
pub(crate) fn signal_if(
    pid: i32,
    is_it: impl Fn(i32) -> std::io::Result<bool>,
) -> std::io::Result<bool> {
    // SAFETY: pidfd_open takes a pid and flags, and returns a new descriptor
    // or -1; nothing else is touched.
    let raw = unsafe { libc::syscall(libc::SYS_pidfd_open, pid, 0) } as i32;
    if raw < 0 {
        return open_failed(pid, std::io::Error::last_os_error());
    }
    // SAFETY: a descriptor pidfd_open just returned, owned by nothing else;
    // closed once, when `pidfd` drops.
    let pidfd = unsafe { OwnedFd::from_raw_fd(raw) };
    if !is_it(pid)? {
        return Ok(false);
    }
    use std::os::fd::AsRawFd as _;
    // SAFETY: a pidfd this function holds; the signal reaches the process it
    // was opened on, or none if that one exited.
    let sent = unsafe {
        libc::syscall(
            libc::SYS_pidfd_send_signal,
            pidfd.as_raw_fd(),
            libc::SIGKILL,
            std::ptr::null::<libc::siginfo_t>(),
            0,
        )
    };
    if sent < 0 {
        return signal_failed(std::io::Error::last_os_error());
    }
    Ok(true)
}

/// What a refused `pidfd_open` on `pid` means: the process is gone
/// (`ESRCH`), or nothing is known of it.
fn open_failed(pid: i32, error: std::io::Error) -> std::io::Result<bool> {
    match error.raw_os_error() {
        Some(libc::ESRCH) => Ok(false),
        Some(libc::ENOSYS) => {
            warn!(
                "cannot stop the helper process {pid}: this kernel has no pidfd, \
                 and Ring needs Linux 5.3 or later to signal a helper safely"
            );
            Err(std::io::Error::other(format!(
                "cannot pin the process {pid}: pidfd_open is not supported \
                 (Ring needs Linux 5.3 or later)"
            )))
        }
        _ => Err(std::io::Error::new(
            error.kind(),
            format!("cannot pin the process {pid}: {error}"),
        )),
    }
}

/// What a refused `pidfd_send_signal` means: the process exited since it
/// was pinned (`ESRCH`), or the signal may not have been delivered.
fn signal_failed(error: std::io::Error) -> std::io::Result<bool> {
    match error.raw_os_error() {
        Some(libc::ESRCH) => Ok(false),
        _ => Err(std::io::Error::new(
            error.kind(),
            format!("cannot signal the process: {error}"),
        )),
    }
}

/// Whether reading `/proc/<pid>/stat` failed because the process is gone.
fn is_gone(error: &std::io::Error) -> bool {
    error.kind() == std::io::ErrorKind::NotFound || error.raw_os_error() == Some(libc::ESRCH)
}

fn context(path: &Path, error: std::io::Error) -> std::io::Error {
    std::io::Error::new(error.kind(), format!("{}: {}", path.display(), error))
}

/// A record: `<pid> <start time> <boot id>`, nothing else.
fn parse(record: &str) -> Option<(i32, u64, &str)> {
    let mut words = record.split_whitespace();
    let pid = words.next()?.parse().ok().filter(|pid: &i32| *pid > 0)?;
    let started = words.next()?.parse().ok()?;
    let boot = words.next()?;
    words.next().is_none().then_some((pid, started, boot))
}

/// The id of the current boot, which tells a record of this boot from one an
/// earlier boot left in a persistent socket directory: start times count
/// from boot, and a new process can take the same pid and start time.
fn boot_id() -> std::io::Result<String> {
    let id = std::fs::read_to_string(BOOT_ID_PATH)?;
    let id = id.trim();
    if id.is_empty() || id.contains(char::is_whitespace) {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            format!("no boot id in {BOOT_ID_PATH}"),
        ));
    }
    Ok(id.to_string())
}

/// When the process `pid` started, in clock ticks since boot: field 22 of
/// `/proc/<pid>/stat`, counted after the command name, which may hold spaces
/// and parentheses but ends at the last `)`.
fn start_time(pid: i32) -> std::io::Result<u64> {
    let stat = std::fs::read_to_string(format!("/proc/{pid}/stat"))?;
    stat.rsplit_once(')')
        .and_then(|(_, fields)| fields.split_whitespace().nth(19))
        .and_then(|field| field.parse().ok())
        .ok_or_else(|| {
            std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                format!("no start time in /proc/{pid}/stat"),
            )
        })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::process::ExitStatusExt as _;

    struct Scratch(PathBuf);

    impl Scratch {
        fn new() -> Self {
            let dir = std::env::temp_dir().join(format!("ring-helpers-{}", uuid::Uuid::new_v4()));
            std::fs::create_dir_all(&dir).unwrap();
            Scratch(dir)
        }
    }

    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn sleeper() -> std::process::Child {
        std::process::Command::new("sleep")
            .arg("30")
            .spawn()
            .unwrap()
    }

    /// The helpers recorded for an instance go, and nothing else: not another
    /// instance's, not a process Ring did not record.
    #[test]
    fn only_the_recorded_helpers_of_the_instance_are_killed() {
        let s = Scratch::new();
        let mut theirs = sleeper();
        let mut other_instance = sleeper();
        let mut unrecorded = sleeper();
        record(&record_path(&s.0, "vm-1", "forward-tcp-80"), theirs.id()).unwrap();
        record(
            &record_path(&s.0, "vm-10", "forward-tcp-80"),
            other_instance.id(),
        )
        .unwrap();

        kill_instance_helpers(&s.0, "vm-1", "").unwrap();

        assert_eq!(theirs.wait().unwrap().signal(), Some(libc::SIGKILL));
        assert!(!record_path(&s.0, "vm-1", "forward-tcp-80").exists());
        for child in [&mut other_instance, &mut unrecorded] {
            assert!(child.try_wait().unwrap().is_none(), "a helper died");
            child.kill().unwrap();
            child.wait().unwrap();
        }
    }

    /// A pid now used by a process that started at another time is not the
    /// helper recorded: it is left alone.
    #[test]
    fn a_reused_pid_is_not_killed() {
        let s = Scratch::new();
        let mut process = sleeper();
        let pid = process.id();
        let started = start_time(pid as i32).unwrap();
        let path = record_path(&s.0, "vm-1", "virtiofs-0");
        std::fs::write(
            &path,
            format!("{pid} {} {}\n", started + 1, boot_id().unwrap()),
        )
        .unwrap();

        kill_recorded(&path).unwrap();

        // A signal sent would have landed by then.
        std::thread::sleep(std::time::Duration::from_millis(200));
        assert!(
            process.try_wait().unwrap().is_none(),
            "another process died"
        );
        assert!(!path.exists());
        process.kill().unwrap();
        process.wait().unwrap();
    }

    /// A record in the format of an earlier Ring, without a boot id, is
    /// malformed: it kills nothing and goes.
    #[test]
    fn a_malformed_record_kills_nothing() {
        let s = Scratch::new();
        let mut process = sleeper();
        let pid = process.id();
        let started = start_time(pid as i32).unwrap();
        let path = record_path(&s.0, "vm-1", "virtiofs-0");
        for bad in [
            String::new(),
            format!("{pid}"),
            format!("{pid} {started}\n"),
            "-1 5 b".into(),
        ] {
            std::fs::write(&path, bad).unwrap();
            kill_recorded(&path).unwrap();
            assert!(!path.exists());
        }
        std::thread::sleep(std::time::Duration::from_millis(200));
        assert!(process.try_wait().unwrap().is_none(), "a process died");
        process.kill().unwrap();
        process.wait().unwrap();
    }

    /// A record from an earlier boot names a helper that went with it, even
    /// when a process of this boot has the same pid and start time.
    #[test]
    fn a_record_from_another_boot_kills_nothing() {
        let s = Scratch::new();
        let mut process = sleeper();
        let pid = process.id();
        let started = start_time(pid as i32).unwrap();
        let path = record_path(&s.0, "vm-1", "forward-0");
        std::fs::write(&path, format!("{pid} {started} another-boot\n")).unwrap();

        kill_recorded(&path).unwrap();

        std::thread::sleep(std::time::Duration::from_millis(200));
        assert!(process.try_wait().unwrap().is_none(), "a process died");
        assert!(!path.exists());
        process.kill().unwrap();
        process.wait().unwrap();
    }

    /// A record that cannot be read stays, and the cleanup fails: the helper
    /// it names may still run. So does a directory that cannot be listed.
    #[test]
    fn a_record_that_cannot_be_read_is_kept() {
        let s = Scratch::new();
        // A directory in place of the record: reading it fails, and not
        // with "not found".
        let path = record_path(&s.0, "vm-1", "forward-0");
        std::fs::create_dir(&path).unwrap();

        assert!(kill_recorded(&path).is_err());
        assert!(path.exists());
        assert!(kill_instance_helpers(&s.0, "vm-1", "").is_err());
        assert!(path.exists());

        let file = s.0.join("not-a-directory");
        std::fs::write(&file, "").unwrap();
        assert!(kill_instance_helpers(&file, "vm-1", "").is_err());
        assert!(kill_instance_helpers(&s.0.join("missing"), "vm-1", "").is_ok());
    }

    /// Only a process known gone is not an error: a kernel without pidfd, or
    /// any other refusal, leaves the helper's fate unknown. No signal is
    /// ever sent by pid.
    #[test]
    fn a_refused_pidfd_or_signal_is_an_error_unless_the_process_is_gone() {
        let errno = std::io::Error::from_raw_os_error;
        assert!(!open_failed(1, errno(libc::ESRCH)).unwrap());
        assert!(open_failed(1, errno(libc::ENOSYS)).is_err());
        assert!(open_failed(1, errno(libc::EMFILE)).is_err());
        assert!(!signal_failed(errno(libc::ESRCH)).unwrap());
        assert!(signal_failed(errno(libc::EPERM)).is_err());
    }

    #[test]
    fn a_record_is_parsed_strictly() {
        assert_eq!(parse("12 345 b-1\n"), Some((12, 345, "b-1")));
        assert!(parse("12 345").is_none());
        assert!(parse("12 345 b 6").is_none());
        assert!(parse("0 345 b").is_none());
        assert!(start_time(std::process::id() as i32).is_ok());
        assert!(!boot_id().unwrap().is_empty());
    }
}
