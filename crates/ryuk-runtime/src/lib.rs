//! ryuk's long-running runtime: session lifecycle plus bounded ingest.
//!
//! The dependency direction flows inward (PLAN.md §3): this crate sits
//! between the CLI and the collectors. It owns *when and how*
//! observations move — attach, absolute-deadline scheduling, the bounded
//! producer → consumer pipeline, backpressure accounting, suspend
//! detection — while `ryuk-collect` owns *what* is observed (procfs,
//! pidfds, and later eBPF) and `ryuk-core` owns pure domain logic.
//!
//! The crate is deliberately thread-light: one sampler thread plus one
//! consumer thread per running session, both joined before the run
//! returns. No global threads, no daemon by default (PLAN.md §6.5).

pub mod session;

// `ObservationSink` lives in `ryuk-core` (the domain seam both sides
// share); re-exported here so existing `ryuk_runtime::ObservationSink`
// paths keep working.
pub use ryuk_core::sink::ObservationSink;
pub use session::{
    CancellationToken, SamplingGap, Session, SessionEvent, SessionOutcome, SessionRun,
    SessionSummary, TelemetryLoss,
};
