use ryuk_core::time::MonotonicTimestamp;
use ryuk_storage::{ChunkStore, SessionMeta, StorageError};

use crate::range::wall_range_to_monotonic;
use crate::summary::{WindowSummary, summarize};

#[derive(Debug, Clone, PartialEq)]
pub struct RangeAnalysis {
    pub summary: WindowSummary,
    pub corrupt_chunks_skipped: u64,
}

pub fn summarize_range<S: ChunkStore>(
    store: &S,
    start: MonotonicTimestamp,
    end: MonotonicTimestamp,
    clock_ticks_per_second: u64,
) -> Result<RangeAnalysis, StorageError> {
    let read = store.read_range(start, end)?;
    Ok(RangeAnalysis {
        summary: summarize(&read.samples, clock_ticks_per_second),
        corrupt_chunks_skipped: read.corrupt_chunks_skipped,
    })
}

/// Summarize a stored session over its own recorded range.
///
/// `None` means the session has no monotonic anchors. The caller supplies
/// the tick rate (the recorded one, never the reader's); a missing rate is
/// the caller's absence to report, because some analyses can still offer
/// RSS without it.
pub fn summarize_session<S: ChunkStore>(
    store: &S,
    session: &SessionMeta,
    clock_ticks_per_second: u64,
) -> Result<Option<RangeAnalysis>, StorageError> {
    let Some((start, end)) = session.recorded_range() else {
        return Ok(None);
    };
    summarize_range(store, start, end, clock_ticks_per_second).map(Some)
}

pub fn summarize_wall_range<S: ChunkStore>(
    store: &S,
    session: &SessionMeta,
    wall_start_secs: u64,
    wall_end_secs: u64,
    clock_ticks_per_second: u64,
) -> Result<Option<RangeAnalysis>, StorageError> {
    let Some((start, end)) = wall_range_to_monotonic(session, wall_start_secs, wall_end_secs)
    else {
        return Ok(None);
    };
    summarize_range(store, start, end, clock_ticks_per_second).map(Some)
}

#[cfg(test)]
mod tests {
    use super::*;
    use ryuk_core::sample::RawSample;
    use ryuk_storage::{CHUNK_FORMAT_VERSION, RedbStore, RetentionPolicy, SessionMeta};

    fn sample(nanos: u64, cpu: u64, rss: u64) -> RawSample {
        RawSample {
            timestamp: MonotonicTimestamp::from_nanos(nanos),
            tick: 0,
            cpu_ticks: Some(cpu),
            rss_bytes: Some(rss),
            pss_bytes: None,
            voluntary_ctxsw: Some(0),
            nonvoluntary_ctxsw: Some(0),
            io_read_bytes: None,
            io_write_bytes: None,
            io_rchar_bytes: None,
            io_wchar_bytes: None,
        }
    }

    #[test]
    fn seeded_history_analyses_arbitrary_ranges_without_a_target() {
        let path = std::env::temp_dir().join(format!("ryuk-history-{}.redb", std::process::id()));
        let _ = std::fs::remove_file(&path);
        let store = RedbStore::open(&path).expect("open");
        let chunk = ryuk_storage::StoredChunk::new(vec![
            sample(0, 0, 100),
            sample(1_000_000_000, 100, 150),
            sample(2_000_000_000, 200, 200),
        ]);
        store
            .store_chunk(&chunk, &RetentionPolicy::default())
            .expect("seed");

        let range = summarize_range(
            &store,
            MonotonicTimestamp::from_nanos(1_000_000_000),
            MonotonicTimestamp::from_nanos(2_000_000_000),
            100,
        )
        .expect("range");
        assert_eq!(range.summary.samples, 2);
        assert_eq!(range.summary.cpu.expect("cpu").mean_percent, Some(100.0));
        assert_eq!(range.corrupt_chunks_skipped, 0);

        let session = SessionMeta {
            id: 0,
            pid: 1,
            process_start_time: 2,
            comm: "worker".to_string(),
            cmdline: "worker".to_string(),
            wall_start_secs: 1_000,
            boot_id: None,
            clock_ticks_per_second: Some(100),
            monotonic_start_nanos: Some(0),
            wall_end_secs: 1_002,
            monotonic_end_nanos: Some(2_000_000_000),
            outcome: "finished".to_string(),
            samples: 3,
            dropped_samples: 0,
            scheduler: None,
            events: Vec::new(),
            events_dropped: 0,
            evidence_ranges: Vec::new(),
            chunk_format_version: CHUNK_FORMAT_VERSION,
            environment: ryuk_core::identity::RunEnvironment::default(),
            identity: ryuk_core::identity::RunIdentity::default(),
            notes: Vec::new(),
        };
        let wall = summarize_wall_range(&store, &session, 1_000, 1_002, 100)
            .expect("wall range")
            .expect("anchor");
        assert_eq!(wall.summary.samples, 3);
        assert_eq!(wall.summary.memory.rss.expect("rss").last_bytes, 200);

        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn old_session_without_anchor_does_not_query_or_invent_history() {
        let path =
            std::env::temp_dir().join(format!("ryuk-history-old-{}.redb", std::process::id()));
        let _ = std::fs::remove_file(&path);
        let store = RedbStore::open(&path).expect("open");
        let session = SessionMeta {
            id: 0,
            pid: 1,
            process_start_time: 2,
            comm: "worker".to_string(),
            cmdline: "worker".to_string(),
            wall_start_secs: 1_000,
            boot_id: None,
            clock_ticks_per_second: Some(100),
            monotonic_start_nanos: None,
            wall_end_secs: 1_002,
            monotonic_end_nanos: None,
            outcome: "finished".to_string(),
            samples: 0,
            dropped_samples: 0,
            scheduler: None,
            events: Vec::new(),
            events_dropped: 0,
            evidence_ranges: Vec::new(),
            chunk_format_version: CHUNK_FORMAT_VERSION,
            environment: ryuk_core::identity::RunEnvironment::default(),
            identity: ryuk_core::identity::RunIdentity::default(),
            notes: Vec::new(),
        };
        assert!(
            summarize_wall_range(&store, &session, 1_000, 1_002, 100)
                .expect("query")
                .is_none()
        );
        let _ = std::fs::remove_file(path);
    }
}
