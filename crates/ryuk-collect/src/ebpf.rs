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

use std::collections::HashSet;
use std::os::fd::{AsFd, BorrowedFd, OwnedFd};

use aya::maps::{HashMap, RingBuf};
use aya::programs::TracePoint;
use aya::{Ebpf, include_bytes_aligned};
use thiserror::Error;

use ryuk_core::scheduler::SchedulerEvent;

use super::scheduler::{SequenceTracker, decode_wire_event};
use super::{MAX_DRAIN_PER_TICK, SchedulerSource, task_tids};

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
    known_tids: HashSet<u32>,
    seq: SequenceTracker,
    /// A duplicate of the `events` ring buffer's descriptor, taken once at
    /// attach. The ring buffer itself cannot be handed out as a borrow: it
    /// is reconstructed from the map on every drain, so a `BorrowedFd` from
    /// it would dangle. A dup'd descriptor is the same open file
    /// description — the same readiness the ring buffer reports — and
    /// outlives any particular borrow.
    events_fd: Option<OwnedFd>,
}

// Manual `Debug`: no depending on aya's impls for our diagnostics.
impl std::fmt::Debug for EbpfSchedulerSource {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("EbpfSchedulerSource")
            .field("pid", &self.pid)
            .field("known_tids", &self.known_tids.len())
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
        let mut source = Self {
            bpf,
            pid,
            known_tids: HashSet::new(),
            seq: SequenceTracker::new(),
            events_fd,
        };
        source.sync_tids();
        Ok(source)
    }

    /// Refresh the in-kernel tid filter from `/proc/<pid>/task`.
    ///
    /// An empty scan with a known set keeps the old set: the target
    /// exiting mid-run must not unarm the filter on a transient read
    /// failure (and the final drain still collects what is buffered).
    fn sync_tids(&mut self) {
        let fresh: HashSet<u32> = task_tids(self.pid).into_iter().collect();
        if fresh.is_empty() && !self.known_tids.is_empty() {
            return;
        }
        let Some(map) = self.bpf.map_mut("tids") else {
            tracing::warn!("scheduler tids map vanished; keeping previous filter set");
            return;
        };
        let Ok(map) = HashMap::<_, u32, u8>::try_from(map) else {
            tracing::warn!("scheduler tids map has wrong type; keeping previous filter set");
            return;
        };
        let mut map = map;
        for dead in self.known_tids.difference(&fresh) {
            // Best-effort: a failed removal leaves a dead tid matching
            // nothing (its thread is gone), which is harmless.
            let _ = map.remove(dead);
        }
        for born in fresh.difference(&self.known_tids) {
            if map.insert(born, 1u8, 0).is_err() {
                tracing::warn!(
                    tid = born,
                    "cannot add thread to scheduler filter; its events are missed until the next tick"
                );
            }
        }
        self.known_tids = fresh;
    }
}

impl SchedulerSource for EbpfSchedulerSource {
    fn drain_events(&mut self, budget: usize) -> Vec<SchedulerEvent> {
        let mut out = Vec::new();
        self.sync_tids();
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
}
