//! ryuk's persistent history: chunked observations with retention.
//!
//! The dependency direction flows inward (PLAN.md §3): this crate turns
//! the observation stream into durable, bounded, queryable history. It
//! depends on `ryuk-core` (domain types, the observation sink seam)
//! and `ryuk-collect` (clocks) — never on the runtime or the CLI, and
//! the profiler's model never names the database.
//!
//! Layout (PLAN.md §7):
//!
//! ```text
//! HOT     ChunkBuilder          in-memory open chunk (this process)
//!         │
//!         ▼ seals every N samples
//! WARM    RedbStore             versioned, checksummed chunks +
//!                               session records, retention-pruned
//!         │
//!         ▼ (future: downsampling)
//! COLD    downsampled summaries — same envelope, newer version
//! ```
//!
//! `redb` is the current WARM implementation behind the [`ChunkStore`]
//! boundary — transactions give crash safety nearly free, and range
//! scans give time-range reads. Nothing outside this crate may assume
//! redb: the day it stops fitting, only this crate changes.

pub mod catalog;
pub mod chunk;
pub mod disk;
pub mod error;
pub mod paths;
pub mod redb_store;
pub mod scheduler_summary;
pub mod session;
pub mod sink;
pub mod store;
pub mod tracker;

pub use catalog::{
    ActiveWriter, CatalogIssue, DEFAULT_CATALOG_LIMIT, SessionCatalog, SessionFileRetention,
    SessionPruneOutcome, SessionRef, prune_session_files,
};
pub use chunk::{CHUNK_FORMAT_VERSION, ChunkBuilder, ChunkDecodeError, StoredChunk};
pub use paths::{StoragePaths, live_socket, session_file, session_filename};
pub use redb_store::RedbStore;
pub use sink::{DEFAULT_CHUNK_CAPACITY, SinkSummary, StorageSink};
pub use store::{
    BaselineRecord, BaselineStore, ChunkStore, EvidenceRangeRecord, PruneOutcome, RangeRead,
    RetentionPolicy, SchedulerSummary, SchedulerThreadSummary, SessionEventRecord, SessionMeta,
    SessionNote, StorageError, WindowRead,
};
pub use tracker::{
    SessionTracker, live_trackers, read_tracker, read_trackers, remove_owned_tracker, tracker_path,
    write_tracker,
};
