use std::path::PathBuf;

use ryuk_analysis::{TimelinePoint, WindowSummary, summarize, timeline};
use ryuk_core::time::MonotonicTimestamp;
use ryuk_storage::{
    ChunkStore, RedbStore, SchedulerSummary, SessionCatalog, SessionMeta, StoragePaths,
};

use crate::error::TuiError;

pub const DEFAULT_POINTS: usize = 120;
pub const MAX_POINTS: usize = 1_000;
pub const DEFAULT_SESSIONS: usize = 2_000;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionListItem {
    pub path: PathBuf,
    pub meta: SessionMeta,
    pub live: bool,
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
    let sessions = catalog
        .sessions()
        .iter()
        .map(|session| SessionListItem {
            path: session.path.clone(),
            meta: session.meta.clone(),
            live: paths
                .run_dir()
                .join(format!("{}.pid", session.meta.pid))
                .exists(),
        })
        .collect::<Vec<_>>();
    if sessions.is_empty() {
        return Err(TuiError::Unavailable(
            "no session files found in the XDG sessions directory".to_string(),
        ));
    }
    let selected = selected.unwrap_or(0).min(sessions.len() - 1);
    let item = &sessions[selected];
    let scheduler = item.meta.scheduler.clone();
    let active_store_path = item.path.clone();
    let store = RedbStore::open_read_only(&item.path)?;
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
    })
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
