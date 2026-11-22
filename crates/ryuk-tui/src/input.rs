//! Keyboard and mouse decoding into [`Action`] values.

use std::sync::mpsc;

use ratatui::crossterm::event::{
    self, Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers, MouseButton, MouseEvent,
    MouseEventKind,
};

use crate::actions::Action;
use crate::model::Focus;
use crate::ui_state::{Target, UiState, View};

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

/// Input on its own thread, feeding the loop over a channel.
///
/// Blocking on `recv_timeout` instead of polling keeps an idle viewer idle:
/// nothing wakes the loop until input arrives or the interval lapses for a
/// live-data check. A dead reader ends the stream rather than spinning.
pub(crate) fn spawn_input() -> mpsc::Receiver<Event> {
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
