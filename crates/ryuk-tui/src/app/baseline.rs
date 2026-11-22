//! Baseline, comparison, trend, and note navigation.

use super::*;

impl App {
    /// Jump the cursor to the next note (or previous), wrapping around the
    /// run. A run without notes says so instead of moving nowhere.
    pub(super) fn jump_note(&mut self, forward: bool) {
        let Some(session) = self.view.sessions.get(self.view.selected) else {
            return;
        };
        let indices = note_point_indices(&session.meta.notes, &self.view.points);
        let Some(target) = crate::model::next_note_index(&indices, self.ui.cursor(), forward)
        else {
            self.ui.toast("no notes on this run — press a to pin one");
            return;
        };
        self.ui.set_cursor(Some(target), self.view.points.len());
        self.view.focus = Focus::Timeline;
    }

    /// Open a note draft at the cursor, or across the selected range.
    /// Offsets freeze now: live growth moves indices, but seconds from the
    /// run's start stay put.
    pub(super) fn start_note(&mut self) {
        let points = &self.view.points;
        if points.is_empty() {
            self.ui.toast("no timeline to annotate yet");
            return;
        }
        let (lo, hi) = match self
            .ui
            .range()
            .or_else(|| self.ui.cursor().map(|index| (index, index)))
        {
            Some(range) => range,
            None => {
                self.ui
                    .toast("move the cursor first — h/l, arrows, or click");
                return;
            }
        };
        let offset = |index: usize| {
            points
                .get(index)
                .map(|point| point.elapsed_nanos as f64 / 1_000_000_000.0)
                .unwrap_or(0.0)
        };
        let (start_secs, end_secs) = if lo == hi {
            (offset(lo), None)
        } else {
            (offset(lo), Some(offset(hi)))
        };
        self.ui.open_overlay(Overlay::NoteDraft {
            text: String::new(),
            start_secs,
            end_secs,
        });
    }

    /// Pin the current run as the baseline for divergence navigation.
    /// Comparing a run against itself would invent divergence against
    /// nothing, so pinning while already pinned to this run is refused
    /// rather than silently succeeding.
    pub(super) fn set_baseline(&mut self) {
        let Some(item) = self.view.sessions.get(self.view.selected).cloned() else {
            return;
        };
        let identity = Some((item.path.clone(), item.meta.id));
        if self.baseline_id == identity {
            self.ui
                .toast("baseline is already this run — select another and re-pin");
            return;
        }
        match crate::model::side_for_item(&item, self.clock_ticks_per_second) {
            Ok(side) => {
                self.baseline_id = identity;
                self.baseline_points = Some(side.points.clone());
                self.baseline_side = Some(side);
                self.baseline_meta = Some(item.meta.clone());
                self.baseline_regions = None;
                self.baseline_digest =
                    Some("baseline pinned — press g to walk regions".to_string());
                self.baseline_stamp = None;
                self.ui
                    .toast(format!("baseline set to {}", item.meta.label()));
            }
            Err(error) => self.ui.toast(format!("cannot read baseline: {error}")),
        }
    }

    /// Rebuild the cross-run trend for the selected workload.
    ///
    /// Derived from the catalog and a bounded read per run, so it is
    /// rebuilt only when the trend is shown or the catalog changes.
    pub(super) fn refresh_trend(&mut self) {
        let Some(item) = self.view.sessions.get(self.view.selected) else {
            return;
        };
        let program = item.meta.identity.program.value.clone();
        // One store file per session: use each row's own path rather than
        // reading every run from the active session's file (REVIEW §2.6).
        let sources: Vec<_> = self
            .view
            .sessions
            .iter()
            .map(|item| (item.path.clone(), item.meta.clone()))
            .collect();
        self.view.trend = Some(crate::trend::build_trend(&program, &sources, 30));
    }

    /// Recompute the comparison and store it on the view.
    ///
    /// The comparison is derived, never stored as a second source of
    /// truth: it is rebuilt from the baseline and the current run
    /// whenever either moves.
    pub(super) fn refresh_comparison(&mut self) {
        self.view.comparison = self.compute_comparison();
    }

    /// Compare the selected run against the pinned baseline.
    ///
    /// Two cases, two bases. A stored run is compared with the baseline
    /// over the same fraction of each run's span — the established
    /// basis, the one `ryuk diff` uses. A live run is compared over the
    /// elapsed stretch of run time both sides observed, because a live
    /// run's span is not its life and keeps growing.
    pub(super) fn compute_comparison(&self) -> Option<Comparison> {
        let baseline_side = self.baseline_side.as_ref()?;
        let baseline_meta = self.baseline_meta.as_ref()?;
        let item = self.view.sessions.get(self.view.selected)?;
        // A run compared against itself would invent divergence against
        // nothing.
        if Some((item.path.clone(), item.meta.id)) == self.baseline_id {
            return None;
        }
        if let Some(live) = self.view.live.as_ref() {
            // The live window's samples are what the viewer has seen,
            // measured from the run's own attach point. The baseline is
            // stored, so it is read whole and cut to the overlap.
            let origin = live.header()?.monotonic_start_nanos;
            let samples = live.to_vec();
            if samples.is_empty() {
                return None;
            }
            // The live header carries the producer's tick rate; use it
            // instead of the viewer machine's CLK_TCK.
            let hz = live.header().map_or(self.clock_ticks_per_second, |header| {
                header.clock_ticks_per_second
            });
            let points = timeline(&samples, hz);
            let current = RunSide::new(points, origin);
            return crate::compare::compare_live(
                baseline_side,
                &current,
                baseline_meta,
                &item.meta,
            )
            .ok();
        }
        let current = crate::model::points_for_item(item, self.clock_ticks_per_second).ok()?;
        Some(crate::compare::compare_stored(
            &baseline_side.points,
            &current,
            baseline_meta,
            &item.meta,
        ))
    }

    /// Cycle to the next (or previous) divergence region against the
    /// pinned baseline, framing the viewport on it. With no baseline
    /// pinned the gesture says so; with identical runs it says there is
    /// nothing to show rather than hanging on an empty cycle.
    pub(super) fn jump_divergence(&mut self, forward: bool) {
        if self.baseline_side.is_none() {
            self.ui
                .toast("no baseline pinned — select a run, press b to pin it");
            return;
        }
        let Some(comparison) = self.compute_comparison() else {
            self.baseline_regions = Some(Vec::new());
            self.baseline_digest = Some("the runs have no comparable stretch".to_string());
            self.ui.toast("the runs have no comparable stretch");
            return;
        };
        if comparison.regions.is_empty() {
            self.baseline_regions = Some(Vec::new());
            self.baseline_digest = Some("no divergence regions — runs are aligned".to_string());
            self.ui.toast("no divergence regions — runs are aligned");
            return;
        }
        // The regions name a place on the run's own clock; the cursor
        // names an observed point. Mapping one to the other lands on a
        // point that was actually measured.
        let indices: Vec<usize> = comparison
            .regions
            .iter()
            .filter_map(|region| comparison.region_index(&self.view.points, region))
            .collect();
        if indices.is_empty() {
            self.ui
                .toast("no divergence regions land on observed points");
            return;
        }
        let start = indices.first().copied().unwrap_or(0);
        let cursor = self.ui.cursor();
        let index = if forward {
            indices
                .iter()
                .copied()
                .find(|index| cursor.is_none_or(|cursor| *index > cursor))
                .unwrap_or(start)
        } else {
            indices
                .iter()
                .rev()
                .copied()
                .find(|index| cursor.is_none_or(|cursor| *index < cursor))
                .unwrap_or_else(|| indices[indices.len() - 1])
        };
        self.ui.set_cursor(Some(index), self.view.points.len());
        // Frame the viewport on the region the cursor landed in.
        if let Some(region) = comparison
            .regions
            .iter()
            .find(|region| comparison.region_index(&self.view.points, region) == Some(index))
        {
            let center = (region.frac_start + region.frac_end) / 2.0;
            self.ui
                .zoom_viewport(Some(center), 4.0, self.view.points.len());
        }
        self.view.focus = Focus::Timeline;
        self.baseline_regions = Some(
            comparison
                .regions
                .iter()
                .map(|region| (region.frac_start, region.frac_end))
                .collect(),
        );
        self.baseline_digest = Some(format!(
            "{} region(s) · largest {:.0}%–{:.0}% of run · CPU {:+.1}pp",
            comparison.regions.len(),
            comparison.regions[0].frac_start * 100.0,
            comparison.regions[0].frac_end * 100.0,
            comparison.regions[0].cpu.absolute.unwrap_or(0.0),
        ));
        self.ui
            .toast(self.baseline_digest.clone().unwrap_or_default());
    }
}
