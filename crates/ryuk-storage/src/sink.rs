//! [`StorageSink`]: the pipeline's consumer that persists history.
//!
//! The sink assembles the HOT open chunk ([`ChunkBuilder`]), seals it
//! every `chunk_capacity` samples, and hands it to the [`ChunkStore`].
//! It is generic over the backend so the chunking/degraded-mode logic
//! is tested once, against any implementation of the boundary.
//!
//! Disk-full behavior (PLAN.md §7.6) is degraded persistence, never a
//! failed run: a refused write is counted, the samples it held are
//! counted as unpersisted, observation continues into a bounded HOT
//! buffer, and the *next* seal retries — recovery is automatic when
//! space returns. The summary tells the report exactly what happened.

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
    /// Sealed chunks written successfully.
    pub chunks_written: u64,
    /// Samples inside those chunks.
    pub samples_persisted: u64,
    pub payload_bytes_written: Option<u64>,
    /// Chunk writes the backend refused or failed. Each is also
    /// accounted sample-wise in `unpersisted_samples`.
    pub failed_chunk_writes: u64,
    /// Samples accepted from the pipeline but never persisted
    /// (degraded mode + failed chunks). Bounded by HOT memory either
    /// way — the builder holds at most one open chunk.
    pub unpersisted_samples: u64,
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
            self.persist(tail.samples.len() as u64, tail);
        }
        self.prune_quietly();
        (self.backend, self.summary)
    }

    /// Persist one sealed chunk's samples, degrading honestly on refusal.
    fn persist(&mut self, sample_count: u64, chunk: crate::chunk::StoredChunk) {
        let before = self.backend.payload_bytes().ok();
        match self.backend.store_chunk(&chunk, &self.policy) {
            Ok(()) => {
                if let Some(before) = before
                    && let Ok(after) = self.backend.payload_bytes()
                {
                    let delta = after.saturating_sub(before);
                    self.summary.payload_bytes_written = Some(
                        self.summary
                            .payload_bytes_written
                            .unwrap_or(0)
                            .saturating_add(delta),
                    );
                }
                if self.warned_degraded {
                    tracing::info!("storage recovered; persistence resumed");
                    self.warned_degraded = false;
                }
                self.summary.chunks_written += 1;
                self.summary.samples_persisted += sample_count;
            }
            Err(e) => {
                // Log once per episode, not once per chunk: a full disk
                // would otherwise spam one line per minute forever.
                if !self.warned_degraded {
                    tracing::warn!(error = %e, "storage degraded; samples will count as unpersisted until writes succeed");
                    self.warned_degraded = true;
                }
                self.summary.failed_chunk_writes += 1;
                self.summary.unpersisted_samples += sample_count;
            }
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
        // The span tracks *received* samples, not persisted ones: the
        // read-back range is the session's committed time, and any gap
        // between received and persisted is counted (unpersisted_samples)
        // and reported, never hidden by narrowing the range.
        if self.summary.first_sample.is_none() {
            self.summary.first_sample = Some(sample.timestamp);
        }
        self.summary.last_sample = Some(sample.timestamp);
        if let Some(sealed) = self.builder.push(sample) {
            let count = sealed.samples.len() as u64;
            self.persist(count, sealed);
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
    use std::collections::BTreeMap;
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
    }

    impl MapStore {
        fn new() -> Self {
            Self {
                chunks: Mutex::new(BTreeMap::new()),
                sessions: Mutex::new(BTreeMap::new()),
                next_session: Mutex::new(0),
                fail_writes: Mutex::new(false),
            }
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
            if *self.fail_writes.lock().expect("test lock") {
                return Err(StorageError::Write("injected failure".to_string()));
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

    /// Recovery is automatic: writes failing then succeeding resume
    /// persistence without losing the samples that arrive after.
    #[test]
    fn recovers_when_writes_succeed_again() {
        let backend = MapStore::new();
        *backend.fail_writes.lock().expect("test lock") = true;
        let mut sink = StorageSink::new(backend, 2, no_limits());
        sink.push(sample_at(0));
        sink.push(sample_at(1)); // first chunk fails
        *sink.backend().fail_writes.lock().expect("test lock") = false;
        sink.push(sample_at(2));
        sink.push(sample_at(3)); // second chunk persists
        let (_, summary) = sink.finish();
        assert_eq!(summary.failed_chunk_writes, 1);
        assert_eq!(summary.unpersisted_samples, 2);
        assert_eq!(summary.chunks_written, 1);
        assert_eq!(summary.samples_persisted, 2);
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
