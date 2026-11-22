use std::path::{Path, PathBuf};
use std::sync::mpsc;
use std::time::{Duration, Instant};

use ratatui::DefaultTerminal;
use ratatui::crossterm::event::{Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use ratatui::crossterm::execute;
use ratatui::crossterm::terminal::{BeginSynchronizedUpdate, EndSynchronizedUpdate};

use ryuk_storage::{ChunkStore, RedbStore, SessionMeta, SessionNote, StoragePaths};

use crate::actions::Action;
use crate::compare::Comparison;
use crate::control::detach;
use crate::error::TuiError;
use crate::input::{action_for, action_for_mouse, spawn_input};
use crate::live::{LiveClient, LiveSession, LiveState};
use crate::model::Focus;
use crate::ui_state::{
    Overlay, PaletteEntry, PaletteRun, PaletteState, UiState, View, palette_rows,
};
use ryuk_analysis::{RunSide, TimelinePoint, summarize, timeline};

use crate::model::{
    DEFAULT_POINTS, LedgerView, MAX_POINTS, load_ledger, note_point_indices, reload_selected,
};
use crate::terminal::{TerminalGuard, install_panic_restore};
use crate::ui;

/// How long to wait before retrying a connection that failed.
///
/// A socket can be missing for a reason that resolves on its own — the
/// observer has not bound it yet, or the session is still starting — so a
/// failed connect is retried rather than treated as permanent.
const RECONNECT_INTERVAL: Duration = Duration::from_millis(500);

pub fn run_catalog(
    limit: Option<usize>,
    clock_ticks_per_second: u64,
    no_motion: bool,
    store: Option<&Path>,
    session: Option<u64>,
) -> Result<(), TuiError> {
    install_panic_restore();
    let mut paths = StoragePaths::from_environment();
    if let Some(store) = store {
        // `--store` names a redb file; the catalog reads its parent so a
        // viewer can still see sibling sessions.
        let dir = store
            .parent()
            .filter(|parent| !parent.as_os_str().is_empty())
            .unwrap_or(store);
        paths = paths.with_sessions_dir(dir.to_path_buf());
    }
    let mut app = App::with_paths(paths, limit, clock_ticks_per_second, no_motion, session)?;
    let (mut terminal, _guard) = TerminalGuard::init()?;
    app.run(&mut terminal)
}

struct App {
    paths: StoragePaths,
    limit: Option<usize>,
    clock_ticks_per_second: u64,
    view: LedgerView,
    ui: UiState,
    /// Identity of the run pinned as comparison baseline. `(path, id)` is
    /// stable across reloads and distinguishes two runs of the same PID —
    /// a PID alone would let re-attaching silently swap the baseline.
    baseline_id: Option<(PathBuf, u64)>,
    /// Cached baseline points and the divergence regions derived from them
    /// vs the current run. `None` means "no baseline set"; the vector may
    /// be empty for identical runs.
    baseline_points: Option<Vec<TimelinePoint>>,
    baseline_regions: Option<Vec<(f64, f64)>>,
    baseline_digest: Option<String>,
    /// The run's own wall-clock signature at the moment the digest was
    /// computed: a change means recompute rather than trust the cache.
    /// Budgets analysis: regions are not live-sampled on every frame.
    baseline_stamp: Option<(usize, i32, Option<usize>)>,
    /// The baseline's own timeline, measured from its attach point, so a
    /// live run and a stored run from another boot can be compared on the
    /// same axis.
    baseline_side: Option<RunSide>,
    /// The baseline's record, for the identity and provenance the
    /// comparison reports.
    baseline_meta: Option<SessionMeta>,
    client: Option<LiveClient>,
    last_attempt: Option<Instant>,
}

impl App {
    /// Build against explicit paths, so the behaviour that depends on where
    /// sessions live can be exercised without the ambient environment.
    fn with_paths(
        paths: StoragePaths,
        limit: Option<usize>,
        clock_ticks_per_second: u64,
        no_motion: bool,
        session: Option<u64>,
    ) -> Result<Self, TuiError> {
        let view = load_ledger(&paths, None, session, limit, clock_ticks_per_second)?;
        let mut ui = UiState::new();
        if no_motion {
            ui.set_motion(false);
        }
        let mut app = Self {
            paths,
            limit,
            clock_ticks_per_second,
            view,
            ui,
            baseline_id: None,
            baseline_points: None,
            baseline_regions: None,
            baseline_digest: None,
            baseline_stamp: None,
            baseline_side: None,
            baseline_meta: None,
            client: None,
            last_attempt: None,
        };
        app.connect_selected();
        Ok(app)
    }

    /// The loop: redraw only when something changed.
    ///
    /// Input arrives on its own thread so the loop blocks on one channel
    /// instead of polling the terminal: a keystroke or mouse event wakes it
    /// immediately, while an idle viewer waits out the poll interval. The
    /// frame is rebuilt only when a packet arrived, input arrived, or a live
    /// row's elapsed label ticked.
    fn run(&mut self, terminal: &mut DefaultTerminal) -> Result<(), TuiError> {
        let input = spawn_input();
        let mut dirty = true;
        let mut last_label_second = u64::MAX;
        let mut last_pulse_phase = 0;
        loop {
            match input.recv_timeout(self.ui.poll_timeout()) {
                Ok(Event::Key(key)) => {
                    if key.kind != KeyEventKind::Press {
                        continue;
                    }
                    // An open overlay owns the keyboard: Esc closes it, the
                    // palette consumes text, and nothing leaks through to the
                    // global map while the user is answering a question.
                    if self.ui.overlay().is_some() {
                        self.overlay_key(&key)?;
                        dirty = true;
                        continue;
                    }
                    if let Some(action) = action_for(&key) {
                        dirty = true;
                        match action {
                            Action::Quit => return Ok(()),
                            action => self.apply(action)?,
                        }
                    }
                }
                Ok(Event::Mouse(mouse)) => {
                    if self.ui.overlay().is_some() {
                        continue;
                    }
                    if let Some(action) = action_for_mouse(&mouse, &mut self.ui) {
                        dirty = true;
                        match action {
                            Action::Quit => return Ok(()),
                            action => self.apply(action)?,
                        }
                    }
                }
                Ok(_) => {}
                Err(mpsc::RecvTimeoutError::Timeout) => {}
                Err(mpsc::RecvTimeoutError::Disconnected) => {
                    return Err(TuiError::Unavailable("input thread ended".to_string()));
                }
            }
            if self.poll_live()? {
                dirty = true;
            }
            let second = self.elapsed_second();
            if self.view.live.is_some() && second != last_label_second {
                last_label_second = second;
                dirty = true;
            }
            // The LIVE pulse redraws at its own 2 Hz cadence, and only while
            // streaming: a stored view never spends a frame on motion.
            let streaming = self
                .view
                .live
                .as_ref()
                .is_some_and(|live| live.state() == LiveState::Streaming);
            let phase = self.ui.pulse_phase();
            if streaming && phase != last_pulse_phase {
                last_pulse_phase = phase;
                dirty = true;
            }
            if dirty {
                // One synchronized update per frame: the picture swaps whole
                // rather than tearing mid-draw, which matters once regions
                // and overlays move independently.
                let mut stdout = std::io::stdout();
                let _ = execute!(stdout, BeginSynchronizedUpdate);
                terminal.draw(|frame| ui::render(frame, &self.view, &mut self.ui))?;
                let _ = execute!(stdout, EndSynchronizedUpdate);
                dirty = false;
            }
        }
    }

    /// Drain the live connection, if the selected session has one.
    ///
    /// Returns whether anything arrived, which is the cue to redraw.
    fn poll_live(&mut self) -> Result<bool, TuiError> {
        if self.client.is_none() {
            self.connect_selected();
            return Ok(false);
        }
        let Some(client) = self.client.as_mut() else {
            return Ok(false);
        };
        let drained = match client.drain() {
            Ok(drained) => drained,
            // A broken connection is not a fatal view error: drop it and try
            // again on a later tick.
            Err(_) => {
                self.client = None;
                return Ok(false);
            }
        };
        let closed = drained.is_closed();
        let mut changed = false;
        if let Some(live) = self.view.live.as_mut() {
            for message in drained.messages() {
                changed |= live.ingest(message.clone());
            }
        }
        if changed {
            self.rebuild_from_live();
            // The comparison is derived from the live window, so it moves
            // with it. Recomputing it only while the comparison is on
            // screen keeps the cost off the timeline view, which does not
            // show it anyway.
            if self.ui.view() == View::Compare {
                self.refresh_comparison();
            }
        }
        if closed {
            // The observer finished, so its store is readable again. The
            // durable history replaces the live window — including the
            // finalize report, which says what actually persisted.
            self.client = None;
            self.view.live = None;
            self.reload()?;
            return Ok(true);
        }
        Ok(changed)
    }

    /// Recompute the derived view from the live window.
    ///
    /// Derivation stays in one place: the same `timeline`/`summarize` the
    /// stored path uses, over the live observations. A live view and a
    /// stored view of the same samples therefore agree, and no arithmetic
    /// is duplicated in the viewer.
    fn rebuild_from_live(&mut self) {
        let fallback = self.clock_ticks_per_second;
        let Some(live) = self.view.live.as_ref() else {
            return;
        };
        // The producer knows `CLK_TCK`; prefer its value once it arrives, so
        // a viewer does not depend on its own machine matching the machine
        // it observes.
        let hz = live
            .header()
            .map_or(fallback, |header| header.clock_ticks_per_second);
        let samples = live.to_vec();
        self.view.points = timeline(&samples, hz);
        self.view.summary = summarize(&samples, hz);
    }

    /// Whole seconds since the live session started, for the row label.
    fn elapsed_second(&self) -> u64 {
        self.view
            .live
            .as_ref()
            .and_then(|live| live.header())
            .map_or(u64::MAX, |header| {
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map(|now| now.as_secs())
                    .unwrap_or(header.wall_start_secs)
                    .saturating_sub(header.wall_start_secs)
            })
    }

    /// Connect to the selected session's live socket, if it has one.
    fn connect_selected(&mut self) {
        self.client = None;
        self.view.live = None;
        let Some(item) = self.view.sessions.get(self.view.selected) else {
            return;
        };
        let Some(socket) = item.live_socket.clone() else {
            return;
        };
        if self
            .last_attempt
            .is_some_and(|last| last.elapsed() < RECONNECT_INTERVAL)
        {
            return;
        }
        self.last_attempt = Some(Instant::now());
        // No socket, or the observer is not publishing, is not an error
        // worth surfacing: the stored view still works.
        if let Ok(client) = LiveClient::connect(&socket) {
            self.client = Some(client);
            self.view.live = Some(LiveSession::new());
        }
    }

    /// One keystroke while an overlay is open. Quit stays a global action:
    /// overlays never quit the viewer, they only close or answer.
    fn overlay_key(&mut self, key: &KeyEvent) -> Result<(), TuiError> {
        let overlay = self.ui.overlay().cloned();
        match overlay {
            None => Ok(()),
            Some(Overlay::Help) => {
                // Any key dismisses help; it is a reference, not a mode.
                self.ui.close_overlay();
                Ok(())
            }
            Some(Overlay::ConfirmDetach { pid, .. }) => {
                match key.code {
                    KeyCode::Char('y') | KeyCode::Char('Y') | KeyCode::Enter => {
                        match detach(pid) {
                            Ok(()) => self.ui.toast(format!("detach sent to observer {pid}")),
                            Err(error) => self.ui.toast(format!("detach failed: {error}")),
                        }
                        self.ui.close_overlay();
                    }
                    _ => self.ui.close_overlay(),
                }
                Ok(())
            }
            Some(Overlay::Palette(_)) => {
                self.palette_key(key)?;
                Ok(())
            }
            Some(Overlay::NoteDraft { .. }) => {
                self.note_key(key)?;
                Ok(())
            }
        }
    }

    /// Palette editing: text filters, Up/Down moves, Enter runs, Esc closes.
    fn palette_key(&mut self, key: &KeyEvent) -> Result<(), TuiError> {
        let Some(Overlay::Palette(state)) = self.ui.overlay().cloned() else {
            return Ok(());
        };
        let mut state = state;
        match key.code {
            KeyCode::Esc => {
                self.ui.close_overlay();
                return Ok(());
            }
            KeyCode::Enter => {
                let entries = self.palette_entries();
                if let Some(entry) = state.filter(&entries).into_iter().nth(state.selected) {
                    let run = entries[entry].run;
                    self.ui.close_overlay();
                    match run {
                        // Quit leaves through its own key, never through a
                        // fuzzy match that might have misread the query.
                        PaletteRun::Action(Action::Quit) => {
                            self.ui.toast("press q to quit; the palette does not quit")
                        }
                        PaletteRun::Action(action) => self.apply(action)?,
                        PaletteRun::Session(index) => self.apply(Action::SelectSession(index))?,
                    }
                }
                return Ok(());
            }
            KeyCode::Up => {
                state.selected = state.selected.saturating_sub(1);
            }
            KeyCode::Down => {
                // Clamped to what the current filter shows: the highlight
                // and Enter must agree, or Enter runs nothing while a row
                // looks selected.
                let shown = state
                    .filter(&self.palette_entries())
                    .len()
                    .saturating_sub(1);
                state.selected = state.selected.saturating_add(1).min(shown);
            }
            KeyCode::Backspace => {
                state.query.pop();
                state.selected = 0;
            }
            KeyCode::Char(c)
                if !key.modifiers.contains(KeyModifiers::CONTROL)
                    && !key.modifiers.contains(KeyModifiers::ALT) =>
            {
                state.query.push(c);
                state.selected = 0;
            }
            _ => {}
        }
        self.ui.open_overlay(Overlay::Palette(state));
        Ok(())
    }

    /// Every runnable row: the action table first, then one jump entry per
    /// session. Sessions are listed because a view without the navigator
    /// still needs a way to move.
    fn palette_entries(&self) -> Vec<PaletteEntry> {
        palette_rows(&self.view.sessions)
    }

    /// Jump the cursor to the next note (or previous), wrapping around the
    /// run. A run without notes says so instead of moving nowhere.
    fn jump_note(&mut self, forward: bool) {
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
    fn start_note(&mut self) {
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
    fn set_baseline(&mut self) {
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
    fn refresh_trend(&mut self) {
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
    fn refresh_comparison(&mut self) {
        self.view.comparison = self.compute_comparison();
    }

    /// Compare the selected run against the pinned baseline.
    ///
    /// Two cases, two bases. A stored run is compared with the baseline
    /// over the same fraction of each run's span — the established
    /// basis, the one `ryuk diff` uses. A live run is compared over the
    /// elapsed stretch of run time both sides observed, because a live
    /// run's span is not its life and keeps growing.
    fn compute_comparison(&self) -> Option<Comparison> {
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
    fn jump_divergence(&mut self, forward: bool) {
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

    /// Esc abandons. An empty Enter refuses rather than storing nothing —
    /// and the draft stays open so the typed-nothing is not lost... which
    /// is nothing, so it simply stays open for another try.
    fn note_key(&mut self, key: &KeyEvent) -> Result<(), TuiError> {
        let Some(Overlay::NoteDraft {
            text,
            start_secs,
            end_secs,
        }) = self.ui.overlay().cloned()
        else {
            return Ok(());
        };
        match key.code {
            KeyCode::Esc => {
                self.ui.close_overlay();
            }
            KeyCode::Enter => {
                if text.trim().is_empty() {
                    self.ui.toast("note text must not be empty");
                    return Ok(());
                }
                self.save_note(text, start_secs, end_secs)?;
            }
            KeyCode::Backspace => {
                let mut text = text;
                text.pop();
                self.ui.open_overlay(Overlay::NoteDraft {
                    text,
                    start_secs,
                    end_secs,
                });
            }
            KeyCode::Char(c)
                if !key.modifiers.contains(KeyModifiers::CONTROL)
                    && !key.modifiers.contains(KeyModifiers::ALT) =>
            {
                let mut text = text;
                text.push(c);
                self.ui.open_overlay(Overlay::NoteDraft {
                    text,
                    start_secs,
                    end_secs,
                });
            }
            _ => {}
        }
        Ok(())
    }

    /// Pin the draft into the selected session's record: a metadata-only
    /// write, like `ryuk note`, through the same validation. The record is
    /// re-read first so a note added elsewhere (another viewer, the CLI)
    /// is kept rather than overwritten.
    fn save_note(
        &mut self,
        text: String,
        start_secs: f64,
        end_secs: Option<f64>,
    ) -> Result<(), TuiError> {
        let Some(item) = self.view.sessions.get(self.view.selected).cloned() else {
            return Ok(());
        };
        let note = match SessionNote::try_new(start_secs, end_secs, None, text) {
            Ok(note) => note,
            Err(error) => {
                self.ui.toast(format!("cannot pin note: {error}"));
                return Ok(());
            }
        };
        let backend = match RedbStore::open(&item.path) {
            Ok(backend) => backend,
            Err(ryuk_storage::StorageError::Locked { .. }) => {
                self.ui
                    .toast("session is still recording — notes land after it finalizes");
                return Ok(());
            }
            Err(error) => {
                self.ui.toast(format!("cannot open store: {error}"));
                return Ok(());
            }
        };
        let mut meta = match backend.load_session(item.meta.id) {
            Ok(Some(meta)) => meta,
            Ok(None) => {
                self.ui.toast("session record is gone");
                return Ok(());
            }
            Err(error) => {
                self.ui.toast(format!("cannot read session: {error}"));
                return Ok(());
            }
        };
        meta.notes.push(note);
        meta.notes.sort_by(|a, b| {
            a.start_offset_secs
                .partial_cmp(&b.start_offset_secs)
                .unwrap_or(std::cmp::Ordering::Equal)
        });
        if let Err(error) = backend.update_session(meta.id, &meta) {
            self.ui.toast(format!("cannot write note: {error}"));
            return Ok(());
        }
        self.ui.close_overlay();
        self.reload()?;
        self.ui.toast("note pinned");
        Ok(())
    }

    /// Keyboard selection follows the visible rows, not the whole catalog:
    /// an experiment filter hides sessions, and stepping into one of them
    /// would move the highlight to a row the user cannot see (REVIEW §3.6).
    fn select_visible(&mut self, direction: isize) -> Result<(), TuiError> {
        let visible = crate::ui::visible_sessions(&self.view, &self.ui);
        if visible.is_empty() {
            return Ok(());
        }
        let position = visible
            .iter()
            .position(|(index, _)| *index == self.view.selected);
        let target = match position {
            None => visible[0].0,
            Some(position) => {
                let next = position as isize + direction;
                if next < 0 || next as usize >= visible.len() {
                    return Ok(());
                }
                visible[next as usize].0
            }
        };
        if target == self.view.selected {
            return Ok(());
        }
        self.view.selected = target;
        self.ui.clear_viewport();
        self.reload()
    }

    fn apply(&mut self, action: Action) -> Result<(), TuiError> {
        match action {
            Action::Quit => {}
            Action::FocusNext => self.view.focus = self.view.focus.next(),
            Action::FocusPanel(focus) => self.view.focus = focus,
            Action::SelectPrevious => self.select_visible(-1)?,
            Action::SelectNext => self.select_visible(1)?,
            Action::SelectSession(index) => {
                if index < self.view.sessions.len() && index != self.view.selected {
                    self.view.selected = index;
                    self.ui.clear_viewport();
                    self.reload()?;
                }
            }
            Action::Reload => {
                self.reload()?;
                self.ui.toast(format!(
                    "catalog reloaded ({} session(s))",
                    self.view.sessions.len()
                ));
            }
            Action::Detach => self.ask_detach()?,
            Action::ZoomIn => {
                let current = self.limit.unwrap_or(DEFAULT_POINTS);
                self.limit = Some(current.saturating_mul(2).clamp(1, MAX_POINTS));
                self.reload()?;
            }
            Action::ZoomOut => {
                let current = self.limit.unwrap_or(DEFAULT_POINTS);
                self.limit = Some((current / 2).clamp(1, MAX_POINTS));
                self.reload()?;
            }
            Action::CursorLeft => {
                self.ui.move_cursor(-1, self.view.points.len());
            }
            Action::CursorRight => {
                self.ui.move_cursor(1, self.view.points.len());
            }
            Action::CursorStart => {
                self.ui.set_cursor(Some(0), self.view.points.len());
            }
            Action::CursorEnd => {
                self.ui.set_cursor(Some(usize::MAX), self.view.points.len());
            }
            Action::RangeToggle => {
                self.ui.toggle_anchor(self.view.points.len());
            }
            Action::ViewportZoomIn => {
                self.ui
                    .zoom_viewport(self.zoom_center(), 2.0, self.view.points.len());
            }
            Action::ViewportZoomOut => {
                self.ui
                    .zoom_viewport(self.zoom_center(), 0.5, self.view.points.len());
            }
            Action::ViewportReset => {
                self.ui.clear_viewport();
                self.ui.toast("viewport reset to full run");
            }
            Action::RangeClear => {
                self.ui.set_cursor(None, self.view.points.len());
                self.ui.set_anchor(None, self.view.points.len());
                self.ui.toast("cursor and range cleared");
            }
            Action::NoteNext => {
                self.jump_note(true);
            }
            Action::NotePrev => {
                self.jump_note(false);
            }
            Action::NoteCreate => {
                self.start_note();
            }
            Action::SetBaseline => {
                self.set_baseline();
            }
            Action::CycleExperiment => {
                // Cycle through experiment names in catalog order.
                // Selecting nothing clears the filter — references only,
                // no sessions are copied into a group.
                let mut names: Vec<String> = self
                    .view
                    .sessions
                    .iter()
                    .filter_map(|item| item.meta.identity.experiment.as_ref())
                    .map(|experiment| experiment.value.clone())
                    .filter(|name| !name.trim().is_empty())
                    .collect();
                names.sort();
                names.dedup();
                let current = self.ui.experiment_filter().map(str::to_string);
                let next = match current {
                    None => names.first().cloned(),
                    Some(name) => names
                        .iter()
                        .position(|candidate| candidate == &name)
                        .and_then(|index| names.get(index + 1))
                        .cloned(),
                };
                self.ui.set_experiment_filter(next.clone());
                // If the pinned selection was filtered out, move it to the
                // first visible run instead of highlighting nothing.
                let visible = crate::ui::visible_sessions(&self.view, &self.ui);
                if !visible.is_empty()
                    && !visible
                        .iter()
                        .any(|(index, _)| *index == self.view.selected)
                {
                    self.view.selected = visible[0].0;
                    self.ui.clear_viewport();
                    self.reload()?;
                }
                match next {
                    Some(name) => self.ui.toast(format!("experiment filter: {name}")),
                    None => self.ui.toast("experiment filter cleared"),
                }
            }
            Action::DivergenceJump => {
                self.jump_divergence(true);
            }
            Action::SwitchView(view) => {
                // The comparison is derived from the current selection, so
                // it is rebuilt when the comparison is brought on screen.
                if view == View::Compare {
                    self.refresh_comparison();
                }
                if view == View::Trend {
                    self.refresh_trend();
                }
                self.ui.set_view(view);
            }
            Action::ToggleMaximize => self.ui.toggle_maximize(),
            Action::FocusAndMaximize(focus) => {
                self.view.focus = focus;
                // Double-click is a toggle: a second double-click on the
                // same (or any) panel restores the workspace rather than
                // re-maximizing a panel that is already full screen.
                self.ui.toggle_maximize();
            }
            Action::OpenPalette => self
                .ui
                .open_overlay(Overlay::Palette(PaletteState::default())),
            Action::OpenHelp => self.ui.open_overlay(Overlay::Help),
        }
        Ok(())
    }

    /// Zoom center as a run fraction: the cursor when placed, else the
    /// middle of the current viewport, else the run middle. Zooming keeps
    /// what the user is looking at in view.
    fn zoom_center(&self) -> Option<f64> {
        let points = self.view.points.len();
        if points >= 2
            && let Some(index) = self.ui.cursor()
        {
            return Some(index.min(points - 1) as f64 / (points - 1) as f64);
        }
        self.ui.viewport().map(|(lo, hi)| (lo + hi) / 2.0)
    }

    fn reload(&mut self) -> Result<(), TuiError> {
        let selected = self.view.selected;
        let focus = self.view.focus;

        // A reload re-reads the catalog, but it must not throw away a live
        // feed that is still running. Reconnecting would blank the chart
        // and flash "offline" for a reconnect interval, which reads as a
        // dead session when it is in fact still being recorded — and it
        // would throw away the observations already streamed in, so a
        // harmless zoom would erase the visible history.
        let previous_pid = self.view.sessions.get(selected).map(|item| item.meta.pid);
        let previous_live = self.view.live.take();
        self.view = reload_selected(
            &self.paths,
            selected,
            focus,
            self.limit,
            self.clock_ticks_per_second,
        )?;

        // Keep the stream only when the same session is still selected and
        // still publishing. Selecting something else, or a session that
        // finished, gets a clean reconnect rather than a stale feed.
        let still_publishing = self
            .view
            .sessions
            .get(self.view.selected)
            .is_some_and(|item| Some(item.meta.pid) == previous_pid && item.live_socket.is_some());
        if still_publishing && self.client.is_some() {
            match previous_live {
                Some(live) => self.view.live = Some(live),
                // No view to restore, so nothing would consume the stream.
                // Drop the connection and let the loop rebuild it.
                None => self.client = None,
            }
        } else {
            self.client = None;
        }
        // A shorter run must not strand the cursor past its end; a longer
        // one keeps the position, so returning to a run returns to it.
        self.ui.clamp_cursor(self.view.points.len());
        // The reload replaced the view, and the comparison was derived
        // from it. It is rebuilt, never carried across.
        self.refresh_comparison();
        if self.ui.view() == View::Trend {
            self.refresh_trend();
        }
        Ok(())
    }

    /// The `d` key asks, it does not act. Detach signals a real observer
    /// process, so the selected target's pid and comm go on screen first and
    /// only an explicit `y` sends the signal. A non-live selection has
    /// nothing to detach and says so instead of opening a meaningless modal.
    fn ask_detach(&mut self) -> Result<(), TuiError> {
        let Some(item) = self.view.sessions.get(self.view.selected) else {
            return Ok(());
        };
        if !item.live {
            self.ui.toast("nothing to detach: selection is not live");
            return Ok(());
        }
        self.ui.open_overlay(Overlay::ConfirmDetach {
            pid: item.meta.pid,
            comm: item.meta.comm.clone(),
        });
        Ok(())
    }
}

#[cfg(test)]
#[path = "app_tests.rs"]
mod tests;
