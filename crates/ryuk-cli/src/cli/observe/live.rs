//! Live socket setup and teardown for an observing session.

use std::sync::Arc;
use std::time::Duration;

use ryuk_collect::{ProcessDetails, clock_ticks_per_second};
use ryuk_core::live::LiveHeader;
use ryuk_runtime::{LiveBroadcaster, SessionObserver, broadcaster::DEFAULT_MAX_CLIENTS};
use ryuk_storage::{StoragePaths, live_socket};

use super::{Cancellation, SessionStart};

/// The live socket a run published to, kept past the run so the report can
/// name it and the socket can be cleaned up if the process died before its
/// `Drop`.
#[derive(Debug, Clone)]
pub(crate) struct LiveSession {
    pub(crate) socket: std::path::PathBuf,
    pub(crate) broadcaster: Arc<LiveBroadcaster>,
}

impl LiveSession {
    /// Remove a socket left behind by an abnormal exit.
    ///
    /// A clean exit unlinks it in the broadcaster's `Drop`; this is the
    /// belt-and-braces path for a panic or a `SIGKILL`, so a recycled PID
    /// does not inherit a dead session's socket.
    pub(crate) fn cleanup(&self) {
        if self.socket.exists() {
            tracing::debug!(socket = %self.socket.display(), "removing a stale live socket");
            let _ = std::fs::remove_file(&self.socket);
        }
    }
}

/// Bind this session's live socket and hand the observer to `cancellation`.
///
/// Shared by `watch` and `attach`, because a foreground run and a background
/// observer are the same observation with a different lifetime, and a viewer
/// should not have to care which one it is watching.
pub(crate) fn attach_live(
    pid: i32,
    details: &ProcessDetails,
    start: &SessionStart,
    live_enabled: bool,
    interval: Duration,
    store_path: &str,
    cancellation: Cancellation,
) -> Cancellation {
    match bind_live_broker(pid, details, start, live_enabled, interval, store_path) {
        Ok(Some(broadcaster)) => {
            let socket = broadcaster.socket_path().to_path_buf();
            // Shared, not moved: the session publishes through it while the
            // run proceeds, and the report asks it afterwards how many
            // viewers it served and how many frames it lost. An `Arc` clone
            // is the whole cost, and it keeps the observer seam free of
            // downcasting.
            let broadcaster = Arc::new(broadcaster);
            cancellation.with_observer(
                Arc::clone(&broadcaster) as Arc<dyn SessionObserver>,
                LiveSession {
                    socket,
                    broadcaster,
                },
            )
        }
        // Off by configuration: a decision, not a failure.
        Ok(None) => cancellation,
        // Publishing is a convenience layered on recording. A socket that
        // cannot be bound must not cost the operator their session.
        Err(error) => {
            tracing::warn!(%error, "live streaming unavailable; recording without it");
            cancellation
        }
    }
}

/// Bind a live socket for this session, when live streaming is enabled.
///
/// Returns `Ok(None)` when the operator turned live streaming off — that is
/// a configuration decision, not a failure, and it is the switch that makes
/// the feature cost nothing when unused (AGENTS.md §3.3).
fn bind_live_broker(
    pid: i32,
    details: &ProcessDetails,
    start: &SessionStart,
    live_enabled: bool,
    interval: Duration,
    store_path: &str,
) -> std::io::Result<Option<LiveBroadcaster>> {
    if !live_enabled {
        return Ok(None);
    }
    let paths = StoragePaths::from_environment();
    let header = LiveHeader {
        pid,
        process_start_time: details.start_time,
        comm: details.comm.clone(),
        cmdline: details.cmdline.clone(),
        monotonic_start_nanos: start.monotonic_nanos,
        wall_start_secs: start.wall_secs,
        // Only the producer knows the kernel's CLK_TCK, and a viewer cannot
        // turn `cpu_ticks` into a percentage without it.
        clock_ticks_per_second: clock_ticks_per_second(),
        interval_nanos: interval.as_nanos().min(u64::MAX as u128) as u64,
        store_path: Some(store_path.to_string()),
    };
    let socket = live_socket(&paths, pid);
    LiveBroadcaster::bind(&socket, header, DEFAULT_MAX_CLIENTS).map(Some)
}
