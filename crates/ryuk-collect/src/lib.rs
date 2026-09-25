//! I/O collectors for ryuk: procfs-backed process sampling.
//!
//! Non-negotiable invariants (AGENT.md): PID identity is always
//! `(pid, start_time)` — never bare `pid` — and every fallible operation
//! returns a `Result` with a `thiserror`-derived error, never a panic.

pub mod pidfd;
pub mod procfs_backend;
pub mod scheduler;

#[cfg(feature = "ebpf")]
pub mod ebpf;

pub use pidfd::PidFd;
pub use procfs_backend::{
    CollectError, CommChange, ProcessDetails, ProcfsWatcher, boottime_nanos,
    clock_ticks_per_second, monotonic_nanos, page_size, process_details, task_tids,
};
pub use scheduler::{
    MAX_DRAIN_PER_TICK, SCHED_EVENT_LEN, SchedulerSource, SequenceTracker,
    SyntheticSchedulerSource, decode_wire_event,
};

#[cfg(feature = "ebpf")]
pub use ebpf::{EbpfError, EbpfSchedulerSource};
