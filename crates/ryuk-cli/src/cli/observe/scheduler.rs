//! Scheduler source attachment, including the no-feature degradation.

use ryuk_collect::SchedulerSource;

#[cfg(feature = "ebpf")]
use ryuk_collect::EbpfSchedulerSource;

/// Attach the eBPF scheduler source for `pid`.
///
/// `None` degrades to sourceless profiling with exactly one warning on
/// stderr — basic profiling continues either way (PLAN.md §8.3). The
/// warning names the cause for the configuration at hand (build
/// without the feature, or a refused load), so the report's
/// "unavailable" line never leaves the operator guessing.
#[cfg(feature = "ebpf")]
pub(crate) fn maybe_scheduler_source(pid: i32) -> Option<Box<dyn SchedulerSource>> {
    match EbpfSchedulerSource::attach(pid) {
        Ok(source) => Some(Box::new(source)),
        Err(error) => {
            eprintln!(
                "ryuk: scheduler tracing unavailable ({error}); continuing without wakeup telemetry"
            );
            None
        }
    }
}

/// Without the `ebpf` build there is no loader to attempt: same
/// degrade-and-warn contract, with the build named as the cause.
#[cfg(not(feature = "ebpf"))]
pub(crate) fn maybe_scheduler_source(_pid: i32) -> Option<Box<dyn SchedulerSource>> {
    eprintln!(
        "ryuk: scheduler tracing unavailable (binary built without the `ebpf` feature); continuing without wakeup telemetry"
    );
    None
}
