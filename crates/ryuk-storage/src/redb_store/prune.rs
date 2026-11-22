//! Retention: age and payload bounds, applied boot by boot.

use crate::chunk::StoredChunk;
use crate::store::{PruneOutcome, RetentionPolicy, SessionMeta, StorageError};

use ryuk_collect::monotonic_nanos;
use ryuk_core::time::MonotonicTimestamp;

use redb::ReadableTable;

use super::{
    CHUNKS, CHUNKS_V2, ChunkScope, META, META_PAYLOAD_BYTES, META_PAYLOAD_BYTES_V3_PREFIX,
    RedbStore, SESSIONS,
};

fn chunk_is_protected(chunk: &StoredChunk, protected: &[(u64, u64)]) -> bool {
    let start = chunk.start.as_nanos();
    let end = chunk.end.as_nanos();
    protected
        .iter()
        .any(|(from, to)| start <= *to && end >= *from)
}

pub(super) fn payload_counter_key(scope: &ChunkScope) -> String {
    match scope {
        ChunkScope::Legacy => META_PAYLOAD_BYTES.to_string(),
        ChunkScope::Boot(boot) => format!("{META_PAYLOAD_BYTES_V3_PREFIX}{}", boot.as_str()),
    }
}

impl RedbStore {
    pub(super) fn prune_chunks(
        &self,
        policy: &RetentionPolicy,
    ) -> Result<PruneOutcome, StorageError> {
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
}
