//! Scheduler event sources: the collector side of Phase 4.
//!
//! A [`SchedulerSource`] hands the session kernel-stamped scheduler
//! events ([`SchedulerEvent`][ryuk_core::scheduler::SchedulerEvent]) on
//! demand. The session drains it once per tick (plus once at finalize),
//! so delivery latency is at most one interval while per-tick work stays
//! bounded by [`MAX_DRAIN_PER_TICK`].
//!
//! The eBPF loader implements this trait in Stage 2; what ships now is
//! the trait plus a synthetic source, so the domain pairing, the
//! runtime drain path, and the report all prove out without privileges.

use std::collections::VecDeque;
use std::fmt::Debug;
use std::os::fd::BorrowedFd;

use ryuk_core::scheduler::SchedulerEvent;
use ryuk_core::time::MonotonicTimestamp;

/// At most this many events per drain: one tick's scheduler work stays
/// bounded no matter how chatty the target is. Undrained events wait
/// for the next tick (synthetic queue) or the next ring-buffer read
/// (eBPF) — delay, never loss; loss is counted separately.
pub const MAX_DRAIN_PER_TICK: usize = 4096;

/// An event-driven scheduler telemetry source, drained by the session.
///
/// Object-safe so the session holds `Option<Box<dyn SchedulerSource>>`:
/// `None` means no source attached (plan off, or eBPF unavailable), and
/// the scheduler data is then absent — never zeroed.
pub trait SchedulerSource: Debug {
    /// Take up to [`MAX_DRAIN_PER_TICK`] pending events, oldest first.
    /// Total: an empty source drains to an empty vec, never an error —
    /// event delivery must not fail a sampling run.
    fn drain_events(&mut self, budget: usize) -> Vec<SchedulerEvent>;

    /// Events the source observed but could not deliver (ring-buffer
    /// overwrite, full staging queue). Counted, never folded into the
    /// delivered stream: after loss, exact totals are unknown
    /// (AGENTS.md §20).
    fn lost_events(&self) -> u64;

    /// A descriptor whose readiness means "events are waiting", when the
    /// source has one.
    ///
    /// The session registers it with its `epoll` set so scheduler
    /// telemetry is drained when it *happens* rather than on the next
    /// cadence tick — the difference between up-to-one-interval latency and
    /// none. The default is `None`, which is honest rather than absent: a
    /// source with no pollable descriptor still works, drained on cadence.
    fn poll_fd(&self) -> Option<BorrowedFd<'_>> {
        None
    }
}

/// A scripted event source: queues events in, drains them out, counts
/// injected loss.
///
/// Test and instrumentation tooling, not a measurement: it lets the
/// runtime drain path, the delay pairing, and the report prove out
/// deterministically (a wakeup-heavy workload on demand, an event storm
/// without forking a thousand threads). The eBPF source replaces it for
/// real observation; both speak [`SchedulerSource`].
#[derive(Debug, Default)]
pub struct SyntheticSchedulerSource {
    staged: VecDeque<SchedulerEvent>,
    lost: u64,
}

impl SyntheticSchedulerSource {
    /// An empty source: nothing staged, nothing lost.
    pub fn new() -> Self {
        Self::default()
    }

    /// Stage events for future drains, in capture order.
    pub fn stage(&mut self, events: impl IntoIterator<Item = SchedulerEvent>) {
        self.staged.extend(events);
    }

    /// Record `count` events as observed-but-undeliverable, the way a
    /// ring-buffer overwrite would. Deterministic loss injection for
    /// the accounting path.
    pub fn note_loss(&mut self, count: u64) {
        self.lost = self.lost.saturating_add(count);
    }

    /// Events still staged, undrained.
    pub fn staged_len(&self) -> usize {
        self.staged.len()
    }
}

impl SchedulerSource for SyntheticSchedulerSource {
    fn drain_events(&mut self, budget: usize) -> Vec<SchedulerEvent> {
        let take = budget.min(self.staged.len());
        self.staged.drain(..take).collect()
    }

    fn lost_events(&self) -> u64 {
        self.lost
    }
}

/// Wire format shared with `ebpf/sched.bpf.c` (`struct ryuk_sched_event`,
/// little-endian): sequence `u64`, kind `u32`, tid `u32`, timestamp
/// `u64` (CLOCK_MONOTONIC nanoseconds — the same clock the collector
/// stamps procfs observations with, so delays derive from one time
/// base). 24 bytes, `#[repr(C)]` mirror; renumbering either side breaks
/// [`decode_wire_event`]'s tests, which pin the layout byte-for-byte.
pub const SCHED_EVENT_LEN: usize = 24;

/// `RYUK_SCHED_WAKEUP` in the C program.
const KIND_WAKEUP: u32 = 1;
/// `RYUK_SCHED_SWITCH_IN` in the C program.
const KIND_SWITCH_IN: u32 = 2;

/// Decode one ring-buffer record into its sequence number and domain
/// event.
///
/// `None` for short buffers and unknown kinds: malformed records are
/// unusable evidence, and the caller counts them as loss rather than
/// guessing at the bytes.
pub fn decode_wire_event(bytes: &[u8]) -> Option<(u64, SchedulerEvent)> {
    if bytes.len() != SCHED_EVENT_LEN {
        return None;
    }
    let seq = u64::from_le_bytes(bytes[0..8].try_into().ok()?);
    let kind = u32::from_le_bytes(bytes[8..12].try_into().ok()?);
    // Kernel `pid_t` values are non-negative and far below `i32::MAX`;
    // the domain speaks `i32` tids throughout.
    let tid = u32::from_le_bytes(bytes[12..16].try_into().ok()?) as i32;
    let at = MonotonicTimestamp::from_nanos(u64::from_le_bytes(bytes[16..24].try_into().ok()?));
    match kind {
        KIND_WAKEUP => Some((seq, SchedulerEvent::WakeupObserved { tid, at })),
        KIND_SWITCH_IN => Some((seq, SchedulerEvent::SwitchIn { tid, at })),
        _ => None,
    }
}

/// Counts sequence gaps as loss across drains.
///
/// The first observed number sets the baseline — there is no
/// pre-history to account for. Duplicates and reorders (below
/// expectation) are ignored, never double-counted; the ring buffer
/// delivers in order, so anything below expectation was already seen.
#[derive(Debug, Default)]
pub struct SequenceTracker {
    next: Option<u64>,
    lost: u64,
}

impl SequenceTracker {
    /// Expecting nothing yet: the first observation sets the baseline.
    pub fn new() -> Self {
        Self::default()
    }

    /// Record one sequence number, counting any gap below it as lost.
    pub fn observe(&mut self, seq: u64) {
        match self.next {
            None => self.next = Some(seq.saturating_add(1)),
            Some(next) if seq >= next => {
                self.lost = self.lost.saturating_add(seq - next);
                self.next = Some(seq.saturating_add(1));
            }
            Some(_) => {}
        }
    }

    /// One unusable record (malformed bytes): evidence arrived that no
    /// decoder can use. Counts like loss — the history has a hole
    /// either way.
    pub fn note_unusable(&mut self) {
        self.lost = self.lost.saturating_add(1);
    }

    /// Events observed-but-undeliverable so far.
    pub fn lost(&self) -> u64 {
        self.lost
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ryuk_core::time::MonotonicTimestamp;

    fn wakeup(tid: i32, nanos: u64) -> SchedulerEvent {
        SchedulerEvent::WakeupObserved {
            tid,
            at: MonotonicTimestamp::from_nanos(nanos),
        }
    }

    /// An empty source drains empty and reports no loss: absence of
    /// events is data (an idle target), not an error.
    #[test]
    fn empty_source_drains_empty() {
        let mut source = SyntheticSchedulerSource::new();
        assert!(source.drain_events(MAX_DRAIN_PER_TICK).is_empty());
        assert_eq!(source.lost_events(), 0);
        assert_eq!(source.staged_len(), 0);
    }

    /// Drains are oldest-first and bounded by the budget: a storm
    /// stages everything, each tick takes its share, nothing reorders.
    #[test]
    fn drains_are_bounded_and_oldest_first() {
        let mut source = SyntheticSchedulerSource::new();
        source.stage((0..10).map(|i| wakeup(i, i as u64 * 100)));
        assert_eq!(source.staged_len(), 10);
        let first = source.drain_events(4);
        assert_eq!(first.len(), 4);
        assert_eq!(source.staged_len(), 6);
        let second = source.drain_events(4);
        assert_eq!(second.len(), 4);
        let tail = source.drain_events(MAX_DRAIN_PER_TICK);
        assert_eq!(tail.len(), 2);
        // Capture order preserved across the three drains.
        let tids: Vec<i32> = first
            .iter()
            .chain(&second)
            .chain(&tail)
            .map(|event| match *event {
                SchedulerEvent::WakeupObserved { tid, .. } => tid,
                SchedulerEvent::SwitchIn { tid, .. } => tid,
            })
            .collect();
        assert_eq!(tids, (0..10).collect::<Vec<_>>());
    }

    /// Injected loss is counted and sticky: the session reads it at
    /// finalize and the report names it.
    #[test]
    fn injected_loss_is_counted() {
        let mut source = SyntheticSchedulerSource::new();
        source.note_loss(3);
        source.note_loss(2);
        assert_eq!(source.lost_events(), 5);
        // Loss never eats staged events.
        source.stage([wakeup(1, 100)]);
        assert_eq!(source.staged_len(), 1);
    }

    /// Helper: one wakeup record on the wire (seq, kind 1, tid, t_ns).
    fn wire_wakeup(seq: u64, tid: u32, nanos: u64) -> [u8; SCHED_EVENT_LEN] {
        let mut bytes = [0u8; SCHED_EVENT_LEN];
        bytes[0..8].copy_from_slice(&seq.to_le_bytes());
        bytes[8..12].copy_from_slice(&1u32.to_le_bytes());
        bytes[12..16].copy_from_slice(&tid.to_le_bytes());
        bytes[16..24].copy_from_slice(&nanos.to_le_bytes());
        bytes
    }

    /// The decoder pins the C layout byte-for-byte: seq, kind, tid,
    /// timestamp land in the right domain fields.
    #[test]
    fn wire_decode_maps_fields() {
        let (seq, event) =
            decode_wire_event(&wire_wakeup(41, 7, 1_000)).expect("valid record decodes");
        assert_eq!(seq, 41);
        assert_eq!(
            event,
            SchedulerEvent::WakeupObserved {
                tid: 7,
                at: MonotonicTimestamp::from_nanos(1_000),
            }
        );
        // Kind 2 decodes as a switch-in with the same layout.
        let mut switch = wire_wakeup(42, 9, 2_000);
        switch[8..12].copy_from_slice(&2u32.to_le_bytes());
        let (seq, event) = decode_wire_event(&switch).expect("valid record decodes");
        assert_eq!(seq, 42);
        assert_eq!(
            event,
            SchedulerEvent::SwitchIn {
                tid: 9,
                at: MonotonicTimestamp::from_nanos(2_000),
            }
        );
    }

    /// Short buffers and unknown kinds are unusable, not guessable.
    #[test]
    fn wire_decode_rejects_garbage() {
        assert_eq!(decode_wire_event(&[0u8; 10]), None);
        assert_eq!(decode_wire_event(&[]), None);
        let mut bad_kind = wire_wakeup(0, 1, 100);
        bad_kind[8..12].copy_from_slice(&99u32.to_le_bytes());
        assert_eq!(decode_wire_event(&bad_kind), None);
        // Trailing garbage is a different record shape, not a record.
        let mut long = vec![0u8; SCHED_EVENT_LEN + 1];
        long[8..12].copy_from_slice(&1u32.to_le_bytes());
        assert_eq!(decode_wire_event(&long), None);
    }

    /// In-order numbers lose nothing; the first number is the baseline,
    /// wherever it starts.
    #[test]
    fn sequence_tracker_baselines_first_number() {
        let mut tracker = SequenceTracker::new();
        tracker.observe(7);
        tracker.observe(8);
        tracker.observe(9);
        assert_eq!(tracker.lost(), 0);
    }

    /// A gap counts exactly its width; later numbers resume from the
    /// new expectation without recounting.
    #[test]
    fn sequence_tracker_counts_gaps_once() {
        let mut tracker = SequenceTracker::new();
        tracker.observe(0);
        tracker.observe(5);
        assert_eq!(tracker.lost(), 4);
        tracker.observe(6);
        assert_eq!(tracker.lost(), 4);
        tracker.observe(10);
        assert_eq!(tracker.lost(), 7);
    }

    /// Duplicates and reorders were already seen: ignored, never
    /// double-counted, and they never move the expectation backwards.
    #[test]
    fn sequence_tracker_ignores_replays() {
        let mut tracker = SequenceTracker::new();
        tracker.observe(3);
        tracker.observe(3);
        tracker.observe(2);
        assert_eq!(tracker.lost(), 0);
        tracker.observe(4);
        assert_eq!(tracker.lost(), 0);
    }

    /// Unusable records count like loss: the history has a hole.
    #[test]
    fn sequence_tracker_counts_unusable() {
        let mut tracker = SequenceTracker::new();
        tracker.observe(0);
        tracker.note_unusable();
        assert_eq!(tracker.lost(), 1);
    }
}
