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
    frame_with(fixture, width, height, UiState::new())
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
