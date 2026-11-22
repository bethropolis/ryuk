//! RedbStore against real files: round trips, reopen survival, retention,
//! corruption skipping, session records, and the session → pipeline →
//! storage end-to-end proof.
//!
//! Time is accelerated throughout (PLAN.md §14): synthetic samples carry
//! arbitrary monotonic timestamps, so multi-hour-equivalent histories
//! store in milliseconds without sleeping.

use std::path::PathBuf;
pub use std::time::{Duration, UNIX_EPOCH};

pub use ryuk_core::sample::RawSample;
pub use ryuk_core::time::MonotonicTimestamp;
pub use ryuk_storage::{
    CHUNK_FORMAT_VERSION, ChunkBuilder, ChunkStore, RedbStore, RetentionPolicy, SessionCatalog,
    SessionFileRetention, SessionMeta, StorageSink, StoredChunk, prune_session_files,
};

/// A unique scratch DB per test: parallel tests must never share a file.
pub fn scratch_db(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("ryuk-store-test-{}-{}", std::process::id(), name));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("create scratch dir");
    dir.join("history.redb")
}

pub fn sample_at(tick: u64, nanos: u64) -> RawSample {
    RawSample {
        timestamp: MonotonicTimestamp::from_nanos(nanos),
        tick,
        cpu_ticks: Some(tick * 10),
        rss_bytes: Some(1 << 20),
        pss_bytes: None,
        voluntary_ctxsw: Some(tick),
        nonvoluntary_ctxsw: Some(0),
        io_read_bytes: None,
        io_write_bytes: None,
        io_rchar_bytes: None,
        io_wchar_bytes: None,
    }
}

pub fn no_limits() -> RetentionPolicy {
    RetentionPolicy::default()
}

pub fn store_three_chunks(path: &std::path::Path) -> RedbStore {
    let store = RedbStore::open(path).expect("open scratch store");
    let mut builder = ChunkBuilder::new(3);
    // 9 samples, 1 s apart, sealing into 3 chunks of 3.
    for tick in 0..9u64 {
        if let Some(chunk) = builder.push(sample_at(tick, tick * 1_000_000_000)) {
            store
                .store_chunk(&chunk, &no_limits())
                .expect("store chunk");
        }
    }
    assert!(builder.finish().is_none(), "9 samples seal exactly");
    store
}
