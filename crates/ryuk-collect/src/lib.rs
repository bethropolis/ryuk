//! I/O collectors for ryuk: procfs-backed process sampling.
//!
//! Non-negotiable invariants (AGENT.md): PID identity is always
//! `(pid, start_time)` — never bare `pid` — and every fallible operation
//! returns a `Result` with a `thiserror`-derived error, never a panic.

pub mod procfs_backend;
pub mod session;

pub use procfs_backend::{CollectError, ProcfsWatcher, clock_ticks_per_second, page_size};
pub use session::{Session, SessionOutcome, SessionRun};
