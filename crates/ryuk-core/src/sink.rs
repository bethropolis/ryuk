//! The observation sink seam: who receives captured observations.
//!
//! This trait lives in `ryuk-core` rather than the runtime on purpose:
//! it names only domain types (`RawSample`), performs no I/O, and both
//! the session (`ryuk-runtime`, which feeds sinks) and the storage
//! backend (`ryuk-storage`, which implements a persisting sink) depend
//! on it without depending on each other (PLAN.md §3 — the profiler's
//! model comes first, never the database).

use crate::sample::RawSample;

/// Receives observations as the session captures them, in capture order.
///
/// The default consumer is an in-memory `Vec` (see the session's short
/// `run`); a long-lived profiler implements this over a bounded buffer,
/// a file, or a downsampler instead, so hot memory stays flat no matter
/// how long the session runs (AGENTS.md §12).
pub trait ObservationSink {
    /// Accept one captured observation, in capture order.
    fn push(&mut self, sample: RawSample);
}

impl ObservationSink for Vec<RawSample> {
    fn push(&mut self, sample: RawSample) {
        // Fully qualified: an unqualified `self.push` would recurse into
        // this very trait method.
        <Vec<RawSample>>::push(self, sample);
    }
}
