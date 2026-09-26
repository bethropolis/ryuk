use std::time::{Duration, Instant};

use ratatui::DefaultTerminal;
use ratatui::crossterm::event::{self, Event, KeyCode, KeyEvent, KeyEventKind};

use ryuk_storage::StoragePaths;

use crate::control::detach;
use crate::error::TuiError;
use crate::live::{LiveClient, LiveSession};
use ryuk_analysis::{summarize, timeline};

use crate::model::{DEFAULT_POINTS, LedgerView, MAX_POINTS, load_ledger, reload_selected};
use crate::ui;

/// How often the loop wakes to look for input and live data.
///
/// 50 ms bounds how long a keystroke or a new observation waits to be seen.
/// It is *not* a redraw rate: [`App::run`] repaints only when something
/// changed, so an idle session costs no repainting at all.
const POLL_INTERVAL: Duration = Duration::from_millis(50);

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
    SelectPrevious,
    SelectNext,
    Reload,
    Detach,
    ZoomIn,
    ZoomOut,
}

/// Map one key press to an action.
///
/// Pure, and separate from the draw loop, so the mapping is testable
/// without a terminal — and so a key cannot be handled twice in two places.
pub fn action_for(key: &KeyEvent) -> Option<Action> {
    if key.kind != KeyEventKind::Press {
        return None;
    }
    match key.code {
        KeyCode::Char('q') | KeyCode::Esc => Some(Action::Quit),
        KeyCode::Tab => Some(Action::FocusNext),
        KeyCode::Up | KeyCode::Char('k') => Some(Action::SelectPrevious),
        KeyCode::Down | KeyCode::Char('j') => Some(Action::SelectNext),
        KeyCode::Char('r') => Some(Action::Reload),
        KeyCode::Char('d') => Some(Action::Detach),
        KeyCode::Char('z') | KeyCode::Char('+') => Some(Action::ZoomIn),
        KeyCode::Char('-') => Some(Action::ZoomOut),
        _ => None,
    }
}

pub fn run_catalog(limit: Option<usize>, clock_ticks_per_second: u64) -> Result<(), TuiError> {
    let mut app = App::new(limit, clock_ticks_per_second)?;
    let mut terminal = ratatui::init();
    let result = app.run(&mut terminal);
    ratatui::restore();
    result
}

struct App {
    paths: StoragePaths,
    limit: Option<usize>,
    clock_ticks_per_second: u64,
    view: LedgerView,
    /// The connection for the selected session, when it publishes.
    client: Option<LiveClient>,
    /// When a connection was last attempted, so a session that is not
    /// publishing does not turn the loop into a dial-per-wakeup.
    last_attempt: Option<Instant>,
}

impl App {
    fn new(limit: Option<usize>, clock_ticks_per_second: u64) -> Result<Self, TuiError> {
        let paths = StoragePaths::from_environment();
        let view = load_ledger(&paths, None, limit, clock_ticks_per_second)?;
        let mut app = Self {
            paths,
            limit,
            clock_ticks_per_second,
            view,
            client: None,
            last_attempt: None,
        };
        app.connect_selected();
        Ok(app)
    }

    /// The loop: redraw only when something changed.
    ///
    /// A 50 ms poll bounds input and live-data latency; the frame is
    /// rebuilt only when a packet arrived, a key was pressed, or a live
    /// row's elapsed label ticked. Repainting an unchanged dashboard twenty
    /// times a second would burn CPU to produce an identical picture.
    fn run(&mut self, terminal: &mut DefaultTerminal) -> Result<(), TuiError> {
        let mut dirty = true;
        let mut last_label_second = u64::MAX;
        loop {
            if self.poll_live()? {
                dirty = true;
            }
            let second = self.elapsed_second();
            if self.view.live.is_some() && second != last_label_second {
                last_label_second = second;
                dirty = true;
            }
            if dirty {
                terminal.draw(|frame| ui::render(frame, &self.view))?;
                dirty = false;
            }
            if let Some(action) = next_action()? {
                dirty = true;
                match action {
                    Action::Quit => return Ok(()),
                    action => self.apply(action)?,
                }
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

    fn apply(&mut self, action: Action) -> Result<(), TuiError> {
        match action {
            Action::Quit => {}
            Action::FocusNext => self.view.focus = self.view.focus.next(),
            Action::SelectPrevious => {
                if self.view.selected > 0 {
                    self.view.selected -= 1;
                    self.reload()?;
                }
            }
            Action::SelectNext => {
                if self.view.selected + 1 < self.view.sessions.len() {
                    self.view.selected += 1;
                    self.reload()?;
                }
            }
            Action::Reload => self.reload()?,
            Action::Detach => self.detach_selected()?,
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
        }
        Ok(())
    }

    fn reload(&mut self) -> Result<(), TuiError> {
        let selected = self.view.selected;
        let focus = self.view.focus;
        self.view = reload_selected(
            &self.paths,
            selected,
            focus,
            self.limit,
            self.clock_ticks_per_second,
        )?;
        // The session list may have changed shape, so the connection is
        // re-established against whatever is selected now.
        self.client = None;
        self.view.live = None;
        self.last_attempt = None;
        self.connect_selected();
        Ok(())
    }

    fn detach_selected(&mut self) -> Result<(), TuiError> {
        let Some(item) = self.view.sessions.get(self.view.selected) else {
            return Ok(());
        };
        if !item.live {
            return Ok(());
        }
        let _ = detach(item.meta.pid);
        // The observer finalizes and closes its socket; the next poll sees
        // the closed stream and reloads from the now-unlocked store.
        Ok(())
    }
}

fn next_action() -> Result<Option<Action>, TuiError> {
    if !event::poll(POLL_INTERVAL)? {
        return Ok(None);
    }
    let Event::Key(key) = event::read()? else {
        return Ok(None);
    };
    Ok(action_for(&key))
}
