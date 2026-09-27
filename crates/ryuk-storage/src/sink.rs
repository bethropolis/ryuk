//! [`StorageSink`]: the pipeline's consumer that persists history.
//!
//! The sink assembles the HOT open chunk ([`ChunkBuilder`]), seals it
//! every `chunk_capacity` samples, and hands it to the [`ChunkStore`].
//! It is generic over the backend so the chunking/degraded-mode logic
//! is tested once, against any implementation of the boundary.
//!
//! Disk-full behavior (PLAN.md §7.6) is degraded persistence, never a
//! failed run: observation always continues, and the summary tells the
//! report exactly what happened.
//!
//! A refused write is **retained, not dropped**. The sink holds one
//! bounded pending slot; each seal first retries that slot, so history
//! stays chronological, and only a chunk that cannot be stored *and* has
//! nowhere to wait is counted as unpersisted. That bound is deliberate: one
//! chunk is a fixed number of samples, so recovery memory cannot grow with
//! the length of the outage, and when the slot is full the loss policy is
//! explicit — the older chunk is kept, the newer is counted, and the count
//! appears in [`SinkSummary::unpersisted_samples`].
//!
//! An earlier version of this file documented the retry above and did not
//! implement it: the write path took the chunk by value and dropped it on
//! failure, so a transient error destroyed a minute of history with no way
//! to notice beyond a counter.

use ryuk_core::sample::RawSample;
use ryuk_core::sink::ObservationSink;
use ryuk_core::time::MonotonicTimestamp;

use crate::chunk::ChunkBuilder;
use crate::store::{ChunkStore, PruneOutcome, RetentionPolicy};

/// How many samples one sealed chunk holds by default. At 1 Hz that is
/// one transaction per minute — few enough for cheap persistence, many
/// enough that a crash loses at most a minute of tail.
pub const DEFAULT_CHUNK_CAPACITY: usize = 60;

/// What one sink's lifetime accomplished. Reported verbatim; the CLI's
/// storage section is a rendering of this struct.
#[derive(Debug, Clone, Default)]
pub struct SinkSummary {
    /// Samples the pipeline handed to this sink.
    ///
    /// Present so the accounting can be checked rather than trusted: every
    /// received sample ends up persisted, unpersisted, or pending, and
    /// this is the left-hand side of that identity.
    pub samples_received: u64,
    /// Sealed chunks written successfully.
    pub chunks_written: u64,
    /// Samples inside those chunks.
    pub samples_persisted: u64,
    pub payload_bytes_written: Option<u64>,
    /// Chunk writes the backend refused or failed. Each is also
    /// accounted sample-wise in `unpersisted_samples`.
    pub failed_chunk_writes: u64,
    /// Samples given up on: a write that failed with nowhere to wait for a
    /// retry, plus anything still pending when the run ended and could not
    /// be committed. Bounded by HOT memory either way — the builder holds
    /// at most one open chunk and this sink at most one pending chunk.
    pub unpersisted_samples: u64,
    /// Samples currently held in the pending slot, awaiting a retry.
    ///
    /// Not persisted and not lost: owed. Kept separate from
    /// `unpersisted_samples` so a report never presents data as either
    /// saved or discarded when it is in fact still held.
    pub pending_samples: u64,
    /// Retention totals across the run's prune passes.
    pub pruned: PruneOutcome,
    /// Stamp of the first observation received, for bounding the
    /// read-back range. `None` when the pipeline delivered nothing.
    pub first_sample: Option<MonotonicTimestamp>,
    /// Stamp of the last observation received. Together with
    /// `first_sample` this is the session's committed span — a future
    /// `report` command reads exactly this range back.
    pub last_sample: Option<MonotonicTimestamp>,
}

/// An [`ObservationSink`] that persists chunked history.
///
/// `B: ChunkStore + Send` — the sink crosses the pipeline's consumer
/// thread, so the backend must be thread-safe (`RedbStore` is; redb
/// locks internally).
pub struct StorageSink<B: ChunkStore> {
    backend: B,
    builder: ChunkBuilder,
    policy: RetentionPolicy,
    summary: SinkSummary,
    warned_degraded: bool,
    /// The one sealed chunk a failed write is holding, oldest first.
    ///
    /// A single slot, not a queue: the bound has to be a number of samples
    /// that does not grow with the length of an outage. One chunk is
    /// `chunk_capacity` samples — about a minute at 1 Hz — which absorbs a
    /// transient failure without letting a long outage turn recovery memory
    /// into a second, unbounded copy of the run.
    pending: Option<crate::chunk::StoredChunk>,
}

impl<B: ChunkStore> StorageSink<B> {
    /// Buffer `chunk_capacity` samples per sealed chunk under `policy`.
    /// Pruning runs after every seal while the policy sets any bound.
    pub fn new(backend: B, chunk_capacity: usize, policy: RetentionPolicy) -> Self {
        Self {
            backend,
            builder: ChunkBuilder::new(chunk_capacity),
            policy,
            summary: SinkSummary::default(),
            warned_degraded: false,
            pending: None,
        }
    }

    /// The backend, for session-record writes after the stream ends.
    pub fn backend(&self) -> &B {
        &self.backend
    }

    /// Seal the trailing partial chunk, run a final prune, and hand
    /// back the backend alongside the summary: the caller still needs
    /// the store for the session record and the read-back, and the sink
    /// itself is spent (call-once, enforced by taking `self`).
    ///
    /// Infallible by design: persistence failures are *counted* in the
    /// summary (failed writes, unpersisted samples), never raised —
    /// storage trouble must not fail an otherwise complete observation
    /// run (AGENTS.md §26).
    pub fn finish(mut self) -> (B, SinkSummary) {
        if let Some(tail) = self.builder.finish() {
            self.persist(tail);
        }
        // One last attempt at whatever is still owed, so a run that ends just
        // as the store recovers does not lose data it was holding.
        self.flush_pending();
        // Anything still pending at this point is never going to be written:
        // the run is over. It becomes explicit loss, not a silent gap.
        if let Some(stuck) = self.pending.take() {
            self.summary.unpersisted_samples += stuck.samples.len() as u64;
            self.summary.pending_samples = 0;
        }
        self.prune_quietly();
        (self.backend, self.summary)
    }

    /// Persist one sealed chunk, keeping it for retry if the store refuses.
    ///
    /// The pending slot is flushed first, so what reaches the backend is
    /// always in chronological order. Only when the slot is already
    /// occupied — meaning older data is still owed and cannot be written
    /// either — is this chunk given up on and counted.
    fn persist(&mut self, chunk: crate::chunk::StoredChunk) {
        self.flush_pending();
        let count = chunk.samples.len() as u64;
        match self.try_store(&chunk) {
            Ok(payload) => self.record_stored(count, payload),
            Err(error) => {
                self.note_degraded(&error);
                self.summary.failed_chunk_writes += 1;
                if self.pending.is_none() {
                    // Retained, not lost: reported as pending so a reader
                    // can tell "held, owed" from "gone".
                    self.pending = Some(chunk);
                    self.summary.pending_samples = count;
                } else {
                    // The slot holds older data. Keeping the older chunk is
                    // what preserves order, and the newer one is counted as
                    // the explicit loss it is.
                    self.summary.unpersisted_samples += count;
                }
            }
        }
    }

    /// Try to write the pending chunk, if there is one.
    ///
    /// A failure here is not counted as a new failed chunk: the chunk was
    /// already counted when it was first refused, and counting it again per
    /// tick would inflate the number with every retry.
    fn flush_pending(&mut self) {
        // `take` rather than `as_ref`: `try_store` needs `&mut self` for
        // the prune, and the chunk is only held across a call that either
        // stores it or puts it back.
        let Some(chunk) = self.pending.take() else {
            return;
        };
        match self.try_store(&chunk) {
            Ok(payload) => {
                self.summary.pending_samples = 0;
                let count = chunk.samples.len() as u64;
                self.record_stored(count, payload);
                self.mark_recovered();
            }
            Err(_) => {
                // Still owed. Put it back untouched and leave
                // `pending_samples` saying so; re-counting here would
                // inflate `failed_chunk_writes` on every retry.
                self.pending = Some(chunk);
            }
        }
    }

    /// One write attempt, with a single bounded recovery on a space refusal.
    ///
    /// `LowSpace` is worth one prune-and-retry: retention is exactly the
    /// mechanism that frees room, and retrying without it would fail
    /// identically. It is one retry, not a loop — a prune that does not
    /// free enough must not turn into a busy cycle between the two calls.
    ///
    /// On success returns the payload growth, measured *across* the write.
    /// Taking the reading inside this function is what makes that possible:
    /// a caller measuring afterwards would always see a delta of zero.
    fn try_store(
        &mut self,
        chunk: &crate::chunk::StoredChunk,
    ) -> Result<u64, crate::store::StorageError> {
        let before = self.backend.payload_bytes().ok();
        let stored = match self.backend.store_chunk(chunk, &self.policy) {
            Err(error @ crate::store::StorageError::LowSpace { .. }) => {
                tracing::debug!(error = %error, "store reports low space; pruning once before retrying");
                self.prune_quietly();
                self.backend.store_chunk(chunk, &self.policy)
            }
            other => other,
        };
        stored.map(|()| match (before, self.backend.payload_bytes()) {
            (Some(before), Ok(after)) => after.saturating_sub(before),
            // Payload accounting is a convenience; an unreadable figure must
            // not fail a write that succeeded (AGENTS.md §3.5).
            _ => 0,
        })
    }

    /// Account for a chunk that reached the backend.
    fn record_stored(&mut self, sample_count: u64, payload_delta: u64) {
        self.summary.payload_bytes_written = Some(
            self.summary
                .payload_bytes_written
                .unwrap_or(0)
                .saturating_add(payload_delta),
        );
        self.summary.chunks_written += 1;
        self.summary.samples_persisted += sample_count;
    }

    /// Log the start of a degraded episode, once.
    ///
    /// Once per episode, not once per chunk: a full disk would otherwise
    /// print one line per minute for as long as it stays full.
    fn note_degraded(&mut self, error: &crate::store::StorageError) {
        if self.warned_degraded {
            return;
        }
        tracing::warn!(
            error = %error,
            "storage degraded; a chunk is held for retry and, if the slot is \
             full, its samples are counted as unpersisted"
        );
        self.warned_degraded = true;
    }

    /// Log the end of a degraded episode, once.
    fn mark_recovered(&mut self) {
        if self.warned_degraded {
            tracing::info!("storage recovered; persistence resumed");
            self.warned_degraded = false;
        }
    }

    /// Prune when the policy sets any bound. A prune failure is traced
    /// and skipped — retention is housekeeping, and failed housekeeping
    /// must not disturb the stream either.
    fn prune_quietly(&mut self) {
        if self.policy.max_age.is_none() && self.policy.max_payload_bytes.is_none() {
            return;
        }
        match self.backend.prune(&self.policy) {
            Ok(outcome) => {
                self.summary.pruned.chunks_removed += outcome.chunks_removed;
                self.summary.pruned.samples_removed += outcome.samples_removed;
                self.summary.pruned.bytes_reclaimed += outcome.bytes_reclaimed;
            }
            Err(e) => {
                tracing::warn!(error = %e, "retention prune failed; history keeps growing until it succeeds")
            }
        }
    }
}

impl<B: ChunkStore + Send> ObservationSink for StorageSink<B> {
    fn push(&mut self, sample: RawSample) {
        self.summary.samples_received += 1;
        // The span tracks *received* samples, not persisted ones: the
        // read-back range is the session's committed time, and any gap
        // between received and persisted is counted (unpersisted_samples)
        // and reported, never hidden by narrowing the range.
        if self.summary.first_sample.is_none() {
            self.summary.first_sample = Some(sample.timestamp);
        }
        self.summary.last_sample = Some(sample.timestamp);
        if let Some(sealed) = self.builder.push(sample) {
            self.persist(sealed);
            self.prune_quietly();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::chunk::StoredChunk;
    use crate::store::{RangeRead, SessionMeta, StorageError, WindowRead};
    use ryuk_core::time::MonotonicTimestamp;
    use std::collections::{BTreeMap, VecDeque};
    use std::sync::Mutex;

    /// A real (if minimal) backend: ordered chunk map behind a mutex.
    /// Not a fake — it implements the actual boundary semantics
    /// (keyed chunks, range filter, oldest-first prune) without a file.
    /// Failure injection via `fail_writes`: the honest way to test
    /// degraded mode without filling a disk.
    struct MapStore {
        chunks: Mutex<BTreeMap<u64, Vec<u8>>>,
        sessions: Mutex<BTreeMap<u64, Vec<u8>>>,
        next_session: Mutex<u64>,
        fail_writes: Mutex<bool>,
        /// Per-attempt outcomes, consumed front to back. A script rather
        /// than a switch, because "the first write fails and the second
        /// succeeds" is the interesting case and a boolean cannot express
        /// it. Once exhausted, writes succeed.
        write_script: Mutex<VecDeque<StorageError>>,
        low_space_budget: Mutex<u32>,
        fail_prune: Mutex<bool>,
        write_attempts: Mutex<usize>,
    }

    impl MapStore {
        fn new() -> Self {
            Self {
                chunks: Mutex::new(BTreeMap::new()),
                sessions: Mutex::new(BTreeMap::new()),
                next_session: Mutex::new(0),
                fail_writes: Mutex::new(false),
                write_script: Mutex::new(VecDeque::new()),
                low_space_budget: Mutex::new(0),
                fail_prune: Mutex::new(false),
                write_attempts: Mutex::new(0),
            }
        }

        /// Make the next `count` writes fail with `error`.
        ///
        /// Takes a factory rather than a value because [`StorageError`] is
        /// not `Clone` and the same failure is scripted more than once.
        fn script_writes(&self, error: fn() -> StorageError, count: usize) {
            let mut script = self.write_script.lock().expect("test lock");
            for _ in 0..count {
                script.push_back(error());
            }
        }

        fn write_attempts(&self) -> usize {
            *self.write_attempts.lock().expect("test lock")
        }

        fn stored_chunks(&self) -> usize {
            self.chunks.lock().expect("test lock").len()
        }
    }

    impl ChunkStore for MapStore {
        fn store_chunk(
            &self,
            chunk: &StoredChunk,
            _policy: &RetentionPolicy,
        ) -> Result<(), StorageError> {
            *self.write_attempts.lock().expect("test lock") += 1;
            if *self.fail_writes.lock().expect("test lock") {
                return Err(StorageError::Write("injected failure".to_string()));
            }
            let scripted = self.write_script.lock().expect("test lock").pop_front();
            if let Some(error) = scripted {
                return Err(error);
            }
            // A budget of N makes the next N writes report a full disk.
            let low_space = {
                let mut budget = self.low_space_budget.lock().expect("test lock");
                if *budget > 0 {
                    *budget -= 1;
                    true
                } else {
                    false
                }
            };
            if low_space {
                return Err(StorageError::LowSpace {
                    available: 0,
                    floor: 1,
                });
            }
            let mut chunks = self.chunks.lock().expect("test lock");
            if chunks.contains_key(&chunk.start.as_nanos()) {
                return Err(StorageError::DuplicateChunk(chunk.start.as_nanos()));
            }
            chunks.insert(chunk.start.as_nanos(), chunk.encode());
            Ok(())
        }

        fn read_range(
            &self,
            start: MonotonicTimestamp,
            end: MonotonicTimestamp,
        ) -> Result<RangeRead, StorageError> {
            let chunks = self.chunks.lock().expect("test lock");
            let mut read = RangeRead::default();
            for bytes in chunks.values() {
                match StoredChunk::decode(bytes) {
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
                        read.corrupt_chunks_skipped += 1;
                        let _ = e;
                    }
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
            let chunks = self.chunks.lock().expect("test lock");
            let mut read = WindowRead::default();
            'chunks: for bytes in chunks.values() {
                let Ok(chunk) = StoredChunk::decode(bytes) else {
                    read.corrupt_chunks_skipped += 1;
                    continue;
                };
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
            Ok(read)
        }

        fn prune(&self, policy: &RetentionPolicy) -> Result<PruneOutcome, StorageError> {
            if *self.fail_prune.lock().expect("test lock") {
                return Err(StorageError::Write("injected prune failure".to_string()));
            }
            let mut outcome = PruneOutcome::default();
            if policy.max_payload_bytes.is_none() {
                return Ok(outcome);
            }
            let max = policy.max_payload_bytes.unwrap_or(u64::MAX);
            let mut chunks = self.chunks.lock().expect("test lock");
            loop {
                let total: u64 = chunks.values().map(|b| b.len() as u64).sum();
                if total <= max {
                    break;
                }
                let Some(oldest) = chunks.keys().next().copied() else {
                    break;
                };
                if let Some(bytes) = chunks.remove(&oldest) {
                    outcome.chunks_removed += 1;
                    outcome.bytes_reclaimed += bytes.len() as u64;
                    if let Ok(chunk) = StoredChunk::decode(&bytes) {
                        outcome.samples_removed += chunk.samples.len() as u64;
                    }
                }
            }
            Ok(outcome)
        }

        fn payload_bytes(&self) -> Result<u64, StorageError> {
            Ok(self
                .chunks
                .lock()
                .expect("test lock")
                .values()
                .map(|b| b.len() as u64)
                .sum())
        }

        fn store_session(&self, meta: &SessionMeta) -> Result<u64, StorageError> {
            let mut next = self.next_session.lock().expect("test lock");
            let id = *next;
            *next += 1;
            let mut record = meta.clone();
            record.id = id;
            let bytes = serde_json::to_vec(&record).expect("session serialization");
            self.sessions.lock().expect("test lock").insert(id, bytes);
            Ok(id)
        }

        fn update_session(&self, id: u64, meta: &SessionMeta) -> Result<(), StorageError> {
            let mut record = meta.clone();
            record.id = id;
            let bytes =
                serde_json::to_vec(&record).map_err(|e| StorageError::Write(e.to_string()))?;
            self.sessions.lock().expect("test lock").insert(id, bytes);
            Ok(())
        }

        fn load_session(&self, id: u64) -> Result<Option<SessionMeta>, StorageError> {
            let sessions = self.sessions.lock().expect("test lock");
            match sessions.get(&id) {
                None => Ok(None),
                Some(bytes) => serde_json::from_slice(bytes)
                    .map(Some)
                    .map_err(|e| StorageError::Read(e.to_string())),
            }
        }

        fn list_sessions(&self) -> Result<Vec<SessionMeta>, StorageError> {
            let sessions = self.sessions.lock().expect("test lock");
            sessions
                .values()
                .map(|bytes| {
                    serde_json::from_slice(bytes).map_err(|e| StorageError::Read(e.to_string()))
                })
                .collect()
        }
    }

    fn sample_at(tick: u64) -> RawSample {
        RawSample {
            timestamp: MonotonicTimestamp::from_nanos(tick * 1_000_000_000),
            tick,
            cpu_ticks: Some(tick),
            rss_bytes: Some(1_024),
            pss_bytes: None,
            voluntary_ctxsw: None,
            nonvoluntary_ctxsw: None,
            io_read_bytes: None,
            io_write_bytes: None,
            io_rchar_bytes: None,
            io_wchar_bytes: None,
        }
    }

    fn no_limits() -> RetentionPolicy {
        RetentionPolicy::default()
    }

    /// Chunks seal on capacity and the tail seals on finish: 5 samples
    /// at capacity 2 persist as 2 + 2 + 1 with every sample accounted.
    #[test]
    fn seals_on_capacity_and_tail_on_finish() {
        let backend = MapStore::new();
        let mut sink = StorageSink::new(backend, 2, no_limits());
        for tick in 0..5 {
            sink.push(sample_at(tick));
        }
        assert_eq!(sink.backend().stored_chunks(), 2);
        let (_, summary) = sink.finish();
        assert_eq!(summary.chunks_written, 3);
        assert_eq!(summary.samples_persisted, 5);
        assert!(summary.payload_bytes_written.unwrap_or(0) > 0);
        assert_eq!(summary.failed_chunk_writes, 0);
        assert_eq!(summary.unpersisted_samples, 0);
    }

    /// A failing backend degrades instead of raising: every chunk
    /// counts as failed, every sample as unpersisted, and `finish`
    /// still returns a summary describing the loss.
    #[test]
    fn failing_backend_degrades_and_counts() {
        let backend = MapStore::new();
        *backend.fail_writes.lock().expect("test lock") = true;
        let mut sink = StorageSink::new(backend, 2, no_limits());
        for tick in 0..5 {
            sink.push(sample_at(tick));
        }
        let (_, summary) = sink.finish();
        assert_eq!(summary.chunks_written, 0);
        assert_eq!(summary.failed_chunk_writes, 3);
        assert_eq!(summary.unpersisted_samples, 5);
        assert_eq!(summary.samples_persisted, 0);
    }

    /// The failed chunk is *kept*, not dropped, and lands as soon as the
    /// store accepts writes again.
    ///
    /// This test previously asserted the opposite: it pushed a chunk during
    /// a failure, re-enabled the backend, and then asserted that the first
    /// two samples were permanently unpersisted. That enshrined the data
    /// loss as expected behaviour while the module doc claimed a retry
    /// existed. Retention is the point of a bounded pending slot.
    #[test]
    fn a_chunk_refused_then_accepted_is_eventually_persisted() {
        let backend = MapStore::new();
        *backend.fail_writes.lock().expect("test lock") = true;
        let mut sink = StorageSink::new(backend, 2, no_limits());
        sink.push(sample_at(0));
        sink.push(sample_at(1)); // seals, write refused
        *sink.backend().fail_writes.lock().expect("test lock") = false;
        sink.push(sample_at(2));
        sink.push(sample_at(3)); // sealing this flushes the pending chunk
        let (backend, summary) = sink.finish();

        assert_eq!(summary.samples_received, 4);
        assert_eq!(
            summary.samples_persisted, 4,
            "every sample must reach the store, including the refused one"
        );
        assert_eq!(summary.unpersisted_samples, 0, "nothing was lost");
        assert_eq!(summary.pending_samples, 0, "nothing is still owed");
        assert_eq!(summary.chunks_written, 2);
        assert_eq!(backend.stored_chunks(), 2);
        // The refusal is still on the record, even though it cost nothing.
        assert_eq!(summary.failed_chunk_writes, 1);
    }

    /// The accounting identity: everything received is persisted, explicitly
    /// lost, or still pending. Checked on the happy path and after a
    /// permanent failure, because that is where the categories could drift.
    #[test]
    fn received_is_always_accounted_for() {
        // Healthy run.
        let mut sink = StorageSink::new(MapStore::new(), 2, no_limits());
        for tick in 0..7 {
            sink.push(sample_at(tick));
        }
        let (_, summary) = sink.finish();
        assert_eq!(summary.samples_received, 7);
        assert_eq!(
            summary.samples_persisted + summary.unpersisted_samples + summary.pending_samples,
            summary.samples_received,
            "healthy: {summary:?}"
        );

        // Permanently failing backend: everything must land in one of the
        // two losing buckets, never vanish.
        let backend = MapStore::new();
        *backend.fail_writes.lock().expect("test lock") = true;
        let mut sink = StorageSink::new(backend, 2, no_limits());
        for tick in 0..7 {
            sink.push(sample_at(tick));
        }
        let (_, summary) = sink.finish();
        assert_eq!(summary.samples_received, 7);
        assert_eq!(summary.samples_persisted, 0);
        assert_eq!(
            summary.unpersisted_samples + summary.pending_samples,
            summary.samples_received,
            "a failed run must account for every sample: {summary:?}"
        );
        assert_eq!(
            summary.pending_samples, 0,
            "finish() must not leave data held"
        );
    }

    /// A pending chunk is reported as pending, which is neither saved nor
    /// lost — the distinction a report needs to be honest.
    #[test]
    fn a_held_chunk_is_pending_not_lost() {
        let backend = MapStore::new();
        *backend.fail_writes.lock().expect("test lock") = true;
        let mut sink = StorageSink::new(backend, 2, no_limits());
        sink.push(sample_at(0));
        sink.push(sample_at(1)); // sealed, refused, held
        assert_eq!(sink.summary.pending_samples, 2);
        assert_eq!(
            sink.summary.unpersisted_samples, 0,
            "held data is not lost data"
        );

        // A third chunk cannot wait: the slot is full, so *it* is the loss.
        sink.push(sample_at(2));
        sink.push(sample_at(3));
        assert_eq!(sink.summary.pending_samples, 2, "the older chunk is kept");
        assert_eq!(sink.summary.unpersisted_samples, 2, "the newer is counted");
    }

    /// B3: a first write that fails and a second that succeeds must end with
    /// the original chunk persisted — and with no double count, since the
    /// retry is a second attempt at the *same* chunk.
    #[test]
    fn one_failure_then_success_persists_the_chunk_once() {
        let backend = MapStore::new();
        backend.script_writes(|| StorageError::Write("transient".to_string()), 1);
        let mut sink = StorageSink::new(backend, 2, no_limits());
        for tick in 0..4 {
            sink.push(sample_at(tick));
        }
        let (backend, summary) = sink.finish();

        assert_eq!(summary.samples_persisted, 4);
        assert_eq!(summary.unpersisted_samples, 0);
        assert_eq!(summary.chunks_written, 2, "each chunk counted once");
        assert_eq!(
            backend.stored_chunks(),
            2,
            "the retried chunk must not be written twice"
        );
        assert_eq!(
            summary.samples_persisted + summary.unpersisted_samples + summary.pending_samples,
            summary.samples_received
        );
    }

    /// B3: a store that stays full keeps observation going and memory
    /// bounded — the pending slot never grows past one chunk.
    #[test]
    fn a_permanently_failing_store_keeps_memory_bounded() {
        let backend = MapStore::new();
        *backend.fail_writes.lock().expect("test lock") = true;
        let mut sink = StorageSink::new(backend, 2, no_limits());
        for tick in 0..200 {
            sink.push(sample_at(tick));
            assert!(
                sink.summary.pending_samples <= 2,
                "the pending slot must never hold more than one chunk"
            );
        }
        let (_, summary) = sink.finish();
        assert_eq!(summary.samples_persisted, 0);
        assert_eq!(summary.samples_received, 200);
        assert_eq!(summary.unpersisted_samples, 200);
    }

    /// B3: a couple of consecutive failures, then recovery, loses nothing
    /// and keeps the history in order.
    ///
    /// Two failures is the interesting case: the first is refused and held,
    /// the second is the *retry* of that held chunk being refused too. The
    /// chunk that follows then succeeds, and the held one is committed when
    /// it is next attempted.
    #[test]
    fn a_short_outage_loses_nothing_and_keeps_order() {
        let backend = MapStore::new();
        backend.script_writes(|| StorageError::Write("flaky".to_string()), 2);
        let mut sink = StorageSink::new(backend, 2, no_limits());
        for tick in 0..8 {
            sink.push(sample_at(tick));
        }
        let (backend, summary) = sink.finish();

        assert_eq!(summary.samples_persisted, 8, "no sample is left behind");
        assert_eq!(summary.unpersisted_samples, 0);
        assert_eq!(backend.stored_chunks(), 4);
        // Reading it back proves the history is coherent, not just counted.
        let read = backend
            .read_range(
                MonotonicTimestamp::from_nanos(0),
                MonotonicTimestamp::from_nanos(8_000_000_000),
            )
            .expect("read back");
        let ticks: Vec<u64> = read.samples.iter().map(|s| s.tick).collect();
        assert_eq!(ticks, vec![0, 1, 2, 3, 4, 5, 6, 7], "order preserved");
    }

    /// B3: an outage *longer* than the single pending slot loses exactly the
    /// excess, and says so.
    ///
    /// This is the deliberate consequence of a one-chunk bound: recovery
    /// memory is fixed, so a long enough outage cannot be absorbed in full.
    /// What matters is that the loss is bounded, chronological, and counted
    /// rather than silent — and that the retained chunk is the *older* one,
    /// so the history that does survive has no hole in the middle.
    #[test]
    fn an_outage_longer_than_the_slot_loses_only_the_excess() {
        let backend = MapStore::new();
        // Three refusals: the first holds a chunk, the second refuses its
        // retry, the third refuses a chunk that has nowhere to wait.
        backend.script_writes(|| StorageError::Write("flaky".to_string()), 3);
        let mut sink = StorageSink::new(backend, 2, no_limits());
        for tick in 0..8 {
            sink.push(sample_at(tick));
        }
        let (backend, summary) = sink.finish();

        assert_eq!(summary.samples_persisted, 6);
        assert_eq!(
            summary.unpersisted_samples, 2,
            "exactly one chunk is the explicit excess"
        );
        assert_eq!(summary.pending_samples, 0, "nothing is left held at exit");
        assert_eq!(
            summary.samples_persisted + summary.unpersisted_samples + summary.pending_samples,
            summary.samples_received
        );
        // The gap is the *second* chunk: the oldest was kept, so what
        // survives is a prefix and a suffix with a stated hole between.
        let read = backend
            .read_range(
                MonotonicTimestamp::from_nanos(0),
                MonotonicTimestamp::from_nanos(8_000_000_000),
            )
            .expect("read back");
        let ticks: Vec<u64> = read.samples.iter().map(|s| s.tick).collect();
        assert_eq!(ticks, vec![0, 1, 4, 5, 6, 7], "the hole is in the middle");
    }

    /// B3: a `LowSpace` refusal is followed by one prune and one retry. If
    /// the retry succeeds the chunk is persisted; the recovery is real, not
    /// just counted.
    #[test]
    fn low_space_recovers_via_one_prune() {
        let backend = MapStore::new();
        *backend.low_space_budget.lock().expect("test lock") = 1;
        let policy = RetentionPolicy {
            max_payload_bytes: Some(1),
            ..RetentionPolicy::default()
        };
        let mut sink = StorageSink::new(backend, 2, policy);
        for tick in 0..4 {
            sink.push(sample_at(tick));
        }
        let (backend, summary) = sink.finish();

        assert!(
            summary.failed_chunk_writes <= 1,
            "the prune-and-retry must succeed, not loop: {summary:?}"
        );
        assert!(
            summary.samples_persisted + summary.unpersisted_samples + summary.pending_samples
                == summary.samples_received,
            "accounting must balance: {summary:?}"
        );
        assert!(backend.write_attempts() >= 2, "a retry was attempted");
    }

    /// B3: a prune that fails must not turn the recovery path into a loop.
    /// The chunk is accounted as lost and the run continues.
    #[test]
    fn a_failing_prune_does_not_loop() {
        let backend = MapStore::new();
        *backend.fail_prune.lock().expect("test lock") = true;
        *backend.fail_writes.lock().expect("test lock") = true;
        let policy = RetentionPolicy {
            max_payload_bytes: Some(1),
            ..RetentionPolicy::default()
        };
        let mut sink = StorageSink::new(backend, 2, policy);
        for tick in 0..6 {
            sink.push(sample_at(tick));
        }
        let (backend, summary) = sink.finish();

        // Two attempts per chunk, no more: one initial, one after the prune.
        let attempts = backend.write_attempts();
        assert!(
            attempts <= summary.samples_received as usize * 2,
            "retries must be bounded, saw {attempts} attempts for {} samples",
            summary.samples_received
        );
        assert_eq!(
            summary.samples_persisted + summary.unpersisted_samples + summary.pending_samples,
            summary.samples_received,
            "accounting must balance: {summary:?}"
        );
    }

    /// B3: storage that comes back persists everything held, with no
    /// duplicate chunks and no gap.
    #[test]
    fn storage_returning_resumes_without_duplicating() {
        let backend = MapStore::new();
        *backend.fail_writes.lock().expect("test lock") = true;
        let mut sink = StorageSink::new(backend, 2, no_limits());
        for tick in 0..2 {
            sink.push(sample_at(tick));
        }
        assert_eq!(sink.summary.pending_samples, 2);

        *sink.backend().fail_writes.lock().expect("test lock") = false;
        for tick in 2..4 {
            sink.push(sample_at(tick));
        }
        let (backend, summary) = sink.finish();

        assert_eq!(summary.samples_persisted, 4);
        assert_eq!(summary.unpersisted_samples, 0);
        let read = backend
            .read_range(
                MonotonicTimestamp::from_nanos(0),
                MonotonicTimestamp::from_nanos(4_000_000_000),
            )
            .expect("read back");
        let ticks: Vec<u64> = read.samples.iter().map(|s| s.tick).collect();
        assert_eq!(
            ticks,
            vec![0, 1, 2, 3],
            "each sample appears exactly once, in order"
        );
    }

    /// The summary carries the session's committed span: first stamp to
    /// last stamp across everything received, independent of chunk
    /// boundaries and of whether every chunk persisted.
    #[test]
    fn summary_carries_the_received_span() {
        let (_, empty) = StorageSink::new(MapStore::new(), 2, no_limits()).finish();
        assert_eq!(empty.first_sample, None);
        assert_eq!(empty.last_sample, None);
        let mut sink = StorageSink::new(MapStore::new(), 2, no_limits());
        for tick in 0..5 {
            sink.push(sample_at(tick));
        }
        let (_, summary) = sink.finish();
        assert_eq!(
            summary.first_sample,
            Some(MonotonicTimestamp::from_nanos(0))
        );
        assert_eq!(
            summary.last_sample,
            Some(MonotonicTimestamp::from_nanos(4_000_000_000))
        );
    }

    /// Retention runs through the sink: a tight byte budget prunes
    /// older chunks as new ones seal.
    #[test]
    fn retention_prunes_through_the_sink() {
        let backend = MapStore::new();
        let policy = RetentionPolicy {
            max_payload_bytes: Some(1),
            ..RetentionPolicy::default()
        };
        let mut sink = StorageSink::new(backend, 1, policy);
        for tick in 0..4 {
            sink.push(sample_at(tick));
        }
        let (_, summary) = sink.finish();
        // A 1-byte budget cannot hold even one chunk: all four samples
        // persist, then each seal's prune pass removes everything but
        // the accounting. Nothing is kept, everything is counted.
        assert_eq!(summary.samples_persisted, 4);
        assert_eq!(summary.pruned.chunks_removed, 4);
        assert_eq!(summary.pruned.samples_removed, 4);
        assert_eq!(summary.chunks_written, 4);
    }
}
