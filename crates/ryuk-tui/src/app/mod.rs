//! The viewer: state, event loop, and module wiring.

mod baseline;
mod live;
mod overlays;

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
}

#[cfg(test)]
mod tests;
