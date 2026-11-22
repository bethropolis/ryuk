//! Observer tracker files: the record of who is recording, right now.
//!
//! A tracker is the only thing that describes a *running* observer. It
//! exists before the session has a record in the store, and it disappears
//! when the observer finalizes — so it answers "is anyone watching this
//! process?" for as long as the answer is yes, and stops answering at all
//! once it is not.
//!
//! That makes it the live session's index entry. `ryuk list` renders it, and
//! the TUI uses it to show a session that has nothing stored yet.
//!
//! The format is JSON with a `#[serde(default)]` on every field added after
//! the first version, so a tracker written by an older ryuk still parses.

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::paths::StoragePaths;
use ryuk_core::identity::RunIdentity;

/// What an observer records about itself while it runs.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionTracker {
    /// The process being observed.
    pub target_pid: i32,
    /// The observer process, which is what `detach` signals.
    pub observer_pid: i32,
    /// Where this session's durable history is being written.
    pub session_file: PathBuf,
    /// The target's `comm` at attach, so a tracker is readable without
    /// touching the target.
    pub comm: String,
    /// Wall-clock attach time, seconds.
    pub started_at: u64,
    /// Requested duration, when the run is bounded.
    pub duration_secs: Option<u64>,
    /// Where this observer publishes live observations, when it does.
    ///
    /// Recorded rather than derived so a viewer reads the endpoint the
    /// observer actually bound, and so a tracker written before the child
    /// existed still names where to look.
    #[serde(default)]
    pub live_socket: Option<PathBuf>,
    /// What the run will be called when it finalizes: explicit flags and
    /// discovery resolved at attach, the process name as fallback. The
    /// finalized record recomputes the same steps, so this is a preview,
    /// not a second source of truth — and a pre-identity tracker simply
    /// reads as anonymous.
    #[serde(default)]
    pub identity: RunIdentity,
}

/// Where a target's tracker lives.
pub fn tracker_path(paths: &StoragePaths, target_pid: i32) -> PathBuf {
    paths.run_dir().join(format!("{target_pid}.pid"))
}

/// Write a tracker, atomically.
///
/// The temporary file plus rename is what makes a tracker's presence
/// meaningful: a reader never sees a half-written file, so "the tracker
/// exists" reliably means "an observer is attached".
pub fn write_tracker(paths: &StoragePaths, tracker: &SessionTracker) -> Result<(), String> {
    paths.ensure_run_dir().map_err(|error| error.to_string())?;
    let path = tracker_path(paths, tracker.target_pid);
    if path.exists() {
        return Err(format!("PID {} is already tracked", tracker.target_pid));
    }
    let temporary = path.with_extension(format!("tmp-{}", tracker.observer_pid));
    let bytes = serde_json::to_vec(tracker).map_err(|error| error.to_string())?;
    std::fs::write(&temporary, bytes).map_err(|error| error.to_string())?;
    std::fs::rename(&temporary, &path).map_err(|error| {
        let _ = std::fs::remove_file(&temporary);
        error.to_string()
    })
}

pub fn read_tracker(path: &Path) -> Result<SessionTracker, String> {
    let bytes = std::fs::read(path).map_err(|error| error.to_string())?;
    serde_json::from_slice(&bytes).map_err(|error| error.to_string())
}

/// Remove a tracker, but only if this observer owns it.
///
/// Ownership is checked because two observers can race to claim the same
/// target: without the check, the loser's cleanup would delete the winner's
/// tracker and the session would become invisible while still running.
pub fn remove_owned_tracker(path: &Path, observer_pid: i32) -> Result<(), String> {
    let tracker = read_tracker(path)?;
    if tracker.observer_pid != observer_pid {
        return Err("tracker belongs to another observer".to_string());
    }
    std::fs::remove_file(path).map_err(|error| error.to_string())
}

impl SessionTracker {
    /// Whether the observer process is still running.
    ///
    /// `test_kill_process` sends no signal; it answers "does this PID
    /// exist and may I signal it?". A tracker whose observer is gone is a
    /// stale file, not a live session — the one authority for that
    /// distinction (REVIEW §2).
    pub fn observer_alive(&self) -> bool {
        rustix::process::Pid::from_raw(self.observer_pid)
            .is_some_and(|pid| rustix::process::test_kill_process(pid).is_ok())
    }
}

/// Trackers whose observer is actually running, in directory order.
///
/// Malformed and stale files are omitted here; `read_trackers` remains the
/// raw view for callers that need to clean up what they find.
pub fn live_trackers(paths: &StoragePaths) -> Vec<SessionTracker> {
    read_trackers(paths)
        .into_iter()
        .filter(SessionTracker::observer_alive)
        .collect()
}

/// Every readable tracker in the run directory.
///
/// A malformed tracker is skipped rather than fatal: one bad file must not
/// hide every other running session.
pub fn read_trackers(paths: &StoragePaths) -> Vec<SessionTracker> {
    let Ok(entries) = std::fs::read_dir(paths.run_dir()) else {
        return Vec::new();
    };
    entries
        .filter_map(Result::ok)
        .map(|entry| entry.path())
        .filter(|path| path.extension().is_some_and(|extension| extension == "pid"))
        .filter_map(|path| read_tracker(&path).ok())
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn paths(root: &Path) -> StoragePaths {
        StoragePaths::from_values(
            Some(root.join("data").as_os_str()),
            Some(root.join("state").as_os_str()),
            Some(root.join("config").as_os_str()),
            Some(root.as_os_str()),
        )
    }

    fn tracker(target_pid: i32, observer_pid: i32) -> SessionTracker {
        SessionTracker {
            target_pid,
            observer_pid,
            session_file: PathBuf::from("/tmp/history.redb"),
            comm: "worker".to_string(),
            started_at: 1_700_000_000,
            duration_secs: None,
            live_socket: None,
            identity: RunIdentity::from_comm("worker"),
        }
    }

    fn temp_root(label: &str) -> PathBuf {
        let root =
            std::env::temp_dir().join(format!("ryuk-tracker-{}-{label}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).expect("temp root");
        root
    }

    /// A tracker round-trips, which is the only reason any of this works.
    #[test]
    fn trackers_round_trip() {
        let root = temp_root("roundtrip");
        let paths = paths(&root);
        let written = tracker(7, 8);
        write_tracker(&paths, &written).expect("write");
        let read = read_tracker(&tracker_path(&paths, 7)).expect("read");
        assert_eq!(read, written);
        let _ = std::fs::remove_dir_all(root);
    }

    /// A tracker written before live streaming existed still parses: the
    /// field is optional, and refusing it would make every older tracker
    /// unreadable.
    #[test]
    fn a_tracker_without_a_live_socket_still_parses() {
        let root = temp_root("legacy");
        let paths = paths(&root);
        paths.ensure_run_dir().expect("run dir");
        std::fs::write(
            tracker_path(&paths, 9),
            br#"{"target_pid":9,"observer_pid":10,"session_file":"/tmp/h.redb","comm":"old","started_at":1,"duration_secs":null}"#,
        )
        .expect("write legacy tracker");
        let read = read_tracker(&tracker_path(&paths, 9)).expect("read legacy");
        assert_eq!(read.live_socket, None);
        assert_eq!(read.comm, "old");
        // Identity is newer than this tracker: absent reads as anonymous,
        // never as a program the run never named.
        assert!(read.identity.is_anonymous());
        let _ = std::fs::remove_dir_all(root);
    }

    /// `live_trackers` is the one place that decides "alive": a stale
    /// tracker file whose observer is gone must not make a finished run
    /// look live or offer a dead socket.
    #[test]
    fn live_trackers_exclude_a_gone_observer() {
        let root = temp_root("live");
        let paths = paths(&root);
        // Our own process is definitely alive; PID 0 is never a signalable
        // user process, so `pidfd`-backed existence checking says no.
        write_tracker(&paths, &tracker(1, std::process::id() as i32)).expect("live tracker");
        write_tracker(&paths, &tracker(2, 0)).expect("stale tracker");
        let live = live_trackers(&paths);
        assert_eq!(live.len(), 1);
        assert_eq!(live[0].target_pid, 1);
        assert!(read_trackers(&paths).len() == 2, "raw view keeps both");
        let _ = std::fs::remove_dir_all(root);
    }

    /// Two observers cannot claim one target: the second is refused, so a
    /// session is never silently double-recorded.
    #[test]
    fn a_target_can_only_be_tracked_once() {
        let root = temp_root("once");
        let paths = paths(&root);
        write_tracker(&paths, &tracker(11, 12)).expect("first");
        assert!(write_tracker(&paths, &tracker(11, 13)).is_err());
        let _ = std::fs::remove_dir_all(root);
    }

    /// Cleanup checks ownership, so a losing observer cannot delete the
    /// winner's tracker and make a running session invisible.
    #[test]
    fn cleanup_refuses_a_tracker_this_observer_does_not_own() {
        let root = temp_root("owned");
        let paths = paths(&root);
        write_tracker(&paths, &tracker(21, 22)).expect("write");
        let path = tracker_path(&paths, 21);
        assert!(remove_owned_tracker(&path, 99).is_err());
        assert!(path.exists(), "another observer's tracker must survive");
        assert!(remove_owned_tracker(&path, 22).is_ok());
        assert!(!path.exists());
        let _ = std::fs::remove_dir_all(root);
    }

    /// Every running observer is listed, and one malformed tracker does not
    /// hide the rest.
    #[test]
    fn every_running_observer_is_listed() {
        let root = temp_root("list");
        let paths = paths(&root);
        write_tracker(&paths, &tracker(31, 32)).expect("write one");
        write_tracker(&paths, &tracker(33, 34)).expect("write two");
        std::fs::write(tracker_path(&paths, 35), b"{ not json").expect("write malformed");

        let mut pids: Vec<i32> = read_trackers(&paths).iter().map(|t| t.target_pid).collect();
        pids.sort_unstable();
        assert_eq!(
            pids,
            vec![31, 33],
            "a malformed tracker must not hide others"
        );
        let _ = std::fs::remove_dir_all(root);
    }

    /// No run directory means nobody is running, not an error.
    #[test]
    fn a_missing_run_directory_lists_nothing() {
        let root = temp_root("missing");
        let paths = paths(&root);
        assert!(read_trackers(&paths).is_empty());
        let _ = std::fs::remove_dir_all(root);
    }
}
