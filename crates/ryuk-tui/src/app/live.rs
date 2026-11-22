//! Live-socket connection and fold-in.

use super::*;

impl App {
    /// Drain the live connection, if the selected session has one.
    ///
    /// Returns whether anything arrived, which is the cue to redraw.
    pub(super) fn poll_live(&mut self) -> Result<bool, TuiError> {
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
    pub(super) fn rebuild_from_live(&mut self) {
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
    pub(super) fn elapsed_second(&self) -> u64 {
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
    pub(super) fn connect_selected(&mut self) {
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
}
