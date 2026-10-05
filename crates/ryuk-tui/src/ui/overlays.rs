//! Modal overlays: help, command palette, detach confirmation.
//!
//! Overlays render last onto a cleared centered rect, so they shadow the
//! dashboard both visually and for hit-testing. Keyboard-only for now: every
//! overlay answers Esc, and the palette answers text, arrows, and Enter.

use ratatui::Frame;
use ratatui::layout::Rect;
use ratatui::text::{Line, Span};
use ratatui::widgets::{Clear, Paragraph};

use crate::app::ACTION_TABLE;
use crate::model::LedgerView;
use crate::theme::Theme;
use crate::ui_state::{Overlay, PaletteState, UiState, palette_rows};

/// Centered rect covering `width_frac`/`height_frac` of `area`, clamped to
/// at least enough room for a border and one line.
fn centered(area: Rect, width_frac: u16, height_frac: u16) -> Rect {
    let width = (area.width * width_frac / 100).max(24).min(area.width);
    let height = (area.height * height_frac / 100).max(8).min(area.height);
    Rect::new(
        area.x + area.width.saturating_sub(width) / 2,
        area.y + area.height.saturating_sub(height) / 2,
        width,
        height,
    )
}

pub fn render_overlay(frame: &mut Frame<'_>, view: &LedgerView, ui: &mut UiState, area: Rect) {
    let Some(overlay) = ui.overlay().cloned() else {
        return;
    };
    let theme = ui.theme();
    match overlay {
        Overlay::Help => render_help(frame, &theme, area),
        Overlay::Palette(state) => render_palette(frame, view, &theme, area, &state),
        Overlay::ConfirmDetach { pid, comm } => render_confirm(frame, &theme, area, pid, &comm),
        Overlay::NoteDraft {
            text,
            start_secs,
            end_secs,
        } => render_note_draft(frame, &theme, area, &text, start_secs, end_secs),
    }
}

fn render_help(frame: &mut Frame<'_>, theme: &Theme, area: Rect) {
    let rect = centered(area, 70, 70);
    frame.render_widget(Clear, rect);
    let mut lines = vec![Line::from(Span::styled(
        " Keys — any key closes ".to_string(),
        theme.muted_style(),
    ))];
    for entry in ACTION_TABLE {
        lines.push(Line::from(vec![
            Span::styled(format!(" {:<9} ", entry.keys), theme.value(theme.accent())),
            Span::styled(entry.label.to_string(), theme.value(theme.white())),
        ]));
    }
    let block = theme.panel(theme.heading(" Help ", theme.accent()), true);
    frame.render_widget(Paragraph::new(lines).block(block), rect);
}

fn render_palette(
    frame: &mut Frame<'_>,
    view: &LedgerView,
    theme: &Theme,
    area: Rect,
    state: &PaletteState,
) {
    let rect = centered(area, 60, 60);
    frame.render_widget(Clear, rect);
    // The same rows the runner offers, filtered the same way: the list on
    // screen and the action on Enter cannot disagree.
    let rows = palette_rows(&view.sessions);
    let shown: Vec<usize> = state.filter(&rows);
    let visible: Vec<usize> = shown
        .into_iter()
        .take(rect.height.saturating_sub(4) as usize)
        .collect();
    let mut lines = vec![Line::from(vec![
        Span::styled(": ", theme.value(theme.accent())),
        Span::styled(state.query.clone(), theme.value(theme.white())),
        Span::styled("▌", theme.value(theme.accent())),
    ])];
    for (position, row) in visible.iter().enumerate() {
        let entry = &rows[*row];
        let style = if position == state.selected.min(visible.len().saturating_sub(1)) {
            theme.value(theme.accent())
        } else {
            theme.muted_style()
        };
        lines.push(Line::from(vec![
            Span::styled(format!(" {:<9} ", entry.keys), style),
            Span::styled(entry.label.clone(), style),
        ]));
    }
    if visible.is_empty() {
        lines.push(Line::from(Span::styled(
            " no match — Esc closes",
            theme.muted_style(),
        )));
    }
    let block = theme.panel(theme.heading(" Command ", theme.accent()), true);
    frame.render_widget(Paragraph::new(lines).block(block), rect);
}

fn render_confirm(frame: &mut Frame<'_>, theme: &Theme, area: Rect, pid: i32, comm: &str) {
    let rect = centered(area, 50, 30);
    frame.render_widget(Clear, rect);
    // The whole point: pid and comm on screen before any signal.
    let lines = vec![
        Line::from(Span::styled(
            format!(" Detach the observer watching {comm} (PID {pid})?"),
            theme.value(theme.white()),
        )),
        Line::from(Span::styled(
            " The target keeps running; only observation stops.".to_string(),
            theme.muted_style(),
        )),
        Line::from(""),
        Line::from(vec![
            Span::styled(" [y] ", theme.badge("y", theme.loss(), theme.white()).style),
            Span::raw("detach   "),
            Span::styled(
                " [any] ",
                theme.badge("any", theme.muted(), theme.black()).style,
            ),
            Span::raw("cancel"),
        ]),
    ];
    let block = theme.panel(theme.heading(" Confirm detach ", theme.loss()), true);
    frame.render_widget(Paragraph::new(lines).block(block), rect);
}

/// A note being composed: the pinned offset first (frozen when the draft
/// opened), the text being typed, and the keys that finish or abandon it.
fn render_note_draft(
    frame: &mut Frame<'_>,
    theme: &Theme,
    area: Rect,
    text: &str,
    start_secs: f64,
    end_secs: Option<f64>,
) {
    let rect = centered(area, 60, 30);
    frame.render_widget(Clear, rect);
    let when = match end_secs {
        Some(end) if end > start_secs => format!(
            "{}→{}",
            format_note_offset(start_secs),
            format_note_offset(end)
        ),
        _ => format_note_offset(start_secs),
    };
    let lines = vec![
        Line::from(Span::styled(
            format!(" Note at {when}"),
            theme.value(theme.white()),
        )),
        Line::from(Span::styled(
            " Enter pins it · Esc abandons the draft".to_string(),
            theme.muted_style(),
        )),
        Line::from(""),
        Line::from(vec![
            Span::styled("> ", theme.value(theme.accent())),
            Span::styled(
                if text.is_empty() {
                    "type the note…".to_string()
                } else {
                    text.to_string()
                },
                if text.is_empty() {
                    theme.muted_style()
                } else {
                    theme.value(theme.white())
                },
            ),
            Span::styled("▌", theme.value(theme.accent())),
        ]),
    ];
    let block = theme.panel(theme.heading(" Pin note ", theme.accent()), true);
    frame.render_widget(Paragraph::new(lines).block(block), rect);
}

/// `42.3` renders as `00:42.3`: the same coordinate shape the CLI uses,
/// so a note pinned here reads identically in `ryuk note --list`.
fn format_note_offset(total_secs: f64) -> String {
    let total_secs = total_secs.max(0.0);
    let minutes = (total_secs / 60.0).floor() as u64;
    let seconds = total_secs - minutes as f64 * 60.0;
    format!("{minutes:02}:{seconds:04.1}")
}
