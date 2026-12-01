//! The helper processes Ring spawns beside a VM (virtiofsd, socat), and how
//! they are stopped after a crash of the server, which no guard does.
//!
//! Each helper is recorded as it is spawned, in a file of the socket
//! directory named `<instance>.<role>.helper`, holding its pid and its start
//! time (from `/proc/<pid>/stat`). Only the process at that pid that started
//! at that time is signalled: a pid since reused by another process is left
//! alone. The check and the signal go through a pidfd, so the pid cannot be
//! reused between them either. Nothing is ever killed for its command line
//! alone: an operator's own socat to a guest would match.

use std::io::Write as _;
use std::path::{Path, PathBuf};

/// The suffix of a helper record.
const RECORD_SUFFIX: &str = ".helper";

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
    let mut staging = record.as_os_str().to_os_string();
    staging.push(".tmp");
    let staging = PathBuf::from(staging);
    let written = std::fs::File::create(&staging)
        .and_then(|mut file| file.write_all(format!("{pid} {started}\n").as_bytes()))
        .and_then(|()| std::fs::rename(&staging, record));
    if written.is_err() {
        let _ = std::fs::remove_file(&staging);
    }
    written
}

/// Kill the helper `record` names, if it is still the process that was
/// recorded, and remove the record. A record that cannot be read or parsed
/// kills nothing.
pub(crate) fn kill_recorded(record: &Path) {
    if let Ok(content) = std::fs::read_to_string(record) {
        match parse(&content) {
            Some((pid, started)) => {
                signal_if(pid, |pid| start_time(pid).ok() == Some(started));
            }
            None => warn!(
                "{} is not a helper record: nothing killed",
                record.display()
            ),
        }
    }
    let _ = std::fs::remove_file(record);
}

/// Kill the recorded helpers of an instance whose role starts with
/// `role_prefix` (every one with an empty prefix): those a crashed server
/// spawned, which no guard kills.
pub(crate) fn kill_instance_helpers(socket_dir: &Path, instance_id: &str, role_prefix: &str) {
    let Ok(entries) = std::fs::read_dir(socket_dir) else {
        return;
    };
    // Instance ids hold no dot: `<instance>.` names this instance's files
    // and no other's.
    let prefix = format!("{instance_id}.{role_prefix}");
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(name) = name.to_str() else {
            continue;
        };
        if name.starts_with(&prefix) && name.ends_with(RECORD_SUFFIX) {
            kill_recorded(&entry.path());
        }
    }
}

/// SIGKILL the process `pid` if `is_it` holds for it once it is pinned by a
/// pidfd: the pid cannot then name another process before the signal. Where
/// the kernel has no pidfd (before Linux 5.3), the signal goes by pid right
/// after the check.
pub(crate) fn signal_if(pid: i32, is_it: impl Fn(i32) -> bool) {
    // SAFETY: pidfd_open takes a pid and flags, and returns a new descriptor
    // or -1; nothing else is touched.
    let pidfd = unsafe { libc::syscall(libc::SYS_pidfd_open, pid, 0) } as i32;
    if pidfd < 0 {
        let unsupported = std::io::Error::last_os_error().raw_os_error() == Some(libc::ENOSYS);
        if unsupported && is_it(pid) {
            // SAFETY: kill(2) on a pid just checked; ESRCH if it exited.
            unsafe {
                libc::kill(pid, libc::SIGKILL);
            }
        }
        return;
    }
    if is_it(pid) {
        // SAFETY: a pidfd this function opened; the signal reaches the
        // process it was opened on, or none if that one exited.
        unsafe {
            libc::syscall(
                libc::SYS_pidfd_send_signal,
                pidfd,
                libc::SIGKILL,
                std::ptr::null::<libc::siginfo_t>(),
                0,
            );
        }
    }
    // SAFETY: closes the descriptor opened above, once.
    unsafe {
        libc::close(pidfd);
    }
}

fn parse(record: &str) -> Option<(i32, u64)> {
    let mut words = record.split_whitespace();
    let pid = words.next()?.parse().ok().filter(|pid: &i32| *pid > 0)?;
    let started = words.next()?.parse().ok()?;
    words.next().is_none().then_some((pid, started))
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

        kill_instance_helpers(&s.0, "vm-1", "");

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
        std::fs::write(&path, format!("{pid} {}\n", started + 1)).unwrap();

        kill_recorded(&path);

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

    #[test]
    fn a_malformed_record_kills_nothing() {
        let s = Scratch::new();
        let mut process = sleeper();
        let path = record_path(&s.0, "vm-1", "virtiofs-0");
        for bad in [String::new(), format!("{}", process.id()), "-1 5".into()] {
            std::fs::write(&path, bad).unwrap();
            kill_recorded(&path);
        }
        std::thread::sleep(std::time::Duration::from_millis(200));
        assert!(process.try_wait().unwrap().is_none(), "a process died");
        process.kill().unwrap();
        process.wait().unwrap();
    }

    #[test]
    fn a_record_is_parsed_strictly() {
        assert_eq!(parse("12 345\n"), Some((12, 345)));
        assert!(parse("12 345 6").is_none());
        assert!(parse("0 345").is_none());
        assert!(start_time(std::process::id() as i32).is_ok());
    }
}
