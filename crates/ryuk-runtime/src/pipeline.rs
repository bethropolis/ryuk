//! The bounded producer → consumer queue and its backpressure accounting.

use std::collections::VecDeque;
use std::sync::{Condvar, Mutex};

use ryuk_core::sample::RawSample;

use crate::events::TelemetryLoss;

/// How many samples the producer → consumer channel stages before
/// backpressure engages. At a 1 Hz cadence this is about a minute of
/// observations; a [`RawSample`] is well under 100 bytes, so the hot
/// bound is a few KiB regardless of session length.
pub const DEFAULT_PIPELINE_CAPACITY: usize = 64;

pub(crate) struct Pipeline {
    state: Mutex<PipelineState>,
    not_empty: Condvar,
    capacity: usize,
}

struct PipelineState {
    queue: VecDeque<RawSample>,
    closed: bool,
    dropped_samples: u64,
}

impl Pipeline {
    /// Stage up to `capacity` samples; clamped to at least 1 like every
    /// other total constructor in this codebase.
    pub(crate) fn new(capacity: usize) -> Self {
        Self {
            state: Mutex::new(PipelineState {
                queue: VecDeque::with_capacity(capacity.max(1)),
                closed: false,
                dropped_samples: 0,
            }),
            not_empty: Condvar::new(),
            capacity: capacity.max(1),
        }
    }

    /// Stage one sample, discarding the oldest staged sample (and
    /// counting it) when full. Never blocks: a slow sink costs data,
    /// never sampler progress or memory.
    pub(crate) fn push(&self, sample: RawSample) {
        let mut state = self.lock();
        if state.queue.len() >= self.capacity {
            state.queue.pop_front();
            state.dropped_samples += 1;
        }
        state.queue.push_back(sample);
        self.not_empty.notify_one();
    }

    /// Take the oldest staged sample, blocking while the queue is empty
    /// and open. Returns `None` once closed *and* drained — the consumer
    /// loop's exact termination condition on every path.
    pub(crate) fn pop(&self) -> Option<RawSample> {
        let mut state = self.lock();
        loop {
            if let Some(sample) = state.queue.pop_front() {
                return Some(sample);
            }
            if state.closed {
                return None;
            }
            state = self.wait(state);
        }
    }

    /// Stop accepting shutdown races: no further samples will arrive.
    /// Wakes the consumer so it drains whatever remains, then observes
    /// `closed && empty` and returns.
    pub(crate) fn close(&self) {
        self.lock().closed = true;
        self.not_empty.notify_all();
    }

    /// Samples dropped so far. Read once, after the consumer joined, so
    /// the count is final. Scheduler loss is unknown to the pipeline —
    /// the session fills it from the event source at finalize.
    pub(crate) fn loss(&self) -> TelemetryLoss {
        TelemetryLoss {
            dropped_samples: self.lock().dropped_samples,
            lost_scheduler_events: 0,
        }
    }

    /// Lock, tolerating poisoning: a panicked holder's data is still
    /// valid here (plain counters and samples), and the data path must
    /// stay total rather than cascade one thread's panic into another's.
    fn lock(&self) -> std::sync::MutexGuard<'_, PipelineState> {
        self.state
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
    }

    /// Wait, tolerating poisoning the same way as [`lock`][Self::lock].
    fn wait<'a>(
        &self,
        guard: std::sync::MutexGuard<'a, PipelineState>,
    ) -> std::sync::MutexGuard<'a, PipelineState> {
        self.not_empty
            .wait(guard)
            .unwrap_or_else(|poison| poison.into_inner())
    }
}
