//! Cross-run trend data for the TUI.
//!
//! A trend is a view over *history*, so it is built from the catalog
//! rather than from one loaded session. CPU and RSS need samples; each run
//! carries the path of its own store file, because `run` and `attach` write
//! one file per session. When a run has no sample coverage the column stays
//! absent and the panel says so rather than drawing an empty chart that
//! reads as "no change" (AGENTS.md §3.5).

use std::path::{Path, PathBuf};

use ryuk_storage::{ChunkStore, RedbStore, SessionMeta};

/// One run in a trend, oldest first.
#[derive(Debug, Clone)]
pub struct TrendRow {
    pub label: String,
    pub version: Option<String>,
    pub started: u64,
    /// Mean CPU percent over a bounded read of the run.
    pub cpu: Option<f64>,
    /// Last RSS observed in that read.
    pub rss: Option<u64>,
    /// Recorded wakeup total, from the scheduler summary.
    pub wakeups: Option<u64>,
    /// Recorded scheduler P99, from the scheduler summary.
    pub p99: Option<u64>,
    /// Relative shift from the previous run above the change threshold.
    pub change_point: bool,
}

/// The trend of one workload over time.
#[derive(Debug, Clone)]
pub struct TrendData {
    pub program: String,
    pub rows: Vec<TrendRow>,
    /// False when none of the shown runs had readable samples, so
    /// sample-derived columns could not be read at all.
    pub samples_available: bool,
}

/// Relative shift used to mark a change point, matching `ryuk trend`.
const CHANGE_THRESHOLD: f64 = 0.20;

fn change(previous: Option<f64>, now: Option<f64>) -> f64 {
    match (previous, now) {
        (Some(p), Some(n)) if p.abs() > f64::EPSILON => ((n - p).abs() / p.abs()).min(1.0),
        _ => 0.0,
    }
}

/// Build a trend for `program` from `sessions`, applying the same
/// chronological order and change-point rule as the CLI command.
///
/// Each entry is a session and the store file that holds its samples.
/// A missing or unreadable file leaves that row's sample columns absent;
/// no value is invented.
pub fn build_trend(
    program: &str,
    sessions: &[(PathBuf, SessionMeta)],
    max_runs: usize,
) -> TrendData {
    let mut selected: Vec<&(PathBuf, SessionMeta)> = sessions
        .iter()
        .filter(|(_, session)| {
            session
                .label()
                .to_lowercase()
                .contains(&program.to_lowercase())
        })
        .collect();
    selected.sort_by_key(|(_, session)| session.wall_start_secs);
    if selected.len() > max_runs {
        let split = selected.len() - max_runs;
        selected = selected.split_off(split);
    }

    let mut rows = Vec::with_capacity(selected.len());
    let mut previous_cpu = None;
    let mut previous_rss = None;
    for (path, session) in selected {
        let (cpu, rss) = read_metrics(path, session);
        let shift = change(previous_cpu, cpu).max(change(
            previous_rss.map(|rss| rss as f64),
            rss.map(|rss| rss as f64),
        ));
        rows.push(TrendRow {
            label: session.label(),
            version: session
                .identity
                .program_version
                .as_ref()
                .map(|version| version.value.clone()),
            started: session.wall_start_secs,
            cpu,
            rss,
            wakeups: session
                .scheduler
                .as_ref()
                .map(|scheduler| scheduler.wakeups),
            p99: session
                .scheduler
                .as_ref()
                .and_then(|scheduler| scheduler.p99_nanos),
            change_point: shift > CHANGE_THRESHOLD,
        });
        previous_cpu = cpu;
        previous_rss = rss;
    }
    let samples_available = rows
        .iter()
        .any(|row| row.cpu.is_some() || row.rss.is_some());
    TrendData {
        program: program.to_string(),
        rows,
        samples_available,
    }
}

/// Read a bounded window of samples for one run. A trend is a glance at
/// many runs, so it must not retain whole histories (AGENTS.md §12).
/// No boot scoping here would read another boot's chunks on this boot's
/// clock, so it is applied from the session record.
fn read_metrics(path: &Path, session: &SessionMeta) -> (Option<f64>, Option<u64>) {
    let (Some(start), Some(end)) = (session.monotonic_start_nanos, session.monotonic_end_nanos)
    else {
        return (None, None);
    };
    let Ok(backend) = RedbStore::open_read_only(path) else {
        return (None, None);
    };
    let Some(hz) = session.recording_hz() else {
        // An old record cannot have CPU% recomputed with the viewer's tick
        // rate. RSS remains available from the same raw window.
        backend.scope_to_boot(session.boot_id.as_ref());
        let read = backend.read_window(
            ryuk_core::time::MonotonicTimestamp::from_nanos(start),
            ryuk_core::time::MonotonicTimestamp::from_nanos(end),
            256,
        );
        let rss = read.ok().and_then(|read| {
            read.samples
                .iter()
                .filter_map(|sample| sample.rss_bytes)
                .next_back()
        });
        return (None, rss);
    };
    backend.scope_to_boot(session.boot_id.as_ref());
    let Ok(read) = backend.read_window(
        ryuk_core::time::MonotonicTimestamp::from_nanos(start),
        ryuk_core::time::MonotonicTimestamp::from_nanos(end),
        256,
    ) else {
        return (None, None);
    };
    let summary = ryuk_analysis::summarize(&read.samples, hz);
    (
        summary.cpu.and_then(|cpu| cpu.mean_percent),
        summary.memory.rss.map(|rss| rss.last_bytes),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use ryuk_core::identity::RunIdentity;

    fn session(label: &str, started: u64) -> (PathBuf, SessionMeta) {
        let mut meta = SessionMeta::provisional(1, 1, label, label, None, started, 0);
        meta.identity = RunIdentity::from_comm(label);
        meta.monotonic_start_nanos = Some(0);
        meta.monotonic_end_nanos = Some(1_000_000_000);
        (
            PathBuf::from("/tmp/ryuk-trend-test-no-such-store.redb"),
            meta,
        )
    }

    #[test]
    fn without_readable_samples_the_columns_are_absent() {
        let sessions = vec![session("worker", 100), session("worker", 200)];
        let trend = build_trend("worker", &sessions, 20);
        assert!(!trend.samples_available);
        assert!(
            trend
                .rows
                .iter()
                .all(|row| row.cpu.is_none() && row.rss.is_none())
        );
        assert!(trend.rows.iter().all(|row| !row.change_point));
    }

    #[test]
    fn trend_is_chronological_and_bounded() {
        let sessions = vec![
            session("worker", 300),
            session("other", 400),
            session("worker", 100),
            session("worker", 200),
        ];
        let trend = build_trend("worker", &sessions, 2);
        assert_eq!(trend.rows.len(), 2);
        assert_eq!(trend.rows[0].started, 200);
        assert_eq!(trend.rows[1].started, 300);
        assert_eq!(trend.program, "worker");
    }
}
