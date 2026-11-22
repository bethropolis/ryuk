use std::path::{Path, PathBuf};
use std::sync::{Once, mpsc};
use std::time::{Duration, Instant};

use ratatui::DefaultTerminal;
use ratatui::crossterm::event::{
    self, DisableMouseCapture, EnableMouseCapture, Event, KeyCode, KeyEvent, KeyEventKind,
    KeyModifiers, KeyboardEnhancementFlags, MouseButton, MouseEvent, MouseEventKind,
    PopKeyboardEnhancementFlags, PushKeyboardEnhancementFlags,
};
use ratatui::crossterm::execute;
use ratatui::crossterm::terminal::{BeginSynchronizedUpdate, EndSynchronizedUpdate};

use ryuk_storage::{ChunkStore, RedbStore, SessionMeta, SessionNote, StoragePaths};

use crate::compare::Comparison;
use crate::control::detach;
use crate::error::TuiError;
use crate::live::{LiveClient, LiveSession, LiveState};
use crate::model::Focus;
use crate::ui_state::{
    Overlay, PaletteEntry, PaletteRun, PaletteState, Target, UiState, View, palette_rows,
};
use ryuk_analysis::{RunSide, TimelinePoint, summarize, timeline};

use crate::model::{
    DEFAULT_POINTS, LedgerView, MAX_POINTS, load_ledger, note_point_indices, reload_selected,
};
use crate::ui;

/// How long to wait before retrying a connection that failed.
///
/// A socket can be missing for a reason that resolves on its own — the
/// observer has not bound it yet, or the session is still starting — so a
/// failed connect is retried rather than treated as permanent.
const RECONNECT_INTERVAL: Duration = Duration::from_millis(500);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Action {
    Quit,
    FocusNext,
    FocusPanel(Focus),
    SelectPrevious,
    SelectNext,
    SelectSession(usize),
    Reload,
    Detach,
    ZoomIn,
    ZoomOut,
    CursorLeft,
    CursorRight,
    CursorStart,
    CursorEnd,
    RangeToggle,
    ViewportZoomIn,
    ViewportZoomOut,
    ViewportReset,
    RangeClear,
    NoteNext,
    NotePrev,
    NoteCreate,
    SetBaseline,
    CycleExperiment,
    DivergenceJump,
    SwitchView(View),
    ToggleMaximize,
    FocusAndMaximize(Focus),
    OpenPalette,
    OpenHelp,
}

/// One row of the single action table. The footer, the help overlay, and the
/// command palette all read this table, so a binding cannot be documented in
/// one place and missing in another.
pub struct ActionEntry {
    pub keys: &'static str,
    pub label: &'static str,
    /// Short footer text. The footer shows a subset (`footer`), with terse
    /// labels; help and the palette show the full rows.
    pub short: &'static str,
    pub action: Action,
    pub footer: bool,
}

pub const ACTION_TABLE: &[ActionEntry] = &[
    ActionEntry {
        keys: "Tab",
        label: "Focus next panel",
        short: "Focus",
        action: Action::FocusNext,
        footer: true,
    },
    ActionEntry {
        keys: "↑/↓ j/k",
        label: "Select session",
        short: "Select",
        action: Action::SelectNext,
        footer: true,
    },
    ActionEntry {
        keys: "1/2/3/4/5/6",
        label: "Overview / Timeline / Scheduler / Evidence / Compare / Trend views",
        short: "View",
        action: Action::SwitchView(View::Overview),
        footer: true,
    },
    ActionEntry {
        keys: "z/+/-",
        label: "Zoom in / out",
        short: "Zoom",
        action: Action::ZoomIn,
        footer: true,
    },
    ActionEntry {
        keys: "←/→ h/l",
        label: "Move investigation cursor",
        short: "Cursor",
        action: Action::CursorRight,
        footer: false,
    },
    ActionEntry {
        keys: "e",
        label: "Cycle experiment filter in the session list",
        short: "Experiment",
        action: Action::CycleExperiment,
        footer: false,
    },
    ActionEntry {
        keys: "v",
        label: "Pin/lift range anchor at cursor",
        short: "Range",
        action: Action::RangeToggle,
        footer: false,
    },
    ActionEntry {
        keys: "[/]",
        label: "Zoom viewport out / in",
        short: "View",
        action: Action::ViewportZoomIn,
        footer: false,
    },
    ActionEntry {
        keys: "n/N",
        label: "Jump to next / previous note",
        short: "Notes",
        action: Action::NoteNext,
        footer: false,
    },
    ActionEntry {
        keys: "a",
        label: "Pin a note at cursor or range",
        short: "Annotate",
        action: Action::NoteCreate,
        footer: false,
    },
    ActionEntry {
        keys: "b",
        label: "Set current run as baseline",
        short: "Baseline",
        action: Action::SetBaseline,
        footer: false,
    },
    ActionEntry {
        keys: "g",
        label: "Jump to next divergence region",
        short: "Diverge",
        action: Action::DivergenceJump,
        footer: false,
    },
    ActionEntry {
        keys: "f",
        label: "Maximize focused panel",
        short: "Max",
        action: Action::ToggleMaximize,
        footer: false,
    },
    ActionEntry {
        keys: "r",
        label: "Reload catalog",
        short: "Reload",
        action: Action::Reload,
        footer: true,
    },
    ActionEntry {
        keys: "d",
        label: "Detach observer (asks first)",
        short: "Detach",
        action: Action::Detach,
        footer: true,
    },
    ActionEntry {
        keys: ":",
        label: "Command palette",
        short: "Palette",
        action: Action::OpenPalette,
        footer: false,
    },
    ActionEntry {
        keys: "?",
        label: "Help",
        short: "Help",
        action: Action::OpenHelp,
        footer: true,
    },
    ActionEntry {
        keys: "q/Esc",
        label: "Quit",
        short: "Quit",
        action: Action::Quit,
        footer: true,
    },
];

/// Map one key press to an action.
///
/// Pure, and separate from the draw loop, so the mapping is testable
/// without a terminal — and so a key cannot be handled twice in two places.
pub fn action_for(key: &KeyEvent) -> Option<Action> {
    if key.kind != KeyEventKind::Press {
        return None;
    }
    if key.modifiers.contains(KeyModifiers::CONTROL) {
        return match key.code {
            KeyCode::Char('p') => Some(Action::OpenPalette),
            _ => None,
        };
    }
    match key.code {
        KeyCode::Char('q') | KeyCode::Esc => Some(Action::Quit),
        KeyCode::Tab => Some(Action::FocusNext),
        KeyCode::Up | KeyCode::Char('k') => Some(Action::SelectPrevious),
        KeyCode::Down | KeyCode::Char('j') => Some(Action::SelectNext),
        KeyCode::Left | KeyCode::Char('h') => Some(Action::CursorLeft),
        KeyCode::Right | KeyCode::Char('l') => Some(Action::CursorRight),
        KeyCode::Home => Some(Action::CursorStart),
        KeyCode::End => Some(Action::CursorEnd),
        KeyCode::Char('n') => Some(if key.modifiers.contains(KeyModifiers::SHIFT) {
            Action::NotePrev
        } else {
            Action::NoteNext
        }),
        KeyCode::Char('N') => Some(Action::NotePrev),
        KeyCode::Char('a') => Some(Action::NoteCreate),
        KeyCode::Char('b') => Some(Action::SetBaseline),
        KeyCode::Char('g') => Some(Action::DivergenceJump),
        KeyCode::Char(']') => Some(Action::ViewportZoomIn),
        KeyCode::Char('[') => Some(Action::ViewportZoomOut),
        KeyCode::Char('0') => Some(Action::ViewportReset),
        KeyCode::Char('c') => Some(Action::RangeClear),
        KeyCode::Char('v') => Some(Action::RangeToggle),
        KeyCode::Char('r') => Some(Action::Reload),
        KeyCode::Char('d') => Some(Action::Detach),
        KeyCode::Char('e') => Some(Action::CycleExperiment),
        KeyCode::Char('z') | KeyCode::Char('+') => Some(Action::ZoomIn),
        KeyCode::Char('-') => Some(Action::ZoomOut),
        KeyCode::Char('1') => Some(Action::SwitchView(View::Overview)),
        KeyCode::Char('2') => Some(Action::SwitchView(View::Timeline)),
        KeyCode::Char('3') => Some(Action::SwitchView(View::Scheduler)),
        KeyCode::Char('4') => Some(Action::SwitchView(View::Evidence)),
        KeyCode::Char('5') => Some(Action::SwitchView(View::Compare)),
        KeyCode::Char('6') => Some(Action::SwitchView(View::Trend)),
        KeyCode::Char('f') => Some(Action::ToggleMaximize),
        KeyCode::Char(':') => Some(Action::OpenPalette),
        KeyCode::Char('?') => Some(Action::OpenHelp),
        _ => None,
    }
}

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

/// Map one mouse event to an action, through the frame's hit map.
///
/// Pure in mapping, stateful in gesture: single clicks behave exactly like
/// their keyboard equivalents, while a double-click on a panel focuses and
/// maximizes it. The double-click clock lives in [`UiState`], beside the
/// hit map it interprets.
pub fn action_for_mouse(mouse: &MouseEvent, ui: &mut UiState) -> Option<Action> {
    match mouse.kind {
        MouseEventKind::Down(MouseButton::Left) => {
            ui.hits().at(mouse.column, mouse.row).and_then(|target| {
                // A double-click is a maximize gesture on whatever panel
                // the click landed on — panels and charts alike — and a
                // second one (FocusAndMaximize toggles) restores the
                // workspace. Sessions and buttons keep their single-click
                // meaning: a double-click there is just two selections.
                let doubled = ui.double_clicked(target);
                if doubled {
                    match target {
                        Target::Panel(focus) => {
                            return Some(Action::FocusAndMaximize(focus));
                        }
                        Target::TimelineChart(chart) => {
                            let geometry = ui.timeline_geometry();
                            if let Some(index) =
                                geometry.and_then(|g| g.index_at(chart, mouse.column))
                            {
                                let points = geometry.map(|g| g.points).unwrap_or(0);
                                ui.set_cursor(Some(index), points);
                            }
                            return Some(Action::FocusAndMaximize(Focus::Timeline));
                        }
                        Target::Minimap => {
                            let geometry = ui.timeline_geometry();
                            if let Some(index) =
                                geometry.and_then(|g| g.minimap_index_at(mouse.column))
                            {
                                let points = geometry.map(|g| g.points).unwrap_or(0);
                                ui.set_cursor(Some(index), points);
                            }
                            return Some(Action::FocusAndMaximize(Focus::Timeline));
                        }
                        _ => {}
                    }
                }
                match target {
                    Target::Session(index) => Some(Action::SelectSession(index)),
                    Target::Panel(focus) => Some(Action::FocusPanel(focus)),
                    Target::TimelineChart(chart) => {
                        // Click positions the cursor; shift-click pins the
                        // range anchor instead. The keyboard stays the
                        // precise path for both. Unknown geometry (chart
                        // never rendered) maps to no action, not to index
                        // zero.
                        let geometry = ui.timeline_geometry();
                        geometry
                            .and_then(|geometry| geometry.index_at(chart, mouse.column))
                            .map(|index| {
                                let points = geometry.map(|geometry| geometry.points).unwrap_or(0);
                                if mouse.modifiers.contains(KeyModifiers::SHIFT) {
                                    ui.set_anchor(Some(index), points);
                                } else {
                                    ui.set_cursor(Some(index), points);
                                }
                                Action::FocusPanel(Focus::Timeline)
                            })
                    }
                    Target::Button(action) => Some(action),
                    Target::Thread(tid) => {
                        let next = if ui.selected_thread() == Some(tid) {
                            None
                        } else {
                            Some(tid)
                        };
                        ui.select_thread(next);
                        Some(Action::FocusPanel(Focus::Evidence))
                    }
                    Target::Minimap => {
                        // The strip is the whole run: a click jumps the
                        // cursor there. Same exact-index contract as charts.
                        let geometry = ui.timeline_geometry();
                        geometry
                            .and_then(|geometry| geometry.minimap_index_at(mouse.column))
                            .map(|index| {
                                ui.set_cursor(
                                    Some(index),
                                    geometry.map(|geometry| geometry.points).unwrap_or(0),
                                );
                                Action::FocusPanel(Focus::Timeline)
                            })
                    }
                }
            })
        }
        MouseEventKind::Down(MouseButton::Right) => {
            if let Some(target) = ui.hits().at(mouse.column, mouse.row)
                && let Target::TimelineChart(_) = target
            {
                ui.set_anchor(None, ui.timeline_geometry().map(|g| g.points).unwrap_or(0));
                return Some(Action::FocusPanel(Focus::Timeline));
            }
            None
        }
        MouseEventKind::ScrollUp => Some(Action::SelectPrevious),
        MouseEventKind::ScrollDown => Some(Action::SelectNext),
        _ => None,
    }
}

/// Owns the terminal from init to restore, including on panic.
///
/// `Drop` runs during unwinding, so a panic anywhere in the viewer still
/// leaves the terminal usable: mouse capture off, keyboard enhancements
/// popped, alternate screen and raw mode restored.
struct TerminalGuard {
    active: bool,
}

impl TerminalGuard {
    fn init() -> Result<(DefaultTerminal, Self), TuiError> {
        let terminal = ratatui::try_init()?;
        let mut guard = Self { active: true };
        if let Err(error) = guard.enable_mouse() {
            guard.restore();
            return Err(error);
        }
        Ok((terminal, guard))
    }

    fn enable_mouse(&self) -> Result<(), TuiError> {
        let mut stdout = std::io::stdout();
        // Best-effort enhancements: terminals that do not speak them ignore
        // the request, and every binding keeps its plain-key fallback.
        let _ = execute!(
            stdout,
            PushKeyboardEnhancementFlags(
                KeyboardEnhancementFlags::DISAMBIGUATE_ESCAPE_CODES
                    | KeyboardEnhancementFlags::REPORT_EVENT_TYPES
            )
        );
        execute!(stdout, EnableMouseCapture)?;
        Ok(())
    }

    fn restore(&mut self) {
        if !self.active {
            return;
        }
        self.active = false;
        let mut stdout = std::io::stdout();
        let _ = execute!(stdout, DisableMouseCapture);
        let _ = execute!(stdout, PopKeyboardEnhancementFlags);
        let _ = ratatui::try_restore();
    }
}

impl Drop for TerminalGuard {
    fn drop(&mut self) {
        self.restore();
    }
}

static PANIC_RESTORE: Once = Once::new();

/// Restore the terminal even if the viewer panics.
///
/// Chains the previous hook: restore best-effort first (never panicking
/// inside the hook), then report the panic as before.
fn install_panic_restore() {
    PANIC_RESTORE.call_once(|| {
        let previous = std::panic::take_hook();
        std::panic::set_hook(Box::new(move |info| {
            let _ = std::panic::catch_unwind(|| {
                let mut stdout = std::io::stdout();
                let _ = execute!(stdout, DisableMouseCapture);
                let _ = execute!(stdout, PopKeyboardEnhancementFlags);
                let _ = ratatui::try_restore();
            });
            previous(info);
        }));
    });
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

/// Input on its own thread, feeding the loop over a channel.
///
/// Blocking on `recv_timeout` instead of polling keeps an idle viewer idle:
/// nothing wakes the loop until input arrives or the interval lapses for a
/// live-data check. A dead reader ends the stream rather than spinning.
fn spawn_input() -> mpsc::Receiver<Event> {
    let (sender, receiver) = mpsc::channel();
    std::thread::Builder::new()
        .name("ryuk-tui-input".to_string())
        .spawn(move || {
            while let Ok(event) = event::read() {
                if sender.send(event).is_err() {
                    break;
                }
            }
        })
        .expect("input thread");
    receiver
}

#[cfg(test)]
mod tests {
    use std::io::Write;
    use std::os::unix::net::UnixListener;
    use std::sync::mpsc::{Sender, channel};
    use std::thread::JoinHandle;

    use ryuk_core::live::{LiveHeader, LiveMessage, SampleBatch};
    use ryuk_core::sample::RawSample;
    use ryuk_core::time::MonotonicTimestamp;
    use ryuk_storage::SessionTracker;

    use super::*;

    /// A running session, wired the way the app finds one: a tracker so the
    /// session list shows it, a bound socket, and a producer that holds the
    /// stream open until the test says otherwise.
    struct Live {
        app: App,
        socket: std::path::PathBuf,
        stop: Option<Sender<()>>,
        producer: Option<JoinHandle<()>>,
    }

    impl Live {
        /// End the stream, as a finalizing observer would.
        fn close(&mut self) {
            drop(self.stop.take());
            if let Some(producer) = self.producer.take() {
                producer.join().ok();
            }
        }
    }

    impl Drop for Live {
        fn drop(&mut self) {
            self.close();
            let _ = std::fs::remove_file(&self.socket);
        }
    }

    fn sample(tick: u64) -> RawSample {
        RawSample {
            timestamp: MonotonicTimestamp::from_nanos(tick * 1_000_000_000),
            tick,
            cpu_ticks: Some(tick),
            rss_bytes: Some(4_096),
            pss_bytes: None,
            voluntary_ctxsw: Some(0),
            nonvoluntary_ctxsw: Some(0),
            io_read_bytes: None,
            io_write_bytes: None,
            io_rchar_bytes: None,
            io_wchar_bytes: None,
        }
    }

    fn header(pid: i32) -> LiveHeader {
        LiveHeader {
            pid,
            process_start_time: 1,
            comm: "worker".to_string(),
            cmdline: "worker".to_string(),
            monotonic_start_nanos: 0,
            wall_start_secs: 1_700_000_000,
            clock_ticks_per_second: 100,
            interval_nanos: 1_000_000_000,
            store_path: None,
        }
    }

    /// Start a live session on `pid` publishing `samples` observations, and
    /// return an app already connected to it.
    fn live(label: &str, pid: i32, samples: u64) -> Live {
        let root = std::env::temp_dir().join(format!("ryuk-app-{}-{label}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let paths = StoragePaths::from_values(
            Some(root.join("data").as_os_str()),
            Some(root.join("state").as_os_str()),
            Some(root.join("config").as_os_str()),
            Some(root.as_os_str()),
        );
        live_at(&paths, &root, label, pid, samples)
    }

    /// Start a live session on an existing set of paths.
    ///
    /// The paths are the caller's, so a stored run and a live one can
    /// share a catalog — which is what a comparison needs: both sides
    /// have to be in the same list to be picked from.
    fn live_at(
        paths: &StoragePaths,
        root: &std::path::Path,
        _label: &str,
        pid: i32,
        samples: u64,
    ) -> Live {
        paths.ensure_run_dir().expect("run dir");
        let socket = paths.run_dir().join("live").join(format!("{pid}.sock"));
        std::fs::create_dir_all(socket.parent().expect("socket dir")).expect("socket dir");
        let listener = UnixListener::bind(&socket).expect("bind live socket");

        // A tracker is the only reason a running session appears at all.
        ryuk_storage::write_tracker(
            paths,
            &SessionTracker {
                target_pid: pid,
                // A live tracker names an observer that must actually be
                // running, or `live_trackers` (correctly) hides it and the
                // test's socket accept blocks forever.
                observer_pid: std::process::id() as i32,
                session_file: root.join("history.redb"),
                comm: "worker".to_string(),
                started_at: 1_700_000_000,
                duration_secs: None,
                live_socket: Some(socket.clone()),
                identity: ryuk_core::identity::RunIdentity::default(),
            },
        )
        .expect("write tracker");

        let (stop, waiting) = channel::<()>();
        let producer = std::thread::spawn(move || {
            // The app connects from `App::with_paths` below, and that
            // connection is already queued here, so this accept returns.
            let (mut stream, _) = listener.accept().expect("accept");
            stream
                .write_all(&ryuk_core::live::encode(&LiveMessage::Header(header(pid))))
                .expect("write header");
            for tick in 1..=samples {
                stream
                    .write_all(&ryuk_core::live::encode(&LiveMessage::Samples(
                        SampleBatch::single(sample(tick)),
                    )))
                    .expect("write sample");
            }
            stream.flush().expect("flush");
            // Hold the stream open so a drain sees an open socket rather
            // than a finalized one.
            waiting.recv().ok();
        });

        let app = App::with_paths(paths.clone(), None, 100, false, None).expect("app");
        Live {
            app,
            socket,
            stop: Some(stop),
            producer: Some(producer),
        }
    }

    /// Drain the way the loop does, until `expected` observations have
    /// arrived.
    ///
    /// Waiting for a *count* rather than for the first sign of data: the
    /// producer writes its header and samples in one burst, but a socket
    /// read can return them split across several reads. Stopping at the
    /// first change therefore made these tests depend on how the burst
    /// happened to be chunked by the kernel — which is not what they are
    /// about, and which failed intermittently for exactly that reason.
    fn pump(app: &mut App, expected: usize) -> usize {
        for _ in 0..200 {
            let len = app
                .view
                .live
                .as_ref()
                .map_or(0, crate::live::LiveSession::len);
            if len >= expected {
                return len;
            }
            let _ = app.poll_live().expect("poll");
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        app.view
            .live
            .as_ref()
            .map_or(0, crate::live::LiveSession::len)
    }

    /// Reloading mid-stream re-reads the catalog. It must not throw away a
    /// feed that is still running: reconnecting blanked the chart and
    /// flashed "offline" for a reconnect interval, and the observations
    /// already streamed in were gone.
    #[test]
    fn a_reload_keeps_a_running_live_feed() {
        let mut live = live("reload", 4_242, 2);
        assert_eq!(pump(&mut live.app, 2), 2, "samples must arrive first");

        live.app.reload().expect("reload");

        assert!(live.app.client.is_some(), "the connection must survive");
        let state = live.app.view.live.as_ref().expect("live view must survive");
        assert_eq!(state.len(), 2, "streamed observations must not be lost");
        assert_eq!(state.header().expect("header").pid, 4_242);
    }

    /// Detach asks before it signals. The `d` key opens a confirmation naming
    /// pid and comm; answering anything but `y` closes it with no signal
    /// sent, and the connection survives.
    #[test]
    fn detach_opens_a_confirmation_not_a_signal() {
        use crate::ui_state::Overlay;

        let mut live = live("detach", 4_245, 2);
        assert_eq!(pump(&mut live.app, 2), 2);

        live.app.apply(Action::Detach).expect("ask");
        let (pid, comm) = match live.app.ui.overlay() {
            Some(Overlay::ConfirmDetach { pid, comm }) => (*pid, comm.clone()),
            other => panic!("detach must ask first, got {other:?}"),
        };
        assert_eq!(pid, 4_245);
        assert_eq!(comm, "worker");
        assert!(
            live.app.client.is_some(),
            "asking must not drop the connection"
        );

        // Anything but `y` cancels with no signal and no toast claiming one.
        let no = KeyEvent::new(KeyCode::Char('n'), KeyModifiers::NONE);
        live.app.overlay_key(&no).expect("cancel");
        assert!(live.app.ui.overlay().is_none());
        assert!(live.app.ui.fresh_toast().is_none());
        assert!(live.app.client.is_some());
    }

    /// Zoom re-reads the store too, and it is not a reason to lose the
    /// stream either.
    #[test]
    fn zooming_keeps_a_running_live_feed() {
        let mut live = live("zoom", 4_243, 2);
        assert_eq!(pump(&mut live.app, 2), 2);

        live.app.apply(Action::ZoomIn).expect("zoom");

        assert!(
            live.app.client.is_some(),
            "zoom must not drop the connection"
        );
        assert_eq!(
            live.app.view.live.as_ref().expect("live").len(),
            2,
            "zoom must not discard streamed observations"
        );
    }

    /// A session that is not publishing must not be marked live, and the
    /// view must still be usable — that is the "nothing stored, nothing
    /// running" case a viewer hits between sessions.
    #[test]
    fn a_session_without_a_socket_is_not_live() {
        let root = std::env::temp_dir().join(format!("ryuk-app-nosock-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let paths = StoragePaths::from_values(
            Some(root.join("data").as_os_str()),
            Some(root.join("state").as_os_str()),
            Some(root.join("config").as_os_str()),
            Some(root.as_os_str()),
        );
        paths.ensure_run_dir().expect("run dir");
        ryuk_storage::write_tracker(
            &paths,
            &SessionTracker {
                target_pid: 9,
                observer_pid: std::process::id() as i32,
                session_file: root.join("history.redb"),
                comm: "c".to_string(),
                started_at: 1,
                duration_secs: None,
                live_socket: None,
                identity: ryuk_core::identity::RunIdentity::default(),
            },
        )
        .expect("write tracker");

        let app = App::with_paths(paths, None, 100, false, None).expect("app");
        assert!(
            app.view.live.is_none(),
            "a tracker with no socket must not be shown as streaming"
        );
        assert!(app.client.is_none());
    }

    /// When the observer finalizes, its store is readable again and the
    /// durable history replaces the live window.
    #[test]
    fn a_finalized_session_falls_back_to_the_store() {
        let mut live = live("final", 4_244, 1);
        assert_eq!(pump(&mut live.app, 1), 1);
        assert!(
            live.app.view.live.is_some(),
            "must be live while publishing"
        );

        // The observer goes away: the stream closes.
        live.close();
        // The next poll sees the close and reloads from the store.
        let mut changed = false;
        for _ in 0..100 {
            if live.app.poll_live().expect("poll") {
                changed = true;
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        assert!(changed, "a closed stream must be noticed");
        assert!(
            live.app.view.live.is_none(),
            "a finalized session must not stay marked live"
        );
        assert!(
            live.app.client.is_none(),
            "a closed stream must be released, not retried forever"
        );
    }

    /// A live run compared against a stored baseline.
    ///
    /// The comparison is over the stretch of run time both sides
    /// observed, and it says so: the live side's coverage is a fraction
    /// of a life that is still growing, not a claim about the whole
    /// run.
    #[test]
    fn a_live_run_compares_against_a_stored_baseline() {
        // A stored run with a real history, written where the catalog
        // will find it.
        let root = std::env::temp_dir().join(format!("ryuk-app-cmp-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let paths = StoragePaths::from_values(
            Some(root.join("data").as_os_str()),
            Some(root.join("state").as_os_str()),
            Some(root.join("config").as_os_str()),
            Some(root.as_os_str()),
        );
        paths.ensure_run_dir().expect("run dir");
        let sessions = paths.sessions_dir();
        std::fs::create_dir_all(sessions).expect("sessions dir");
        let store_path = sessions.join("20260101_000000_p100_baseline.redb");
        let store = RedbStore::open(&store_path).expect("store");
        let samples: Vec<RawSample> = (0..40)
            .map(|tick| RawSample {
                timestamp: MonotonicTimestamp::from_nanos(tick * 1_000_000_000),
                tick,
                cpu_ticks: Some(1),
                rss_bytes: Some(4_096),
                pss_bytes: None,
                voluntary_ctxsw: Some(0),
                nonvoluntary_ctxsw: Some(0),
                io_read_bytes: None,
                io_write_bytes: None,
                io_rchar_bytes: None,
                io_wchar_bytes: None,
            })
            .collect();
        let mut builder = ryuk_storage::ChunkBuilder::new(16);
        for sample in &samples {
            if let Some(chunk) = builder.push(*sample) {
                store
                    .store_chunk(&chunk, &ryuk_storage::RetentionPolicy::default())
                    .expect("chunk");
            }
        }
        if let Some(chunk) = builder.finish() {
            store
                .store_chunk(&chunk, &ryuk_storage::RetentionPolicy::default())
                .expect("tail chunk");
        }
        store
            .store_session(&SessionMeta {
                id: 0,
                pid: 100,
                process_start_time: 1,
                comm: "baseline".to_string(),
                cmdline: "baseline".to_string(),
                // The chunks live under this boot's namespace, so the
                // record must name it — a reader scopes to the boot the
                // session names.
                boot_id: store.boot(),
                clock_ticks_per_second: Some(100),
                wall_start_secs: 1_700_000_000,
                monotonic_start_nanos: Some(0),
                wall_end_secs: 1_700_000_040,
                monotonic_end_nanos: Some(40_000_000_000),
                outcome: "finished".to_string(),
                samples: samples.len() as u64,
                dropped_samples: 0,
                scheduler: None,
                events: Vec::new(),
                events_dropped: 0,
                evidence_ranges: Vec::new(),
                chunk_format_version: ryuk_storage::CHUNK_FORMAT_VERSION,
                identity: ryuk_core::identity::RunIdentity::default(),
                environment: ryuk_core::identity::RunEnvironment::default(),
                notes: Vec::new(),
            })
            .expect("store session");
        drop(store);

        // A live session, on the same paths, publishing its own samples.
        let mut live = live_at(&paths, &root, "cmp", 4_243, 8);
        assert_eq!(pump(&mut live.app, 8), 8);

        // Pin the stored run as the baseline, then select the live one.
        let baseline_index = live
            .app
            .view
            .sessions
            .iter()
            .position(|item| item.meta.pid == 100)
            .expect("the stored run must be in the catalog");
        live.app.view.selected = baseline_index;
        live.app.apply(Action::SetBaseline).expect("pin");
        assert!(
            live.app.baseline_id.is_some(),
            "the stored run must be pinned as baseline"
        );

        let live_index = live
            .app
            .view
            .sessions
            .iter()
            .position(|item| item.meta.pid == 4_243)
            .expect("the live run must be in the catalog");
        live.app.view.selected = live_index;
        live.app
            .apply(Action::SwitchView(View::Compare))
            .expect("compare");

        let comparison = live
            .app
            .view
            .comparison
            .as_ref()
            .expect("a live run against a stored baseline must compare");
        assert_eq!(comparison.basis, crate::compare::Basis::ElapsedWindow);
        assert!(comparison.current_is_live);
        // The live side has only been watched for a few seconds, so its
        // coverage is a fraction of a life that is still growing.
        assert!(comparison.current_coverage > 0.0);
        assert!(comparison.current_coverage < 1.0);
        // The baseline is fully covered by the live side's short life.
        assert!(comparison.baseline_coverage > 0.0);

        let _ = std::fs::remove_dir_all(&root);
    }
}
