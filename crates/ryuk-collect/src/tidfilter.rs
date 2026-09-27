//! Reconciling the kernel's tid filter against the target's real threads.
//!
//! The eBPF program filters on a kernel-side map of tids
//! (`ebpf/sched.bpf.c`). Userspace's job is to make that map equal the
//! target's thread set — and "equal" is where this goes wrong, because
//! every step of the way can fail independently:
//!
//! ```text
//!   desired  = /proc/<pid>/task          (may be partial, or unavailable)
//!   actual   = the kernel map            (may refuse an insert or removal)
//!   outcome  = what the map will hold    (only what both sides confirmed)
//! ```
//!
//! The obvious implementation — apply the diff, then record the new set as
//! known — silently loses a tid forever when its insert fails, because the
//! next pass computes no diff for a tid it already believes is registered.
//! The same shape hides a *failed removal*, leaving a phantom entry that
//! keeps matching, which is how a recycled tid starts delivering another
//! thread's events to this target.
//!
//! So the model here is explicit. `registered` means "the kernel confirmed
//! this tid is in the map", never "userspace meant to put it there". A
//! failed operation leaves the tid on the *pending* side, where the next
//! tick retries it, and a partial or failed `/proc` scan produces no
//! removals at all — an unknown thread set is not an empty one.
//!
//! The reconciler is a pure function over a [`TidFilter`] trait so all of
//! this is testable without privileges, a kernel object, or a real target.

use std::collections::HashSet;

use crate::procfs_backend::TidScan;
pub use ryuk_core::scheduler::SchedulerCoverage;

/// Kernel map capacity, mirrored from `RYUK_TID_MAP_CAPACITY` in
/// `ebpf/sched.bpf.c`.
///
/// Not an arbitrary tuning knob: it bounds how many of the target's
/// threads can be filtered at all. A target with more threads than this has
/// *incomplete* coverage, and that is reported through
/// [`SchedulerCoverage`] rather than presented as a whole.
///
/// The build passes the C file's own value to `_Static_assert`, so the two
/// definitions cannot drift apart silently.
pub const TID_MAP_CAPACITY: usize = 4096;

/// What one reconciliation pass wants done to the kernel map.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ReconcilePlan {
    /// Tids to add, in ascending order so behaviour is reproducible.
    pub insert: Vec<u32>,
    /// Tids to remove, in ascending order.
    pub remove: Vec<u32>,
    /// Tids the map is full of and cannot accept.
    pub capacity_exhausted: Vec<u32>,
}

/// Why an operation on the kernel map did not happen.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TidMapError {
    /// The map refused because it is at capacity.
    Full,
    /// Any other refusal: the map went away, a transaction failed, the
    /// tid was rejected. Treated the same way — retry next tick.
    Refused,
}

impl TidMapError {
    fn is_full(self) -> bool {
        matches!(self, Self::Full)
    }
}

/// The kernel-side tid filter, narrowed to what reconciliation needs.
///
/// Exists so the reconciler can be tested against an in-memory
/// implementation that fails on demand. Every failure the real map can
/// produce has to be reproducible, or the recovery paths are untested.
pub trait TidFilter {
    /// Add `tid` to the filter.
    fn insert(&mut self, tid: u32) -> Result<(), TidMapError>;
    /// Remove `tid` from the filter.
    fn remove(&mut self, tid: u32) -> Result<(), TidMapError>;
    /// The tids the kernel currently holds.
    fn entries(&self) -> Vec<u32>;
}

/// The user's view of the filter: what the kernel has confirmed, plus
/// whatever we still owe it.
///
/// `registered` is the only thing treated as fact. `pending_insert` and
/// `pending_remove` are the debt from a failed operation, and they are what
/// the next pass retries — the exact bookkeeping whose absence caused a
/// failed insertion to be forgotten.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct FilterState {
    /// Confirmed by the kernel to be in the map.
    pub registered: HashSet<u32>,
    /// Wanted in the map, not confirmed yet.
    pub pending_insert: HashSet<u32>,
    /// Believed removed, not confirmed yet. Kept so a failed removal is
    /// retried instead of leaving a phantom entry behind.
    pub pending_remove: HashSet<u32>,
}

impl FilterState {
    /// The tids believed to be in the map, including any removal the
    /// kernel has not confirmed. Used to decide what a *complete* scan may
    /// take away: a tid awaiting removal is still, as far as the kernel is
    /// concerned, armed.
    fn believed_present(&self) -> HashSet<u32> {
        self.registered
            .union(&self.pending_remove)
            .copied()
            .collect()
    }
}

/// Decide what to do, without touching the kernel.
///
/// `scan` is the `/proc` read, `state` is what we believe the map holds, and
/// `occupied` is how many entries the map *actually* holds. Occupancy is a
/// parameter rather than something derived from `state` on purpose: the
/// kernel map is the authority on its own capacity, and sizing the check
/// against our own bookkeeping is how a full map gets told it has room.
///
/// Returning a plan rather than performing it keeps the policy — which
/// removals are safe, what happens when the map is full — reviewable on its
/// own, and keeps the mutation out of the decision.
pub fn plan_reconciliation(
    state: &FilterState,
    scan: &TidScan,
    occupied: usize,
    capacity: usize,
) -> ReconcilePlan {
    let mut plan = ReconcilePlan::default();

    // A partial or failed scan cannot support removals. The threads it
    // failed to list may all still be alive, and removing them would
    // disarm the target on the strength of an I/O error. Retries of
    // previous debt are still safe: they concern tids we already know
    // something about.
    if !scan.is_partial() {
        let desired: HashSet<u32> = scan.tids.iter().copied().collect();
        let believed = state.believed_present();
        plan.remove.extend(believed.difference(&desired).copied());
    }
    // Removals the kernel refused last time are retried regardless of this
    // scan's completeness: they are already-known debt, and leaving them
    // is what keeps a stale entry matching.
    for tid in &state.pending_remove {
        if !plan.remove.contains(tid) {
            plan.remove.push(*tid);
        }
    }
    let removing: HashSet<u32> = plan.remove.iter().copied().collect();

    // Occupancy after the removals above land, so a thread exiting in the
    // same tick makes room for one being created.
    let mut filled = occupied.saturating_sub(
        state
            .believed_present()
            .intersection(&removing)
            .count()
            .min(occupied),
    );

    // Pending inserts are unioned back in: a tid the kernel refused last
    // tick is not present, so it must be offered again. Treating our own
    // pending set as "already there" is precisely the bug that stranded
    // failed insertions.
    //
    // Sorted before the capacity walk, not after: when the map is full only
    // some candidates fit, and iterating a `HashSet` would make *which*
    // threads get filtered vary between runs. Ascending order makes the
    // choice reproducible, so a report naming the excluded threads names
    // the same threads every time.
    let mut wanted: Vec<u32> = state
        .pending_insert
        .iter()
        .copied()
        .chain(scan.tids.iter().copied())
        .collect::<HashSet<_>>()
        .into_iter()
        .collect();
    wanted.sort_unstable();
    for tid in wanted {
        if state.registered.contains(&tid) || removing.contains(&tid) || plan.insert.contains(&tid)
        {
            continue;
        }
        if filled >= capacity {
            plan.capacity_exhausted.push(tid);
        } else {
            plan.insert.push(tid);
            filled += 1;
        }
    }

    plan.remove.sort_unstable();
    plan.capacity_exhausted.sort_unstable();
    plan
}

/// Apply a plan to the kernel map, recording only what it confirmed.
///
/// On failure the tid stays pending, which is the whole point: the next
/// pass retries it. Returns the coverage observed during this pass.
pub fn apply_reconciliation(
    state: &mut FilterState,
    plan: &ReconcilePlan,
    map: &mut impl TidFilter,
    scan: &TidScan,
) -> SchedulerCoverage {
    for tid in &plan.remove {
        match map.remove(*tid) {
            Ok(()) => {
                state.registered.remove(tid);
                state.pending_insert.remove(tid);
                state.pending_remove.remove(tid);
            }
            Err(_) => {
                // Still believed present, so retried next pass. The
                // conservative direction: a tid left in the map costs extra
                // events, whereas dropping a live one loses them silently.
                state.registered.insert(*tid);
                state.pending_remove.insert(*tid);
            }
        }
    }
    for tid in &plan.insert {
        match map.insert(*tid) {
            Ok(()) => {
                state.registered.insert(*tid);
                state.pending_insert.remove(tid);
                state.pending_remove.remove(tid);
            }
            Err(error) => {
                // Not confirmed, so not counted as present. The tid stays
                // pending and is retried — the defect this replaces marked
                // it known and never looked at it again.
                state.registered.remove(tid);
                if error.is_full() {
                    // Capacity is not a transient refusal, so it is not
                    // retried blindly: the next pass re-derives it from the
                    // desired set, once capacity allows.
                    state.pending_insert.remove(tid);
                } else {
                    state.pending_insert.insert(*tid);
                }
            }
        }
    }
    for tid in &plan.capacity_exhausted {
        state.pending_insert.remove(tid);
    }

    SchedulerCoverage {
        discovered: scan.tids.len() as u32,
        registered: state.registered.len() as u32,
        unregistered: state.pending_insert.len() as u32,
        stale: state.pending_remove.len() as u32,
        capacity_exhausted: plan.capacity_exhausted.len() as u32,
        scan_incomplete: scan.is_partial(),
    }
}

/// Convenience: plan and apply in one step.
///
/// `occupied` comes from the map itself ([`TidFilter::entries`]), because
/// the kernel is the only authority on how full it is.
pub fn reconcile(
    state: &mut FilterState,
    scan: &TidScan,
    map: &mut impl TidFilter,
    capacity: usize,
) -> SchedulerCoverage {
    let occupied = map.entries().len();
    let plan = plan_reconciliation(state, scan, occupied, capacity);
    apply_reconciliation(state, &plan, map, scan)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// An in-memory filter that can be told to fail.
    ///
    /// `fail_insert` and `fail_remove` hold a script of outcomes consumed
    /// one per call, so "the first insert fails and the retry succeeds" is
    /// expressible rather than approximated.
    #[derive(Debug, Default)]
    pub(super) struct FakeMap {
        present: HashSet<u32>,
        fail_insert: Vec<TidMapError>,
        fail_remove: Vec<TidMapError>,
        insert_calls: usize,
        remove_calls: usize,
    }

    impl FakeMap {
        fn with(tids: impl IntoIterator<Item = u32>) -> Self {
            Self {
                present: tids.into_iter().collect(),
                ..Self::default()
            }
        }

        fn full() -> Self {
            Self {
                present: (0..TID_MAP_CAPACITY as u32).collect(),
                ..Self::default()
            }
        }
    }

    impl TidFilter for FakeMap {
        fn insert(&mut self, tid: u32) -> Result<(), TidMapError> {
            let call = self.insert_calls;
            self.insert_calls += 1;
            if let Some(error) = self.fail_insert.get(call).copied() {
                return Err(error);
            }
            self.present.insert(tid);
            Ok(())
        }

        fn remove(&mut self, tid: u32) -> Result<(), TidMapError> {
            let call = self.remove_calls;
            self.remove_calls += 1;
            if let Some(error) = self.fail_remove.get(call).copied() {
                return Err(error);
            }
            self.present.remove(&tid);
            Ok(())
        }

        fn entries(&self) -> Vec<u32> {
            let mut tids: Vec<u32> = self.present.iter().copied().collect();
            tids.sort_unstable();
            tids
        }
    }

    fn scan(tids: impl IntoIterator<Item = u32>) -> TidScan {
        TidScan {
            tids: tids.into_iter().collect(),
            unreadable: 0,
            failed: false,
        }
    }

    /// A scan that could not be completed: some entries were unreadable.
    fn partial_scan(tids: impl IntoIterator<Item = u32>, unreadable: usize) -> TidScan {
        TidScan {
            tids: tids.into_iter().collect(),
            unreadable,
            failed: false,
        }
    }

    fn failed_scan() -> TidScan {
        TidScan {
            tids: Vec::new(),
            unreadable: 0,
            failed: true,
        }
    }

    /// Thread creation: a new tid reaches the map and is then reported as
    /// covered.
    #[test]
    fn a_new_thread_is_registered() {
        let mut state = FilterState::default();
        let mut map = FakeMap::default();
        let first = reconcile(&mut state, &scan([10]), &mut map, TID_MAP_CAPACITY);
        assert_eq!(first.registered, 1);
        assert!(first.is_complete());
        assert_eq!(map.entries(), vec![10]);

        let second = reconcile(&mut state, &scan([10, 11]), &mut map, TID_MAP_CAPACITY);
        assert_eq!(second.discovered, 2);
        assert_eq!(second.registered, 2);
        assert!(second.is_complete());
        assert_eq!(map.entries(), vec![10, 11]);
    }

    /// Thread exit: the tid leaves the map, so a later tid cannot inherit
    /// its events.
    #[test]
    fn a_dead_thread_is_removed() {
        let mut state = FilterState::default();
        let mut map = FakeMap::default();
        reconcile(&mut state, &scan([10, 11]), &mut map, TID_MAP_CAPACITY);
        let after = reconcile(&mut state, &scan([10]), &mut map, TID_MAP_CAPACITY);
        assert_eq!(after.registered, 1);
        assert!(after.is_complete());
        assert_eq!(map.entries(), vec![10]);
    }

    /// The defect this whole module exists for: a refused insertion must be
    /// retried, not forgotten. The old code recorded the tid as known on
    /// failure, so the next pass saw no diff and never tried again.
    #[test]
    fn a_refused_insertion_is_retried_and_then_succeeds() {
        let mut state = FilterState::default();
        let mut map = FakeMap {
            fail_insert: vec![TidMapError::Refused],
            ..FakeMap::default()
        };

        let first = reconcile(&mut state, &scan([10]), &mut map, TID_MAP_CAPACITY);
        assert_eq!(first.registered, 0, "a refused insert is not registered");
        assert_eq!(first.unregistered, 1, "and it is still owed");
        assert!(!first.is_complete());
        assert!(
            !first.limitation().expect("limitation").is_empty(),
            "an incomplete filter must say so"
        );

        // Next tick, no further failures: the retry must happen.
        let second = reconcile(&mut state, &scan([10]), &mut map, TID_MAP_CAPACITY);
        assert_eq!(second.registered, 1);
        assert!(second.is_complete());
        assert_eq!(map.entries(), vec![10]);
    }

    /// A refused removal must not be recorded as done. Leaving the tid
    /// believed-present means it is retried; the old code dropped it from
    /// the known set on failure and left a phantom entry in the kernel.
    #[test]
    fn a_refused_removal_is_retried() {
        let mut state = FilterState::default();
        let mut map = FakeMap::default();
        reconcile(&mut state, &scan([10, 11]), &mut map, TID_MAP_CAPACITY);
        map.fail_remove = vec![TidMapError::Refused];

        let failed = reconcile(&mut state, &scan([10]), &mut map, TID_MAP_CAPACITY);
        assert_eq!(failed.stale, 1, "the removal is still owed");
        assert!(!failed.is_complete());
        assert!(
            map.entries().contains(&11),
            "a failed removal leaves the kernel entry in place"
        );

        let retried = reconcile(&mut state, &scan([10]), &mut map, TID_MAP_CAPACITY);
        assert_eq!(retried.stale, 0);
        assert!(retried.is_complete());
        assert_eq!(map.entries(), vec![10]);
    }

    /// An empty but *complete* scan means the target's threads are gone:
    /// the filter empties, and nothing is left matching.
    #[test]
    fn an_empty_complete_scan_empties_the_filter() {
        let mut state = FilterState::default();
        let mut map = FakeMap::default();
        reconcile(&mut state, &scan([10, 11]), &mut map, TID_MAP_CAPACITY);
        let after = reconcile(&mut state, &scan([]), &mut map, TID_MAP_CAPACITY);
        assert_eq!(after.registered, 0);
        assert!(after.is_complete());
        assert!(map.entries().is_empty());
    }

    /// A failed scan is an unknown thread set, not an empty one. Removing
    /// on its account would disarm a live target because of an I/O error.
    #[test]
    fn a_failed_scan_keeps_the_filter_armed() {
        let mut state = FilterState::default();
        let mut map = FakeMap::default();
        reconcile(&mut state, &scan([10, 11]), &mut map, TID_MAP_CAPACITY);

        let after = reconcile(&mut state, &failed_scan(), &mut map, TID_MAP_CAPACITY);
        assert_eq!(map.entries(), vec![10, 11], "no thread may be dropped");
        assert!(after.scan_incomplete);
        assert!(
            !after.is_complete(),
            "an unverifiable filter is not a complete one"
        );
        assert!(
            after.limitation().expect("limitation").contains("scan"),
            "the limitation must name the incomplete scan: {:?}",
            after.limitation()
        );
    }

    /// The subtler version of the same bug: a scan that read *some* entries
    /// must not read as "the rest exited". This is the case a plain
    /// `Vec<u32>` could not express at all.
    #[test]
    fn a_partial_scan_keeps_unreadable_threads_armed() {
        let mut state = FilterState::default();
        let mut map = FakeMap::default();
        reconcile(&mut state, &scan([10, 11, 12]), &mut map, TID_MAP_CAPACITY);

        // Only tid 10 came back; 11 and 12 were not actually observed.
        let after = reconcile(
            &mut state,
            &partial_scan([10], 2),
            &mut map,
            TID_MAP_CAPACITY,
        );
        assert_eq!(
            map.entries(),
            vec![10, 11, 12],
            "a partial read must not disarm threads it failed to see"
        );
        assert!(after.scan_incomplete);
        assert!(!after.is_complete());
    }

    /// Once a complete scan arrives, the removals it justifies happen.
    #[test]
    fn a_later_complete_scan_applies_the_deferred_removals() {
        let mut state = FilterState::default();
        let mut map = FakeMap::default();
        reconcile(&mut state, &scan([10, 11, 12]), &mut map, TID_MAP_CAPACITY);
        reconcile(
            &mut state,
            &partial_scan([10], 2),
            &mut map,
            TID_MAP_CAPACITY,
        );
        let after = reconcile(&mut state, &scan([10]), &mut map, TID_MAP_CAPACITY);
        assert_eq!(map.entries(), vec![10]);
        assert!(after.is_complete());
    }

    /// A map that is full reports exhaustion rather than pretending the
    /// thread was filtered. The overflow tid is never marked registered.
    #[test]
    fn a_full_map_reports_capacity_exhaustion() {
        let mut state = FilterState::default();
        let mut map = FakeMap::full();
        let overflow = TID_MAP_CAPACITY as u32 + 1;

        let after = reconcile(&mut state, &scan([overflow]), &mut map, TID_MAP_CAPACITY);
        assert_eq!(after.capacity_exhausted, 1);
        assert!(!after.is_complete());
        assert!(
            !map.entries().contains(&overflow),
            "a tid the map could not hold must not be reported as filtered"
        );
        let limitation = after.limitation().expect("limitation");
        assert!(limitation.contains("filter"), "{limitation}");
    }

    /// Capacity is measured against what the map actually holds, and the
    /// overflow tid is reported rather than silently dropped. Sizing this
    /// against our own bookkeeping instead is how a full map gets told it
    /// has room.
    #[test]
    fn capacity_is_measured_against_the_real_map() {
        let state = FilterState::default();
        let plan = plan_reconciliation(&state, &scan([10, 11, 12]), 0, 2);
        assert_eq!(plan.insert, vec![10, 11], "the map has room for two");
        assert_eq!(plan.capacity_exhausted, vec![12], "the third does not fit");
        assert!(
            !plan.insert.contains(&12),
            "an over-capacity tid is never offered"
        );
    }

    /// A thread exiting frees a slot in the same tick a new one needs it,
    /// so a churning thread group does not accumulate as "full".
    #[test]
    fn a_removal_frees_capacity_in_the_same_pass() {
        let state = FilterState {
            registered: [10, 11].into_iter().collect(),
            ..FilterState::default()
        };
        // 11 exited, 12 arrived; the map holds two and has room for two.
        let plan = plan_reconciliation(&state, &scan([10, 12]), 2, 2);
        assert_eq!(plan.remove, vec![11]);
        assert_eq!(plan.insert, vec![12]);
        assert!(plan.capacity_exhausted.is_empty());
    }

    /// A refused insert stays owed even when the scan keeps reporting the
    /// thread, so the retry cannot be skipped by a repeated scan.
    #[test]
    fn a_pending_insert_is_re_offered_on_every_pass() {
        let mut state = FilterState::default();
        let mut map = FakeMap {
            fail_insert: vec![TidMapError::Refused, TidMapError::Refused],
            ..FakeMap::default()
        };
        reconcile(&mut state, &scan([10]), &mut map, TID_MAP_CAPACITY);
        reconcile(&mut state, &scan([10]), &mut map, TID_MAP_CAPACITY);
        assert_eq!(map.insert_calls, 2, "each pass must retry the owed insert");
        assert_eq!(state.pending_insert, [10].into_iter().collect());
    }

    /// Which threads fit when the map is full must not vary between runs.
    ///
    /// The candidate set is deduplicated through a `HashSet`, so iterating it
    /// directly would pick a different pair on every run — and a report
    /// naming the excluded threads would name a different pair each time.
    #[test]
    fn capacity_selection_is_deterministic() {
        let state = FilterState::default();
        let first = plan_reconciliation(&state, &scan([10, 11, 12, 13, 14]), 0, 2);
        for _ in 0..32 {
            let again = plan_reconciliation(&state, &scan([10, 11, 12, 13, 14]), 0, 2);
            assert_eq!(again.insert, first.insert, "inserts must be stable");
            assert_eq!(
                again.capacity_exhausted, first.capacity_exhausted,
                "the excluded set must be stable"
            );
        }
        assert_eq!(first.insert, vec![10, 11], "lowest tids are preferred");
    }

    /// Reconciliation is idempotent: a tick where nothing changed performs
    /// no kernel work. Otherwise a 1 Hz cadence would issue 2N map
    /// operations per second forever.
    #[test]
    fn an_unchanged_thread_set_touches_nothing() {
        let mut state = FilterState::default();
        let mut map = FakeMap::default();
        reconcile(&mut state, &scan([10, 11]), &mut map, TID_MAP_CAPACITY);
        let inserts = map.insert_calls;
        let removals = map.remove_calls;

        let after = reconcile(&mut state, &scan([10, 11]), &mut map, TID_MAP_CAPACITY);
        assert_eq!(map.insert_calls, inserts, "no redundant inserts");
        assert_eq!(map.remove_calls, removals, "no redundant removals");
        assert!(after.is_complete());
    }

    /// Every registered tid really is in the map, and nothing else is. The
    /// map and the reported coverage must never disagree.
    #[test]
    fn registered_always_matches_the_map() {
        let mut state = FilterState::default();
        let mut map = FakeMap {
            fail_insert: vec![TidMapError::Refused],
            fail_remove: vec![TidMapError::Refused],
            ..FakeMap::default()
        };

        reconcile(&mut state, &scan([10, 11]), &mut map, TID_MAP_CAPACITY);
        let after = reconcile(&mut state, &scan([10]), &mut map, TID_MAP_CAPACITY);

        assert_eq!(
            u64::from(after.registered),
            map.entries().len() as u64,
            "reported coverage must equal the map's real contents"
        );
        assert!(!after.is_complete());
    }

    /// The `entries` accessor on the trait is what a real implementation
    /// would use to rebuild `registered`; the fake proves the shape works.
    #[test]
    fn the_map_can_be_enumerated() {
        let map = FakeMap::with([3, 1, 2]);
        assert_eq!(map.entries(), vec![1, 2, 3]);
        let state = FilterState {
            registered: map.entries().into_iter().collect(),
            ..FilterState::default()
        };
        assert_eq!(state.registered.len(), 3);
    }
}
