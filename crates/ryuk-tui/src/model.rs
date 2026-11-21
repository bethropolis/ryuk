use std::path::PathBuf;

pub use ryuk_analysis::TimelinePoint;
use ryuk_analysis::{RunSide, WindowSummary, summarize, timeline};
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
    /// The pinned baseline compared against the selected run, when one
    /// is pinned and the two have something in common to compare.
    ///
    /// `None` covers three different situations — no baseline pinned, a
    /// baseline with no comparable stretch, and a comparison not yet
    /// computed — and the panel tells them apart rather than showing an
    /// empty comparison that would read as "they agree".
    pub comparison: Option<crate::compare::Comparison>,
    /// Cross-run trend for the selected workload, when the Trend view is
    /// active. Derived from the catalog, never stored as a second truth.
    pub trend: Option<crate::trend::TrendData>,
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
    selected_id: Option<u64>,
    limit: Option<usize>,
    clock_ticks_per_second: u64,
) -> Result<LedgerView, TuiError> {
    let catalog = SessionCatalog::discover_limited(paths.sessions_dir(), DEFAULT_SESSIONS)?;
    // A tracker names the file its observer writes. That is this run's
    // identity. A PID is not: re-attaching to a long-running service, or a
    // recycled PID, must not hide the new session or relabel old finished
    // ones as live (REVIEW §3.4).
    let trackers = read_trackers(paths);
    let active_files: Vec<_> = trackers
        .iter()
        .map(|tracker| tracker.session_file.as_path())
        .collect();
    let mut sessions = catalog
        .sessions()
        .iter()
        .map(|session| {
            let live = active_files.contains(&session.path.as_path());
            let socket = live.then(|| live_socket(paths, session.meta.pid));
            let socket = socket.filter(|socket| socket.exists());
            SessionListItem {
                path: session.path.clone(),
                meta: session.meta.clone(),
                live,
                live_socket: socket,
            }
        })
        .collect::<Vec<_>>();

    // A running session has no store record yet — the record is written at
    // finalize, and the store is locked until then — so the catalog cannot
    // see it. Trackers are the only index of what is running *now*, which is
    // exactly what a live view needs to show.
    for tracker in trackers {
        if catalog
            .sessions()
            .iter()
            .any(|session| session.path == tracker.session_file)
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
    let selected = match selected_id {
        Some(id) => sessions
            .iter()
            .position(|item| item.meta.id == id)
            .ok_or_else(|| TuiError::Unavailable(format!("session {id} was not found")))?,
        None => selected.unwrap_or(0).min(sessions.len() - 1),
    };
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
            comparison: None,
            trend: None,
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
    let hz = item.meta.recording_hz().unwrap_or(clock_ticks_per_second);
    let mut points = timeline(&read.samples, hz);
    let mut summary = summarize(&read.samples, hz);
    clear_unrecorded_cpu(&item.meta, &mut points, &mut summary);
    Ok(LedgerView {
        sessions,
        selected,
        focus: Focus::Sessions,
        points,
        summary,
        scheduler,
        truncated: read.truncated,
        corrupt_chunks_skipped: read.corrupt_chunks_skipped,
        issues: catalog.issues().len(),
        active_store_path,
        live: None,
        comparison: None,
        trend: None,
    })
}

/// CPU evidence from a stored run must use the recorder's `CLK_TCK`. When
/// an older record lacks it, clear derived CPU rather than let the
/// reader's tick rate masquerade as a measurement (REVIEW §5.5).
fn clear_unrecorded_cpu(
    session: &SessionMeta,
    points: &mut [TimelinePoint],
    summary: &mut WindowSummary,
) {
    if session.recording_hz().is_none() {
        for point in points.iter_mut() {
            point.cpu_percent = None;
        }
        summary.cpu = None;
    }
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
        // No ticks have been captured yet; the finalized record carries it.
        clock_ticks_per_second: None,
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
        evidence_ranges: Vec::new(),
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
    let mut next = load_ledger(paths, Some(selected), None, limit, clock_ticks_per_second)?;
    next.focus = focus;
    Ok(next)
}

/// Note offsets to point indices, sorted and deduplicated.
///
/// Notes address seconds from the run's start; charts address point
/// indices. Each offset maps to its nearest observed point — never an
/// interpolation — and interval notes mark both ends. Shared by the chart
/// markers and note jumping, so the dots and the jumps cannot disagree.
pub fn note_point_indices(
    notes: &[ryuk_storage::SessionNote],
    points: &[TimelinePoint],
) -> Vec<usize> {
    if notes.is_empty() || points.is_empty() {
        return Vec::new();
    }
    let mut indices: Vec<usize> = notes
        .iter()
        .flat_map(|note| {
            let mut offsets = vec![note.start_offset_secs];
            if let Some(end) = note.end_offset_secs
                && end > note.start_offset_secs
            {
                offsets.push(end);
            }
            offsets
        })
        .map(|offset| nearest_point(points, offset))
        .collect();
    indices.sort_unstable();
    indices.dedup();
    indices
}

/// The next note index from the cursor, wrapping around the run. Forward
/// from nothing starts at the first note; backward from nothing at the
/// last. `None` only when there are no notes — never a silent stay.
pub fn next_note_index(indices: &[usize], cursor: Option<usize>, forward: bool) -> Option<usize> {
    if indices.is_empty() {
        return None;
    }
    match cursor {
        None => Some(if forward {
            indices[0]
        } else {
            indices[indices.len() - 1]
        }),
        Some(cursor) => {
            if forward {
                indices
                    .iter()
                    .find(|index| **index > cursor)
                    .or(Some(&indices[0]))
                    .copied()
            } else {
                indices
                    .iter()
                    .rev()
                    .find(|index| **index < cursor)
                    .or(Some(&indices[indices.len() - 1]))
                    .copied()
            }
        }
    }
}

/// Full point history for one stored session, for cross-run comparison.
///
/// The ledger view loads a bounded window; divergence needs whole-run
/// shape, so this reads the full range. Boundedness lives downstream:
/// detection strides to a capped point count before bucketing, so a long
/// history costs a transient read, not a resident copy.
pub fn points_for_item(
    item: &SessionListItem,
    clock_ticks_per_second: u64,
) -> Result<Vec<TimelinePoint>, TuiError> {
    let start = item.meta.monotonic_start_nanos.ok_or_else(|| {
        TuiError::Unavailable("baseline must be a finalized, stored run".to_string())
    })?;
    let end = item.meta.monotonic_end_nanos.unwrap_or(u64::MAX);
    let store = RedbStore::open_read_only_for_boot(&item.path, item.meta.boot_id.as_ref())?;
    let read = store.read_range(
        MonotonicTimestamp::from_nanos(start),
        MonotonicTimestamp::from_nanos(end),
    )?;
    let hz = item.meta.recording_hz().unwrap_or(clock_ticks_per_second);
    let mut points = timeline(&read.samples, hz);
    if item.meta.recording_hz().is_none() {
        for point in points.iter_mut() {
            point.cpu_percent = None;
        }
    }
    Ok(points)
}

/// One stored run, measured from its own attach point.
///
/// The origin is what makes two runs comparable: each side's elapsed
/// time is counted from when *that* run started, so the two never have
/// to share a clock. A live run and a stored run from another boot are
/// then comparable on the same axis — "how far into the run was this".
pub fn side_for_item(
    item: &SessionListItem,
    clock_ticks_per_second: u64,
) -> Result<RunSide, TuiError> {
    let origin = item.meta.monotonic_start_nanos.ok_or_else(|| {
        TuiError::Unavailable("a comparison side must be a finalized, stored run".to_string())
    })?;
    let points = points_for_item(item, clock_ticks_per_second)?;
    Ok(RunSide::new(points, origin))
}

/// Nearest point to an offset in seconds. Points are in capture order, so/// a partition finds the first point at or past the offset; ties and
/// overshoots clamp to the ends rather than inventing positions.
fn nearest_point(points: &[TimelinePoint], offset_secs: f64) -> usize {
    let nanos = (offset_secs.max(0.0) * 1_000_000_000.0) as u64;
    let at = points.partition_point(|point| point.elapsed_nanos < nanos);
    if at >= points.len() {
        return points.len() - 1;
    }
    if at > 0 {
        let before = points[at - 1].elapsed_nanos;
        let after = points[at].elapsed_nanos;
        if nanos.saturating_sub(before) < after.saturating_sub(nanos) {
            return at - 1;
        }
    }
    at
}
