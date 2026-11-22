//! Time and kernel-unit readers.
//!
//! These are the only places the collector turns kernel clocks and page
//! units into numbers. They live apart from the procfs watcher because
//! `ryuk-storage` and the runtime consume them without wanting a watcher.

use ryuk_core::time::{BootId, NANOS_PER_SEC};

const FALLBACK_CLK_TCK: u64 = 100;
const FALLBACK_PAGE_SIZE: u64 = 4096;

/// Exported (like [`boottime_nanos`]) because retention age is measured
/// on this same clock: storage compares chunk bounds against "now" from
/// the identical source the collector stamps with.
///
/// Infallible by construction (`rustix::time::clock_gettime` cannot
/// fail); the saturating math keeps a hypothetical negative reading from
/// becoming a huge bogus interval downstream.
pub fn monotonic_nanos() -> u64 {
    let spec = rustix::time::clock_gettime(rustix::time::ClockId::Monotonic);
    (spec.tv_sec.max(0) as u64)
        .saturating_mul(NANOS_PER_SEC)
        .saturating_add(spec.tv_nsec.max(0) as u64)
}

/// The identity of the running boot.
///
/// Read from the kernel's per-boot UUID, with `btime` (boot wall-clock
/// seconds) as a fallback: both change on every boot, which is all the
/// guarantee needed. Neither is readable only by root, so this works in the
/// unprivileged case that matters most.
///
/// The fallbacks are ordered by how precisely they identify a boot. A UUID
/// cannot collide; `btime` is a second-resolution wall clock, so two boots
/// within the same second would share it — not physically possible, but the
/// ordering says which assumption is being made. If neither file can be read
/// the result is `None`, and callers record no boot rather than inventing
/// one: a wrong boot id would merge two histories, which is the failure this
/// whole mechanism exists to prevent.
pub fn current_boot_id() -> Option<BootId> {
    if let Ok(raw) = std::fs::read_to_string("/proc/sys/kernel/random/boot_id")
        && let Some(id) = BootId::new(raw)
    {
        return Some(id);
    }
    let stat = std::fs::read_to_string("/proc/stat").ok()?;
    let btime = stat
        .lines()
        .find_map(|line| line.strip_prefix("btime "))?
        .trim();
    BootId::new(format!("btime-{btime}"))
}

/// Capture `CLOCK_BOOTTIME` as nanoseconds.
///
/// The suspend detector's second clock (see `ryuk-runtime`): unlike
/// `CLOCK_MONOTONIC`, boottime keeps counting across system suspend, so
/// `boottime_delta − monotonic_delta` over one tick is the time the
/// machine spent asleep. Same infallible contract as
/// [`self::monotonic_nanos`].
pub fn boottime_nanos() -> u64 {
    let spec = rustix::time::clock_gettime(rustix::time::ClockId::Boottime);
    (spec.tv_sec.max(0) as u64)
        .saturating_mul(NANOS_PER_SEC)
        .saturating_add(spec.tv_nsec.max(0) as u64)
}

/// Kernel clock tick rate (`USER_HZ`): jiffies per second as seen from
/// userspace, from the `AT_CLKTCK` auxv entry via `rustix`. Turns raw
/// `utime + stime` tick deltas into CPU percentages.
///
/// Never panics and never zero (CPU% divides by it later); falls back to
/// the conventional 100 Hz if the reading ever comes back empty.
pub fn clock_ticks_per_second() -> u64 {
    let hz = rustix::param::clock_ticks_per_second();
    if hz > 0 { hz } else { FALLBACK_CLK_TCK }
}

/// Page size in bytes, for converting `/proc/<pid>/stat` field 24
/// (`rss`, in pages) into bytes. Never panics, never zero (a zero page
/// size would zero every RSS reading).
pub fn page_size() -> u64 {
    let sz = rustix::param::page_size();
    if sz > 0 {
        sz as u64
    } else {
        FALLBACK_PAGE_SIZE
    }
}
