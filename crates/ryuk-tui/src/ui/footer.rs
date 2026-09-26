use ratatui::Frame;
use ratatui::layout::{Alignment, Rect};
use ratatui::style::Color;
use ratatui::text::{Line, Span};
use ratatui::widgets::Paragraph;

use crate::theme;

pub fn render_footer(frame: &mut Frame<'_>, area: Rect) {
    let mut spans = Vec::new();
    push_hint(&mut spans, "Tab", theme::ACCENT, Color::Black, "Focus");
    push_hint(&mut spans, "↑/↓ j/k", theme::MUTED, Color::Black, "Select");
    push_hint(&mut spans, "z/+", theme::MUTED, Color::Black, "Zoom");
    push_hint(&mut spans, "d", theme::WARN, Color::White, "Detach");
    push_hint(&mut spans, "r", theme::MUTED, Color::Black, "Reload");
    push_hint(&mut spans, "q", theme::MUTED, Color::Black, "Quit");

    frame.render_widget(
        Paragraph::new(Line::from(spans)).alignment(Alignment::Left),
        area,
    );
}

fn push_hint(
    spans: &mut Vec<Span<'static>>,
    key: &str,
    background: Color,
    foreground: Color,
    label: &str,
) {
    spans.push(theme::badge(&format!(" {key} "), background, foreground));
    spans.push(Span::raw(format!(" {label}  ")));
}
