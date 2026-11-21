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
use std::sync::RwLock;

use redb::{Database, DatabaseError, ReadableDatabase, ReadableTable, TableDefinition};

use ryuk_collect::monotonic_nanos;
use ryuk_core::time::MonotonicTimestamp;

use crate::chunk::StoredChunk;
use crate::disk::free_bytes;
use ryuk_collect::current_boot_id;
use ryuk_core::time::BootId;

use crate::store::{
    BaselineRecord, BaselineStore, ChunkStore, PruneOutcome, RangeRead, RetentionPolicy,
    SessionMeta, StorageError, WindowRead,
};

/// Chunk payloads keyed by first-sample monotonic nanos.
///
/// **Pre-namespacing layout.** Kept readable so history written before boot
/// identity existed is not lost, but nothing writes here any more: its key
/// carries no boot, so two sessions from different boots can collide on it.
/// See [`CHUNKS_V2`] and [`ChunkScope`].
const CHUNKS: TableDefinition<u64, &[u8]> = TableDefinition::new("chunks_v1");
/// Chunk payloads keyed by `(boot id, first-sample monotonic nanos)`.
///
/// The boot id is what makes the key unique across reboots: monotonic
/// readings restart at zero, so without it a chunk written 5s into one boot
/// and a chunk written 5s into the next collide, the second is rejected as a
/// duplicate, and a range read spans both. Within a boot, starts are
/// strictly increasing, so iteration order is still time order.
const CHUNKS_V2: TableDefinition<(&str, u64), &[u8]> = TableDefinition::new("chunks_v2");
/// Session records keyed by store-assigned id.
const SESSIONS: TableDefinition<u64, &[u8]> = TableDefinition::new("sessions_v1");
/// Counters: next session id, envelope payload bytes currently stored.
const META: TableDefinition<&str, u64> = TableDefinition::new("meta_v1");
const BASELINES: TableDefinition<&str, &[u8]> = TableDefinition::new("baselines_v1");

/// Meta-table keys. Stringly-typed inside this module only — the table
/// itself is an implementation detail no caller ever names.
const META_NEXT_SESSION_ID: &str = "next_session_id";
/// Legacy, boot-agnostic payload counter for `chunks_v1`.
const META_PAYLOAD_BYTES: &str = "payload_bytes";
/// Per-boot payload counters for the namespaced `chunks_v2` layout.
///
/// The old shared `payload_bytes_v2` key is deliberately never read: a value
/// accumulated across boots cannot be attributed to one of them, so using
/// it as this boot's total would invent a measurement (AGENTS.md §3.5).
/// Chunks written before this key existed are therefore not counted against
/// a boot's budget — an honest unknown, not a fabricated byte count.
const META_PAYLOAD_BYTES_V3_PREFIX: &str = "payload_bytes_v3:";

/// A redb-backed [`ChunkStore`] at one file path. `Send + Sync` (redb
/// handles internal locking), so a [`crate::StorageSink`] can hold it
/// across the pipeline's threads.
/// Which chunk generation a handle reads and writes.
///
/// A handle is always scoped to one scope, because a range read over a file
/// that spans several boots has no correct answer until you say which boot's
/// monotonic axis you mean.
#[derive(Debug, Clone, PartialEq, Eq)]
enum ChunkScope {
    /// Current layout: one boot's chunks, keyed by `(boot id, monotonic)`.
    Boot(BootId),
    /// Pre-namespacing chunks, whose boot was never recorded.
    ///
    /// Distinct from [`Self::Boot`] on purpose. A record with no boot id is
    /// not evidence of "the current boot" — it is evidence that the boot is
    /// unknown, and the only honest thing to do with it is read the table
    /// that matches how it was written.
    Legacy,
}

#[derive(Debug)]
pub struct RedbStore {
    db: Database,
    path: PathBuf,
    /// Which chunk generation this handle is currently reading.
    ///
    /// Interior-mutable because a redb database allows exactly one open
    /// handle per file per process: a second `open` of the same path fails
    /// with "Database already open". So comparing two sessions from one file
    /// — necessarily two different boots — has to reuse this handle and move
    /// the scope between reads rather than open the file twice.
    ///
    /// A cursor, not shared state: callers set it immediately before a read
    /// and it is not read concurrently.
    scope: RwLock<ChunkScope>,
}

/// Decode one stored chunk into `read`, keeping the samples inside the
/// range. A corrupt chunk is counted and skipped, never fatal: history
/// continues around it (AGENTS.md §26).
fn decode_into(
    read: &mut RangeRead,
    bytes: &[u8],
    start: MonotonicTimestamp,
    end: MonotonicTimestamp,
) {
    match StoredChunk::decode(bytes) {
        Ok(chunk) => {
            // A chunk starting after `end` cannot overlap; one starting
            // before `start` can extend into it, hence decoding the bounds
            // rather than trusting the key.
            if chunk.end < start || chunk.start > end {
                return;
            }
            read.samples.extend(
                chunk
                    .samples
                    .iter()
                    .filter(|sample| sample.timestamp >= start && sample.timestamp <= end)
                    .copied(),
            );
        }
        Err(error) => {
            tracing::warn!(error = %error, "skipping corrupt chunk; history continues");
            read.corrupt_chunks_skipped += 1;
        }
    }
}

/// Append one chunk's in-range samples to a window read, stopping at
/// `max_samples`. Returns whether the caller should keep scanning.
fn absorb_window_chunk(
    read: &mut WindowRead,
    bytes: &[u8],
    start: MonotonicTimestamp,
    end: MonotonicTimestamp,
    max_samples: usize,
) -> bool {
    match StoredChunk::decode(bytes) {
        Ok(chunk) => {
            if chunk.end < start || chunk.start > end {
                return true;
            }
            for sample in chunk
                .samples
                .iter()
                .filter(|sample| sample.timestamp >= start && sample.timestamp <= end)
            {
                if read.samples.len() >= max_samples {
                    read.truncated = true;
                    return false;
                }
                read.samples.push(*sample);
            }
        }
        Err(error) => {
            tracing::warn!(error = %error, "skipping corrupt chunk; history continues");
            read.corrupt_chunks_skipped += 1;
        }
    }
    true
}

/// The meta key holding a scope's payload total.
///
/// Per-scope, not global: a shared file accumulates chunks from several
/// boots, and a single counter would let one boot's retention prune against
/// another boot's bytes — deleting the wrong history.
/// Whether a chunk carries observations inside a preserved range.
///
/// Overlap, not containment: a chunk straddling a range boundary is kept
/// whole. Chunks are the unit of storage, so keeping part of one is not
/// an option; dropping it would silently truncate the evidence the
/// range promises to preserve.
fn chunk_is_protected(chunk: &StoredChunk, protected: &[(u64, u64)]) -> bool {
    let start = chunk.start.as_nanos();
    let end = chunk.end.as_nanos();
    protected
        .iter()
        .any(|(from, to)| start <= *to && end >= *from)
}

fn payload_counter_key(scope: &ChunkScope) -> String {
    match scope {
        ChunkScope::Legacy => META_PAYLOAD_BYTES.to_string(),
        ChunkScope::Boot(boot) => format!("{META_PAYLOAD_BYTES_V3_PREFIX}{}", boot.as_str()),
    }
}

/// The boot id recorded when no `/proc` reading was available.
///
/// Distinct from a real boot id so it can never collide with one, and used
/// only when the collector genuinely could not read either source. Sessions
/// written this way still round-trip, because the value is stored and read
/// back rather than re-derived.
const UNIDENTIFIED_BOOT: &str = "unidentified";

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
        let store = Self {
            db,
            path,
            scope: RwLock::new(ChunkScope::Boot(
                current_boot_id()
                    .and_then(|id| BootId::new(id.to_string()))
                    .or_else(|| BootId::new(UNIDENTIFIED_BOOT))
                    .expect("UNIDENTIFIED_BOOT is a non-empty literal"),
            )),
        };
        store.ensure_schema()?;
        Ok(store)
    }

    /// Open for writing against an explicit boot, so a caller (or a test
    /// simulating a reboot) can choose the namespace rather than inheriting
    /// the running system's.
    pub fn open_for_boot(path: impl AsRef<Path>, boot: BootId) -> Result<Self, StorageError> {
        let store = Self::open(path)?;
        store.scope_to_boot(Some(&boot));
        Ok(store)
    }

    /// The boot this handle reads and writes, or `None` for a legacy
    /// (pre-namespacing) handle.
    pub fn boot(&self) -> Option<BootId> {
        match &*self.scope.read().unwrap_or_else(|e| e.into_inner()) {
            ChunkScope::Boot(boot) => Some(boot.clone()),
            ChunkScope::Legacy => None,
        }
    }

    /// The scope this handle is currently reading, without the caller
    /// having to hold a lock.
    fn current_scope(&self) -> ChunkScope {
        self.scope.read().unwrap_or_else(|e| e.into_inner()).clone()
    }

    /// Re-scope this handle to a session's recorded boot.
    ///
    /// Reads are only meaningful once the boot is known, and the boot is a
    /// property of the *session* rather than of the file — a single file can
    /// hold sessions from several boots. `None` means the record predates
    /// boot identity, which selects the legacy table rather than guessing.
    pub fn scope_to_boot(&self, boot: Option<&BootId>) {
        let next = match boot {
            Some(boot) => ChunkScope::Boot(boot.clone()),
            None => ChunkScope::Legacy,
        };
        *self.scope.write().unwrap_or_else(|e| e.into_inner()) = next;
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
        Ok(Self {
            db,
            path,
            scope: RwLock::new(ChunkScope::Legacy),
        })
    }

    /// Open read-only, already scoped to `boot`.
    ///
    /// [`Self::open_read_only`] deliberately starts in the legacy scope: a
    /// reader that has not yet looked at a session record does not know
    /// which boot's monotonic axis it wants, and defaulting to the running
    /// system's boot would quietly answer the wrong question.
    pub fn open_read_only_for_boot(
        path: impl AsRef<Path>,
        boot: Option<&BootId>,
    ) -> Result<Self, StorageError> {
        let store = Self::open_read_only(path)?;
        store.scope_to_boot(boot);
        Ok(store)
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
            let _ = txn.open_table(CHUNKS_V2).map_err(|e| StorageError::Open {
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

    /// Read the pre-namespacing table.
    ///
    /// Reached only by a handle explicitly scoped [`ChunkScope::Legacy`],
    /// which a reader gets when the session record carries no boot id.
    /// Its age bounds are unknowable (there is no boot to compare against),
    /// which is why nothing writes to it any more.
    fn read_legacy_range(
        &self,
        txn: &redb::ReadTransaction,
        start: MonotonicTimestamp,
        end: MonotonicTimestamp,
        mut read: RangeRead,
    ) -> Result<RangeRead, StorageError> {
        let table = txn
            .open_table(CHUNKS)
            .map_err(|e| StorageError::Read(e.to_string()))?;
        let range = table
            .range::<u64>(..)
            .map_err(|e| StorageError::Read(e.to_string()))?;
        for entry in range {
            let (_key, value) = entry.map_err(|e| StorageError::Read(e.to_string()))?;
            decode_into(&mut read, value.value(), start, end);
        }
        Ok(read)
    }
}

impl ChunkStore for RedbStore {
    fn store_chunk(
        &self,
        chunk: &StoredChunk,
        policy: &RetentionPolicy,
    ) -> Result<(), StorageError> {
        self.check_space(policy)?;
        let scope = self.current_scope();
        // A write always names its boot. A legacy-scoped handle is a reader;
        // refusing is better than writing into the old table and losing the
        // boot identity that makes the key unique.
        let ChunkScope::Boot(boot) = &scope else {
            return Err(StorageError::Write(
                "cannot write through a legacy-scoped store handle".to_string(),
            ));
        };
        let key = (boot.as_str(), chunk.start.as_nanos());
        let bytes = chunk.encode();
        let txn = self
            .db
            .begin_write()
            .map_err(|e| StorageError::Write(e.to_string()))?;
        {
            let mut chunks = txn
                .open_table(CHUNKS_V2)
                .map_err(|e| StorageError::Write(e.to_string()))?;
            if chunks
                .get(&key)
                .map_err(|e| StorageError::Write(e.to_string()))?
                .is_some()
            {
                return Err(StorageError::DuplicateChunk(chunk.start.as_nanos()));
            }
            chunks
                .insert(&key, bytes.as_slice())
                .map_err(|e| StorageError::Write(e.to_string()))?;
            let mut meta = txn
                .open_table(META)
                .map_err(|e| StorageError::Write(e.to_string()))?;
            let counter = payload_counter_key(&scope);
            let payload = meta
                .get(counter.as_str())
                .map_err(|e| StorageError::Write(e.to_string()))?
                .map(|v| v.value())
                .unwrap_or(0);
            meta.insert(counter.as_str(), payload.saturating_add(bytes.len() as u64))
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
        // Only this handle's boot is scanned. A file that spans reboots
        // holds chunks from several monotonic axes, and a range on one of
        // them must not return samples from another.
        let scope = self.current_scope();
        let mut read = RangeRead::default();
        let ChunkScope::Boot(boot) = &scope else {
            return self.read_legacy_range(&txn, start, end, read);
        };
        let table = txn
            .open_table(CHUNKS_V2)
            .map_err(|e| StorageError::Read(e.to_string()))?;
        // Bounded on *both* ends. An open-ended upper bound would sweep in
        // every boot whose id merely sorts after this one — which is exactly
        // the cross-boot contamination the boot key exists to prevent, and it
        // is silent because the samples decode fine.
        let range = table
            .range::<(&str, u64)>((boot.as_str(), 0)..=(boot.as_str(), u64::MAX))
            .map_err(|e| StorageError::Read(e.to_string()))?;
        for entry in range {
            let (_key, value) = entry.map_err(|e| StorageError::Read(e.to_string()))?;
            decode_into(&mut read, value.value(), start, end);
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
        let scope = self.current_scope();
        let mut read = WindowRead::default();
        let is_boot = matches!(scope, ChunkScope::Boot(_));
        // Both tables are scanned, but each is filtered to what this handle
        // is allowed to see: a namespaced handle sees only its own boot, and
        // a legacy handle only the pre-namespacing table.
        if is_boot {
            let ChunkScope::Boot(boot) = &scope else {
                unreachable!("checked by is_boot");
            };
            let table = txn
                .open_table(CHUNKS_V2)
                .map_err(|e| StorageError::Read(e.to_string()))?;
            'chunks: for entry in table
                .range::<(&str, u64)>((boot.as_str(), 0)..=(boot.as_str(), u64::MAX))
                .map_err(|e| StorageError::Read(e.to_string()))?
            {
                let (_key, value) = entry.map_err(|e| StorageError::Read(e.to_string()))?;
                if !absorb_window_chunk(&mut read, value.value(), start, end, max_samples) {
                    break 'chunks;
                }
            }
        } else {
            let table = txn
                .open_table(CHUNKS)
                .map_err(|e| StorageError::Read(e.to_string()))?;
            'chunks: for entry in table
                .range::<u64>(..)
                .map_err(|e| StorageError::Read(e.to_string()))?
            {
                let (_key, value) = entry.map_err(|e| StorageError::Read(e.to_string()))?;
                if !absorb_window_chunk(&mut read, value.value(), start, end, max_samples) {
                    break 'chunks;
                }
            }
        }
        Ok(read)
    }

    fn prune(&self, policy: &RetentionPolicy) -> Result<PruneOutcome, StorageError> {
        let mut outcome = PruneOutcome::default();
        if policy.max_age.is_none() && policy.max_payload_bytes.is_none() {
            return Ok(outcome);
        }
        // The running kernel's monotonic clock, which defines "now" for
        // this boot's chunks. Meaningless against another boot's, which is
        // why the scan below never leaves this scope.
        let now = MonotonicTimestamp::from_nanos(monotonic_nanos());
        let scope = self.current_scope();
        let txn = self
            .db
            .begin_write()
            .map_err(|e| StorageError::Write(e.to_string()))?;
        // Evidence ranges are declared in session metadata. Collect the
        // ones in this handle's boot before pruning: a chunk overlapping
        // one of them is kept whole, even when it is old or over budget.
        // Corrupt session records are skipped rather than failing a prune
        // — the chunk data is still valid, and dropping retention is not
        // the right response to a bad metadata row.
        let protected: Vec<(u64, u64)> = {
            let sessions = txn
                .open_table(SESSIONS)
                .map_err(|e| StorageError::Write(e.to_string()))?;
            let mut ranges = Vec::new();
            for entry in sessions
                .iter()
                .map_err(|e| StorageError::Write(e.to_string()))?
            {
                let (_, value) = entry.map_err(|e| StorageError::Write(e.to_string()))?;
                let Ok(record) = serde_json::from_slice::<SessionMeta>(value.value()) else {
                    continue;
                };
                let in_scope = match &scope {
                    ChunkScope::Boot(boot) => record
                        .boot_id
                        .as_ref()
                        .is_some_and(|id| id.as_str() == boot.as_str()),
                    ChunkScope::Legacy => record.boot_id.is_none(),
                };
                if in_scope {
                    ranges.extend(
                        record
                            .evidence_ranges
                            .into_iter()
                            .map(|range| (range.start_nanos, range.end_nanos)),
                    );
                }
            }
            ranges
        };
        {
            let mut meta = txn
                .open_table(META)
                .map_err(|e| StorageError::Write(e.to_string()))?;
            let counter = payload_counter_key(&scope);
            let mut payload = meta
                .get(counter.as_str())
                .map_err(|e| StorageError::Write(e.to_string()))?
                .map(|v| v.value())
                .unwrap_or(0);

            let ChunkScope::Boot(boot) = &scope else {
                // Legacy chunks have no boot, so `now` from *this* boot's
                // monotonic clock means nothing against them: a pre-reboot
                // chunk's end can be larger than today's `now`, the
                // subtraction saturates to zero, and an age bound silently
                // stops applying — history that can never be age-pruned.
                // Size bounding still works, so that is all that is applied
                // here, and the reason is recorded rather than assumed.
                if policy.max_age.is_some() {
                    tracing::warn!(
                        "age-based retention does not apply to pre-namespacing chunks: \
                         their boot is unknown, so their age cannot be computed"
                    );
                }
                if policy.max_payload_bytes.is_none() {
                    return Ok(outcome);
                }
                // Keep the sample count with each victim: decoding twice
                // would be wasteful, and a victim that fails to decode has
                // no honest sample count to report.
                let mut victims: Vec<(u64, u64)> = Vec::new();
                let mut bytes = payload;
                let scan = txn
                    .open_table(CHUNKS)
                    .map_err(|e| StorageError::Write(e.to_string()))?;
                for entry in scan
                    .iter()
                    .map_err(|e| StorageError::Write(e.to_string()))?
                {
                    let (key, value) = entry.map_err(|e| StorageError::Write(e.to_string()))?;
                    if bytes <= policy.max_payload_bytes.unwrap_or(u64::MAX) {
                        break;
                    }
                    let chunk = StoredChunk::decode(value.value()).ok();
                    if chunk
                        .as_ref()
                        .is_some_and(|chunk| chunk_is_protected(chunk, &protected))
                    {
                        continue;
                    }
                    let samples = chunk.map_or(0, |chunk| chunk.samples.len() as u64);
                    victims.push((key.value(), samples));
                    bytes = bytes.saturating_sub(value.value().len() as u64);
                }
                drop(scan);
                // Removal happens after the scan, still inside the same
                // write transaction, so a reader never sees a half-pruned
                // table. The outcome describes what actually happened, not
                // what the scan intended.
                {
                    let mut table = txn
                        .open_table(CHUNKS)
                        .map_err(|e| StorageError::Write(e.to_string()))?;
                    for (victim, samples) in &victims {
                        if let Some(removed) = table
                            .remove(victim)
                            .map_err(|e| StorageError::Write(e.to_string()))?
                        {
                            let reclaimed = removed.value().len() as u64;
                            payload = payload.saturating_sub(reclaimed);
                            outcome.chunks_removed += 1;
                            outcome.bytes_reclaimed += reclaimed;
                            outcome.samples_removed += samples;
                        }
                    }
                }
                meta.insert(counter.as_str(), payload)
                    .map_err(|e| StorageError::Write(e.to_string()))?;
                drop(meta);
                // Returning before this commit rolled the whole prune back,
                // so legacy history could never be reclaimed (REVIEW §2.3).
                txn.commit()
                    .map_err(|e| StorageError::Write(e.to_string()))?;
                return Ok(outcome);
            };

            let mut victims: Vec<(u64, u64)> = Vec::new();
            let mut bytes = payload;
            // Collect-then-delete. The scan opens the table, so it has to
            // be dropped before the removal reopens it: redb permits one
            // open handle per table per transaction, and holding both would
            // fail the prune outright.
            {
                let table = txn
                    .open_table(CHUNKS_V2)
                    .map_err(|e| StorageError::Write(e.to_string()))?;
                let scan = table
                    .range::<(&str, u64)>((boot.as_str(), 0)..=(boot.as_str(), u64::MAX))
                    .map_err(|e| StorageError::Write(e.to_string()))?;
                for entry in scan {
                    let (key, value) = entry.map_err(|e| StorageError::Write(e.to_string()))?;
                    // Only the numeric half of the key is kept: the boot
                    // half is borrowed from the access guard, which dies
                    // with the iteration, and it is this handle's own boot
                    // anyway.
                    let start: u64 = key.value().1;
                    let decoded = StoredChunk::decode(value.value()).ok();
                    // Evidence wins over both retention rules. A range is
                    // a promise that the surrounding samples survive, so
                    // a protected chunk is not a victim even when it is
                    // older than the age bound or the store is over budget.
                    if decoded
                        .as_ref()
                        .is_some_and(|chunk| chunk_is_protected(chunk, &protected))
                    {
                        continue;
                    }
                    // Age is only meaningful *within* this boot, which is
                    // exactly the scope this scan is restricted to.
                    let dominated_by_age = policy.max_age.is_some_and(|max_age| {
                        // Stale when even its newest sample is older than
                        // the window, so use the chunk's end bound.
                        decoded
                            .as_ref()
                            .is_some_and(|c| now.saturating_duration_since(c.end) > max_age)
                    });
                    // Size pruning is oldest-first by key order: once over
                    // budget, every older chunk goes until the running total
                    // fits again.
                    let over_budget = policy.max_payload_bytes.is_some_and(|max| bytes > max);
                    if !dominated_by_age && !over_budget {
                        continue;
                    }
                    // Every removed chunk lost its samples, whether it was
                    // stale or over budget. A size-only prune previously
                    // reported zero samples removed (REVIEW §2.3).
                    let samples = decoded.map_or(0, |chunk| chunk.samples.len() as u64);
                    bytes = bytes.saturating_sub(value.value().len() as u64);
                    victims.push((start, samples));
                }
            }
            {
                let mut table = txn
                    .open_table(CHUNKS_V2)
                    .map_err(|e| StorageError::Write(e.to_string()))?;
                for (start, samples) in &victims {
                    if let Some(removed) = table
                        .remove(&(boot.as_str(), *start))
                        .map_err(|e| StorageError::Write(e.to_string()))?
                    {
                        let reclaimed = removed.value().len() as u64;
                        payload = payload.saturating_sub(reclaimed);
                        outcome.chunks_removed += 1;
                        outcome.bytes_reclaimed += reclaimed;
                        outcome.samples_removed += samples;
                    }
                }
            }
            meta.insert(counter.as_str(), payload)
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
        // This handle's own scope, so a shared file does not report one
        // boot's payload as another's.
        let scope = self.current_scope();
        Ok(meta
            .get(payload_counter_key(&scope).as_str())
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
