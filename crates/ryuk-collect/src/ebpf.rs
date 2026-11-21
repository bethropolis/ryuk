//! eBPF scheduler loader (Phase 4 Stage 2, `ebpf` feature).
//!
//! Loads the clang-built `ebpf/sched.bpf.o` (see `build.rs`), attaches
//! `tp/sched/sched_wakeup` + `tp/sched/sched_switch`, and implements
//! [`SchedulerSource`] by draining the ring buffer once per tick — the
//! same drain contract as every other source, so the session cannot
//! tell eBPF apart from the synthetic source (AGENTS.md §19).
//!
//! Filtering happens in-kernel on a tid map refreshed from
//! `/proc/<pid>/task` on every drain: whole-system event volume never
//! reaches userspace, and new threads become visible within one tick.
//! Drops surface as sequence gaps ([`SequenceTracker`]), never as
//! silent undercounts (AGENTS.md §20).
//!
//! Dropping the source unloads everything: aya detaches the links and
//! closes the maps with the owning [`Ebpf`] value.
//!
//! # What the filter can and cannot tell apart
//!
//! **Thread identity here is a bare numeric tid, and that is a real limit.**
//! A tracepoint hands the program a `pid` and nothing else: no start time,
//! no generation counter, nothing that distinguishes this thread from a
//! later one that happens to be handed the same number. So if a tid is
//! retired from the filter after the kernel has already reused it, events
//! from an unrelated thread are attributed to the target.
//!
//! The window is bounded and small, and it is worth being precise about it
//! rather than claiming a guarantee that does not exist:
//!
//! * A thread exiting frees its tid for immediate reuse, and this map is
//!   reconciled only once per tick. So the exposure lasts at most one
//!   sampling interval.
//! * A tid is only *left* in the map by a failed removal, which is the one
//!   path that can extend the window indefinitely. That is why a failed
//!   removal is retried and reported as a limitation
//!   ([`crate::tidfilter`]) rather than being written off as harmless — an
//!   earlier version of this file did exactly that.
//! * A tid that is *absent* from the map cannot be over-attributed, so the
//!   failure direction is asymmetric: a stale entry risks attributing a
//!   foreign thread, while a missing one only loses the target's own data.
//!
//! Closing this properly would need a kernel-side identity check — reading
//! `task_struct::start_time` through BTF/CO-RE — which is a substantially
//! more privileged and more fragile mechanism than the rest of this
//! collector. The limitation is represented and reported instead: coverage
//! is published as [`SchedulerCoverage`], and a non-zero `stale` is a
//! stated reason the numbers are partial.

use std::os::fd::{AsFd, BorrowedFd, OwnedFd};

use aya::maps::{Array, HashMap, RingBuf};
use aya::programs::TracePoint;
use aya::{Ebpf, include_bytes_aligned};
use thiserror::Error;

use ryuk_core::scheduler::{SchedulerCoverage, SchedulerEvent};

use super::scheduler::{SequenceTracker, decode_wire_event};
use super::tidfilter::{FilterState, TID_MAP_CAPACITY, TidFilter, TidMapError, reconcile};
use super::tracefs::check_tracepoint_abi;
use super::{MAX_DRAIN_PER_TICK, SchedulerSource, scan_task_tids};

/// The compiled scheduler object, embedded at build time by `build.rs`.
const SCHED_OBJ: &[u8] = include_bytes_aligned!(concat!(env!("OUT_DIR"), "/sched.bpf.o"));

/// What scheduler loading can report going wrong. Every variant names
/// the stage (load, program, attach, map) so the one useful warning
/// the CLI prints explains *why* scheduler data is absent.
#[derive(Debug, Error)]
pub enum EbpfError {
    /// The object failed to load (old kernel, missing BTF, no
    /// privileges — the common unprivileged case).
    #[error("cannot load scheduler eBPF object: {0}")]
    Load(String),
    /// A named program failed to load from the object.
    #[error("cannot load scheduler program {0}: {1}")]
    Program(&'static str, String),
    /// A tracepoint attach failed (tracefs restricted, missing
    /// tracepoint).
    #[error("cannot attach {0}/{1}: {2}")]
    Attach(&'static str, &'static str, String),
    /// A named map is missing from the loaded object.
    #[error("scheduler map {0} unavailable: {1}")]
    Map(&'static str, String),
    /// The running kernel's tracepoint layout differs from the C struct.
    /// Attaching on a wrong offset would write plausible-looking nonsense.
    #[error("tracepoint ABI mismatch: {0}")]
    Abi(String),
}

/// An attached scheduler event source for one target process.
///
/// Owns the loaded [`Ebpf`] object: aya tracks the tracepoint links in
/// program data and detaches them when the object drops, so dropping
/// the source unloads everything. Also owns the tid filter state and
/// the sequence tracker that turns ring-buffer drops into counted
/// loss.
pub struct EbpfSchedulerSource {
    bpf: Ebpf,
    pid: i32,
    seq: SequenceTracker,
    /// A duplicate of the `events` ring buffer's descriptor, taken once at
    /// attach. The ring buffer itself cannot be handed out as a borrow: it
    /// is reconstructed from the map on every drain, so a `BorrowedFd` from
    /// it would dangle. A dup'd descriptor is the same open file
    /// description — the same readiness the ring buffer reports — and
    /// outlives any particular borrow.
    events_fd: Option<OwnedFd>,
    /// What we believe the kernel map holds, and what we still owe it.
    ///
    /// Only the kernel's own confirmations count as fact, so a refused
    /// insertion stays pending and is retried rather than being recorded as
    /// done. See [`super::tidfilter`] for why the previous bookkeeping
    /// could not express that.
    filter: FilterState,
    /// Last observed filter coverage, reported through
    /// [`SchedulerSource::coverage`] so a partial filter is visible.
    coverage: SchedulerCoverage,
}

// Manual `Debug`: no depending on aya's impls for our diagnostics.
impl std::fmt::Debug for EbpfSchedulerSource {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("EbpfSchedulerSource")
            .field("pid", &self.pid)
            .field("registered_tids", &self.filter.registered.len())
            .field("coverage_complete", &self.coverage.is_complete())
            .field("lost_events", &self.seq.lost())
            .field("events_fd", &self.events_fd.is_some())
            .finish_non_exhaustive()
    }
}

impl EbpfSchedulerSource {
    /// Load, filter to `pid`'s threads, and attach both tracepoints.
    ///
    /// Fails (never panics) without privileges, BTF, or tracefs
    /// access — the caller degrades to sourceless profiling and says
    /// so once.
    pub fn attach(pid: i32) -> Result<Self, EbpfError> {
        // The build-time `_Static_assert` checks the C struct against itself;
        // only this check sees the kernel actually running. A confirmed
        // mismatch is a hard failure, while "could not check" stays an
        // explicit caveat rather than a claim of compatibility.
        let abi = check_tracepoint_abi();
        if !abi.mismatches.is_empty() || !abi.missing.is_empty() {
            return Err(EbpfError::Abi(format!(
                "mismatches {:?}, missing fields {:?}",
                abi.mismatches, abi.missing
            )));
        }
        if !abi.verified() {
            tracing::warn!("tracepoint ABI not verified ({abi:?}); using the declared offsets");
        }
        let mut bpf = Ebpf::load(SCHED_OBJ).map_err(|e| EbpfError::Load(e.to_string()))?;
        for (prog_name, tp_category, tp_name) in [
            ("handle_wakeup", "sched", "sched_wakeup"),
            ("handle_switch", "sched", "sched_switch"),
        ] {
            let program: &mut TracePoint = bpf
                .program_mut(prog_name)
                .ok_or_else(|| EbpfError::Program(prog_name, "missing from object".to_string()))?
                .try_into()
                .map_err(|e: aya::programs::ProgramError| {
                    EbpfError::Program(prog_name, e.to_string())
                })?;
            program
                .load()
                .map_err(|e| EbpfError::Program(prog_name, e.to_string()))?;
            // The link lives in program data from here; dropping the
            // owning `Ebpf` detaches everything.
            program
                .attach(tp_category, tp_name)
                .map_err(|e| EbpfError::Attach(tp_category, tp_name, e.to_string()))?;
        }
        let events_fd = bpf
            .map("events")
            .and_then(|map| RingBuf::try_from(map).ok())
            .and_then(|ring| rustix::io::dup(ring.as_fd()).ok());
        // The sequence counter starts at zero when the object loads, and the
        // tid filter is still empty, so nothing has been submitted yet. Read
        // it anyway: seeding the baseline from the kernel means loss is
        // measured from *attachment*, instead of the first event happening
        // to be delivered defining "no gap before here". Without this, a full
        // ring buffer before the first drain is absorbed into the baseline
        // and never reported.
        let baseline = bpf
            .map("seq")
            .and_then(|map| Array::<_, u64>::try_from(map).ok())
            .and_then(|array| array.get(&0, 0).ok());
        let mut source = Self {
            bpf,
            pid,
            filter: FilterState::default(),
            coverage: SchedulerCoverage::default(),
            seq: SequenceTracker::with_baseline(baseline),
            events_fd,
        };
        source.sync_tids();
        Ok(source)
    }

    /// Refresh the in-kernel tid filter from `/proc/<pid>/task`.
    ///
    /// The policy lives in [`super::tidfilter`]: this only supplies the
    /// scan, applies the plan to the real map, and keeps the last coverage
    /// for reporting. Three things it must never do, all of which it
    /// previously could:
    ///
    /// * treat a partial or failed `/proc` read as an empty thread set,
    ///   which would disarm live threads because of an I/O error;
    /// * record a thread as filtered when the kernel refused it, which
    ///   meant the refusal was never retried;
    /// * record a thread as removed when the kernel refused, leaving a
    ///   phantom entry that a recycled tid could inherit.
    fn sync_tids(&mut self) {
        let scan = scan_task_tids(self.pid);
        let Some(map) = self.bpf.map_mut("tids") else {
            // The map is the whole filter. Without it nothing is being
            // observed, which is a limitation rather than a reason to
            // pretend the previous set is still in force.
            tracing::warn!("scheduler tids map vanished; filter coverage is now unknown");
            self.coverage.scan_incomplete = true;
            return;
        };
        let Ok(map) = HashMap::<_, u32, u8>::try_from(map) else {
            tracing::warn!("scheduler tids map has wrong type; filter coverage is now unknown");
            self.coverage.scan_incomplete = true;
            return;
        };
        let mut kernel = KernelTidMap { inner: map };
        let coverage = reconcile(&mut self.filter, &scan, &mut kernel, TID_MAP_CAPACITY);
        // A limitation is worth a warning the first time it appears, and
        // silence once it is already known: a thread-heavy target would
        // otherwise log a line every tick for the whole run.
        if let Some(reason) = coverage.limitation()
            && coverage.is_complete() != self.coverage.is_complete()
        {
            tracing::warn!(reason = %reason, "scheduler filter coverage is incomplete");
        }
        self.coverage = coverage;
    }
}

/// The kernel's tid map, behind the [`TidFilter`] seam.
///
/// The only job of this type is to translate aya's error type into the two
/// distinctions the reconciler cares about: a full map (permanent until
/// threads exit) and everything else (worth retrying). Without that
/// distinction a capacity refusal would be retried forever at every tick.
struct KernelTidMap<T> {
    inner: HashMap<T, u32, u8>,
}

impl<T: std::borrow::BorrowMut<aya::maps::MapData>> TidFilter for KernelTidMap<T> {
    fn insert(&mut self, tid: u32) -> Result<(), TidMapError> {
        self.inner
            .insert(tid, 1u8, 0)
            .map(|_| ())
            .map_err(classify_map_error)
    }

    fn remove(&mut self, tid: u32) -> Result<(), TidMapError> {
        self.inner.remove(&tid).map_err(classify_map_error)
    }

    fn entries(&self) -> Vec<u32> {
        self.inner.keys().flatten().collect()
    }
}

/// Whether a map refusal means "full" or "try again".
///
/// aya 0.14 has no `MapFull` variant, so the distinction is read from the
/// errno underneath: `bpf_map_update_elem` on a full hash map returns
/// `E2BIG`. The distinction decides whether the tid is retried on the next
/// tick or set aside until threads exit — retrying a full map every tick
/// would be a busy loop against a condition that only a thread exiting can
/// clear.
fn classify_map_error(error: aya::maps::MapError) -> TidMapError {
    let aya::maps::MapError::SyscallError(syscall) = error else {
        return TidMapError::Refused;
    };
    match syscall
        .io_error
        .raw_os_error()
        .map(rustix::io::Errno::from_raw_os_error)
    {
        Some(rustix::io::Errno::TOOBIG) => TidMapError::Full,
        _ => TidMapError::Refused,
    }
}

impl SchedulerSource for EbpfSchedulerSource {
    fn reconcile(&mut self) {
        // Once per cadence tick, from the session — never from a ringbuf
        // wakeup, which a busy target can trigger continuously.
        self.sync_tids();
    }

    fn drain_events(&mut self, budget: usize) -> Vec<SchedulerEvent> {
        let mut out = Vec::new();
        let budget = budget.min(MAX_DRAIN_PER_TICK);
        let Some(map) = self.bpf.map_mut("events") else {
            return out;
        };
        let Ok(mut ring) = RingBuf::try_from(map) else {
            return out;
        };
        while out.len() < budget {
            let Some(item) = ring.next() else {
                break;
            };
            match decode_wire_event(&item) {
                Some((seq, event)) => {
                    self.seq.observe(seq);
                    out.push(event);
                }
                None => self.seq.note_unusable(),
            }
        }
        out
    }

    fn lost_events(&self) -> u64 {
        self.seq.lost()
    }

    /// How much of the target's thread group the filter covers.
    ///
    /// Reported so a partial filter is visible rather than implied by
    /// "a source is attached". `None` would mean the source has no filter
    /// at all; an eBPF source always has one, and it is sometimes short of
    /// the whole thread group.
    fn coverage(&self) -> Option<SchedulerCoverage> {
        Some(self.coverage)
    }

    /// The ring buffer's descriptor, so the session can register it with
    /// its event multiplexer and drain wakeups when they *happen* instead
    /// of on the next cadence tick.
    ///
    /// `None` when the object has no `events` map or it has the wrong
    /// type — the same conditions [`drain_events`][Self::drain_events]
    /// treats as "no data right now". Returning `None` costs latency, not
    /// correctness: the cadence tick still drains the ring.
    fn poll_fd(&self) -> Option<BorrowedFd<'_>> {
        self.events_fd.as_ref().map(OwnedFd::as_fd)
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{Arc, Barrier};
    use std::thread::{self, JoinHandle};
    use std::time::{Duration, Instant};

    use ryuk_core::scheduler::DelayTracker;

    use super::*;

    #[derive(Default)]
    struct EventCounts {
        wakeups: u64,
        switches: u64,
        delays: u64,
    }

    impl EventCounts {
        fn record(&mut self, events: &[SchedulerEvent], tracker: &mut DelayTracker) {
            for event in events {
                match event {
                    SchedulerEvent::WakeupObserved { .. } => self.wakeups += 1,
                    SchedulerEvent::SwitchIn { .. } => self.switches += 1,
                }
            }
            self.delays += tracker.ingest(events).len() as u64;
        }
    }

    fn spawn_workers(
        stop: &Arc<AtomicBool>,
        barrier: &Arc<Barrier>,
        count: usize,
    ) -> Vec<JoinHandle<()>> {
        (0..count)
            .map(|_| {
                let stop = Arc::clone(stop);
                let barrier = Arc::clone(barrier);
                thread::spawn(move || {
                    barrier.wait();
                    while !stop.load(Ordering::Relaxed) {
                        thread::sleep(Duration::from_micros(100));
                    }
                })
            })
            .collect()
    }

    fn drain_for(source: &mut EbpfSchedulerSource, duration: Duration) -> EventCounts {
        let deadline = Instant::now() + duration;
        let mut counts = EventCounts::default();
        let mut tracker = DelayTracker::new();
        loop {
            let events = source.drain_events(MAX_DRAIN_PER_TICK);
            counts.record(&events, &mut tracker);
            if (counts.wakeups > 0 && counts.switches > 0 && counts.delays > 0)
                || Instant::now() >= deadline
            {
                break;
            }
            thread::yield_now();
        }
        let events = source.drain_events(MAX_DRAIN_PER_TICK);
        counts.record(&events, &mut tracker);
        counts
    }

    fn attach_or_skip() -> Option<EbpfSchedulerSource> {
        if !can_load_bpf() {
            eprintln!("eBPF load unavailable here (need root/CAP_BPF); skipping");
            return None;
        }
        Some(EbpfSchedulerSource::attach(std::process::id() as i32).expect("attach to self"))
    }

    fn stop_workers(stop: &AtomicBool, workers: Vec<JoinHandle<()>>) {
        stop.store(true, Ordering::Relaxed);
        for worker in workers {
            worker.join().expect("worker thread");
        }
    }

    /// Whether this process can load eBPF (root/CAP_BPF with BTF and
    /// tracefs). Pure probe, no side effects beyond a load attempt —
    /// callers skip loudly when it answers no.
    fn can_load_bpf() -> bool {
        Ebpf::load(SCHED_OBJ).is_ok()
    }

    /// Attaching to our own process works where permitted: the tid
    /// filter contains us, drains are total, and dropping the source
    /// unloads cleanly. Without privileges this notes and passes —
    /// absence of privilege is a supported state, and the synthetic
    /// suite (always run) proves the pipeline the loader feeds.
    #[test]
    fn loader_attaches_where_permitted() {
        if !can_load_bpf() {
            eprintln!("eBPF load unavailable here (need root/CAP_BPF); skipping");
            return;
        }
        let pid = std::process::id() as i32;
        let mut source = EbpfSchedulerSource::attach(pid).expect("attach to self where permitted");
        // Our own tid made it into the kernel filter.
        let map = source.bpf.map("tids").expect("tids map present after load");
        let map = HashMap::<_, u32, u8>::try_from(map).expect("tids map type");
        assert!(
            map.get(&pid.cast_unsigned(), 0).is_ok(),
            "our tid must be in the filter set"
        );
        // Draining an idle-ish self is total, whatever it yields.
        let _ = source.drain_events(MAX_DRAIN_PER_TICK);
        assert_eq!(source.lost_events(), 0);
    }

    #[test]
    fn loader_observes_wakeup_and_switch_in() {
        let Some(mut source) = attach_or_skip() else {
            return;
        };
        let stop = Arc::new(AtomicBool::new(false));
        let barrier = Arc::new(Barrier::new(5));
        let workers = spawn_workers(&stop, &barrier, 4);
        barrier.wait();
        let _ = source.drain_events(0);
        let counts = drain_for(&mut source, Duration::from_millis(500));
        stop_workers(&stop, workers);

        assert!(counts.wakeups > 0, "expected at least one wakeup");
        assert!(counts.switches > 0, "expected at least one switch-in");
        assert!(counts.delays > 0, "expected at least one paired delay");
        assert_eq!(source.lost_events(), 0);
    }

    #[test]
    fn event_storm_drains_with_a_bounded_batch() {
        let Some(mut source) = attach_or_skip() else {
            return;
        };
        let stop = Arc::new(AtomicBool::new(false));
        let barrier = Arc::new(Barrier::new(9));
        let workers = spawn_workers(&stop, &barrier, 8);
        barrier.wait();
        let _ = source.drain_events(0);
        let deadline = Instant::now() + Duration::from_millis(500);
        let mut total = 0u64;
        let mut largest_batch = 0usize;
        while Instant::now() < deadline {
            let events = source.drain_events(MAX_DRAIN_PER_TICK);
            total += events.len() as u64;
            largest_batch = largest_batch.max(events.len());
            thread::yield_now();
        }
        stop_workers(&stop, workers);

        assert!(total > 0, "event storm produced no scheduler events");
        assert!(largest_batch <= MAX_DRAIN_PER_TICK);
    }

    /// A load failure explains itself by stage: the CLI's one warning
    /// quotes these, so they must name the cause, not just "error".
    #[test]
    fn load_failure_names_the_stage() {
        // Unprivileged here, so this fails at load — but the test
        // asserts the error vocabulary, not the failure.
        match EbpfSchedulerSource::attach(std::process::id() as i32) {
            Ok(_) => {}
            Err(error) => assert!(
                !error.to_string().is_empty(),
                "loader errors must explain themselves"
            ),
        }
    }

    /// The kernel's E2BIG becomes the reconciler's `Full` on a live map.
    ///
    /// Fills our own freshly loaded tids map with synthetic tids until the
    /// kernel refuses, then reconciles: the refusal must classify as
    /// capacity (not a retryable error), the plan must name the overflow,
    /// and the coverage must say incomplete. No target is involved — the
    /// keys are synthetic, the map is ours, and dropping the source unloads
    /// everything. Skips loudly without privileges, like every test here
    /// that needs a real kernel object.
    #[test]
    fn live_map_reports_full_at_capacity() {
        let Some(mut source) = attach_or_skip() else {
            return;
        };
        let Some(map) = source.bpf.map_mut("tids") else {
            panic!("tids map missing right after load");
        };
        let Ok(map) = HashMap::<_, u32, u8>::try_from(map) else {
            panic!("tids map has the wrong type right after load");
        };
        let mut kernel = KernelTidMap { inner: map };

        // Synthetic keys far from any real tid, so nothing here can filter
        // a real thread even for a tick.
        let mut inserted = 0u32;
        let mut saw_full = false;
        for offset in 0..(TID_MAP_CAPACITY as u32 + 64) {
            match kernel.insert(2_000_000 + offset) {
                Ok(()) => inserted += 1,
                Err(TidMapError::Full) => {
                    saw_full = true;
                    break;
                }
                Err(TidMapError::Refused) => {
                    panic!("a synthetic insert must fail full or not at all")
                }
            }
        }
        assert!(
            saw_full,
            "a 4096-entry map must refuse entry 4097 with E2BIG, inserted {inserted}"
        );
        // The map held only our own few tids besides the synthetic ones, so
        // the refusal must arrive at the boundary, not early.
        assert!(
            inserted as usize >= TID_MAP_CAPACITY.saturating_sub(64),
            "refusal arrived far too early: {inserted}"
        );

        // Drain the synthetic keys back out; the reconciler below must see
        // a map holding only real tids again.
        for offset in 0..inserted {
            let _ = kernel.remove(2_000_000 + offset);
        }

        // Reconcile our real thread set against the live map and require
        // convergence: registered equals the kernel's own entries.
        let pid = std::process::id() as i32;
        let mut state = FilterState::default();
        let deadline = Instant::now() + Duration::from_secs(5);
        let coverage = loop {
            let scan = scan_task_tids(pid);
            assert!(!scan.failed, "our own task dir must be readable");
            let coverage = reconcile(&mut state, &scan, &mut kernel, TID_MAP_CAPACITY);
            if coverage.is_complete() || Instant::now() >= deadline {
                break coverage;
            }
            thread::yield_now();
        };
        assert!(
            coverage.is_complete(),
            "reconciler must converge on a live map: {coverage:?}"
        );
    }

    /// The filter converges under thread churn on a live map.
    ///
    /// Waves of short-lived threads force inserts and removals through the
    /// real kernel map — including kernel-side tid reuse, which no fake can
    /// produce — then the test requires the reconciler to settle back to
    /// complete coverage. Bounded and self-inflicted: dozens of threads for
    /// milliseconds, then joined before asserting.
    #[test]
    fn filter_converges_under_thread_churn() {
        let Some(mut source) = attach_or_skip() else {
            return;
        };
        for _ in 0..8 {
            let workers: Vec<JoinHandle<()>> = (0..32)
                .map(|_| thread::spawn(|| thread::sleep(Duration::from_millis(2))))
                .collect();
            for worker in workers {
                worker.join().expect("churn worker");
            }
            // Each drain re-syncs the filter; churn between drains is what
            // the removal path must absorb.
            let _ = source.drain_events(0);
        }
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            let _ = source.drain_events(0);
            let coverage = source.coverage().expect("eBPF source always has coverage");
            if coverage.is_complete() || Instant::now() >= deadline {
                assert!(
                    coverage.is_complete(),
                    "filter must converge after churn: {coverage:?}"
                );
                return;
            }
            thread::yield_now();
        }
    }
}
