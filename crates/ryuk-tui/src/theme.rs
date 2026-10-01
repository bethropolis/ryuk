//! Token-based theme with capability tiers.
//!
//! Widgets ask for a semantic token (`accent`, `warn`, `live`, …), never for
//! RGB. The one dark palette is mapped down per terminal capability:
//! truecolor → 256 colors → 16 colors → no color. `NO_COLOR` and dumb
//! terminals get `Reset` everywhere: no color means no color, and selection
//! and status remain readable through markers (`›`, `●`, chips), never
//! through hue alone.
//!
//! Only the dark theme exists. Light, high-contrast, and novelty themes are
//! deferred by project policy, not by this module's shape: adding one means
//! adding a palette mapping, not touching widgets.

use ratatui::style::{Color, Style};
use ratatui::text::Span;
use ratatui::widgets::{Block, BorderType, Borders};

/// What the terminal can show.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Tier {
    /// 24-bit color: the palette as designed.
    TrueColor,
    /// 256-color palette: nearest indexed approximations.
    Ansi256,
    /// 16 named colors.
    Ansi16,
    /// No color at all (`NO_COLOR`, dumb terminal).
    Mono,
}

/// Pure capability decision, testable without touching the environment.
pub fn tier_from_env(no_color: Option<&str>, colorterm: Option<&str>, term: Option<&str>) -> Tier {
    // NO_COLOR is honored when present and non-empty; a dumb terminal
    // cannot do anything useful with color either.
    if no_color.is_some_and(|value| !value.is_empty()) {
        return Tier::Mono;
    }
    if term.is_some_and(|term| term == "dumb") {
        return Tier::Mono;
    }
    let lowered = colorterm.unwrap_or_default().to_lowercase();
    if lowered.contains("truecolor") || lowered.contains("24bit") {
        return Tier::TrueColor;
    }
    if term.is_some_and(|term| term.contains("256color")) {
        return Tier::Ansi256;
    }
    Tier::Ansi16
}

/// Read the ambient terminal description once per viewer.
pub fn detect_tier() -> Tier {
    tier_from_env(
        std::env::var("NO_COLOR").ok().as_deref(),
        std::env::var("COLORTERM").ok().as_deref(),
        std::env::var("TERM").ok().as_deref(),
    )
}

/// Responsive breakpoint. Detection only for now: layouts change later, and
/// a breakpoint that silently restyles nothing is still the honest place to
/// name the widths.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LayoutMode {
    /// Under 100 columns: stack, hide secondary lines.
    Compact,
    /// The current cockpit.
    Normal,
    /// 160 columns and up: room for a side inspector.
    Wide,
}

pub fn layout_mode(width: u16) -> LayoutMode {
    if width < 100 {
        LayoutMode::Compact
    } else if width < 160 {
        LayoutMode::Normal
    } else {
        LayoutMode::Wide
    }
}

/// Below this size the cockpit cannot be laid out without garbling: show a
/// clear message instead of a broken dashboard.
pub const MIN_WIDTH: u16 = 40;
pub const MIN_HEIGHT: u16 = 10;

/// The viewer's theme: one dark palette, one capability tier.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Theme {
    tier: Tier,
}

impl Theme {
    /// Detect the ambient terminal once. Tests use explicit tiers instead.
    pub fn detect() -> Self {
        Self {
            tier: detect_tier(),
        }
    }

    pub fn truecolor() -> Self {
        Self {
            tier: Tier::TrueColor,
        }
    }

    pub fn mono() -> Self {
        Self { tier: Tier::Mono }
    }

    pub fn tier(self) -> Tier {
        self.tier
    }

    fn map(self, truecolor: Color, ansi256: Color, ansi16: Color) -> Color {
        match self.tier {
            Tier::TrueColor => truecolor,
            Tier::Ansi256 => ansi256,
            Tier::Ansi16 => ansi16,
            Tier::Mono => Color::Reset,
        }
    }

    /// Sky blue/cyan: identity, selection, focus.
    pub fn accent(self) -> Color {
        self.map(Color::Rgb(56, 189, 248), Color::Indexed(39), Color::Cyan)
    }

    /// Slate: labels, hints, secondary text.
    pub fn muted(self) -> Color {
        self.map(
            Color::Rgb(100, 116, 139),
            Color::Indexed(60),
            Color::DarkGray,
        )
    }

    /// Inactive panel borders.
    pub fn border_inactive(self) -> Color {
        self.map(Color::Rgb(30, 41, 59), Color::Indexed(235), Color::Black)
    }

    /// CPU values.
    pub fn cpu(self) -> Color {
        self.map(Color::Rgb(0, 242, 254), Color::Indexed(51), Color::Cyan)
    }

    /// Memory values.
    pub fn memory(self) -> Color {
        self.map(
            Color::Rgb(192, 132, 252),
            Color::Indexed(141),
            Color::Magenta,
        )
    }

    /// Healthy/running states.
    pub fn live(self) -> Color {
        self.map(Color::Rgb(34, 197, 94), Color::Indexed(40), Color::Green)
    }

    /// Loss, corruption, errors.
    pub fn loss(self) -> Color {
        self.map(Color::Rgb(239, 68, 68), Color::Indexed(196), Color::Red)
    }

    /// Caveats worth reading.
    pub fn caveat(self) -> Color {
        self.map(Color::Rgb(245, 158, 11), Color::Indexed(214), Color::Yellow)
    }

    /// Selected-row background.
    pub fn selected_background(self) -> Color {
        self.map(Color::Rgb(20, 33, 61), Color::Indexed(17), Color::Black)
    }

    pub fn white(self) -> Color {
        self.map(Color::White, Color::White, Color::White)
    }

    pub fn black(self) -> Color {
        self.map(Color::Black, Color::Black, Color::Black)
    }

    pub fn gray(self) -> Color {
        self.map(Color::Gray, Color::Gray, Color::Gray)
    }

    pub fn border(self, focused: bool) -> Style {
        if focused {
            Style::default().fg(self.accent()).bold()
        } else {
            Style::default().fg(self.border_inactive())
        }
    }

    pub fn panel(self, title: Span<'_>, focused: bool) -> Block<'_> {
        Block::default()
            .borders(Borders::ALL)
            .border_type(BorderType::Rounded)
            .border_style(self.border(focused))
            .title(title)
    }

    pub fn heading(self, text: &str, color: Color) -> Span<'static> {
        Span::styled(text.to_string(), Style::default().fg(color).bold())
    }

    pub fn value(self, color: Color) -> Style {
        Style::default().fg(color).bold()
    }

    pub fn muted_style(self) -> Style {
        Style::default().fg(self.muted())
    }

    pub fn badge(self, text: &str, background: Color, foreground: Color) -> Span<'static> {
        Span::styled(
            text.to_string(),
            Style::default().bg(background).fg(foreground).bold(),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn no_color_and_dumb_terminals_get_no_color() {
        assert_eq!(tier_from_env(Some("1"), None, None), Tier::Mono);
        assert_eq!(tier_from_env(Some(""), None, None), Tier::Ansi16);
        assert_eq!(tier_from_env(None, None, Some("dumb")), Tier::Mono);
    }

    #[test]
    fn capability_detection_prefers_truecolor_then_256() {
        assert_eq!(
            tier_from_env(None, Some("truecolor"), Some("xterm-256color")),
            Tier::TrueColor
        );
        assert_eq!(
            tier_from_env(None, None, Some("xterm-256color")),
            Tier::Ansi256
        );
        assert_eq!(tier_from_env(None, None, Some("xterm")), Tier::Ansi16);
        assert_eq!(tier_from_env(None, None, None), Tier::Ansi16);
    }

    #[test]
    fn mono_maps_every_token_to_reset() {
        let theme = Theme::mono();
        for color in [
            theme.accent(),
            theme.muted(),
            theme.border_inactive(),
            theme.cpu(),
            theme.memory(),
            theme.live(),
            theme.loss(),
            theme.caveat(),
            theme.selected_background(),
        ] {
            assert_eq!(color, Color::Reset, "mono must carry no hue");
        }
    }

    #[test]
    fn truecolor_keeps_the_designed_palette() {
        let theme = Theme::truecolor();
        assert_eq!(theme.accent(), Color::Rgb(56, 189, 248));
        assert_eq!(theme.loss(), Color::Rgb(239, 68, 68));
    }

    #[test]
    fn breakpoints_name_the_widths() {
        assert_eq!(layout_mode(80), LayoutMode::Compact);
        assert_eq!(layout_mode(120), LayoutMode::Normal);
        assert_eq!(layout_mode(200), LayoutMode::Wide);
    }
}
