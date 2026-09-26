//! [`RedbStore`]: the WARM history file behind the [`ChunkStore`] boundary.
//!
//! Three tables, all created at open:
//!
//! ```text
//! chunks      u64 start_nanos → envelope bytes   (one row per sealed chunk)
//! sessions    u64 id          → session JSON      (one row per finished run)
//! meta        &str            → u64               ("next_session_id", "payload_bytes")
//! ```
//!
//! Crash model (PLAN.md §7.7): redb commits are atomic — a sealed chunk
//! is either fully in the file or not in it at all. A torn write can
//! only exist *inside* a value's bytes if the file itself is corrupt,
//! and values self-verify (magic, version, length, checksum), so the
//! reader skips instead of choking. `payload_bytes` is maintained in the
//! *same* transaction as the chunk insert/delete, so the retention
//! counter can never drift from the table it measures.

use std::path::{Path, PathBuf};

use redb::{Database, DatabaseError, ReadableDatabase, ReadableTable, TableDefinition};

use ryuk_collect::monotonic_nanos;
use ryuk_core::time::MonotonicTimestamp;

use crate::chunk::StoredChunk;
use crate::disk::free_bytes;
use crate::store::{
    BaselineRecord, BaselineStore, ChunkStore, PruneOutcome, RangeRead, RetentionPolicy,
    SessionMeta, StorageError, WindowRead,
};

/// Chunk payloads keyed by first-sample monotonic nanos. Starts are
/// strictly increasing in practice (a chunk spans dozens of samples on
/// a monotonic clock), so iteration order *is* time order.
const CHUNKS: TableDefinition<u64, &[u8]> = TableDefinition::new("chunks_v1");
/// Session records keyed by store-assigned id.
const SESSIONS: TableDefinition<u64, &[u8]> = TableDefinition::new("sessions_v1");
/// Counters: next session id, envelope payload bytes currently stored.
const META: TableDefinition<&str, u64> = TableDefinition::new("meta_v1");
const BASELINES: TableDefinition<&str, &[u8]> = TableDefinition::new("baselines_v1");

/// Meta-table keys. Stringly-typed inside this module only — the table
/// itself is an implementation detail no caller ever names.
const META_NEXT_SESSION_ID: &str = "next_session_id";
const META_PAYLOAD_BYTES: &str = "payload_bytes";

/// A redb-backed [`ChunkStore`] at one file path. `Send + Sync` (redb
/// handles internal locking), so a [`crate::StorageSink`] can hold it
/// across the pipeline's threads.
#[derive(Debug)]
pub struct RedbStore {
    db: Database,
    path: PathBuf,
}

impl RedbStore {
    /// Open (creating parent directories and the file) at `path` and
    /// ensure the schema exists. A path through a directory, a missing
    /// permission, or a non-redb file all surface as [`StorageError::Open`]
    /// — the CLI treats that as a usage error before any observation runs.
    pub fn open(path: impl AsRef<Path>) -> Result<Self, StorageError> {
        let path = path.as_ref().to_path_buf();
        if let Some(parent) = path.parent()
            && !parent.as_os_str().is_empty()
        {
            std::fs::create_dir_all(parent).map_err(|e| StorageError::Open {
                path: path.display().to_string(),
                reason: format!("cannot create parent directories: {e}"),
            })?;
        }
        let db = Database::create(&path).map_err(|e| StorageError::Open {
            path: path.display().to_string(),
            reason: e.to_string(),
        })?;
        let store = Self { db, path };
        store.ensure_schema()?;
        Ok(store)
    }

    /// Open an existing store without taking a write lock.
    ///
    /// Fails with [`StorageError::Locked`] when an observer is recording
    /// into this file: redb holds an exclusive whole-file lock for a
    /// writable database, so there is nothing to read *yet*. That is a
    /// normal state during a run, and callers are expected to say "an
    /// observer is writing this" rather than "this file is broken".
    pub fn open_read_only(path: impl AsRef<Path>) -> Result<Self, StorageError> {
        let path = path.as_ref().to_path_buf();
        let db = Database::open(&path).map_err(|error| match error {
            DatabaseError::DatabaseAlreadyOpen => StorageError::Locked {
                path: path.display().to_string(),
                reason: error.to_string(),
            },
            other => StorageError::Open {
                path: path.display().to_string(),
                reason: other.to_string(),
            },
        })?;
        Ok(Self { db, path })
    }

    /// The file this store persists to (for reports and `statvfs`).
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Create the three tables if a fresh file was just made. Runs inside
    /// one write transaction; on an existing file it is a no-op commit.
    fn ensure_schema(&self) -> Result<(), StorageError> {
        let txn = self.db.begin_write().map_err(|e| StorageError::Open {
            path: self.path.display().to_string(),
            reason: format!("cannot initialize schema: {e}"),
        })?;
        {
            let _ = txn.open_table(CHUNKS).map_err(|e| StorageError::Open {
                path: self.path.display().to_string(),
                reason: format!("cannot initialize schema: {e}"),
            })?;
            let _ = txn.open_table(SESSIONS).map_err(|e| StorageError::Open {
                path: self.path.display().to_string(),
                reason: format!("cannot initialize schema: {e}"),
            })?;
            let _ = txn.open_table(META).map_err(|e| StorageError::Open {
                path: self.path.display().to_string(),
                reason: format!("cannot initialize schema: {e}"),
            })?;
            let _ = txn.open_table(BASELINES).map_err(|e| StorageError::Open {
                path: self.path.display().to_string(),
                reason: format!("cannot initialize schema: {e}"),
            })?;
        }
        txn.commit().map_err(|e| StorageError::Open {
            path: self.path.display().to_string(),
            reason: format!("cannot initialize schema: {e}"),
        })?;
        Ok(())
    }

    /// Refuse the write when free space is known and below the floor.
    fn check_space(&self, policy: &RetentionPolicy) -> Result<(), StorageError> {
        let Some(floor) = policy.min_free_bytes else {
            return Ok(());
        };
        match free_bytes(&self.path) {
            Some(free) if free < floor => Err(StorageError::LowSpace {
                available: free,
                floor,
            }),
            // Unknown free space never blocks a write.
            _ => Ok(()),
        }
    }
}

impl ChunkStore for RedbStore {
    fn store_chunk(
        &self,
        chunk: &StoredChunk,
        policy: &RetentionPolicy,
    ) -> Result<(), StorageError> {
        self.check_space(policy)?;
        let bytes = chunk.encode();
        let txn = self
            .db
            .begin_write()
            .map_err(|e| StorageError::Write(e.to_string()))?;
        {
            let mut chunks = txn
                .open_table(CHUNKS)
                .map_err(|e| StorageError::Write(e.to_string()))?;
            if chunks
                .get(&chunk.start.as_nanos())
                .map_err(|e| StorageError::Write(e.to_string()))?
                .is_some()
            {
                return Err(StorageError::DuplicateChunk(chunk.start.as_nanos()));
            }
            chunks
                .insert(&chunk.start.as_nanos(), bytes.as_slice())
                .map_err(|e| StorageError::Write(e.to_string()))?;
            let mut meta = txn
                .open_table(META)
                .map_err(|e| StorageError::Write(e.to_string()))?;
            let payload = meta
                .get(META_PAYLOAD_BYTES)
                .map_err(|e| StorageError::Write(e.to_string()))?
                .map(|v| v.value())
                .unwrap_or(0);
            meta.insert(
                META_PAYLOAD_BYTES,
                payload.saturating_add(bytes.len() as u64),
            )
            .map_err(|e| StorageError::Write(e.to_string()))?;
        }
        txn.commit()
            .map_err(|e| StorageError::Write(e.to_string()))?;
        Ok(())
    }

    fn read_range(
        &self,
        start: MonotonicTimestamp,
        end: MonotonicTimestamp,
    ) -> Result<RangeRead, StorageError> {
        let txn = self
            .db
            .begin_read()
            .map_err(|e| StorageError::Read(e.to_string()))?;
        let table = txn
            .open_table(CHUNKS)
            .map_err(|e| StorageError::Read(e.to_string()))?;
        // Chunks overlapping [start, end]: a chunk starting after `end`
        // cannot overlap, but one starting before `start` can extend into
        // it — so scan from the beginning and filter by decoded bounds.
        // (Chunk starts are minute-scale apart; the scan touches a
        // handful of envelopes per hour of history.)
        let mut read = RangeRead::default();
        let range = table
            .range::<u64>(..)
            .map_err(|e| StorageError::Read(e.to_string()))?;
        for entry in range {
            let (_key, value) = entry.map_err(|e| StorageError::Read(e.to_string()))?;
            match StoredChunk::decode(value.value()) {
                Ok(chunk) => {
                    if chunk.end < start || chunk.start > end {
                        continue;
                    }
                    read.samples.extend(
                        chunk
                            .samples
                            .iter()
                            .filter(|s| s.timestamp >= start && s.timestamp <= end)
                            .copied(),
                    );
                }
                Err(e) => {
                    tracing::warn!(error = %e, "skipping corrupt chunk; history continues");
                    read.corrupt_chunks_skipped += 1;
                }
            }
            if read.samples.last().is_some_and(|s| s.timestamp >= end) {
                // Samples arrive in time order; once the newest staged
                // sample reaches `end`, later chunks cannot contribute.
                break;
            }
        }
        Ok(read)
    }

    fn read_window(
        &self,
        start: MonotonicTimestamp,
        end: MonotonicTimestamp,
        max_samples: usize,
    ) -> Result<WindowRead, StorageError> {
        let txn = self
            .db
            .begin_read()
            .map_err(|e| StorageError::Read(e.to_string()))?;
        let table = txn
            .open_table(CHUNKS)
            .map_err(|e| StorageError::Read(e.to_string()))?;
        let mut read = WindowRead::default();
        'chunks: for entry in table
            .range::<u64>(..)
            .map_err(|e| StorageError::Read(e.to_string()))?
        {
            let (_key, value) = entry.map_err(|e| StorageError::Read(e.to_string()))?;
            match StoredChunk::decode(value.value()) {
                Ok(chunk) => {
                    if chunk.end < start || chunk.start > end {
                        continue;
                    }
                    for sample in chunk
                        .samples
                        .iter()
                        .filter(|sample| sample.timestamp >= start && sample.timestamp <= end)
                    {
                        if read.samples.len() >= max_samples {
                            read.truncated = true;
                            break 'chunks;
                        }
                        read.samples.push(*sample);
                    }
                }
                Err(e) => {
                    tracing::warn!(error = %e, "skipping corrupt chunk; history continues");
                    read.corrupt_chunks_skipped += 1;
                }
            }
            if read
                .samples
                .last()
                .is_some_and(|sample| sample.timestamp >= end)
            {
                break;
            }
        }
        Ok(read)
    }

    fn prune(&self, policy: &RetentionPolicy) -> Result<PruneOutcome, StorageError> {
        let mut outcome = PruneOutcome::default();
        if policy.max_age.is_none() && policy.max_payload_bytes.is_none() {
            return Ok(outcome);
        }
        let now = MonotonicTimestamp::from_nanos(monotonic_nanos());
        let txn = self
            .db
            .begin_write()
            .map_err(|e| StorageError::Write(e.to_string()))?;
        {
            let mut chunks = txn
                .open_table(CHUNKS)
                .map_err(|e| StorageError::Write(e.to_string()))?;
            let mut meta = txn
                .open_table(META)
                .map_err(|e| StorageError::Write(e.to_string()))?;
            let mut payload = meta
                .get(META_PAYLOAD_BYTES)
                .map_err(|e| StorageError::Write(e.to_string()))?
                .map(|v| v.value())
                .unwrap_or(0);

            // Collect-then-delete: redb cursors borrow the table, so
            // removal happens after the scan, still inside one txn.
            let mut victims: Vec<u64> = Vec::new();
            let mut bytes: u64 = payload;
            let scan = chunks
                .iter()
                .map_err(|e| StorageError::Write(e.to_string()))?;
            for entry in scan {
                let (key, value) = entry.map_err(|e| StorageError::Write(e.to_string()))?;
                let start = key.value();
                let dominated_by_age = policy.max_age.is_some_and(|max_age| {
                    // A chunk is stale when even its *newest* sample is
                    // older than the window — decode for the end bound.
                    // (Pruning runs ~once a minute; one JSON parse per
                    // chunk per pass is the documented v1 cost.)
                    StoredChunk::decode(value.value())
                        .map(|c| now.saturating_duration_since(c.end) > max_age)
                        .unwrap_or(false)
                });
                // Size pruning is oldest-first by key order: once over
                // budget, every older chunk goes until the running total
                // fits again.
                let over_budget = policy.max_payload_bytes.is_some_and(|max| bytes > max);
                if dominated_by_age || over_budget {
                    // Decode for honest accounting; a corrupt victim
                    // still frees its bytes, counted by envelope length.
                    match StoredChunk::decode(value.value()) {
                        Ok(chunk) => {
                            outcome.samples_removed += chunk.samples.len() as u64;
                            let len = chunk.encode().len() as u64;
                            outcome.bytes_reclaimed += len;
                            bytes = bytes.saturating_sub(len);
                        }
                        Err(_) => {
                            outcome.bytes_reclaimed += value.value().len() as u64;
                            bytes = bytes.saturating_sub(value.value().len() as u64);
                        }
                    }
                    outcome.chunks_removed += 1;
                    victims.push(start);
                }
            }
            for start in victims {
                chunks
                    .remove(&start)
                    .map_err(|e| StorageError::Write(e.to_string()))?;
            }
            payload = bytes;
            meta.insert(META_PAYLOAD_BYTES, payload)
                .map_err(|e| StorageError::Write(e.to_string()))?;
        }
        txn.commit()
            .map_err(|e| StorageError::Write(e.to_string()))?;
        Ok(outcome)
    }

    fn payload_bytes(&self) -> Result<u64, StorageError> {
        let txn = self
            .db
            .begin_read()
            .map_err(|e| StorageError::Read(e.to_string()))?;
        let meta = txn
            .open_table(META)
            .map_err(|e| StorageError::Read(e.to_string()))?;
        Ok(meta
            .get(META_PAYLOAD_BYTES)
            .map_err(|e| StorageError::Read(e.to_string()))?
            .map(|v| v.value())
            .unwrap_or(0))
    }

    fn store_session(&self, meta: &SessionMeta) -> Result<u64, StorageError> {
        let txn = self
            .db
            .begin_write()
            .map_err(|e| StorageError::Write(e.to_string()))?;
        let id = {
            let mut meta_table = txn
                .open_table(META)
                .map_err(|e| StorageError::Write(e.to_string()))?;
            let id = meta_table
                .get(META_NEXT_SESSION_ID)
                .map_err(|e| StorageError::Write(e.to_string()))?
                .map(|v| v.value())
                .unwrap_or(0);
            let mut record = meta.clone();
            record.id = id;
            let bytes = serde_json::to_vec(&record)
                .map_err(|e| StorageError::Write(format!("session record: {e}")))?;
            let mut sessions = txn
                .open_table(SESSIONS)
                .map_err(|e| StorageError::Write(e.to_string()))?;
            sessions
                .insert(&id, bytes.as_slice())
                .map_err(|e| StorageError::Write(e.to_string()))?;
            meta_table
                .insert(META_NEXT_SESSION_ID, id.saturating_add(1))
                .map_err(|e| StorageError::Write(e.to_string()))?;
            id
        };
        txn.commit()
            .map_err(|e| StorageError::Write(e.to_string()))?;
        Ok(id)
    }

    fn update_session(&self, id: u64, meta: &SessionMeta) -> Result<(), StorageError> {
        let txn = self
            .db
            .begin_write()
            .map_err(|e| StorageError::Write(e.to_string()))?;
        {
            let mut sessions = txn
                .open_table(SESSIONS)
                .map_err(|e| StorageError::Write(e.to_string()))?;
            let mut record = meta.clone();
            record.id = id;
            let bytes = serde_json::to_vec(&record)
                .map_err(|e| StorageError::Write(format!("session record: {e}")))?;
            sessions
                .insert(&id, bytes.as_slice())
                .map_err(|e| StorageError::Write(e.to_string()))?;
        }
        txn.commit()
            .map_err(|e| StorageError::Write(e.to_string()))?;
        Ok(())
    }

    fn load_session(&self, id: u64) -> Result<Option<SessionMeta>, StorageError> {
        let txn = self
            .db
            .begin_read()
            .map_err(|e| StorageError::Read(e.to_string()))?;
        let sessions = txn
            .open_table(SESSIONS)
            .map_err(|e| StorageError::Read(e.to_string()))?;
        let Some(entry) = sessions
            .get(&id)
            .map_err(|e| StorageError::Read(e.to_string()))?
        else {
            return Ok(None);
        };
        let meta: SessionMeta = serde_json::from_slice(entry.value())
            .map_err(|e| StorageError::Read(format!("session {id} is corrupt: {e}")))?;
        Ok(Some(meta))
    }

    fn list_sessions(&self) -> Result<Vec<SessionMeta>, StorageError> {
        let txn = self
            .db
            .begin_read()
            .map_err(|e| StorageError::Read(e.to_string()))?;
        let sessions = txn
            .open_table(SESSIONS)
            .map_err(|e| StorageError::Read(e.to_string()))?;
        let mut records = Vec::new();
        for entry in sessions
            .iter()
            .map_err(|e| StorageError::Read(e.to_string()))?
        {
            let (key, value) = entry.map_err(|e| StorageError::Read(e.to_string()))?;
            let id = key.value();
            let record: SessionMeta = serde_json::from_slice(value.value())
                .map_err(|e| StorageError::Read(format!("session {id} is corrupt: {e}")))?;
            records.push(record);
        }
        Ok(records)
    }
}

impl BaselineStore for RedbStore {
    fn store_baseline(&self, record: &BaselineRecord) -> Result<(), StorageError> {
        let txn = self
            .db
            .begin_write()
            .map_err(|e| StorageError::Write(e.to_string()))?;
        {
            let mut baselines = txn
                .open_table(BASELINES)
                .map_err(|e| StorageError::Write(e.to_string()))?;
            let bytes = serde_json::to_vec(record)
                .map_err(|e| StorageError::Write(format!("baseline record: {e}")))?;
            baselines
                .insert(record.name.as_str(), bytes.as_slice())
                .map_err(|e| StorageError::Write(e.to_string()))?;
        }
        txn.commit()
            .map_err(|e| StorageError::Write(e.to_string()))?;
        Ok(())
    }

    fn load_baseline(&self, name: &str) -> Result<Option<BaselineRecord>, StorageError> {
        let txn = self
            .db
            .begin_read()
            .map_err(|e| StorageError::Read(e.to_string()))?;
        let table = txn
            .open_table(BASELINES)
            .map_err(|e| StorageError::Read(e.to_string()))?;
        let Some(entry) = table
            .get(name)
            .map_err(|e| StorageError::Read(e.to_string()))?
        else {
            return Ok(None);
        };
        let record: BaselineRecord = serde_json::from_slice(entry.value())
            .map_err(|e| StorageError::Read(format!("baseline {name} is corrupt: {e}")))?;
        if record.name != name {
            return Err(StorageError::Read(format!(
                "baseline {name} is corrupt: record names {}",
                record.name
            )));
        }
        Ok(Some(record))
    }
}
