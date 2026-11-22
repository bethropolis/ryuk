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
//!
//! Waiting is the runtime's other half: [`engine`] multiplexes the cadence
//! timer, the target's pidfd, cancellation, and kernel-event descriptors
//! into a single blocking `epoll_wait`, so an idle observer costs the
//! machine nothing.

pub mod broadcaster;
pub mod cancel;
pub mod delays;
pub mod engine;
pub mod events;
pub mod pipeline;
pub mod session;

pub use broadcaster::{LiveBroadcaster, NoObserver, SessionObserver};
pub use engine::{CancelSignal, EventEngine, Signals};

// `ObservationSink` lives in `ryuk-core` (the domain seam both sides
// share); re-exported here so existing `ryuk_runtime::ObservationSink`
// paths keep working.
pub use ryuk_core::sink::ObservationSink;
pub use session::{
    CancellationToken, SamplingGap, Session, SessionEvent, SessionOutcome, SessionRun,
    SessionSummary, TelemetryLoss,
};
