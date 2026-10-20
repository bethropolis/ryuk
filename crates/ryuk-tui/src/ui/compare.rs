//! The comparison panel: a baseline beside the run on screen.
//!
//! Everything here is bounded by what the comparison actually knows.
//! The coverage line is not decoration: a comparison that looked at a
//! third of the baseline's life means something different from one that
//! looked at all of it, and the reader is the one who has to decide
//! whether the difference matters.

use ratatui::Frame;
use ratatui::layout::Rect;
use ratatui::text::{Line, Span};
use ratatui::widgets::Paragraph;

use crate::compare::{Basis, Comparison};
use crate::format::format_seconds;
use crate::theme::Theme;

/// Render the comparison of a baseline against the run on screen.
pub fn render_compare(
    frame: &mut Frame<'_>,
    comparison: Option<&Comparison>,
    area: Rect,
    theme: &Theme,
) {
    let block = theme.panel(
        theme.heading(" Baseline vs Current ", theme.accent()),
        false,
    );
    let Some(comparison) = comparison else {
        frame.render_widget(
            Paragraph::new(Line::from(Span::styled(
                " No baseline pinned. Select a stored run and press b to pin it.",
                theme.value(theme.muted()),
            )))
            .block(block),
            area,
        );
        return;
    };

    let mut lines: Vec<Line<'static>> = Vec::new();

    lines.push(Line::from(vec![
        theme.badge(" BASE ", theme.accent(), theme.black()),
        Span::raw(" "),
        Span::styled(
            comparison.baseline_label.clone(),
            theme.value(theme.white()),
        ),
    ]));
    lines.push(Line::from(vec![
        theme.badge(" CURR ", theme.live(), theme.black()),
        Span::raw(" "),
        Span::styled(comparison.current_label.clone(), theme.value(theme.white())),
        Span::styled(
            if comparison.current_is_live {
                "  (live)"
            } else {
                "  (stored)"
            },
            theme.muted_style(),
        ),
    ]));

    // The stretch both sides cover, and the basis it was chosen on.
    // Without this the deltas below would read as if they described the
    // whole run.
    let window = match comparison.basis {
        Basis::Proportional => "whole run, matched by fraction".to_string(),
        Basis::ElapsedWindow => format!(
            "{} → {} of run time",
            format_seconds(comparison.window_start_nanos / 1_000_000_000),
            format_seconds(comparison.window_end_nanos / 1_000_000_000),
        ),
    };
    lines.push(Line::from(vec![
        theme.badge(" BASIS ", theme.muted(), theme.black()),
        Span::raw(" "),
        Span::styled(window, theme.value(theme.white())),
        Span::styled(
            format!("  ({})", comparison.basis.describe()),
            theme.muted_style(),
        ),
    ]));
    let coverage = format!(
        "baseline {:.0}% of its life · current {:.0}% of its life",
        comparison.baseline_coverage * 100.0,
        comparison.current_coverage * 100.0,
    );
    lines.push(Line::from(vec![
        theme.badge(" COVER ", theme.muted(), theme.black()),
        Span::raw(" "),
        Span::styled(coverage, theme.value(theme.caveat())),
    ]));

    lines.push(Line::from(Span::styled("", theme.muted_style())));

    // Per-metric deltas. A metric one side never collected is absent,
    // and says so — a zero would read as "measured, and it did not
    // move".
    lines.push(Line::from(vec![
        theme.badge(" DELTAS ", theme.muted(), theme.black()),
        Span::raw(" "),
        Span::styled("per metric, over the compared stretch", theme.muted_style()),
    ]));
    for metric in &comparison.metrics {
        let color = match metric.name {
            "CPU mean" => theme.cpu(),
            "RSS mean" => theme.memory(),
            _ => theme.accent(),
        };
        let render: fn(f64) -> String = match metric.name {
            "CPU mean" => |value| format!("{value:.2}%"),
            "RSS mean" => |value| format!("{:.1} MiB", value / (1024.0 * 1024.0)),
            _ => |value| format!("{value:.2}/s"),
        };
        lines.push(Line::from(vec![
            Span::raw("  "),
            Span::styled(format!("{:<10}", metric.name), theme.value(color)),
            Span::raw(" "),
            Span::styled(
                metric
                    .delta
                    .as_ref()
                    .and_then(|delta| delta.baseline)
                    .map(&render)
                    .unwrap_or_else(|| "—".to_string()),
                theme.value(theme.white()),
            ),
            Span::styled(" → ", theme.muted_style()),
            Span::styled(
                metric
                    .delta
                    .as_ref()
                    .and_then(|delta| delta.comparison)
                    .map(&render)
                    .unwrap_or_else(|| "—".to_string()),
                theme.value(theme.white()),
            ),
            Span::raw("  "),
            // The difference is direction, not verdict: an increase is
            // not a fault and a decrease is not an achievement.
            Span::styled(
                metric
                    .delta
                    .as_ref()
                    .and_then(|delta| delta.absolute)
                    .map(&render)
                    .unwrap_or_else(|| "—".to_string()),
                theme.value(theme.accent()),
            ),
            Span::styled(
                metric
                    .delta
                    .as_ref()
                    .and_then(|delta| delta.relative_percent)
                    .map(|value| format!(" ({value:+.1}%)"))
                    .unwrap_or_default(),
                theme.muted_style(),
            ),
        ]));
    }
    if comparison
        .metrics
        .iter()
        .all(|metric| metric.delta.is_none())
    {
        lines.push(Line::from(vec![
            Span::raw("  "),
            Span::styled(
                "unavailable — not collected on one side",
                theme.value(theme.muted()),
            ),
        ]));
    }

    // Regions, largest first.
    lines.push(Line::from(Span::styled("", theme.muted_style())));
    let region_title = if comparison.regions.is_empty() {
        " REGIONS  none diverged".to_string()
    } else {
        format!(
            " REGIONS  {} diverged, largest first",
            comparison.regions.len()
        )
    };
    lines.push(Line::from(Span::styled(
        region_title,
        theme.value(theme.caveat()),
    )));
    for region in comparison.regions.iter().take(3) {
        let (start, end) = match comparison.basis {
            Basis::Proportional => (
                format!("{:.0}%", region.frac_start * 100.0),
                format!("{:.0}%", region.frac_end * 100.0),
            ),
            Basis::ElapsedWindow => (
                format_seconds(comparison.region_start_nanos(region) / 1_000_000_000),
                format_seconds(comparison.region_end_nanos(region) / 1_000_000_000),
            ),
        };
        let cpu = region
            .cpu
            .absolute
            .map(|value| format!("CPU {:+.1}pp", value))
            .unwrap_or_else(|| "CPU —".to_string());
        let rss = region
            .rss
            .absolute
            .map(|value| format!("RSS {:+.1} MiB", value / (1024.0 * 1024.0)))
            .unwrap_or_else(|| "RSS —".to_string());
        lines.push(Line::from(vec![
            Span::raw("  "),
            Span::styled(format!("{start} → {end}"), theme.value(theme.white())),
            Span::raw("  "),
            Span::styled(cpu, theme.value(theme.cpu())),
            Span::raw("  "),
            Span::styled(rss, theme.value(theme.memory())),
        ]));
    }

    // Trust is metric-specific, and the caveats are the point: a
    // comparison of a different workload, or on a different kernel, is
    // not the comparison the numbers look like.
    lines.push(Line::from(Span::styled("", theme.muted_style())));
    lines.push(Line::from(vec![
        theme.badge(" TRUST ", theme.muted(), theme.black()),
        Span::raw(" "),
        Span::styled(
            comparison.comparability.stance.label().to_string(),
            theme.value(match comparison.comparability.stance {
                ryuk_analysis::Stance::High => theme.live(),
                ryuk_analysis::Stance::Medium => theme.caveat(),
                ryuk_analysis::Stance::Low => theme.loss(),
            }),
        ),
    ]));
    for check in comparison.comparability.checks.iter().take(4) {
        let (mark, color) = match check.verdict {
            ryuk_analysis::Verdict::Same => ("=", theme.live()),
            ryuk_analysis::Verdict::ExpectedDifference => ("~", theme.accent()),
            ryuk_analysis::Verdict::Caution => ("!", theme.caveat()),
            ryuk_analysis::Verdict::Mismatch => ("×", theme.loss()),
        };
        lines.push(Line::from(vec![
            Span::raw("  "),
            Span::styled(format!("{mark} "), theme.value(color)),
            Span::styled(format!("{:<12}", check.topic), theme.value(theme.muted())),
            Span::styled(check.detail.clone(), theme.value(theme.white())),
        ]));
    }

    frame.render_widget(Paragraph::new(lines).block(block), area);
}
