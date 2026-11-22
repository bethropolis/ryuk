//! I/O collectors for ryuk: procfs-backed process sampling.
//!
//! Non-negotiable invariants (AGENT.md): PID identity is always
//! `(pid, start_time)` — never bare `pid` — and every fallible operation
//! returns a `Result` with a `thiserror`-derived error, never a panic.

pub mod clock;
pub mod discovery;
pub mod inspect;
pub mod pidfd;
pub mod procfs_backend;
pub mod scheduler;
pub mod tidfilter;
pub mod tracefs;

#[cfg(feature = "ebpf")]
pub mod ebpf;

pub use discovery::{discover_environment, discover_identity};
pub use pidfd::PidFd;
pub use procfs_backend::{
    CollectError, CommChange, ProcessDetails, ProcfsWatcher, TidScan, boottime_nanos,
    clock_ticks_per_second, current_boot_id, monotonic_nanos, page_size, process_details,
    scan_task_tids, task_tids,
};
pub use scheduler::{
    MAX_DRAIN_PER_TICK, SCHED_EVENT_LEN, SchedulerSource, SequenceTracker,
    SyntheticSchedulerSource, decode_wire_event,
};
pub use tidfilter::{
    FilterState, ReconcilePlan, TID_MAP_CAPACITY, TidFilter, TidMapError, reconcile,
};

#[cfg(feature = "ebpf")]
pub use ebpf::{EbpfError, EbpfSchedulerSource};
