use ratatui::style::{Color, Style};
use ratatui::text::Span;
use ratatui::widgets::{Block, BorderType, Borders};

/// High-tech terminal palette.
pub const ACCENT: Color = Color::Rgb(56, 189, 248); // Sky blue / cyan
pub const MUTED: Color = Color::Rgb(100, 116, 139); // Slate 500
pub const BORDER_INACTIVE: Color = Color::Rgb(30, 41, 59); // Slate 800
pub const CPU: Color = Color::Rgb(0, 242, 254); // Neon cyan
pub const RSS: Color = Color::Rgb(192, 132, 252); // Neon purple
pub const LIVE: Color = Color::Rgb(34, 197, 94); // Emerald 500
pub const WARN: Color = Color::Rgb(239, 68, 68); // Red 500
pub const SPIKE: Color = Color::Rgb(245, 158, 11); // Amber 500

pub const SELECTED_BACKGROUND: Color = Color::Rgb(20, 33, 61);

pub fn border(focused: bool) -> Style {
    if focused {
        Style::default().fg(ACCENT).bold()
    } else {
        Style::default().fg(BORDER_INACTIVE)
    }
}

pub fn panel(title: Span<'_>, focused: bool) -> Block<'_> {
    Block::default()
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .border_style(border(focused))
        .title(title)
}

pub fn heading(text: &str, color: Color) -> Span<'static> {
    Span::styled(text.to_string(), Style::default().fg(color).bold())
}

pub fn value(color: Color) -> Style {
    Style::default().fg(color).bold()
}

pub fn muted() -> Style {
    Style::default().fg(MUTED)
}

pub fn badge(text: &str, background: Color, foreground: Color) -> Span<'static> {
    Span::styled(
        text.to_string(),
        Style::default().bg(background).fg(foreground).bold(),
    )
}
