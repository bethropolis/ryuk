//! Frame dumps and visual regression snapshots for the TUI.
//!
//! A frame dump renders a deterministic fixture to Ratatui's test backend
//! at a fixed size and captures it as text. Snapshot tests then make visual
//! regressions reviewable: a failing snapshot is a picture that changed,
//! not a bare assertion about one string.

use super::fixtures::{Fixture, view};
use super::theme::Theme;
use super::ui;
use super::ui_state::UiState;

fn frame_text(fixture: Fixture, width: u16, height: u16) -> String {
    // Snapshots render motion-off: a pulse phase is a clock reading, not a
    // regression signal.
    frame_with(fixture, width, height, UiState::still())
}

fn frame_with(fixture: Fixture, width: u16, height: u16, mut ui: UiState) -> String {
    let view = view(fixture);
    let backend = ratatui::backend::TestBackend::new(width, height);
    let mut terminal = ratatui::Terminal::new(backend).expect("test terminal");
    terminal
        .draw(|frame| ui::render(frame, &view, &mut ui))
        .expect("draw fixture");
    let buffer = terminal.backend().buffer().clone();
    let mut rows = Vec::new();
    for y in 0..height {
        let mut row = String::new();
        for x in 0..width {
            row.push_str(buffer[(x, y)].symbol());
        }
        rows.push(row.trim_end().to_string());
    }
    format!("{fixture:?} {width}x{height}\n{}", rows.join("\n"))
}

fn snapshot(fixture: Fixture, width: u16, height: u16) {
    insta::assert_snapshot!(
        format!("{fixture:?}-{width}x{height}"),
        frame_text(fixture, width, height)
    );
}

#[test]
fn steady_frame_at_three_sizes() {
    snapshot(Fixture::Steady, 80, 24);
    snapshot(Fixture::Spiky, 80, 24);
    snapshot(Fixture::Steady, 120, 40);
    snapshot(Fixture::Steady, 200, 60);
}

#[test]
fn spiky_lossy_and_unpaired_frames() {
    snapshot(Fixture::Spiky, 120, 40);
    snapshot(Fixture::LossyLive, 120, 40);
    snapshot(Fixture::UnpairedScheduler, 120, 40);
}

#[test]
fn cursor_and_readout_render_on_the_charts() {
    // Mid-chart cursor on the spiky fixture: the line, both title
    // readouts, and no layout shift versus the cursorless frame.
    let view = view(Fixture::Spiky);
    let mut ui = UiState::still();
    ui.set_cursor(Some(view.points.len() / 2), view.points.len());
    let backend = ratatui::backend::TestBackend::new(120, 40);
    let mut terminal = ratatui::Terminal::new(backend).expect("test terminal");
    terminal
        .draw(|frame| ui::render(frame, &view, &mut ui))
        .expect("draw fixture");
    let buffer = terminal.backend().buffer().clone();
    let mut rows = Vec::new();
    for y in 0..40 {
        let mut row = String::new();
        for x in 0..120 {
            row.push_str(buffer[(x, y)].symbol());
        }
        rows.push(row.trim_end().to_string());
    }
    let text = format!("Spiky-cursor 120x40\n{}", rows.join("\n"));
    assert!(
        text.contains("@"),
        "the cursor readout must render in a title:\n{text}"
    );
    insta::assert_snapshot!("Spiky-cursor-120x40", text);
}

#[test]
fn range_selection_renders_bounds_and_summary() {
    // Anchored range on the spiky fixture: both bound lines plus the
    // per-chart mean summary in the titles.
    let view = view(Fixture::Spiky);
    let mut ui = UiState::still();
    let len = view.points.len();
    ui.set_cursor(Some(len - 1), len);
    ui.set_anchor(Some(0), len);
    let backend = ratatui::backend::TestBackend::new(120, 40);
    let mut terminal = ratatui::Terminal::new(backend).expect("test terminal");
    terminal
        .draw(|frame| ui::render(frame, &view, &mut ui))
        .expect("draw fixture");
    let buffer = terminal.backend().buffer().clone();
    let mut rows = Vec::new();
    for y in 0..40 {
        let mut row = String::new();
        for x in 0..120 {
            row.push_str(buffer[(x, y)].symbol());
        }
        rows.push(row.trim_end().to_string());
    }
    let text = format!("Spiky-range 120x40\n{}", rows.join("\n"));
    assert!(
        text.contains("→"),
        "the range bounds must render in a title:\n{text}"
    );
    insta::assert_snapshot!("Spiky-range-120x40", text);
}

#[test]
fn zoomed_viewport_shows_window_and_minimap_bracket() {
    // Middle-half viewport on the spiky fixture: zoomed axes, the window
    // prefix on the minimap, and brackets around the visible span.
    let view = view(Fixture::Spiky);
    let mut ui = UiState::still();
    ui.zoom_viewport(Some(0.5), 2.0, view.points.len());
    let backend = ratatui::backend::TestBackend::new(120, 40);
    let mut terminal = ratatui::Terminal::new(backend).expect("test terminal");
    terminal
        .draw(|frame| ui::render(frame, &view, &mut ui))
        .expect("draw fixture");
    let buffer = terminal.backend().buffer().clone();
    let mut rows = Vec::new();
    for y in 0..40 {
        let mut row = String::new();
        for x in 0..120 {
            row.push_str(buffer[(x, y)].symbol());
        }
        rows.push(row.trim_end().to_string());
    }
    let text = format!("Spiky-zoomed 120x40\n{}", rows.join("\n"));
    assert!(
        text.contains("25%→75%"),
        "the minimap must name the window:\n{text}"
    );
    insta::assert_snapshot!("Spiky-zoomed-120x40", text);
}

#[test]
fn notes_render_as_markers_charts_and_ledger_lines() {
    use ryuk_storage::SessionNote;

    // Two notes on the spiky fixture: a labeled point and an interval.
    // Markers on both charts, [NOTE] lines in the evidence ledger.
    let mut view = view(Fixture::Spiky);
    let span = view
        .points
        .last()
        .map(|point| point.elapsed_nanos / 1_000_000_000)
        .unwrap_or(12);
    let session = view.sessions.get_mut(view.selected).expect("selected");
    session.meta.notes.push(
        SessionNote::try_new(
            2.0,
            None,
            Some("spike".to_string()),
            "first excursion".to_string(),
        )
        .expect("note"),
    );
    session.meta.notes.push(
        SessionNote::try_new(
            4.0,
            Some(span as f64),
            None,
            "elevated remainder".to_string(),
        )
        .expect("note"),
    );
    let mut ui = UiState::still();
    let backend = ratatui::backend::TestBackend::new(120, 40);
    let mut terminal = ratatui::Terminal::new(backend).expect("test terminal");
    terminal
        .draw(|frame| ui::render(frame, &view, &mut ui))
        .expect("draw fixture");
    let buffer = terminal.backend().buffer().clone();
    let mut rows = Vec::new();
    for y in 0..40 {
        let mut row = String::new();
        for x in 0..120 {
            row.push_str(buffer[(x, y)].symbol());
        }
        rows.push(row.trim_end().to_string());
    }
    let text = format!("Spiky-notes 120x40\n{}", rows.join("\n"));
    assert!(text.contains("[NOTE]"), "ledger must list notes:\n{text}");
    assert!(text.contains("first excursion"), "{text}");
    insta::assert_snapshot!("Spiky-notes-120x40", text);
}

#[test]
fn small_terminal_gets_a_clear_message() {
    insta::assert_snapshot!("TooSmall-30x8", frame_text(Fixture::Steady, 30, 8));
    let dumped = frame_text(Fixture::Steady, 30, 8);
    assert!(
        dumped.contains("too small"),
        "below the floor the viewer must say so:\n{dumped}"
    );
}

#[test]
fn mono_tier_changes_no_glyphs() {
    // Capability tiers recolor; they must never reshape. If a tier ever
    // changes a glyph, the snapshot diff will show it as a layout change,
    // which is exactly what this guards.
    for fixture in [
        Fixture::Steady,
        Fixture::Spiky,
        Fixture::LossyLive,
        Fixture::UnpairedScheduler,
    ] {
        assert_eq!(
            frame_with(fixture, 120, 40, UiState::with_theme(Theme::truecolor())),
            frame_with(fixture, 120, 40, UiState::with_theme(Theme::mono())),
            "{fixture:?} must read the same with and without color"
        );
    }
}
#[test]
fn views_and_overlays_render() {
    use super::ui_state::{Overlay, PaletteState, View};

    let mut ui = UiState::new();
    ui.set_view(View::Timeline);
    insta::assert_snapshot!(
        "TimelineView-120x40",
        frame_with(Fixture::Steady, 120, 40, ui)
    );

    let mut ui = UiState::new();
    ui.set_view(View::Evidence);
    insta::assert_snapshot!(
        "EvidenceView-120x40",
        frame_with(Fixture::LossyLive, 120, 40, ui)
    );

    let mut ui = UiState::new();
    ui.set_view(View::Scheduler);
    let scheduler = frame_with(Fixture::Steady, 120, 40, ui);
    insta::assert_snapshot!("SchedulerView-120x40", scheduler.clone());
    assert!(
        scheduler.contains("TID") && scheduler.contains("p50"),
        "the scheduler view must show per-thread evidence:\n{scheduler}"
    );

    let mut ui = UiState::new();
    ui.set_view(View::Compare);
    let compare = frame_with(Fixture::ComparedLive, 120, 40, ui);
    insta::assert_snapshot!("CompareView-120x40", compare.clone());
    // The comparison must name what it compared and how much of each run
    // it saw, or the numbers below read as if they covered everything.
    assert!(
        compare.contains("BASE") && compare.contains("CURR"),
        "the comparison must name both sides:\n{compare}"
    );
    assert!(
        compare.contains("COVER"),
        "the comparison must state its coverage:\n{compare}"
    );

    let mut ui = UiState::new();
    ui.set_view(View::Trend);
    let trend = frame_with(Fixture::TrendHistory, 120, 40, ui);
    insta::assert_snapshot!("TrendView-120x40", trend.clone());
    assert!(
        trend.contains("PROGRAM") && trend.contains("shift"),
        "the trend must name the workload and mark change points:\n{trend}"
    );

    let mut ui = UiState::new();
    ui.open_overlay(Overlay::Help);
    let help = frame_with(Fixture::Steady, 120, 40, ui);
    insta::assert_snapshot!("HelpOverlay-120x40", help.clone());
    assert!(
        help.contains("Detach observer (asks first)") && help.contains("Command palette"),
        "help must come from the action table:\n{help}"
    );

    let mut ui = UiState::new();
    ui.open_overlay(Overlay::Palette(PaletteState {
        query: "detach".to_string(),
        selected: 0,
    }));
    let palette = frame_with(Fixture::Steady, 120, 40, ui);
    assert!(
        palette.contains("Detach observer (asks first)"),
        "palette must filter to the matching row:\n{palette}"
    );
    assert!(
        !palette.contains("Reload catalog"),
        "non-matching rows must be filtered out:\n{palette}"
    );

    let mut ui = UiState::new();
    ui.open_overlay(Overlay::ConfirmDetach {
        pid: 4242,
        comm: "worker".to_string(),
    });
    let confirm = frame_with(Fixture::Steady, 120, 40, ui);
    assert!(
        confirm.contains("4242") && confirm.contains("worker"),
        "confirmation must name its target:\n{confirm}"
    );
}

#[test]
fn motion_off_changes_no_glyphs() {
    // Motion is style-only by construction: pulse and fade recolor, they
    // never reshape. If that ever stops being true, this is the test that
    // must fail first.
    for fixture in [
        Fixture::Steady,
        Fixture::Spiky,
        Fixture::LossyLive,
        Fixture::UnpairedScheduler,
    ] {
        let mut moving = UiState::new();
        moving.set_motion(true);
        assert_eq!(
            frame_with(fixture, 120, 40, moving),
            frame_text(fixture, 120, 40),
            "{fixture:?} must read the same with motion on and off"
        );
    }
}

#[test]
fn loss_and_absence_survive_the_frame() {
    let lossy = frame_text(Fixture::LossyLive, 120, 40);
    assert!(
        lossy.contains("dropped") || lossy.contains("LOSS"),
        "loss must be visible in the dumped frame"
    );
    assert!(
        lossy.contains("GAP") || lossy.contains("gap"),
        "sampling gaps must be visible in the dumped frame"
    );
    let unpaired = frame_text(Fixture::UnpairedScheduler, 120, 40);
    assert!(
        unpaired.contains("—"),
        "absent percentiles must read as absent, not zero"
    );
    assert!(
        !unpaired.contains("P50: 0"),
        "absent percentiles must never render as zero"
    );
}
