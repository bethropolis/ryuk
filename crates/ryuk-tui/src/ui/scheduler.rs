//! The scheduler panel: per-thread wakeup-delay evidence.
//!
//! Only stored runs carry per-thread delay samples. A live viewer sees
//! aggregate percentiles from the socket, so the panel says per-thread
//! detail is unavailable while streaming rather than drawing an empty
//! table that would read as "no delays" (AGENTS.md §3.5, §36.5).

use ratatui::Frame;
use ratatui::layout::Rect;
use ratatui::text::{Line, Span};
use ratatui::widgets::Paragraph;

use crate::format::{format_seconds, mib};
use crate::model::{Focus, LedgerView};
use crate::theme::Theme;
use crate::ui_state::{Target, UiState};

/// Render the scheduler workspace.
pub fn render_scheduler_panel(
    frame: &mut Frame<'_>,
    view: &LedgerView,
    area: Rect,
    theme: &Theme,
    ui: &mut UiState,
) {
    let block = theme.panel(theme.heading(" Scheduler Evidence ", theme.accent()), false);
    let mut lines: Vec<Line<'static>> = Vec::new();
    let mut thread_rows: Vec<(usize, i32)> = Vec::new();

    let Some(scheduler) = view.scheduler.as_ref() else {
        lines.push(Line::from(Span::styled(
            " Scheduler tracing unavailable (requires eBPF privileges)",
            theme.value(theme.muted()),
        )));
        frame.render_widget(Paragraph::new(lines).block(block), area);
        return;
    };

    lines.push(Line::from(vec![
        theme.badge(" SOURCE ", theme.muted(), theme.black()),
        Span::raw(" "),
        Span::styled(
            if scheduler.source_attached {
                "kernel event source attached"
            } else {
                "no kernel event source"
            },
            theme.value(if scheduler.source_attached {
                theme.live()
            } else {
                theme.caveat()
            }),
        ),
    ]));
    lines.push(Line::from(vec![
        theme.badge(" COVER ", theme.muted(), theme.black()),
        Span::raw(" "),
        Span::styled(
            format!(
                "{} wakeups · {} paired · {} unpaired · {} lost events",
                scheduler.wakeups,
                scheduler.paired_delays,
                scheduler.unpaired,
                scheduler.lost_events
            ),
            theme.value(theme.white()),
        ),
    ]));
    if let Some(limitation) = scheduler
        .coverage
        .as_ref()
        .and_then(|coverage| coverage.limitation())
    {
        lines.push(Line::from(vec![
            Span::raw("  "),
            Span::styled(limitation, theme.value(theme.caveat())),
        ]));
    }
    lines.push(Line::from(vec![
        theme.badge(" DELAY ", theme.muted(), theme.black()),
        Span::raw(" "),
        Span::styled(
            format!(
                "p50 {} · p99 {}",
                percentile_line(scheduler.p50_nanos),
                percentile_line(scheduler.p99_nanos)
            ),
            theme.value(theme.white()),
        ),
    ]));
    lines.push(Line::from(Span::styled("", theme.muted_style())));

    if view.live.is_some() {
        lines.push(Line::from(Span::styled(
            "  per-thread delays unavailable while streaming (socket carries aggregates only)",
            theme.value(theme.caveat()),
        )));
    } else if scheduler.threads.is_empty() {
        lines.push(Line::from(Span::styled(
            "  no per-thread delays recorded",
            theme.value(theme.muted()),
        )));
    } else {
        lines.push(Line::from(Span::styled(
            format!(
                "  {:<8} {:>7} {:>10} {:>10} {:>8}",
                "TID", "PAIRED", "P50", "P99", "SHARE"
            ),
            theme.muted_style(),
        )));
        let total: u64 = scheduler
            .threads
            .iter()
            .map(|thread| thread.paired_delays)
            .sum();
        for thread in scheduler.threads.iter().take(10) {
            let share = if total == 0 {
                0.0
            } else {
                thread.paired_delays as f64 / total as f64 * 100.0
            };
            let selected = ui.selected_thread() == Some(thread.tid);
            let style = if selected {
                theme.value(theme.accent())
            } else if ui.selected_thread().is_some() {
                theme.muted_style()
            } else {
                theme.value(theme.white())
            };
            thread_rows.push((lines.len(), thread.tid));
            lines.push(Line::from(vec![
                Span::styled(
                    if selected { "›" } else { " " },
                    theme.value(theme.accent()),
                ),
                Span::styled(
                    format!(
                        " {:<8} {:>7} {:>10} {:>10} {:>7.1}%",
                        thread.tid,
                        thread.paired_delays,
                        percentile_line(ryuk_core::stats::percentile_sorted(
                            &thread.delays_nanos,
                            50.0
                        )),
                        percentile_line(ryuk_core::stats::percentile_sorted(
                            &thread.delays_nanos,
                            99.0
                        )),
                        share
                    ),
                    style,
                ),
            ]));
        }
        if scheduler.threads.len() > 10 {
            lines.push(Line::from(Span::styled(
                format!("  …and {} more thread(s)", scheduler.threads.len() - 10),
                theme.muted_style(),
            )));
        }
    }

    lines.push(Line::from(Span::styled("", theme.muted_style())));
    lines.push(Line::from(Span::styled(
        format!(
            "  run span {}  ·  {} samples  ·  RSS {}",
            format_seconds(
                view.points
                    .last()
                    .map_or(0, |p| p.elapsed_nanos / 1_000_000_000)
            ),
            view.summary.samples,
            view.summary
                .memory
                .rss
                .map(|rss| format!("{:.1} MiB", mib(rss.last_bytes)))
                .unwrap_or_else(|| "—".to_string())
        ),
        theme.muted_style(),
    )));

    // Panel first, rows after: clicking a thread selects it, clicking
    // elsewhere focuses the panel. Identity coloring, never a verdict.
    ui.hits_mut().push(area, Target::Panel(Focus::Evidence));
    for (line, tid) in thread_rows {
        let y = area.y.saturating_add(1).saturating_add(line as u16);
        ui.hits_mut().push(
            Rect::new(area.x.saturating_add(1), y, area.width.saturating_sub(2), 1),
            Target::Thread(tid),
        );
    }
    frame.render_widget(Paragraph::new(lines).block(block), area);
}

fn percentile_line(value: Option<u64>) -> String {
    value.map_or_else(|| "—".to_string(), ryuk_core::time::fmt_latency)
}

#[cfg(test)]
mod tests {
    #[test]
    fn percentile_comes_from_the_shared_definition() {
        assert_eq!(ryuk_core::stats::percentile_sorted(&[], 50.0), None);
        let values = [1, 2, 3, 4];
        assert_eq!(ryuk_core::stats::percentile_sorted(&values, 50.0), Some(2));
        assert_eq!(ryuk_core::stats::percentile_sorted(&values, 100.0), Some(4));
    }
}
