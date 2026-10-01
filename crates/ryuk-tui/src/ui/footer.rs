use ratatui::Frame;
use ratatui::layout::{Alignment, Rect};
use ratatui::style::Color;
use ratatui::text::{Line, Span};
use ratatui::widgets::Paragraph;

use crate::app::Action;
use crate::theme;
use crate::ui_state::{Target, UiState};

pub fn render_footer(frame: &mut Frame<'_>, area: Rect, ui: &mut UiState) {
    // Hints are ASCII, so character counts are cell widths. Only safe,
    // non-destructive actions are clickable here: detach stays keyboard-only
    // until its confirmation modal exists.
    let hints: Vec<(Option<Action>, &str, Color, Color, &str)> = vec![
        (
            Some(Action::FocusNext),
            "Tab",
            theme::ACCENT,
            Color::Black,
            "Focus",
        ),
        (None, "↑/↓ j/k", theme::MUTED, Color::Black, "Select"),
        (None, "z/+", theme::MUTED, Color::Black, "Zoom"),
        (None, "d", theme::WARN, Color::White, "Detach"),
        (
            Some(Action::Reload),
            "r",
            theme::MUTED,
            Color::Black,
            "Reload",
        ),
        (Some(Action::Quit), "q", theme::MUTED, Color::Black, "Quit"),
    ];
    let mut spans = Vec::new();
    let mut x = area.x;
    for (action, key, background, foreground, label) in hints {
        let badge = format!(" {key} ");
        let text = format!(" {label}  ");
        let width = (badge.chars().count() + text.chars().count()) as u16;
        if let Some(action) = action {
            ui.hits_mut().push(
                Rect::new(
                    x,
                    area.y,
                    width.min(area.width.saturating_sub(x.saturating_sub(area.x))),
                    1,
                ),
                Target::Button(action),
            );
        }
        spans.push(theme::badge(&badge, background, foreground));
        spans.push(Span::raw(text));
        x = x.saturating_add(width);
        if x >= area.x.saturating_add(area.width) {
            break;
        }
    }

    frame.render_widget(
        Paragraph::new(Line::from(spans)).alignment(Alignment::Left),
        area,
    );
}
