use std::path::PathBuf;

use ryuk_analysis::{TimelinePoint, WindowSummary, summarize, timeline};
use ryuk_core::time::MonotonicTimestamp;
use ryuk_storage::{
    CHUNK_FORMAT_VERSION, ChunkStore, RedbStore, SchedulerSummary, SessionCatalog, SessionMeta,
    SessionTracker, StoragePaths, live_socket, read_trackers,
};

use crate::error::TuiError;

pub const DEFAULT_POINTS: usize = 120;
pub const MAX_POINTS: usize = 1_000;
pub const DEFAULT_SESSIONS: usize = 2_000;

#[derive(Debug, Clone, PartialEq)]
pub struct SessionListItem {
    pub path: PathBuf,
    pub meta: SessionMeta,
    /// An observer is attached to this target right now.
    pub live: bool,
    /// The live socket this session publishes to, when one exists.
    ///
    /// `None` for a stored session, and also for a live observer started
    /// with streaming off: both mean "there is nothing to connect to", and
    /// neither is an error.
    pub live_socket: Option<PathBuf>,
}

#[derive(Debug, Clone)]
pub struct LedgerView {
    pub sessions: Vec<SessionListItem>,
    pub selected: usize,
    pub focus: Focus,
    pub points: Vec<TimelinePoint>,
    pub summary: WindowSummary,
    pub scheduler: Option<SchedulerSummary>,
    pub truncated: bool,
    pub corrupt_chunks_skipped: u64,
    pub issues: usize,
    pub active_store_path: PathBuf,
    /// Live state for the selected session, once one is connected. `None`
    /// while viewing stored history.
    pub live: Option<crate::live::LiveSession>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Focus {
    Sessions,
    Timeline,
    Evidence,
}

impl Focus {
    pub fn next(self) -> Self {
        match self {
            Self::Sessions => Self::Timeline,
            Self::Timeline => Self::Evidence,
            Self::Evidence => Self::Sessions,
        }
    }
}

pub fn load_ledger(
    paths: &StoragePaths,
    selected: Option<usize>,
    limit: Option<usize>,
    clock_ticks_per_second: u64,
) -> Result<LedgerView, TuiError> {
    let catalog = SessionCatalog::discover_limited(paths.sessions_dir(), DEFAULT_SESSIONS)?;
    let mut sessions = catalog
        .sessions()
        .iter()
        .map(|session| {
            let socket = live_socket(paths, session.meta.pid);
            let socket = socket.exists().then_some(socket);
            SessionListItem {
                path: session.path.clone(),
                meta: session.meta.clone(),
                live: paths
                    .run_dir()
                    .join(format!("{}.pid", session.meta.pid))
                    .exists(),
                live_socket: socket,
            }
        })
        .collect::<Vec<_>>();

    // A running session has no store record yet — the record is written at
    // finalize, and the store is locked until then — so the catalog cannot
    // see it. Trackers are the only index of what is running *now*, which is
    // exactly what a live view needs to show.
    for tracker in read_trackers(paths) {
        if sessions
            .iter()
            .any(|session| session.meta.pid == tracker.target_pid)
        {
            continue;
        }
        let socket = tracker
            .live_socket
            .clone()
            .or_else(|| Some(live_socket(paths, tracker.target_pid)))
            .filter(|socket| socket.exists());
        sessions.push(SessionListItem {
            path: tracker.session_file.clone(),
            meta: provisional_meta(&tracker),
            live: true,
            live_socket: socket,
        });
    }
    // Newest first, so a session that just started leads the list.
    sessions.sort_by(|left, right| {
        right
            .meta
            .wall_start_secs
            .cmp(&left.meta.wall_start_secs)
            .then_with(|| right.path.cmp(&left.path))
    });

    if sessions.is_empty() {
        return Err(TuiError::Unavailable(
            "no sessions found: nothing recorded yet, and no observer is running".to_string(),
        ));
    }
    let selected = selected.unwrap_or(0).min(sessions.len() - 1);
    let item = &sessions[selected];
    let scheduler = item.meta.scheduler.clone();
    let active_store_path = item.path.clone();

    // A live session's store is locked and holds no record, so there is
    // nothing to read: the view starts empty and fills from the socket.
    if item.meta.monotonic_start_nanos.is_none() {
        return Ok(LedgerView {
            sessions,
            selected,
            focus: Focus::Sessions,
            points: Vec::new(),
            summary: summarize(&[], clock_ticks_per_second),
            scheduler: None,
            truncated: false,
            corrupt_chunks_skipped: 0,
            issues: catalog.issues().len(),
            active_store_path,
            live: None,
        });
    }

    // Scoped to the session's own boot: the file may hold sessions from
    // several reboots, and this view is one of them.
    let store = RedbStore::open_read_only_for_boot(&item.path, item.meta.boot_id.as_ref())?;
    let start = item.meta.monotonic_start_nanos.ok_or_else(|| {
        TuiError::Unavailable(format!("session {} has no monotonic start", item.meta.id))
    })?;
    let end = item.meta.monotonic_end_nanos.unwrap_or(u64::MAX);
    let limit = limit.unwrap_or(DEFAULT_POINTS).clamp(1, MAX_POINTS);
    let read = store.read_window(
        MonotonicTimestamp::from_nanos(start),
        MonotonicTimestamp::from_nanos(end),
        limit,
    )?;
    Ok(LedgerView {
        sessions,
        selected,
        focus: Focus::Sessions,
        points: timeline(&read.samples, clock_ticks_per_second),
        summary: summarize(&read.samples, clock_ticks_per_second),
        scheduler,
        truncated: read.truncated,
        corrupt_chunks_skipped: read.corrupt_chunks_skipped,
        issues: catalog.issues().len(),
        active_store_path,
        live: None,
    })
}

/// The stand-in record for a session that is still recording.
///
/// Everything the stored record would say is unknown until finalize, and
/// this says so rather than guessing: no monotonic start (which is what
/// tells the loader "do not read a store"), no end, and an outcome that
/// names the state it is actually in.
fn provisional_meta(tracker: &SessionTracker) -> SessionMeta {
    SessionMeta {
        id: 0,
        pid: tracker.target_pid,
        process_start_time: 0,
        comm: tracker.comm.clone(),
        cmdline: String::new(),
        // A session still recording has no stored record to copy a boot
        // from; the value is what makes the absence explicit rather than a
        // silent default.
        boot_id: None,
        wall_start_secs: tracker.started_at,
        monotonic_start_nanos: None,
        wall_end_secs: tracker.started_at,
        monotonic_end_nanos: None,
        outcome: "recording".to_string(),
        samples: 0,
        dropped_samples: 0,
        scheduler: None,
        events: Vec::new(),
        events_dropped: 0,
        chunk_format_version: CHUNK_FORMAT_VERSION,
        environment: ryuk_core::identity::RunEnvironment::default(),
        // The tracker's identity preview names the run the way the stored
        // record will; a pre-identity tracker falls back to the process,
        // never to an invented name. Same rule as `ryuk list`.
        identity: if tracker.identity.is_anonymous() {
            ryuk_core::identity::RunIdentity::from_comm(&tracker.comm)
        } else {
            tracker.identity.clone()
        },
        notes: Vec::new(),
    }
}

pub fn reload_selected(
    paths: &StoragePaths,
    selected: usize,
    focus: Focus,
    limit: Option<usize>,
    clock_ticks_per_second: u64,
) -> Result<LedgerView, TuiError> {
    let mut next = load_ledger(paths, Some(selected), limit, clock_ticks_per_second)?;
    next.focus = focus;
    Ok(next)
}
