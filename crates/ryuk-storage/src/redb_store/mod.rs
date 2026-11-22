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

use redb::{Database, DatabaseError, TableDefinition};

use ryuk_core::time::MonotonicTimestamp;

use crate::disk::free_bytes;
use ryuk_collect::current_boot_id;
use ryuk_core::time::BootId;

use crate::store::{RangeRead, RetentionPolicy, StorageError};

/// Chunk payloads keyed by first-sample monotonic nanos.
///
/// **Pre-namespacing layout.** Kept readable so history written before boot
/// identity existed is not lost, but nothing writes here any more: its key
/// carries no boot, so two sessions from different boots can collide on it.
/// See [`CHUNKS_V2`] and [`ChunkScope`].
pub(crate) mod chunks;
pub(crate) mod prune;
pub(crate) mod records;

use chunks::decode_into;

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
