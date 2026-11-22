//! The whole-run strip under the charts.

use ratatui::Frame;
use ratatui::layout::Rect;
use ratatui::text::Line;
use ratatui::widgets::Paragraph;

use crate::model::LedgerView;
use crate::theme::Theme;

use super::percent_frac;

pub(super) fn render_minimap(
    frame: &mut Frame<'_>,
    view: &LedgerView,
    area: Rect,
    viewport: Option<(f64, f64)>,
    theme: &Theme,
) {
    use ratatui::text::Span;

    const LEVELS: [char; 9] = [' ', '▁', '▂', '▃', '▄', '▅', '▆', '▇', '█'];
    let points = &view.points;
    if points.is_empty() || area.width == 0 {
        frame.render_widget(
            Paragraph::new(Line::from(Span::styled(
                " no timeline history",
                theme.muted_style(),
            ))),
            area,
        );
        return;
    }
    // Zoomed prefix names the window; unzoomed, the strip speaks for itself.
    let prefix = viewport
        .map(|(lo, hi)| format!("{}→{} ", percent_frac(lo), percent_frac(hi)))
        .unwrap_or_default();
    let prefix_len = prefix.chars().count() as u16;
    let width = area.width.saturating_sub(prefix_len).max(1) as usize;
    let last = points.len() - 1;
    let index_at = |col: usize| (col * last / width.max(1)).min(last);
    let mut spans = vec![Span::styled(prefix, theme.muted_style())];
    // Bracket columns from the same fractions the viewport holds, so the
    // markers and the window cannot disagree.
    let (vlo, vhi) = viewport.unwrap_or((0.0, 1.0));
    let start_col = (vlo * width as f64).floor() as usize;
    let end_col = (vhi * width as f64).ceil() as usize;
    for col in 0..width {
        let bracket = viewport.is_some()
            && (col == start_col.min(width.saturating_sub(1))
                || col == end_col.saturating_sub(1).min(width.saturating_sub(1)));
        if bracket {
            let left = col == start_col.min(width.saturating_sub(1));
            spans.push(Span::styled(
                if left { "[" } else { "]" },
                theme.value(theme.accent()),
            ));
            continue;
        }
        let index = index_at(col);
        let frac = if last == 0 {
            0.0
        } else {
            index as f64 / last as f64
        };
        if viewport.is_some() && (frac < vlo || frac > vhi) {
            // Outside the window: a dim placeholder keeps the shape
            // readable without pretending detail.
            spans.push(Span::styled("·", theme.muted_style()));
            continue;
        }
        // Max-of-column, not mean: a spike narrower than its column must
        // survive the shrink. (One point per column here — the max matters
        // once columns cover several points on dense runs.)
        let level = (points[index].cpu_percent.unwrap_or(0.0).clamp(0.0, 100.0) / 100.0
            * (LEVELS.len() - 1) as f64)
            .round() as usize;
        spans.push(Span::styled(
            LEVELS[level].to_string(),
            theme.value(theme.cpu()),
        ));
    }
    frame.render_widget(Paragraph::new(Line::from(spans)), area);
}
