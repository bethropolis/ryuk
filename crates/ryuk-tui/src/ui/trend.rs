//! The trend panel: one workload across its runs.
//!
//! A trend is history, not a verdict. Change points are marked so the
//! reader can look harder at a run; nothing here says that a change was
//! good or bad (AGENTS.md §24).

use ratatui::Frame;
use ratatui::layout::Rect;
use ratatui::text::{Line, Span};
use ratatui::widgets::Paragraph;

use crate::theme::Theme;
use crate::trend::TrendData;

/// Render a trend, or say plainly that no store was configured.
pub fn render_trend(frame: &mut Frame<'_>, trend: Option<&TrendData>, area: Rect, theme: &Theme) {
    let block = theme.panel(theme.heading(" Workload Trend ", theme.accent()), false);
    let Some(trend) = trend else {
        frame.render_widget(
            Paragraph::new(Line::from(Span::styled(
                " No trend loaded.",
                theme.value(theme.muted()),
            )))
            .block(block),
            area,
        );
        return;
    };

    let mut lines: Vec<Line<'static>> = Vec::new();
    lines.push(Line::from(vec![
        theme.badge(" PROGRAM ", theme.accent(), theme.black()),
        Span::raw(" "),
        Span::styled(trend.program.clone(), theme.value(theme.white())),
        Span::styled(
            format!("  ·  {} run(s)", trend.rows.len()),
            theme.muted_style(),
        ),
    ]));
    if !trend.samples_available {
        lines.push(Line::from(vec![
            theme.badge(" COVER ", theme.muted(), theme.black()),
            Span::raw(" "),
            Span::styled(
                "no readable samples in these runs: CPU/RSS absent; wakeups/P99 are recorded metadata",
                theme.value(theme.caveat()),
            ),
        ]));
    }
    lines.push(Line::from(Span::styled("", theme.muted_style())));
    lines.push(Line::from(Span::styled(
        format!(
            "  {}  {:<12} {:>9} {:>11} {:>9} {:>9}",
            " ", "Run", "CPU", "RSS", "Wakeups", "P99"
        ),
        theme.muted_style(),
    )));
    lines.push(Line::from(Span::styled(
        format!("  {}", "─".repeat(70)),
        theme.muted_style(),
    )));

    for row in &trend.rows {
        let mark = if row.change_point {
            Span::styled("*", theme.value(theme.caveat()))
        } else {
            Span::styled(" ", theme.value(theme.muted()))
        };
        let version = row.version.clone().unwrap_or_else(|| "—".to_string());
        let cpu = row
            .cpu
            .map(|value| format!("{value:.2}%"))
            .unwrap_or_else(|| "—".to_string());
        let rss = row
            .rss
            .map(|bytes| format!("{:.1} MiB", crate::format::mib(bytes)))
            .unwrap_or_else(|| "—".to_string());
        let wakeups = row
            .wakeups
            .map(|value| value.to_string())
            .unwrap_or_else(|| "—".to_string());
        let p99 = row
            .p99
            .map(|nanos| format!("{:.1}ms", nanos as f64 / 1_000_000.0))
            .unwrap_or_else(|| "—".to_string());
        lines.push(Line::from(vec![
            mark,
            Span::raw(" "),
            Span::styled(
                format!(
                    "{:<12} {:>9} {:>11} {:>9} {:>9}",
                    truncate(&version, 12),
                    cpu,
                    rss,
                    wakeups,
                    p99
                ),
                theme.value(theme.white()),
            ),
        ]));
    }
    lines.push(Line::from(Span::styled("", theme.muted_style())));
    lines.push(Line::from(Span::styled(
        format!(
            "  {} marks a >20% relative shift from the previous run; a closer look, not a verdict",
            Span::styled("*", theme.value(theme.caveat()))
        ),
        theme.muted_style(),
    )));
    frame.render_widget(Paragraph::new(lines).block(block), area);
}

fn truncate(text: &str, max: usize) -> String {
    if text.chars().count() <= max {
        return text.to_string();
    }
    let kept = text.chars().take(max.saturating_sub(1)).collect::<String>();
    format!("{kept}…")
}
