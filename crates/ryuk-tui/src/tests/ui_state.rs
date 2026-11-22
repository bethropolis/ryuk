use super::*;

#[test]
fn focus_cycles_through_every_panel() {
    let mut focus = Focus::Sessions;
    focus = focus.next();
    assert_eq!(focus, Focus::Timeline);
    focus = focus.next();
    assert_eq!(focus, Focus::Evidence);
    focus = focus.next();
    assert_eq!(focus, Focus::Sessions);
}

#[test]
fn range_anchor_pins_lifts_and_orders_either_way() {
    use crate::ui_state::UiState;

    let mut ui = UiState::new();
    assert_eq!(ui.range(), None);
    // Toggling with no cursor places one at the start, then pins there:
    // a zero-width range, honest about being a single point.
    ui.toggle_anchor(10);
    assert_eq!(ui.cursor(), Some(0));
    assert_eq!(ui.range(), Some((0, 0)));
    // Moving the cursor extends; direction does not matter.
    ui.move_cursor(4, 10);
    assert_eq!(ui.range(), Some((0, 4)));
    ui.set_cursor(Some(0), 10);
    ui.set_anchor(Some(7), 10);
    assert_eq!(ui.range(), Some((0, 7)), "anchor past cursor still orders");
    // Toggling lifts the anchor but keeps the cursor.
    ui.toggle_anchor(10);
    assert_eq!(ui.range(), None);
    assert_eq!(ui.cursor(), Some(0));
    // Reload clamps both ends.
    ui.set_anchor(Some(9), 10);
    ui.set_cursor(Some(9), 10);
    ui.clamp_cursor(4);
    assert_eq!(ui.range(), Some((3, 3)));
    ui.clamp_cursor(0);
    assert_eq!(ui.range(), None);
}

#[test]
fn cursor_steps_and_clamps_at_both_ends() {
    use crate::ui_state::UiState;

    let mut ui = UiState::new();
    assert_eq!(ui.cursor(), None);
    // From nothing, the direction of travel decides the entry point.
    ui.move_cursor(1, 10);
    assert_eq!(ui.cursor(), Some(0));
    ui.move_cursor(-1, 10);
    assert_eq!(ui.cursor(), Some(0), "at the start, left clamps");
    ui.move_cursor(1, 10);
    ui.move_cursor(1, 10);
    assert_eq!(ui.cursor(), Some(2));
    ui.set_cursor(Some(usize::MAX), 10);
    assert_eq!(ui.cursor(), Some(9), "past-the-end clamps to last");
    ui.move_cursor(1, 10);
    assert_eq!(ui.cursor(), Some(9), "right clamps at the end");
    // A shorter run re-clamps; an empty one clears.
    ui.clamp_cursor(3);
    assert_eq!(ui.cursor(), Some(2));
    ui.clamp_cursor(0);
    assert_eq!(ui.cursor(), None);
}

#[test]
fn viewport_zooms_around_a_center_and_returns_to_full() {
    use crate::ui_state::UiState;

    let mut ui = UiState::new();
    assert_eq!(ui.viewport(), None);
    assert_eq!(ui.viewport_indices(100), None);
    // Zoom in at the middle: a quarter window, centered.
    ui.zoom_viewport(Some(0.5), 2.0, 100);
    assert_eq!(ui.viewport(), Some((0.25, 0.75)));
    assert_eq!(ui.viewport_indices(100), Some((24, 76)));
    // Again around the cursor fraction: eighths.
    ui.zoom_viewport(Some(0.5), 2.0, 100);
    assert_eq!(ui.viewport(), Some((0.375, 0.625)));
    // Zooming out restores, then clears: a 99% window behaves like full
    // but would still render brackets, so it collapses instead.
    ui.zoom_viewport(Some(0.5), 0.5, 100);
    assert_eq!(ui.viewport(), Some((0.25, 0.75)));
    ui.zoom_viewport(Some(0.5), 0.5, 100);
    assert_eq!(ui.viewport(), None);
    // Edges clamp inside the run rather than sliding past it.
    ui.zoom_viewport(Some(0.0), 2.0, 100);
    assert_eq!(ui.viewport(), Some((0.0, 0.25)));
    ui.zoom_viewport(Some(1.0), 4.0, 100);
    let (lo, hi) = ui.viewport().expect("zoomed");
    assert!(lo >= 0.0 && hi <= 1.0, "{lo} {hi}");
    assert!(hi - lo >= 2.0 / 99.0, "never narrower than two points");
    // Degenerate inputs change nothing.
    ui.clear_viewport();
    ui.zoom_viewport(Some(0.5), 2.0, 1);
    assert_eq!(ui.viewport(), None);
    ui.zoom_viewport(Some(f64::NAN), 2.0, 100);
    assert_eq!(ui.viewport(), None, "NaN centers nothing");
}

#[test]
fn palette_filter_matches_labels_and_keys() {
    use crate::ui_state::{PaletteState, palette_rows};

    let rows = palette_rows(&[]);
    let all = PaletteState::default();
    assert_eq!(all.filter(&rows).len(), rows.len());
    let quit = PaletteState {
        query: "quit".to_string(),
        selected: 0,
    };
    let matched = quit.filter(&rows);
    assert_eq!(matched.len(), 1);
    assert_eq!(rows[matched[0]].label, "Quit");
    let none = PaletteState {
        query: "zzz-no-such-action".to_string(),
        selected: 0,
    };
    assert!(none.filter(&rows).is_empty());
}
