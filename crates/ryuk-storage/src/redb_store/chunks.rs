//! Chunk payloads: writing, range reads, and windowed reads.

use ryuk_core::time::MonotonicTimestamp;

use crate::chunk::StoredChunk;
use redb::{ReadableDatabase, ReadableTable};

use crate::store::{ChunkStore, RangeRead, RetentionPolicy, SessionMeta, StorageError, WindowRead};

use super::prune::payload_counter_key;
use super::{CHUNKS, CHUNKS_V2, ChunkScope, META, RedbStore};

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
pub(super) fn decode_into(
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

    fn prune(&self, policy: &RetentionPolicy) -> Result<crate::store::PruneOutcome, StorageError> {
        self.prune_chunks(policy)
    }

    fn payload_bytes(&self) -> Result<u64, StorageError> {
        self.payload_bytes_impl()
    }

    fn store_session(&self, meta: &SessionMeta) -> Result<u64, StorageError> {
        self.store_session_impl(meta)
    }

    fn update_session(&self, id: u64, meta: &SessionMeta) -> Result<(), StorageError> {
        self.update_session_impl(id, meta)
    }

    fn load_session(&self, id: u64) -> Result<Option<SessionMeta>, StorageError> {
        self.load_session_impl(id)
    }

    fn list_sessions(&self) -> Result<Vec<SessionMeta>, StorageError> {
        self.list_sessions_impl()
    }
}
