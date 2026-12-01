//! Starts of VM instances under way, so a start cut short is told apart from a
//! VM that runs or one that ended.
//!
//! A start runs inside a reconcile pass, which the scheduler drops when it
//! outlives the apply timeout, at whatever point the start had reached: a disk
//! copy half done, a VMM spawned with no guest booted yet. Ring may also stop
//! in the middle of one. What such a start leaves behind is no instance, and
//! must not be counted as a running replica, nor as one that ended.
//!
//! Each start leaves a `<instance>.starting` marker in the socket directory
//! until it succeeds. A marker whose start is not under way in this process
//! is an abandoned start: the runtime stops what it spawned and removes its
//! files instead of reporting it.

use std::collections::HashSet;
use std::io::Write as _;
use std::os::unix::fs::OpenOptionsExt as _;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

/// The suffix of a start marker, after the instance id.
pub(crate) const MARKER_SUFFIX: &str = ".starting";

#[derive(Default)]
pub(crate) struct Starts {
    in_flight: Arc<Mutex<HashSet<String>>>,
}

impl Starts {
    fn marker(dir: &Path, instance_id: &str) -> PathBuf {
        dir.join(format!("{instance_id}{MARKER_SUFFIX}"))
    }

    /// Record the start of `instance_id`, before it creates anything else.
    /// The start is under way until the returned guard is dropped; it
    /// succeeded once [`StartGuard::succeeded`] is called.
    pub(crate) fn begin(&self, dir: &Path, instance_id: &str) -> std::io::Result<StartGuard> {
        std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(Self::marker(dir, instance_id))?
            .write_all(b"")?;
        if let Ok(mut in_flight) = self.in_flight.lock() {
            in_flight.insert(instance_id.to_string());
        }
        Ok(StartGuard {
            in_flight: Arc::clone(&self.in_flight),
            marker: Self::marker(dir, instance_id),
            instance_id: instance_id.to_string(),
        })
    }

    /// Whether `instance_id` is being started by this process.
    pub(crate) fn under_way(&self, instance_id: &str) -> bool {
        self.in_flight
            .lock()
            .is_ok_and(|in_flight| in_flight.contains(instance_id))
    }

    /// Whether `instance_id` is what remains of a start that never finished:
    /// its marker is there and no start of it is under way.
    pub(crate) fn abandoned(&self, dir: &Path, instance_id: &str) -> bool {
        Self::marker(dir, instance_id).exists() && !self.under_way(instance_id)
    }

    /// Whether `instance_id` has a start marker: its start is under way, was
    /// abandoned, or failed and its files are being removed.
    pub(crate) fn marked(dir: &Path, instance_id: &str) -> bool {
        Self::marker(dir, instance_id).exists()
    }

    /// Remove the marker of `instance_id`, with the rest of its files.
    pub(crate) fn remove_marker(dir: &Path, instance_id: &str) {
        let _ = std::fs::remove_file(Self::marker(dir, instance_id));
    }
}

/// A start under way. Dropped without [`Self::succeeded`], it leaves its
/// marker: the start was abandoned, or failed and its files are being removed.
pub(crate) struct StartGuard {
    in_flight: Arc<Mutex<HashSet<String>>>,
    marker: PathBuf,
    instance_id: String,
}

impl StartGuard {
    /// The instance is up: it is no longer a start. Fails when the marker
    /// stays: the next pass would take the instance for an abandoned start
    /// and stop it, so the caller stops it now and reports the start failed.
    pub(crate) fn succeeded(self) -> std::io::Result<()> {
        match std::fs::remove_file(&self.marker) {
            Ok(()) => Ok(()),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(e) => Err(e),
        }
    }
}

impl Drop for StartGuard {
    fn drop(&mut self) {
        if let Ok(mut in_flight) = self.in_flight.lock() {
            in_flight.remove(&self.instance_id);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn dir() -> PathBuf {
        let dir = std::env::temp_dir().join(format!("ring-starts-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn a_start_under_way_is_not_abandoned_and_a_successful_one_leaves_nothing() {
        let (starts, dir) = (Starts::default(), dir());
        let guard = starts.begin(&dir, "vm-1").unwrap();
        assert!(starts.under_way("vm-1"));
        assert!(!starts.abandoned(&dir, "vm-1"));
        guard.succeeded().unwrap();
        assert!(!starts.under_way("vm-1"));
        assert!(!starts.abandoned(&dir, "vm-1"));
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 0);
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn a_start_dropped_midway_is_abandoned_until_its_files_go() {
        let (starts, dir) = (Starts::default(), dir());
        // The pass running the start is dropped by the apply timeout.
        drop(starts.begin(&dir, "vm-1").unwrap());
        assert!(starts.abandoned(&dir, "vm-1"));
        Starts::remove_marker(&dir, "vm-1");
        assert!(!starts.abandoned(&dir, "vm-1"));
        std::fs::remove_dir_all(&dir).ok();
    }

    /// A marker that cannot be removed is a failed transition, not a success
    /// the next pass would take for an abandoned start.
    #[test]
    fn a_success_whose_marker_stays_is_an_error() {
        let (starts, dir) = (Starts::default(), dir());
        let guard = starts.begin(&dir, "vm-1").unwrap();
        // A non-empty directory in place of the marker: unlink fails.
        std::fs::remove_file(Starts::marker(&dir, "vm-1")).unwrap();
        std::fs::create_dir_all(Starts::marker(&dir, "vm-1").join("x")).unwrap();
        assert!(guard.succeeded().is_err());
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn a_marker_left_by_an_earlier_server_is_abandoned() {
        let dir = dir();
        drop(Starts::default().begin(&dir, "vm-1").unwrap());
        assert!(Starts::default().abandoned(&dir, "vm-1"));
        std::fs::remove_dir_all(&dir).ok();
    }
}
