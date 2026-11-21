//! procfs-backed process watcher: the permission-free sampling backend.

use std::cell::{Cell, RefCell};
use std::sync::atomic::{AtomicBool, Ordering};

use procfs::process::Process;
use ryuk_core::plan::ObservationPlan;
use ryuk_core::sample::RawSample;
use ryuk_core::time::{BootId, MonotonicTimestamp, NANOS_PER_SEC};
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
    /// A kernel event multiplexer call failed (`epoll`, `timerfd`,
    /// `eventfd`, `write` to a cancellation eventfd).
    ///
    /// Distinct from a procfs failure on purpose: this says the *profiler's
    /// own* plumbing broke, never that the target misbehaved.
    #[error("event engine error: {0}")]
    Engine(#[from] std::io::Error),
}

/// Capture `CLOCK_MONOTONIC` as nanoseconds.
///
/// This is the collector-side timestamp source: every observation is
/// stamped at capture time, and `ryuk-core` only ever sees the resulting
/// data. `CLOCK_MONOTONIC` is elapsed-time data, not wall-clock time —
/// see [`MonotonicTimestamp`] for why that distinction matters.
///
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

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProcessDetails {
    pub comm: String,
    pub cmdline: String,
    pub start_time: u64,
}

pub fn process_details(pid: i32) -> Result<ProcessDetails, CollectError> {
    let process = Process::new(pid).map_err(|error| map_proc_err(pid, error))?;
    let stat = process.stat().map_err(|error| map_proc_err(pid, error))?;
    let arguments = process
        .cmdline()
        .map_err(|error| map_proc_err(pid, error))?;
    let cmdline = if arguments.is_empty() {
        stat.comm.clone()
    } else {
        arguments.join(" ")
    };
    Ok(ProcessDetails {
        comm: stat.comm,
        cmdline,
        start_time: stat.starttime,
    })
}

/// The result of reading `/proc/<pid>/task`.
///
/// Whether the read was *complete* is part of the answer, and that is the
/// point. A scan that saw three of a target's nine threads is not a scan
/// that says "six threads died", and the eBPF tid filter must not be told
/// that: acting on a partial read silently disarms live threads, which
/// looks exactly like a target that stopped generating scheduler events.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TidScan {
    /// The tids actually seen.
    pub tids: Vec<u32>,
    /// Directory entries that could not be turned into a tid — an
    /// unreadable entry, or a name that is not a tid. Non-zero means the
    /// scan is partial.
    pub unreadable: usize,
    /// The task directory itself could not be opened: the target exited,
    /// or permissions changed. Distinct from "no threads", and from
    /// "partial".
    pub failed: bool,
}

impl TidScan {
    /// A scan whose result must not be treated as authoritative.
    pub fn is_partial(&self) -> bool {
        self.failed || self.unreadable > 0
    }
}

/// Read `pid`'s thread ids from `/proc/<pid>/task`.
///
/// The eBPF loader refreshes its in-kernel tid filter from this once per
/// tick: new threads become visible within one interval, dead ones stop
/// matching.
pub fn scan_task_tids(pid: i32) -> TidScan {
    let entries = match std::fs::read_dir(format!("/proc/{pid}/task")) {
        Ok(entries) => entries,
        Err(_) => {
            return TidScan {
                tids: Vec::new(),
                unreadable: 0,
                failed: true,
            };
        }
    };
    let mut scan = TidScan::default();
    // A read_dir iterator that itself errors mid-way is a partial read, not
    // the end of the list: `flatten()` would swallow that and quietly
    // shrink the result.
    for entry in entries {
        match entry {
            Ok(entry) => {
                let name = entry.file_name();
                let Some(text) = name.to_str() else {
                    scan.unreadable += 1;
                    continue;
                };
                match text.parse::<u32>() {
                    Ok(tid) => scan.tids.push(tid),
                    Err(_) => scan.unreadable += 1,
                }
            }
            Err(_) => scan.unreadable += 1,
        }
    }
    scan
}

/// Thread ids of `pid`'s thread group, from `/proc/<pid>/task`.
///
/// A thin wrapper for callers that only need the ids and do not reconcile
/// anything. The eBPF loader uses [`scan_task_tids`] instead, because it
/// needs to know whether the list is trustworthy.
pub fn task_tids(pid: i32) -> Vec<u32> {
    let scan = scan_task_tids(pid);
    if scan.is_partial() {
        return Vec::new();
    }
    scan.tids
}

/// A main-thread `comm` change observed between two samples.
///
/// The kernel rewrites `comm` on `execve`, so a change is consistent with
/// the target having exec'd — but threads can also rename themselves via
/// `prctl`/`pthread_setname_np`, so this is a heuristic, not proof. Exact
/// exec tracing (a `sched_process_exec` event source) is a later phase;
/// until then the session records the raw fact and the report says
/// "suspected".
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CommChange {
    /// `comm` at the previous sample.
    pub before: String,
    /// `comm` now.
    pub after: String,
}
/// Watches one process pinned as `(pid, start_time)`.
///
/// `start_time` (field 22, `starttime`, of `/proc/<pid>/stat`) is
/// re-verified on *every* sample: PIDs are recycled by the kernel over
/// long runs, and a bare `pid` is not an identity (AGENT.md rule 4).
///
/// Returned [`RawSample`]s carry cumulative kernel counters plus a
/// monotonic capture timestamp; deltas are derived later from
/// consecutive observations (PLAN.md §4, tasks 0.1–0.2).
#[derive(Debug)]
pub struct ProcfsWatcher {
    pid: i32,
    start_time: u64,
    tick: Cell<u64>,
    /// Ensures the missing-`smaps_rollup` warning logs once per run,
    /// not once per sample (AGENT.md "log once per run" rule).
    warned_pss: AtomicBool,
    /// Same once-per-run warning for an unreadable `/proc/<pid>/io`.
    warned_io: AtomicBool,
    /// Main-thread `comm` at the previous sample, for exec-heuristic
    /// detection. `RefCell` because sampling takes `&self`.
    comm: RefCell<String>,
    /// A pending comm change not yet drained via
    /// [`take_comm_change`][Self::take_comm_change].
    pending_comm: RefCell<Option<CommChange>>,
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
        Ok(Self {
            pid,
            start_time: stat.starttime,
            tick: Cell::new(0),
            warned_pss: AtomicBool::new(false),
            warned_io: AtomicBool::new(false),
            comm: RefCell::new(stat.comm.clone()),
            pending_comm: RefCell::new(None),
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

    /// Drain a pending main-thread `comm` change, if one was observed
    /// since the last drain. The session calls this once per tick and
    /// turns the raw fact into a lifecycle event; an undrained change is
    /// overwritten by a newer one rather than queued, so this never
    /// grows memory.
    pub fn take_comm_change(&self) -> Option<CommChange> {
        self.pending_comm.borrow_mut().take()
    }

    /// Take one full sample, re-verifying process identity first.
    ///
    /// Equivalent to [`sample_with_plan`][Self::sample_with_plan] under
    /// [`ObservationPlan::all`]: every metric, every tick.
    ///
    /// Errors: [`CollectError::NoSuchProcess`] when the target is gone,
    /// [`CollectError::ProcessIdentityChanged`] when the PID was reused
    /// by a different process mid-run.
    pub fn sample(&self) -> Result<RawSample, CollectError> {
        self.sample_with_plan(&ObservationPlan::all())
    }

    /// Take one sample under `plan`, re-verifying process identity
    /// first — the identity check always runs, regardless of the plan.
    ///
    /// Skipped metrics come back as `None` ("not collected"), and
    /// their procfs reads are skipped, not merely hidden downstream:
    ///
    /// - `stat` is always read (the identity anchor; CPU + RSS derive
    ///   from its already-parsed fields at zero marginal cost).
    /// - `status` is read only when `plan.context_switches`.
    /// - `smaps_rollup` is read only when [`wants_pss`][ObservationPlan::wants_pss]
    ///   holds for this tick — the one genuinely expensive read.
    /// - `/proc/<pid>/io` is read only when [`wants_io`][ObservationPlan::wants_io]
    ///   holds for this tick — its own independent cadence.
    ///
    /// Every sample also compares the main-thread `comm` against the
    /// previous tick; a change stages a [`CommChange`] for
    /// [`take_comm_change`][Self::take_comm_change]. Identity (`starttime`)
    /// is checked before any of this, so a recycled PID never reaches the
    /// comm comparison.
    ///
    /// Errors: same as [`sample`][Self::sample]. Unavailable PSS or I/O
    /// (older kernel, insufficient permission) is `None` — an absence of
    /// data, never an error, warned about once per run each.
    pub fn sample_with_plan(&self, plan: &ObservationPlan) -> Result<RawSample, CollectError> {
        let proc = Process::new(self.pid).map_err(|e| map_proc_err(self.pid, e))?;
        let stat = proc.stat().map_err(|e| map_proc_err(self.pid, e))?;
        if stat.starttime != self.start_time {
            return Err(CollectError::ProcessIdentityChanged(self.pid));
        }
        let status = if plan.context_switches {
            Some(proc.status().map_err(|e| map_proc_err(self.pid, e))?)
        } else {
            None
        };

        let tick = self.tick.get();
        let pss_bytes = if plan.wants_pss(tick) {
            match proc.smaps_rollup() {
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
            }
        } else {
            None
        };

        let (io_read_bytes, io_write_bytes, io_rchar_bytes, io_wchar_bytes) = if plan.wants_io(tick)
        {
            match proc.io() {
                Ok(io) => (
                    Some(io.read_bytes),
                    Some(io.write_bytes),
                    Some(io.rchar),
                    Some(io.wchar),
                ),
                Err(e) => {
                    // Same ENOENT ambiguity as `smaps_rollup`: dead
                    // process vs. unreadable file. Re-probe to tell them
                    // apart.
                    if is_process_gone(self.pid) {
                        return Err(CollectError::NoSuchProcess(self.pid));
                    }
                    if !self.warned_io.swap(true, Ordering::Relaxed) {
                        tracing::warn!(
                            pid = self.pid,
                            error = %e,
                            "/proc io unavailable; I/O bytes will be reported as absent"
                        );
                    }
                    (None, None, None, None)
                }
            }
        } else {
            (None, None, None, None)
        };

        // A changed main-thread `comm` is consistent with execve (see
        // `CommChange` for the caveat). Stage it for the session to drain;
        // the stored identity moves forward so each change reports once.
        if stat.comm != *self.comm.borrow() {
            let before = std::mem::replace(&mut *self.comm.borrow_mut(), stat.comm.clone());
            *self.pending_comm.borrow_mut() = Some(CommChange {
                before,
                after: stat.comm.clone(),
            });
        }

        // `stat.rss` is in pages; the report speaks bytes.
        let sample = RawSample {
            timestamp: MonotonicTimestamp::from_nanos(monotonic_nanos()),
            tick,
            cpu_ticks: plan.cpu.then(|| stat.utime.saturating_add(stat.stime)),
            rss_bytes: plan.memory.then(|| stat.rss.saturating_mul(page_size())),
            pss_bytes,
            // An unreadable field is absent, not zero: a zero would be a
            // claim about the target that `/proc` never made (REVIEW §4).
            voluntary_ctxsw: status.as_ref().and_then(|s| s.voluntary_ctxt_switches),
            nonvoluntary_ctxsw: status.as_ref().and_then(|s| s.nonvoluntary_ctxt_switches),
            io_read_bytes,
            io_write_bytes,
            io_rchar_bytes,
            io_wchar_bytes,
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
            warned_pss: AtomicBool::new(false),
            warned_io: AtomicBool::new(false),
            comm: RefCell::new(String::new()),
            pending_comm: RefCell::new(None),
        };
        assert!(matches!(
            watcher.sample(),
            Err(CollectError::ProcessIdentityChanged(_))
        ));
    }

    /// Attach + sample our own process end-to-end: tick progression,
    /// timestamp ordering, cumulative counters, nonzero RSS, and a
    /// positive CPU delta after actually burning CPU.
    #[test]
    fn sample_self_produces_sane_values() {
        let watcher = ProcfsWatcher::attach(std::process::id() as i32).expect("attach to self");
        let s0 = watcher.sample().expect("first sample");
        assert_eq!(s0.tick, 0);
        assert!(s0.rss_bytes.unwrap_or(0) > 0, "our own RSS cannot be zero");
        // Cumulative model: the first sample already carries the
        // process's lifetime totals, never zeros.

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
        assert!(
            s1.timestamp >= s0.timestamp,
            "timestamps must not go backwards"
        );
        assert!(
            s1.cpu_ticks.unwrap_or(0) >= s0.cpu_ticks.unwrap_or(0),
            "cumulative CPU must not go backwards"
        );
        assert!(
            s1.cpu_ticks_since(&s0).unwrap_or(0) > 0,
            "250ms of work must show in the CPU delta"
        );
    }

    /// A disabled metric is `None`, not zero: unknown is unknown.
    /// (`status`/`smaps_rollup` absence is structural here — the plan
    /// skips the reads — not environmental, so no fixture needed.)
    #[test]
    fn disabled_metrics_come_back_none_not_zero() {
        let watcher = ProcfsWatcher::attach(std::process::id() as i32).expect("attach to self");
        let plan = ObservationPlan {
            cpu: false,
            memory: true,
            context_switches: false,
            io: false,
            scheduler: false,
            pss_every_n_ticks: 0,
            io_every_n_ticks: 0,
        };
        let sample = watcher.sample_with_plan(&plan).expect("sample");
        assert_eq!(sample.cpu_ticks, None);
        assert!(sample.rss_bytes.is_some());
        assert_eq!(sample.pss_bytes, None);
        assert_eq!(sample.voluntary_ctxsw, None);
        assert_eq!(sample.nonvoluntary_ctxsw, None);
        assert_eq!(sample.io_read_bytes, None);
        assert_eq!(sample.io_write_bytes, None);
        assert_eq!(sample.io_rchar_bytes, None);
        assert_eq!(sample.io_wchar_bytes, None);
    }

    /// PSS cadence is honored: with `pss_every_n_ticks = 3`, only
    /// ticks 0, 3, 6, … attempt the read (each may still be `None`
    /// for environmental reasons — what matters is the tick pattern).
    ///
    /// PSS is mapper-count sensitive by nature, so each successful
    /// read only needs the shape `Some(_)`, not a stable value.
    #[test]
    fn pss_cadence_skips_non_cadence_ticks() {
        let watcher = ProcfsWatcher::attach(std::process::id() as i32).expect("attach to self");
        let plan = ObservationPlan {
            pss_every_n_ticks: 3,
            ..ObservationPlan::all()
        };
        for _ in 0..7 {
            let sample = watcher.sample_with_plan(&plan).expect("sample");
            if sample.tick.is_multiple_of(3) {
                // Cadence tick: the read ran. `None` here means the
                // kernel genuinely had no `smaps_rollup` to give.
                let _ = sample.pss_bytes;
            } else {
                assert_eq!(
                    sample.pss_bytes, None,
                    "tick {} must skip the smaps_rollup read",
                    sample.tick
                );
            }
        }
    }

    /// I/O cadence is honored like PSS: with `io_every_n_ticks = 3`,
    /// only ticks 0, 3, 6, … attempt the `/proc/<pid>/io` read. The test
    /// process itself does little I/O, so cadence ticks only need the
    /// shape `Some(_)` — the counters are cumulative lifetime totals and
    /// must be monotone across the run either way.
    #[test]
    fn io_cadence_skips_non_cadence_ticks() {
        let watcher = ProcfsWatcher::attach(std::process::id() as i32).expect("attach to self");
        let plan = ObservationPlan {
            io_every_n_ticks: 3,
            ..ObservationPlan::all()
        };
        let mut prev = [0u64; 4];
        for _ in 0..7 {
            let sample = watcher.sample_with_plan(&plan).expect("sample");
            if sample.tick.is_multiple_of(3) {
                // Cadence tick: the read ran (`None` would mean the kernel
                // hid `/proc/<pid>/io`, which must not happen for self).
                let counters = [
                    sample.io_read_bytes.expect("self I/O must be readable"),
                    sample.io_write_bytes.expect("self I/O must be readable"),
                    sample.io_rchar_bytes.expect("self I/O must be readable"),
                    sample.io_wchar_bytes.expect("self I/O must be readable"),
                ];
                for (i, &value) in counters.iter().enumerate() {
                    assert!(
                        value >= prev[i],
                        "cumulative I/O counter {i} must not go backwards"
                    );
                    prev[i] = value;
                }
            } else {
                assert_eq!(
                    sample.io_read_bytes, None,
                    "tick {} must skip the io read",
                    sample.tick
                );
                assert_eq!(
                    sample.io_write_bytes, None,
                    "tick {} must skip the io read",
                    sample.tick
                );
                assert_eq!(
                    sample.io_rchar_bytes, None,
                    "tick {} must skip the io read",
                    sample.tick
                );
                assert_eq!(
                    sample.io_wchar_bytes, None,
                    "tick {} must skip the io read",
                    sample.tick
                );
            }
        }
    }

    /// No comm change on a stable process: sampling our own process (no
    /// exec between ticks) stages nothing to drain.
    #[test]
    fn stable_comm_stages_no_change() {
        let watcher = ProcfsWatcher::attach(std::process::id() as i32).expect("attach to self");
        for _ in 0..3 {
            watcher.sample().expect("sample");
            assert_eq!(watcher.take_comm_change(), None);
        }
    }

    #[test]
    fn process_details_include_identity_and_command_line() {
        let details = process_details(std::process::id() as i32).expect("process details");
        assert!(!details.comm.is_empty());
        assert!(!details.cmdline.is_empty());
        assert!(details.start_time > 0);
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

    #[test]
    fn task_tids_lists_thread_heavy_process() {
        use std::sync::atomic::{AtomicBool, Ordering};
        use std::sync::{Arc, Barrier};

        let stop = Arc::new(AtomicBool::new(false));
        let barrier = Arc::new(Barrier::new(17));
        let mut workers = Vec::new();
        for _ in 0..16 {
            let stop = Arc::clone(&stop);
            let barrier = Arc::clone(&barrier);
            workers.push(std::thread::spawn(move || {
                barrier.wait();
                while !stop.load(Ordering::Relaxed) {
                    std::thread::yield_now();
                }
            }));
        }
        barrier.wait();
        let tids = task_tids(std::process::id() as i32);
        stop.store(true, Ordering::Relaxed);
        for worker in workers {
            worker.join().expect("worker thread");
        }
        assert!(tids.len() >= 17, "expected main plus 16 workers: {tids:?}");
    }

    /// Our own thread group lists our own tid; a PID that cannot exist
    /// yields an empty set, not an error — the loader keeps its
    /// previous filter on a transient failure.
    #[test]
    fn task_tids_lists_self_and_empty_for_missing() {
        let pid = std::process::id();
        let tids = task_tids(pid as i32);
        // The main thread's tid is the pid, and /proc/<pid>/task always
        // lists it for a live process.
        assert!(tids.contains(&pid), "our task dir must list us: {tids:?}");
        let pid_max: i32 = std::fs::read_to_string("/proc/sys/kernel/pid_max")
            .expect("read pid_max")
            .trim()
            .parse()
            .expect("parse pid_max");
        assert!(
            task_tids(pid_max).is_empty(),
            "a nonexistent PID has no threads"
        );
    }
}
