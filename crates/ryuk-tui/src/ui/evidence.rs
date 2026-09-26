use ratatui::Frame;
use ratatui::layout::Rect;
use ratatui::style::Color;
use ratatui::text::{Line, Span};
use ratatui::widgets::Paragraph;

use crate::model::{Focus, LedgerView};
use crate::theme;

const HISTOGRAM_LABELS: [&str; 6] = ["<50μs", "100μs", "500μs", "1.0ms", "5.0ms", ">5.0ms"];
const HISTOGRAM_WIDTH: usize = 16;

pub fn render_latency_histogram(frame: &mut Frame<'_>, view: &LedgerView, area: Rect) {
    let block = theme::panel(
        theme::heading(" Scheduler Wakeup Delay Distribution ", theme::ACCENT),
        false,
    );

    // The live snapshot wins while streaming. Its buckets share the stored
    // summary's boundaries, so the shape does not jump at finalize.
    let live = view
        .live
        .as_ref()
        .and_then(|live| live.scheduler())
        .map(|snapshot| (snapshot.buckets, snapshot.paired));
    let lines = match live {
        Some((buckets, paired)) => {
            let total = paired.max(1);
            let peak = buckets.iter().copied().max().unwrap_or(1).max(1);
            buckets
                .iter()
                .enumerate()
                .map(|(index, count)| {
                    let share = *count as f64 / total as f64 * 100.0;
                    let filled =
                        ((*count as f64 / peak as f64) * HISTOGRAM_WIDTH as f64).round() as usize;
                    histogram_line(index, *count, share, filled)
                })
                .collect::<Vec<_>>()
        }
        None => match &view.scheduler {
            Some(scheduler) => {
                let total = scheduler.paired_delays.max(1);
                let peak = scheduler
                    .histogram
                    .iter()
                    .copied()
                    .max()
                    .unwrap_or(1)
                    .max(1);
                scheduler
                    .histogram
                    .iter()
                    .enumerate()
                    .map(|(index, count)| {
                        let share = *count as f64 / total as f64 * 100.0;
                        let filled = ((*count as f64 / peak as f64) * HISTOGRAM_WIDTH as f64)
                            .round() as usize;
                        histogram_line(index, *count, share, filled)
                    })
                    .collect::<Vec<_>>()
            }
            None => vec![Line::from(Span::styled(
                " Scheduler tracing unavailable (requires eBPF privileges)",
                theme::muted(),
            ))],
        },
    };

    frame.render_widget(Paragraph::new(lines).block(block), area);
}

fn histogram_line(index: usize, count: u64, share: f64, filled: usize) -> Line<'static> {
    let color = match index {
        index if index >= 4 => theme::WARN,
        3 => theme::SPIKE,
        _ => theme::ACCENT,
    };
    Line::from(vec![
        Span::styled(format!("{:<7} ", HISTOGRAM_LABELS[index]), theme::muted()),
        Span::styled("█".repeat(filled), theme::value(color)),
        Span::styled(
            "░".repeat(HISTOGRAM_WIDTH.saturating_sub(filled)),
            ratatui::style::Style::default().fg(theme::BORDER_INACTIVE),
        ),
        Span::styled(format!(" {share:>5.1}% "), theme::value(Color::White)),
        Span::styled(format!("({count})"), theme::muted()),
    ])
}

pub fn render_evidence_ledger(frame: &mut Frame<'_>, view: &LedgerView, area: Rect) {
    let block = theme::panel(
        theme::heading(" Evidence & Anomaly Ledger ", theme::SPIKE),
        view.focus == Focus::Evidence,
    );

    let mut lines = Vec::new();
    // A live session's evidence comes from the stream, because its store
    // holds nothing yet: the record is written at finalize.
    if let Some(live) = view.live.as_ref() {
        for event in live.events().iter().rev().take(3) {
            lines.push(Line::from(vec![
                theme::badge(" [EVENT] ", theme::ACCENT, Color::Black),
                Span::raw(" "),
                Span::styled(
                    format!("Tick {}: {}", event.tick, event.description),
                    theme::value(Color::White),
                ),
            ]));
        }
        for gap in live.gaps().iter().rev().take(2) {
            lines.push(Line::from(vec![
                theme::badge(" [GAP] ", theme::SPIKE, Color::Black),
                Span::raw(" "),
                Span::styled(
                    format!(
                        "tick {}: {:.0} ms of {:.0} ms expected",
                        gap.after_tick,
                        gap.actual_nanos as f64 / 1_000_000.0,
                        gap.expected_nanos as f64 / 1_000_000.0
                    ),
                    theme::value(theme::SPIKE),
                ),
            ]));
        }
        if let Some(report) = live.final_report() {
            lines.push(Line::from(vec![
                theme::badge(" [STATUS] ", theme::MUTED, Color::Black),
                Span::raw(" "),
                Span::styled(report.outcome.clone(), theme::value(Color::White)),
            ]));
        }
    }
    if let Some(session) = view.sessions.get(view.selected) {
        lines.push(Line::from(vec![
            theme::badge(" [STATUS] ", theme::MUTED, Color::Black),
            Span::raw(" "),
            Span::styled(session.meta.outcome.clone(), theme::value(Color::White)),
        ]));

        // The stored record repeats what a live window already showed; only
        // show it when there is no live view.
        for event in session
            .meta
            .events
            .iter()
            .take(3)
            .filter(|_| view.live.is_none())
        {
            lines.push(Line::from(vec![
                theme::badge(" [EVENT] ", theme::ACCENT, Color::Black),
                Span::raw(" "),
                Span::styled(
                    format!("Tick {}: {}", event.tick, event.description),
                    theme::value(Color::White),
                ),
            ]));
        }

        if session.meta.dropped_samples > 0 {
            lines.push(Line::from(vec![
                theme::badge(" [DROP] ", theme::WARN, Color::White),
                Span::raw(" "),
                Span::styled(
                    format!(
                        "{} pipeline sample(s) dropped under backpressure",
                        session.meta.dropped_samples
                    ),
                    theme::value(theme::WARN),
                ),
            ]));
        }
    }

    if view.corrupt_chunks_skipped > 0 {
        lines.push(Line::from(vec![
            theme::badge(" [WARN] ", theme::WARN, Color::White),
            Span::raw(" "),
            Span::styled(
                format!(
                    "{} corrupt chunk(s) skipped on disk",
                    view.corrupt_chunks_skipped
                ),
                theme::value(theme::WARN),
            ),
        ]));
    }

    if lines.is_empty() {
        lines.push(Line::from(Span::styled(
            " No anomalous excursions or errors recorded for this session.",
            theme::value(theme::LIVE),
        )));
    }

    frame.render_widget(Paragraph::new(lines).block(block), area);
}
