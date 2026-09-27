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

fn next_action() -> Result<Option<Action>, TuiError> {
    if !event::poll(POLL_INTERVAL)? {
        return Ok(None);
    }
    let Event::Key(key) = event::read()? else {
        return Ok(None);
    };
    Ok(action_for(&key))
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
