use super::*;

#[test]
fn keys_map_to_actions_and_ignore_non_presses() {
    let press = |code| KeyEvent::new(code, KeyModifiers::NONE);
    assert_eq!(action_for(&press(KeyCode::Char('q'))), Some(Action::Quit));
    assert_eq!(action_for(&press(KeyCode::Esc)), Some(Action::Quit));
    assert_eq!(action_for(&press(KeyCode::Tab)), Some(Action::FocusNext));
    assert_eq!(
        action_for(&press(KeyCode::Char('k'))),
        Some(Action::SelectPrevious)
    );
    assert_eq!(action_for(&press(KeyCode::Char('+'))), Some(Action::ZoomIn));
    assert_eq!(
        action_for(&press(KeyCode::Char('-'))),
        Some(Action::ZoomOut)
    );
    assert_eq!(action_for(&press(KeyCode::Char('x'))), None);

    let release = KeyEvent {
        kind: KeyEventKind::Release,
        ..press(KeyCode::Char('q'))
    };
    assert_eq!(action_for(&release), None);
}

#[test]
fn new_keys_map_to_new_actions() {
    use crate::ui_state::View;

    let press = |code| KeyEvent::new(code, KeyModifiers::NONE);
    assert_eq!(
        action_for(&press(KeyCode::Char('1'))),
        Some(Action::SwitchView(View::Overview))
    );
    assert_eq!(
        action_for(&press(KeyCode::Char('3'))),
        Some(Action::SwitchView(View::Scheduler))
    );
    assert_eq!(
        action_for(&press(KeyCode::Char('f'))),
        Some(Action::ToggleMaximize)
    );
    assert_eq!(
        action_for(&press(KeyCode::Char('?'))),
        Some(Action::OpenHelp)
    );
    assert_eq!(
        action_for(&press(KeyCode::Char(':'))),
        Some(Action::OpenPalette)
    );
    let ctrl_p = KeyEvent::new(KeyCode::Char('p'), KeyModifiers::CONTROL);
    assert_eq!(action_for(&ctrl_p), Some(Action::OpenPalette));
    assert_eq!(action_for(&press(KeyCode::Char('x'))), None);
}

#[test]
fn cursor_keys_map_to_cursor_actions() {
    let press = |code| KeyEvent::new(code, KeyModifiers::NONE);
    assert_eq!(
        action_for(&press(KeyCode::Char('h'))),
        Some(Action::CursorLeft)
    );
    assert_eq!(
        action_for(&press(KeyCode::Char('l'))),
        Some(Action::CursorRight)
    );
    assert_eq!(action_for(&press(KeyCode::Left)), Some(Action::CursorLeft));
    assert_eq!(
        action_for(&press(KeyCode::Right)),
        Some(Action::CursorRight)
    );
    assert_eq!(action_for(&press(KeyCode::Home)), Some(Action::CursorStart));
    assert_eq!(action_for(&press(KeyCode::End)), Some(Action::CursorEnd));
    assert_eq!(
        action_for(&press(KeyCode::Char(']'))),
        Some(Action::ViewportZoomIn)
    );
    assert_eq!(
        action_for(&press(KeyCode::Char('['))),
        Some(Action::ViewportZoomOut)
    );
}

#[test]
fn chart_clicks_map_columns_to_point_indices() {
    use crate::ui_state::{TimelineGeometry, UiState};
    use ratatui::layout::Rect;

    let geometry = TimelineGeometry {
        charts: [Rect::new(10, 5, 100, 10), Rect::new(110, 5, 100, 10)],
        minimap: Rect::new(10, 16, 200, 1),
        points: 11,
        window: None,
    };
    // Ten usable columns per ten steps: left edge is point 0, right is 10.
    assert_eq!(geometry.index_at(0, 11), Some(0));
    assert_eq!(geometry.index_at(0, 109), Some(10));
    assert_eq!(geometry.index_at(1, 111), Some(0));
    assert_eq!(geometry.index_at(2, 11), None, "no third chart");
    assert_eq!(
        TimelineGeometry {
            charts: [Rect::new(0, 0, 0, 0), Rect::new(0, 0, 0, 0)],
            minimap: Rect::new(0, 0, 0, 0),
            points: 11,
            window: None,
        }
        .index_at(0, 5),
        None,
        "a zero-width chart maps nowhere"
    );
    assert_eq!(
        TimelineGeometry {
            charts: [Rect::new(10, 5, 100, 10), Rect::new(110, 5, 100, 10)],
            minimap: Rect::new(10, 16, 200, 1),
            points: 0,
            window: None,
        }
        .index_at(0, 50),
        None,
        "no points maps nowhere"
    );
    // Zoomed clicks land inside the visible window, not at that fraction of
    // the whole run (REVIEW §3.5).
    let zoomed = TimelineGeometry {
        charts: [Rect::new(10, 5, 100, 10), Rect::new(110, 5, 100, 10)],
        minimap: Rect::new(10, 16, 200, 1),
        points: 101,
        window: Some((24, 76)),
    };
    assert_eq!(zoomed.index_at(0, 11), Some(24));
    assert_eq!(zoomed.index_at(0, 109), Some(75));
    assert_eq!(zoomed.minimap_index_at(11), Some(0), "minimap is unzoomed");
    let _ = UiState::new();
}

#[test]
fn minimap_click_jumps_the_cursor() {
    use crate::model::Focus;
    use crate::ui_state::{TimelineGeometry, UiState};
    use ratatui::layout::Rect;

    let mut ui = UiState::new();
    ui.hits_mut()
        .push(Rect::new(10, 20, 100, 1), Target::Minimap);
    ui.set_timeline_geometry(Some(TimelineGeometry {
        charts: [Rect::new(10, 5, 100, 10), Rect::new(110, 5, 100, 10)],
        minimap: Rect::new(10, 20, 100, 1),
        points: 101,
        window: None,
    }));
    let click = |column| MouseEvent {
        kind: MouseEventKind::Down(MouseButton::Left),
        column,
        row: 20,
        modifiers: KeyModifiers::NONE,
    };
    assert_eq!(
        action_for_mouse(&click(11), &mut ui),
        Some(Action::FocusPanel(Focus::Timeline))
    );
    assert_eq!(ui.cursor(), Some(0));
    assert_eq!(
        action_for_mouse(&click(109), &mut ui),
        Some(Action::FocusAndMaximize(Focus::Timeline))
    );
    assert_eq!(ui.cursor(), Some(100));
}

#[test]
fn note_keys_map_to_jump_and_create() {
    let press = |code| KeyEvent::new(code, KeyModifiers::NONE);
    assert_eq!(
        action_for(&press(KeyCode::Char('n'))),
        Some(Action::NoteNext)
    );
    assert_eq!(
        action_for(&press(KeyCode::Char('N'))),
        Some(Action::NotePrev)
    );
    assert_eq!(
        action_for(&press(KeyCode::Char('a'))),
        Some(Action::NoteCreate)
    );
    let shift_n = KeyEvent::new(KeyCode::Char('n'), KeyModifiers::SHIFT);
    assert_eq!(action_for(&shift_n), Some(Action::NotePrev));
}

#[test]
fn chart_click_positions_the_cursor() {
    use crate::model::Focus;
    use crate::ui_state::{TimelineGeometry, UiState};

    let mut ui = UiState::new();
    ui.hits_mut()
        .push(Rect::new(10, 5, 100, 10), Target::TimelineChart(0));
    ui.set_timeline_geometry(Some(TimelineGeometry {
        charts: [Rect::new(10, 5, 100, 10), Rect::new(110, 5, 100, 10)],
        minimap: Rect::new(10, 16, 200, 1),
        points: 11,
        window: None,
    }));
    let click = |column| MouseEvent {
        kind: MouseEventKind::Down(MouseButton::Left),
        column,
        row: 6,
        modifiers: KeyModifiers::NONE,
    };
    assert_eq!(
        action_for_mouse(&click(11), &mut ui),
        Some(Action::FocusPanel(Focus::Timeline))
    );
    assert_eq!(ui.cursor(), Some(0));
    assert_eq!(
        action_for_mouse(&click(109), &mut ui),
        Some(Action::FocusAndMaximize(Focus::Timeline))
    );
    assert_eq!(ui.cursor(), Some(10));
}

#[test]
fn clicks_map_through_hit_regions() {
    use crate::model::Focus;
    use crate::ui_state::UiState;

    let mut ui = UiState::new();
    ui.hits_mut()
        .push(Rect::new(0, 0, 30, 10), Target::Panel(Focus::Timeline));
    ui.hits_mut()
        .push(Rect::new(1, 2, 10, 2), Target::Session(1));
    let click = |column, row| MouseEvent {
        kind: MouseEventKind::Down(MouseButton::Left),
        column,
        row,
        modifiers: KeyModifiers::NONE,
    };
    assert_eq!(
        action_for_mouse(&click(2, 3), &mut ui),
        Some(Action::SelectSession(1))
    );
    assert_eq!(
        action_for_mouse(&click(2, 5), &mut ui),
        Some(Action::FocusPanel(Focus::Timeline))
    );
    assert_eq!(action_for_mouse(&click(30, 0), &mut ui), None);
    assert_eq!(
        action_for_mouse(
            &MouseEvent {
                kind: MouseEventKind::ScrollUp,
                column: 0,
                row: 0,
                modifiers: KeyModifiers::NONE,
            },
            &mut ui
        ),
        Some(Action::SelectPrevious)
    );
}

#[test]
fn double_click_focuses_and_maximizes() {
    use crate::model::Focus;
    use crate::ui_state::UiState;

    let mut ui = UiState::new();
    ui.hits_mut()
        .push(Rect::new(0, 0, 30, 10), Target::Panel(Focus::Timeline));
    let click = MouseEvent {
        kind: MouseEventKind::Down(MouseButton::Left),
        column: 2,
        row: 5,
        modifiers: KeyModifiers::NONE,
    };
    assert_eq!(
        action_for_mouse(&click, &mut ui),
        Some(Action::FocusPanel(Focus::Timeline))
    );
    assert_eq!(
        action_for_mouse(&click, &mut ui),
        Some(Action::FocusAndMaximize(Focus::Timeline))
    );
}
