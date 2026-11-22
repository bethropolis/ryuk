use std::io::Write;
use std::os::unix::net::UnixListener;
use std::sync::mpsc::{Sender, channel};
use std::thread::JoinHandle;

use ryuk_core::live::{LiveHeader, LiveMessage, SampleBatch};
use ryuk_core::sample::RawSample;
use ryuk_core::time::MonotonicTimestamp;
use ryuk_storage::SessionTracker;

use super::*;

/// A running session, wired the way the app finds one: a tracker so the
/// session list shows it, a bound socket, and a producer that holds the
/// stream open until the test says otherwise.
struct Live {
    app: App,
    socket: std::path::PathBuf,
    stop: Option<Sender<()>>,
    producer: Option<JoinHandle<()>>,
}

impl Live {
    /// End the stream, as a finalizing observer would.
    fn close(&mut self) {
        drop(self.stop.take());
        if let Some(producer) = self.producer.take() {
            producer.join().ok();
        }
    }
}

impl Drop for Live {
    fn drop(&mut self) {
        self.close();
        let _ = std::fs::remove_file(&self.socket);
    }
}

fn sample(tick: u64) -> RawSample {
    RawSample {
        timestamp: MonotonicTimestamp::from_nanos(tick * 1_000_000_000),
        tick,
        cpu_ticks: Some(tick),
        rss_bytes: Some(4_096),
        pss_bytes: None,
        voluntary_ctxsw: Some(0),
        nonvoluntary_ctxsw: Some(0),
        io_read_bytes: None,
        io_write_bytes: None,
        io_rchar_bytes: None,
        io_wchar_bytes: None,
    }
}

fn header(pid: i32) -> LiveHeader {
    LiveHeader {
        pid,
        process_start_time: 1,
        comm: "worker".to_string(),
        cmdline: "worker".to_string(),
        monotonic_start_nanos: 0,
        wall_start_secs: 1_700_000_000,
        clock_ticks_per_second: 100,
        interval_nanos: 1_000_000_000,
        store_path: None,
    }
}

/// Start a live session on `pid` publishing `samples` observations, and
/// return an app already connected to it.
fn live(label: &str, pid: i32, samples: u64) -> Live {
    let root = std::env::temp_dir().join(format!("ryuk-app-{}-{label}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    let paths = StoragePaths::from_values(
        Some(root.join("data").as_os_str()),
        Some(root.join("state").as_os_str()),
        Some(root.join("config").as_os_str()),
        Some(root.as_os_str()),
    );
    live_at(&paths, &root, label, pid, samples)
}

/// Start a live session on an existing set of paths.
///
/// The paths are the caller's, so a stored run and a live one can
/// share a catalog — which is what a comparison needs: both sides
/// have to be in the same list to be picked from.
fn live_at(
    paths: &StoragePaths,
    root: &std::path::Path,
    _label: &str,
    pid: i32,
    samples: u64,
) -> Live {
    paths.ensure_run_dir().expect("run dir");
    let socket = paths.run_dir().join("live").join(format!("{pid}.sock"));
    std::fs::create_dir_all(socket.parent().expect("socket dir")).expect("socket dir");
    let listener = UnixListener::bind(&socket).expect("bind live socket");

    // A tracker is the only reason a running session appears at all.
    ryuk_storage::write_tracker(
        paths,
        &SessionTracker {
            target_pid: pid,
            // A live tracker names an observer that must actually be
            // running, or `live_trackers` (correctly) hides it and the
            // test's socket accept blocks forever.
            observer_pid: std::process::id() as i32,
            session_file: root.join("history.redb"),
            comm: "worker".to_string(),
            started_at: 1_700_000_000,
            duration_secs: None,
            live_socket: Some(socket.clone()),
            identity: ryuk_core::identity::RunIdentity::default(),
        },
    )
    .expect("write tracker");

    let (stop, waiting) = channel::<()>();
    let producer = std::thread::spawn(move || {
        // The app connects from `App::with_paths` below, and that
        // connection is already queued here, so this accept returns.
        let (mut stream, _) = listener.accept().expect("accept");
        stream
            .write_all(&ryuk_core::live::encode(&LiveMessage::Header(header(pid))))
            .expect("write header");
        for tick in 1..=samples {
            stream
                .write_all(&ryuk_core::live::encode(&LiveMessage::Samples(
                    SampleBatch::single(sample(tick)),
                )))
                .expect("write sample");
        }
        stream.flush().expect("flush");
        // Hold the stream open so a drain sees an open socket rather
        // than a finalized one.
        waiting.recv().ok();
    });

    let app = App::with_paths(paths.clone(), None, 100, false, None).expect("app");
    Live {
        app,
        socket,
        stop: Some(stop),
        producer: Some(producer),
    }
}

/// Drain the way the loop does, until `expected` observations have
/// arrived.
///
/// Waiting for a *count* rather than for the first sign of data: the
/// producer writes its header and samples in one burst, but a socket
/// read can return them split across several reads. Stopping at the
/// first change therefore made these tests depend on how the burst
/// happened to be chunked by the kernel — which is not what they are
/// about, and which failed intermittently for exactly that reason.
fn pump(app: &mut App, expected: usize) -> usize {
    for _ in 0..200 {
        let len = app
            .view
            .live
            .as_ref()
            .map_or(0, crate::live::LiveSession::len);
        if len >= expected {
            return len;
        }
        let _ = app.poll_live().expect("poll");
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
    app.view
        .live
        .as_ref()
        .map_or(0, crate::live::LiveSession::len)
}

/// Reloading mid-stream re-reads the catalog. It must not throw away a
/// feed that is still running: reconnecting blanked the chart and
/// flashed "offline" for a reconnect interval, and the observations
/// already streamed in were gone.
#[test]
fn a_reload_keeps_a_running_live_feed() {
    let mut live = live("reload", 4_242, 2);
    assert_eq!(pump(&mut live.app, 2), 2, "samples must arrive first");

    live.app.reload().expect("reload");

    assert!(live.app.client.is_some(), "the connection must survive");
    let state = live.app.view.live.as_ref().expect("live view must survive");
    assert_eq!(state.len(), 2, "streamed observations must not be lost");
    assert_eq!(state.header().expect("header").pid, 4_242);
}

/// Detach asks before it signals. The `d` key opens a confirmation naming
/// pid and comm; answering anything but `y` closes it with no signal
/// sent, and the connection survives.
#[test]
fn detach_opens_a_confirmation_not_a_signal() {
    use crate::ui_state::Overlay;

    let mut live = live("detach", 4_245, 2);
    assert_eq!(pump(&mut live.app, 2), 2);

    live.app.apply(Action::Detach).expect("ask");
    let (pid, comm) = match live.app.ui.overlay() {
        Some(Overlay::ConfirmDetach { pid, comm }) => (*pid, comm.clone()),
        other => panic!("detach must ask first, got {other:?}"),
    };
    assert_eq!(pid, 4_245);
    assert_eq!(comm, "worker");
    assert!(
        live.app.client.is_some(),
        "asking must not drop the connection"
    );

    // Anything but `y` cancels with no signal and no toast claiming one.
    let no = KeyEvent::new(KeyCode::Char('n'), KeyModifiers::NONE);
    live.app.overlay_key(&no).expect("cancel");
    assert!(live.app.ui.overlay().is_none());
    assert!(live.app.ui.fresh_toast().is_none());
    assert!(live.app.client.is_some());
}

/// Zoom re-reads the store too, and it is not a reason to lose the
/// stream either.
#[test]
fn zooming_keeps_a_running_live_feed() {
    let mut live = live("zoom", 4_243, 2);
    assert_eq!(pump(&mut live.app, 2), 2);

    live.app.apply(Action::ZoomIn).expect("zoom");

    assert!(
        live.app.client.is_some(),
        "zoom must not drop the connection"
    );
    assert_eq!(
        live.app.view.live.as_ref().expect("live").len(),
        2,
        "zoom must not discard streamed observations"
    );
}

/// A session that is not publishing must not be marked live, and the
/// view must still be usable — that is the "nothing stored, nothing
/// running" case a viewer hits between sessions.
#[test]
fn a_session_without_a_socket_is_not_live() {
    let root = std::env::temp_dir().join(format!("ryuk-app-nosock-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    let paths = StoragePaths::from_values(
        Some(root.join("data").as_os_str()),
        Some(root.join("state").as_os_str()),
        Some(root.join("config").as_os_str()),
        Some(root.as_os_str()),
    );
    paths.ensure_run_dir().expect("run dir");
    ryuk_storage::write_tracker(
        &paths,
        &SessionTracker {
            target_pid: 9,
            observer_pid: std::process::id() as i32,
            session_file: root.join("history.redb"),
            comm: "c".to_string(),
            started_at: 1,
            duration_secs: None,
            live_socket: None,
            identity: ryuk_core::identity::RunIdentity::default(),
        },
    )
    .expect("write tracker");

    let app = App::with_paths(paths, None, 100, false, None).expect("app");
    assert!(
        app.view.live.is_none(),
        "a tracker with no socket must not be shown as streaming"
    );
    assert!(app.client.is_none());
}

/// When the observer finalizes, its store is readable again and the
/// durable history replaces the live window.
#[test]
fn a_finalized_session_falls_back_to_the_store() {
    let mut live = live("final", 4_244, 1);
    assert_eq!(pump(&mut live.app, 1), 1);
    assert!(
        live.app.view.live.is_some(),
        "must be live while publishing"
    );

    // The observer goes away: the stream closes.
    live.close();
    // The next poll sees the close and reloads from the store.
    let mut changed = false;
    for _ in 0..100 {
        if live.app.poll_live().expect("poll") {
            changed = true;
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    assert!(changed, "a closed stream must be noticed");
    assert!(
        live.app.view.live.is_none(),
        "a finalized session must not stay marked live"
    );
    assert!(
        live.app.client.is_none(),
        "a closed stream must be released, not retried forever"
    );
}

/// A live run compared against a stored baseline.
///
/// The comparison is over the stretch of run time both sides
/// observed, and it says so: the live side's coverage is a fraction
/// of a life that is still growing, not a claim about the whole
/// run.
#[test]
fn a_live_run_compares_against_a_stored_baseline() {
    // A stored run with a real history, written where the catalog
    // will find it.
    let root = std::env::temp_dir().join(format!("ryuk-app-cmp-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    let paths = StoragePaths::from_values(
        Some(root.join("data").as_os_str()),
        Some(root.join("state").as_os_str()),
        Some(root.join("config").as_os_str()),
        Some(root.as_os_str()),
    );
    paths.ensure_run_dir().expect("run dir");
    let sessions = paths.sessions_dir();
    std::fs::create_dir_all(sessions).expect("sessions dir");
    let store_path = sessions.join("20260101_000000_p100_baseline.redb");
    let store = RedbStore::open(&store_path).expect("store");
    let samples: Vec<RawSample> = (0..40)
        .map(|tick| RawSample {
            timestamp: MonotonicTimestamp::from_nanos(tick * 1_000_000_000),
            tick,
            cpu_ticks: Some(1),
            rss_bytes: Some(4_096),
            pss_bytes: None,
            voluntary_ctxsw: Some(0),
            nonvoluntary_ctxsw: Some(0),
            io_read_bytes: None,
            io_write_bytes: None,
            io_rchar_bytes: None,
            io_wchar_bytes: None,
        })
        .collect();
    let mut builder = ryuk_storage::ChunkBuilder::new(16);
    for sample in &samples {
        if let Some(chunk) = builder.push(*sample) {
            store
                .store_chunk(&chunk, &ryuk_storage::RetentionPolicy::default())
                .expect("chunk");
        }
    }
    if let Some(chunk) = builder.finish() {
        store
            .store_chunk(&chunk, &ryuk_storage::RetentionPolicy::default())
            .expect("tail chunk");
    }
    store
        .store_session(&SessionMeta {
            id: 0,
            pid: 100,
            process_start_time: 1,
            comm: "baseline".to_string(),
            cmdline: "baseline".to_string(),
            // The chunks live under this boot's namespace, so the
            // record must name it — a reader scopes to the boot the
            // session names.
            boot_id: store.boot(),
            clock_ticks_per_second: Some(100),
            wall_start_secs: 1_700_000_000,
            monotonic_start_nanos: Some(0),
            wall_end_secs: 1_700_000_040,
            monotonic_end_nanos: Some(40_000_000_000),
            outcome: "finished".to_string(),
            samples: samples.len() as u64,
            dropped_samples: 0,
            scheduler: None,
            events: Vec::new(),
            events_dropped: 0,
            evidence_ranges: Vec::new(),
            chunk_format_version: ryuk_storage::CHUNK_FORMAT_VERSION,
            identity: ryuk_core::identity::RunIdentity::default(),
            environment: ryuk_core::identity::RunEnvironment::default(),
            notes: Vec::new(),
        })
        .expect("store session");
    drop(store);

    // A live session, on the same paths, publishing its own samples.
    let mut live = live_at(&paths, &root, "cmp", 4_243, 8);
    assert_eq!(pump(&mut live.app, 8), 8);

    // Pin the stored run as the baseline, then select the live one.
    let baseline_index = live
        .app
        .view
        .sessions
        .iter()
        .position(|item| item.meta.pid == 100)
        .expect("the stored run must be in the catalog");
    live.app.view.selected = baseline_index;
    live.app.apply(Action::SetBaseline).expect("pin");
    assert!(
        live.app.baseline_id.is_some(),
        "the stored run must be pinned as baseline"
    );

    let live_index = live
        .app
        .view
        .sessions
        .iter()
        .position(|item| item.meta.pid == 4_243)
        .expect("the live run must be in the catalog");
    live.app.view.selected = live_index;
    live.app
        .apply(Action::SwitchView(View::Compare))
        .expect("compare");

    let comparison = live
        .app
        .view
        .comparison
        .as_ref()
        .expect("a live run against a stored baseline must compare");
    assert_eq!(comparison.basis, crate::compare::Basis::ElapsedWindow);
    assert!(comparison.current_is_live);
    // The live side has only been watched for a few seconds, so its
    // coverage is a fraction of a life that is still growing.
    assert!(comparison.current_coverage > 0.0);
    assert!(comparison.current_coverage < 1.0);
    // The baseline is fully covered by the live side's short life.
    assert!(comparison.baseline_coverage > 0.0);

    let _ = std::fs::remove_dir_all(&root);
}
