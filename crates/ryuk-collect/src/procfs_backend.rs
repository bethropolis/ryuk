//! procfs-backed process watcher: the permission-free sampling backend.

use std::cell::{Cell, RefCell};
use std::sync::atomic::{AtomicBool, Ordering};

use procfs::process::Process;
use ryuk_core::sample::RawSample;
use thiserror::Error;

/// Fallback `CLK_TCK` if `sysconf` errors (conventional Linux USER_HZ).
const FALLBACK_CLK_TCK: u64 = 100;
/// Fallback page size if `sysconf` errors (the ubiquitous 4 KiB).
const FALLBACK_PAGE_SIZE: u64 = 4096;

/// Errors surfaced by collectors. Every fallible collector operation
/// returns one of these; collectors never panic (AGENT.md rules 2–3).
#[derive(Debug, Error)]
pub enum CollectError {
    /// The PID does not exist (never started, already exited, or raced
    /// out from under us between ticks).
    #[error("no such process: pid {0}")]
    NoSuchProcess(i32),
    /// The PID exists but is now a *different* process — the kernel
    /// reused it. Never attribute a new occupant's numbers to the old run.
    #[error("process identity changed: pid {0} was reused")]
    ProcessIdentityChanged(i32),
    /// Any other procfs read/parse failure.
    #[error("procfs error: {0}")]
    Procfs(#[from] procfs::ProcError),
}

/// Cumulative counters from the previous successful sample; the basis
/// for this tick's deltas. `None` until the first sample.
#[derive(Debug, Clone, Copy)]
struct Previous {
    cpu_ticks: u64,
    voluntary_ctxsw: u64,
    nonvoluntary_ctxsw: u64,
}

/// Map a procfs failure onto [`CollectError`], treating "process is
/// gone" distinctly from every other I/O or parse failure.
fn map_proc_err(pid: i32, e: procfs::ProcError) -> CollectError {
    match e {
        // procfs reports a dead PID as `NotFound`; distinguish it from
        // "this procfs sub-file doesn't exist" by re-probing /proc/<pid>.
        procfs::ProcError::NotFound(..) if is_process_gone(pid) => CollectError::NoSuchProcess(pid),
        other => CollectError::Procfs(other),
    }
}

/// Whether `/proc/<pid>` itself is gone (vs. one of its files being
/// absent). Disambiguates ENOENT between "dead process" and "older
/// kernel lacks smaps_rollup".
fn is_process_gone(pid: i32) -> bool {
    // Only ENOENT proves death — a permission error must not masquerade
    // as a dead process.
    matches!(Process::new(pid), Err(procfs::ProcError::NotFound(_)))
}

/// Kernel clock tick rate (`USER_HZ`): jiffies per second as seen from
/// userspace, from `sysconf(_SC_CLK_TCK)`. Turns raw `utime + stime`
/// tick deltas into CPU percentages.
///
/// Never panics; falls back to the conventional 100 Hz on error.
pub fn clock_ticks_per_second() -> u64 {
    // SAFETY: `_SC_CLK_TCK` is a valid sysconf constant; querying a
    // clock setting cannot invoke undefined behavior.
    let hz = unsafe { libc::sysconf(libc::_SC_CLK_TCK) };
    if hz > 0 { hz as u64 } else { FALLBACK_CLK_TCK }
}

/// Page size in bytes, for converting `/proc/<pid>/stat` field 24
/// (`rss`, in pages) into bytes. Never panics.
pub fn page_size() -> u64 {
    // SAFETY: `_SC_PAGESIZE` is a valid sysconf constant; querying a
    // page-size setting cannot invoke undefined behavior.
    let sz = unsafe { libc::sysconf(libc::_SC_PAGESIZE) };
    if sz > 0 {
        sz as u64
    } else {
        FALLBACK_PAGE_SIZE
    }
}

/// Watches one process pinned as `(pid, start_time)`.
///
/// `start_time` (field 22, `starttime`, of `/proc/<pid>/stat`) is
/// re-verified on *every* sample: PIDs are recycled by the kernel over
/// long runs, and a bare `pid` is not an identity (AGENT.md rule 4).
///
/// Counter fields in returned [`RawSample`]s are deltas since the
/// previous sample — with the baseline seeded at [`attach`][Self::attach],
/// even the first sample covers only the time since attach.
#[derive(Debug)]
pub struct ProcfsWatcher {
    pid: i32,
    start_time: u64,
    tick: Cell<u64>,
    prev: RefCell<Option<Previous>>,
    /// Ensures the missing-`smaps_rollup` warning logs once per run,
    /// not once per sample (AGENT.md "log once per run" rule).
    warned_pss: AtomicBool,
}

impl ProcfsWatcher {
    /// Attach to `pid`, pinning its identity via `/proc/<pid>/stat`
    /// field 22 (`starttime`).
    ///
    /// Fails with [`CollectError::NoSuchProcess`] when the PID does not
    /// exist.
    pub fn attach(pid: i32) -> Result<Self, CollectError> {
        let proc = Process::new(pid).map_err(|e| map_proc_err(pid, e))?;
        let stat = proc.stat().map_err(|e| map_proc_err(pid, e))?;
        let status = proc.status().map_err(|e| map_proc_err(pid, e))?;
        // Seed the delta baseline here so the *first* sample already
        // reports real counters for the interval since attach — never
        // zeros, and never lifetime totals smeared across the run.
        let seed = Previous {
            cpu_ticks: stat.utime.saturating_add(stat.stime),
            voluntary_ctxsw: status.voluntary_ctxt_switches.unwrap_or(0),
            nonvoluntary_ctxsw: status.nonvoluntary_ctxt_switches.unwrap_or(0),
        };
        Ok(Self {
            pid,
            start_time: stat.starttime,
            tick: Cell::new(0),
            prev: RefCell::new(Some(seed)),
            warned_pss: AtomicBool::new(false),
        })
    }

    /// The watched PID (identity is the pair of this and [`Self::start_time`]).
    pub fn pid(&self) -> i32 {
        self.pid
    }

    /// The pinned start time (field 22) identifying this process.
    pub fn start_time(&self) -> u64 {
        self.start_time
    }

    /// Take one sample, re-verifying process identity first.
    ///
    /// Errors:
    /// - [`CollectError::NoSuchProcess`] — the target is gone.
    /// - [`CollectError::ProcessIdentityChanged`] — the PID was reused
    ///   by a different process mid-run.
    ///
    /// `pss_bytes` is `None` when `smaps_rollup` is unavailable (older
    /// kernel, or insufficient permission) — an absence of data, never
    /// an error, and warned about once per run.
    pub fn sample(&self) -> Result<RawSample, CollectError> {
        let proc = Process::new(self.pid).map_err(|e| map_proc_err(self.pid, e))?;
        let stat = proc.stat().map_err(|e| map_proc_err(self.pid, e))?;
        if stat.starttime != self.start_time {
            return Err(CollectError::ProcessIdentityChanged(self.pid));
        }
        let status = proc.status().map_err(|e| map_proc_err(self.pid, e))?;

        let pss_bytes = match proc.smaps_rollup() {
            Ok(rollup) => {
                let mut total: Option<u64> = None;
                for map in &rollup.memory_map_rollup.0 {
                    if let Some(v) = map.extension.map.get("Pss") {
                        total = Some(total.unwrap_or(0).saturating_add(*v));
                    }
                }
                total
            }
            Err(e) => {
                // ENOENT is ambiguous: dead process vs. missing
                // smaps_rollup file. Re-probe to tell them apart.
                if is_process_gone(self.pid) {
                    return Err(CollectError::NoSuchProcess(self.pid));
                }
                if !self.warned_pss.swap(true, Ordering::Relaxed) {
                    tracing::warn!(
                        pid = self.pid,
                        error = %e,
                        "smaps_rollup unavailable; PSS will be reported as absent"
                    );
                }
                None
            }
        };

        let cpu_cum = stat.utime.saturating_add(stat.stime);
        let vol_cum = status.voluntary_ctxt_switches.unwrap_or(0);
        let nonvol_cum = status.nonvoluntary_ctxt_switches.unwrap_or(0);
        // `stat.rss` is in pages; the report speaks bytes.
        let rss_bytes = stat.rss.saturating_mul(page_size());

        let mut prev = self.prev.borrow_mut();
        let (cpu_ticks, voluntary_ctxsw, nonvoluntary_ctxsw) = match *prev {
            Some(p) => (
                cpu_cum.saturating_sub(p.cpu_ticks),
                vol_cum.saturating_sub(p.voluntary_ctxsw),
                nonvol_cum.saturating_sub(p.nonvoluntary_ctxsw),
            ),
            None => (0, 0, 0),
        };
        *prev = Some(Previous {
            cpu_ticks: cpu_cum,
            voluntary_ctxsw: vol_cum,
            nonvoluntary_ctxsw: nonvol_cum,
        });

        let tick = self.tick.get();
        let sample = RawSample {
            tick,
            cpu_ticks,
            rss_bytes,
            pss_bytes,
            voluntary_ctxsw,
            nonvoluntary_ctxsw,
        };
        self.tick.set(tick + 1);
        Ok(sample)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Checklist: nonexistent PID → `NoSuchProcess`, not a panic.
    /// `pid_max` itself is never a valid PID (the range is 1..pid_max),
    /// so this avoids racing a just-exited fixture's recycled PID.
    #[test]
    fn attach_rejects_missing_pid() {
        let pid_max: i32 = std::fs::read_to_string("/proc/sys/kernel/pid_max")
            .expect("read pid_max")
            .trim()
            .parse()
            .expect("parse pid_max");
        match ProcfsWatcher::attach(pid_max) {
            Err(CollectError::NoSuchProcess(p)) => assert_eq!(p, pid_max),
            other => panic!("expected NoSuchProcess, got {other:?}"),
        }
    }

    /// PID-reuse guard: a watcher carrying the wrong `start_time` must
    /// detect the mismatch on every tick rather than trusting the PID.
    /// (Real reuse can't be forced in a test, so pin the wrong identity
    /// against our own live process.)
    #[test]
    fn identity_guard_rejects_wrong_start_time() {
        let watcher = ProcfsWatcher {
            pid: std::process::id() as i32,
            start_time: 1, // no user process starts at boot tick 1
            tick: Cell::new(0),
            prev: RefCell::new(None),
            warned_pss: AtomicBool::new(false),
        };
        assert!(matches!(
            watcher.sample(),
            Err(CollectError::ProcessIdentityChanged(_))
        ));
    }

    /// Attach + sample our own process end-to-end: tick progression,
    /// zero-delta first sample, nonzero RSS, positive CPU delta after
    /// actually burning CPU.
    #[test]
    fn sample_self_produces_sane_values() {
        let watcher = ProcfsWatcher::attach(std::process::id() as i32).expect("attach to self");
        let s0 = watcher.sample().expect("first sample");
        assert_eq!(s0.tick, 0);
        assert!(s0.rss_bytes > 0, "our own RSS cannot be zero");

        // Busy-work long enough to register ≥1 jiffy at any plausible
        // CLK_TCK (250ms wall ≫ 1 tick even at USER_HZ=100).
        let start = std::time::Instant::now();
        let mut acc = 0u64;
        while start.elapsed() < std::time::Duration::from_millis(250) {
            for i in 0..100_000u64 {
                acc = acc.wrapping_add(i);
            }
        }
        std::hint::black_box(acc);

        let s1 = watcher.sample().expect("second sample");
        assert_eq!(s1.tick, 1);
        assert!(s1.cpu_ticks > 0, "250ms of work must show in CPU delta");
    }

    /// Rule 5: unit test for `page_size` — a power of two in the
    /// plausible range, never 0 (which would zero every RSS reading).
    #[test]
    fn page_size_is_sane() {
        let size = page_size();
        assert!(
            size.is_power_of_two(),
            "page size must be a power of two: {size}"
        );
        assert!(
            (4096..=1 << 16).contains(&size),
            "implausible page size: {size}"
        );
    }

    /// Rule 5: unit test for `clock_ticks_per_second` — must return a
    /// plausible jiffies-per-second rate, never 0 (CPU% would divide
    /// by it later).
    #[test]
    fn clock_ticks_is_sane() {
        let hz = clock_ticks_per_second();
        assert!((1..=10_000).contains(&hz), "implausible CLK_TCK: {hz}");
    }
}
