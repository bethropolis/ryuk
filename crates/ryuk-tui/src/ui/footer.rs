use ratatui::Frame;
use ratatui::layout::{Alignment, Rect};
use ratatui::text::{Line, Span};
use ratatui::widgets::Paragraph;

use crate::actions::{ACTION_TABLE, Action};
use crate::ui_state::{Target, UiState};

pub fn render_footer(frame: &mut Frame<'_>, area: Rect, ui: &mut UiState) {
    let theme = ui.theme();
    // Hints come from the single action table, so the footer can never
    // document a binding the help overlay does not know. Only safe,
    // non-destructive actions are clickable: a misclick must never signal
    // an observer, so detach stays keyboard-only even with its modal.
    let mut spans = Vec::new();
    let mut x = area.x;
    for entry in ACTION_TABLE.iter().filter(|entry| entry.footer) {
        let (background, foreground) = match entry.action {
            Action::FocusNext => (theme.accent(), theme.black()),
            Action::Detach => (theme.loss(), theme.white()),
            _ => (theme.muted(), theme.black()),
        };
        let badge = format!(" {} ", entry.keys);
        let text = format!(" {}  ", entry.short);
        let width = (badge.chars().count() + text.chars().count()) as u16;
        let clickable = matches!(
            entry.action,
            Action::FocusNext | Action::Reload | Action::Quit
        );
        if clickable {
            ui.hits_mut().push(
                Rect::new(
                    x,
                    area.y,
                    width.min(area.width.saturating_sub(x.saturating_sub(area.x))),
                    1,
                ),
                Target::Button(entry.action),
            );
        }
        spans.push(theme.badge(&badge, background, foreground));
        spans.push(Span::raw(text));
        x = x.saturating_add(width);
        if x >= area.x.saturating_add(area.width) {
            break;
        }
    }
    // A fresh toast rides the footer rather than covering the data: notices,
    // not obstructions. Its last second fades from bold to dim — style-only,
    // so the glyphs never move under the reader.
    if let Some(toast) = ui.fresh_toast() {
        let style = if ui.toast_fading() {
            ratatui::style::Style::default()
                .fg(theme.caveat())
                .add_modifier(ratatui::style::Modifier::DIM)
        } else {
            theme.value(theme.caveat())
        };
        spans.push(Span::styled(format!("   •  {toast}"), style));
    }
    frame.render_widget(
        Paragraph::new(Line::from(spans)).alignment(Alignment::Left),
        area,
    );
}
