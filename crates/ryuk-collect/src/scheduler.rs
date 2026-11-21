//! Scheduler event sources: the collector side of Phase 4.
//!
//! A [`SchedulerSource`] hands the session kernel-stamped scheduler
//! events ([`ryuk_core::scheduler::SchedulerEvent`]) on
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

    /// Reconcile the source's view of the target's threads, once per
    /// cadence tick. A wakeup-heavy target can fill the ring buffer many
    /// times between ticks; scanning `/proc` and the kernel map on every
    /// drain would make the observer itself the busiest thing around
    /// (REVIEW §5.3). The default is a no-op for event-only sources.
    fn reconcile(&mut self) {}

    /// Events the source observed but could not deliver (ring-buffer
    /// overwrite, full staging queue). Counted, never folded into the
    /// delivered stream: after loss, exact totals are unknown
    /// (AGENTS.md §20).
    fn lost_events(&self) -> u64;

    /// How much of the target's thread group this source actually covers.
    ///
    /// `None` for a source with no filter concept (the synthetic one, which
    /// delivers everything staged). A filtered source returns `Some` even
    /// when coverage is partial: "attached" and "watching every thread" are
    /// different claims, and only the second one is allowed to sound
    /// complete.
    fn coverage(&self) -> Option<crate::tidfilter::SchedulerCoverage> {
        None
    }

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
/// Loss is measured from a *stated starting point*, and which starting
/// point is the whole question. Two options, and they are not equivalent:
///
/// - **First observation as the baseline.** Anything lost before the first
///   delivered event is indistinguishable from "nothing happened yet", so it
///   is not counted. Simple, and wrong whenever the producer was already
///   running when we started watching — which is exactly the eBPF case,
///   where the kernel counter is live from the moment the object loads.
/// - **A baseline read from the producer at attach.** Loss is then measured
///   from attachment, and a full ring buffer before the first drain is
///   reported rather than absorbed.
///
/// [`Self::with_baseline`] takes the second. [`Self::new`] is the first, for
/// a source that genuinely has no earlier history (the synthetic one).
///
/// Duplicates and reorders — numbers below the expectation — are ignored
/// rather than double-counted: the ring buffer delivers in order, so
/// anything lower was already seen.
#[derive(Debug, Default)]
pub struct SequenceTracker {
    /// The next sequence number expected. `None` until a baseline or a
    /// first observation establishes one.
    next: Option<u64>,
    lost: u64,
    /// Whether the baseline came from the producer (so a gap before the
    /// first delivered event is real loss) or from the first event seen.
    anchored: bool,
}

impl SequenceTracker {
    /// Expecting nothing yet: the first observation sets the baseline.
    ///
    /// Loss before that first event cannot be detected, and is not counted.
    /// Correct only for a source with no history before we attached.
    pub fn new() -> Self {
        Self::default()
    }

    /// Start counting from a sequence number the producer reported.
    ///
    /// `next` is the value the producer's counter held at attach: the next
    /// event will carry it. Everything from there on is a real gap.
    pub fn with_baseline(next: Option<u64>) -> Self {
        Self {
            next,
            lost: 0,
            anchored: next.is_some(),
        }
    }

    /// Whether loss is being measured against a known producer baseline
    /// rather than against the first event that happened to arrive.
    pub fn is_anchored(&self) -> bool {
        self.anchored
    }

    /// Record one sequence number, counting any gap below it as lost.
    pub fn observe(&mut self, seq: u64) {
        match self.next {
            None => {
                self.next = Some(seq.wrapping_add(1));
                // The first observation defines where counting starts. If
                // it did not come from zero, the numbers before it were
                // produced by someone else's watch, not a loss of ours.
                self.anchored = false;
            }
            Some(next) => {
                if seq >= next {
                    self.lost = self.lost.saturating_add(seq - next);
                    self.next = Some(seq.wrapping_add(1));
                }
                // Below expectation: already seen, or reordered. Ignored
                // rather than counted, and the expectation does not move.
            }
        }
    }

    /// One unusable record (malformed bytes): evidence arrived that no
    /// decoder can use. Counts like loss — the history has a hole either
    /// way.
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

    /// A producer baseline closes the hole the first observation leaves.
    ///
    /// The kernel counter is live from the moment the object loads, so a
    /// full ring buffer before the first drain is real loss. Baselining on
    /// the first delivered event would absorb exactly that.
    #[test]
    fn a_producer_baseline_counts_loss_before_the_first_event() {
        let mut tracker = SequenceTracker::with_baseline(Some(100));
        assert!(tracker.is_anchored(), "we know where counting started");
        // The first event we ever see is 103: 100, 101 and 102 were lost.
        tracker.observe(103);
        assert_eq!(tracker.lost(), 3);
        tracker.observe(104);
        assert_eq!(tracker.lost(), 3, "and counting continues from there");
    }

    /// With a baseline, the very first event is measured like any other. A
    /// tracker without one would have recorded it as the start.
    #[test]
    fn the_first_event_is_not_special_once_anchored() {
        let mut anchored = SequenceTracker::with_baseline(Some(0));
        anchored.observe(0);
        assert_eq!(anchored.lost(), 0);

        let mut unanchored = SequenceTracker::new();
        unanchored.observe(5);
        assert_eq!(unanchored.lost(), 0);
        assert!(
            !unanchored.is_anchored(),
            "an unanchored tracker cannot claim to have counted from a known point"
        );
    }

    /// A source whose baseline could not be read degrades to the old
    /// behaviour, and says so rather than pretending to be anchored.
    #[test]
    fn an_unreadable_baseline_degrades_honestly() {
        let tracker = SequenceTracker::with_baseline(None);
        assert!(!tracker.is_anchored());
    }

    /// Sequence numbers wrap in the kernel (a plain `__sync_fetch_and_add`),
    /// so the tracker must wrap too. A saturating `+ 1` would pin the
    /// expectation at `u64::MAX`, after which every subsequent event looks
    /// like a replay and is ignored — loss accounting would go permanently
    /// quiet after roughly 584 billion years, which is exactly the kind of
    /// bug that is never noticed and never worth having.
    #[test]
    fn sequence_numbers_wrap_without_silencing_the_tracker() {
        let mut tracker = SequenceTracker::with_baseline(Some(u64::MAX));
        tracker.observe(u64::MAX);
        assert_eq!(tracker.lost(), 0, "the wrap itself loses no event");
        // The counter has rolled over; the next number is 0.
        tracker.observe(0);
        // A gap after the wrap must still be counted, which is the whole
        // property: counting did not go quiet.
        tracker.observe(4);
        assert_eq!(tracker.lost(), 3, "gaps after a wrap are still counted");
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
