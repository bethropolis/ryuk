//! Modal overlay key handling.

use super::*;

impl App {
    /// One keystroke while an overlay is open. Quit stays a global action:
    /// overlays never quit the viewer, they only close or answer.
    pub(super) fn overlay_key(&mut self, key: &KeyEvent) -> Result<(), TuiError> {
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
    pub(super) fn palette_key(&mut self, key: &KeyEvent) -> Result<(), TuiError> {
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
    pub(super) fn palette_entries(&self) -> Vec<PaletteEntry> {
        palette_rows(&self.view.sessions)
    }

    /// Esc abandons. An empty Enter refuses rather than storing nothing —
    /// and the draft stays open so the typed-nothing is not lost... which
    /// is nothing, so it simply stays open for another try.
    pub(super) fn note_key(&mut self, key: &KeyEvent) -> Result<(), TuiError> {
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
    pub(super) fn save_note(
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

    /// The `d` key asks, it does not act. Detach signals a real observer
    /// process, so the selected target's pid and comm go on screen first and
    /// only an explicit `y` sends the signal. A non-live selection has
    /// nothing to detach and says so instead of opening a meaningless modal.
    pub(super) fn ask_detach(&mut self) -> Result<(), TuiError> {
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
