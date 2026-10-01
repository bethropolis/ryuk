use std::sync::{Once, mpsc};
use std::time::{Duration, Instant};

use ratatui::DefaultTerminal;
use ratatui::crossterm::event::{
    self, DisableMouseCapture, EnableMouseCapture, Event, KeyCode, KeyEvent, KeyEventKind,
    KeyboardEnhancementFlags, MouseButton, MouseEvent, MouseEventKind, PopKeyboardEnhancementFlags,
    PushKeyboardEnhancementFlags,
};
use ratatui::crossterm::execute;
use ratatui::crossterm::terminal::{BeginSynchronizedUpdate, EndSynchronizedUpdate};

use ryuk_storage::StoragePaths;

use crate::control::detach;
use crate::error::TuiError;
use crate::live::{LiveClient, LiveSession};
use crate::model::Focus;
use crate::ui_state::{HitMap, Target, UiState};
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
    FocusPanel(Focus),
    SelectPrevious,
    SelectNext,
    SelectSession(usize),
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
    install_panic_restore();
    let mut app = App::new(limit, clock_ticks_per_second)?;
    let (mut terminal, _guard) = TerminalGuard::init()?;
    app.run(&mut terminal)
}

/// Map one mouse event to an action, through the frame's hit map.
///
/// Pure like [`action_for`]: the same regions and actions are testable
/// without a terminal, and a click can never do something its keyboard
/// equivalent cannot. Scrolling moves selection; left-click selects a
/// session, focuses a panel, or presses a registered footer button.
pub fn action_for_mouse(mouse: &MouseEvent, hits: &HitMap) -> Option<Action> {
    match mouse.kind {
        MouseEventKind::Down(MouseButton::Left) => {
            hits.at(mouse.column, mouse.row).map(|target| match target {
                Target::Session(index) => Action::SelectSession(index),
                Target::Panel(focus) => Action::FocusPanel(focus),
                Target::Button(action) => action,
            })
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
    /// The connection for the selected session, when it publishes.
    client: Option<LiveClient>,
    /// When a connection was last attempted, so a session that is not
    /// publishing does not turn the loop into a dial-per-wakeup.
    last_attempt: Option<Instant>,
}

impl App {
    fn new(limit: Option<usize>, clock_ticks_per_second: u64) -> Result<Self, TuiError> {
        Self::with_paths(
            StoragePaths::from_environment(),
            limit,
            clock_ticks_per_second,
        )
    }

    /// Build against explicit paths, so the behaviour that depends on where
    /// sessions live can be exercised without the ambient environment.
    fn with_paths(
        paths: StoragePaths,
        limit: Option<usize>,
        clock_ticks_per_second: u64,
    ) -> Result<Self, TuiError> {
        let view = load_ledger(&paths, None, limit, clock_ticks_per_second)?;
        let mut app = Self {
            paths,
            limit,
            clock_ticks_per_second,
            view,
            ui: UiState::new(),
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
        loop {
            match input.recv_timeout(POLL_INTERVAL) {
                Ok(Event::Key(key)) => {
                    if let Some(action) = action_for(&key) {
                        dirty = true;
                        match action {
                            Action::Quit => return Ok(()),
                            action => self.apply(action)?,
                        }
                    }
                }
                Ok(Event::Mouse(mouse)) => {
                    if let Some(action) = action_for_mouse(&mouse, self.ui.hits()) {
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
            Action::FocusPanel(focus) => self.view.focus = focus,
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
            Action::SelectSession(index) => {
                if index < self.view.sessions.len() && index != self.view.selected {
                    self.view.selected = index;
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
        paths.ensure_run_dir().expect("run dir");
        let socket = paths.run_dir().join("live").join(format!("{pid}.sock"));
        std::fs::create_dir_all(socket.parent().expect("socket dir")).expect("socket dir");
        let listener = UnixListener::bind(&socket).expect("bind live socket");

        // A tracker is the only reason a running session appears at all.
        ryuk_storage::write_tracker(
            &paths,
            &SessionTracker {
                target_pid: pid,
                observer_pid: pid + 1,
                session_file: root.join("history.redb"),
                comm: "worker".to_string(),
                started_at: 1_700_000_000,
                duration_secs: None,
                live_socket: Some(socket.clone()),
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

        let app = App::with_paths(paths, None, 100).expect("app");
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
                observer_pid: 10,
                session_file: root.join("history.redb"),
                comm: "c".to_string(),
                started_at: 1,
                duration_secs: None,
                live_socket: None,
            },
        )
        .expect("write tracker");

        let app = App::with_paths(paths, None, 100).expect("app");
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
}
