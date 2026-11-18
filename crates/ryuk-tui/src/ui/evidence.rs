use ratatui::Frame;
use ratatui::layout::Rect;
use ratatui::text::{Line, Span};
use ratatui::widgets::Paragraph;

use ryuk_core::scheduler::{DELAY_BUCKET_LABELS, delay_bucket};

use crate::model::{Focus, LedgerView};
use crate::theme::Theme;

const HISTOGRAM_WIDTH: usize = 14;

pub fn render_latency_histogram(
    frame: &mut Frame<'_>,
    view: &LedgerView,
    area: Rect,
    theme: &Theme,
) {
    let block = theme.panel(
        theme.heading(" Scheduler Wakeup Delay Distribution ", theme.accent()),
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
                    histogram_line(theme, index, *count, share, filled, "")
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
                // Percentile markers name which buckets hold P50 and P99, so
                // the distribution and the KPI card corroborate each other.
                // A live reservoir is approximate by construction, so its
                // markers wait for finalize rather than imply exactness.
                let mark = |index: usize| -> &'static str {
                    let p50 = scheduler.p50_nanos.map(delay_bucket);
                    let p99 = scheduler.p99_nanos.map(delay_bucket);
                    match (p50 == Some(index), p99 == Some(index)) {
                        (true, true) => " P50/P99",
                        (true, false) => " P50",
                        (false, true) => " P99",
                        (false, false) => "",
                    }
                };
                scheduler
                    .histogram
                    .iter()
                    .enumerate()
                    .map(|(index, count)| {
                        let share = *count as f64 / total as f64 * 100.0;
                        let filled = ((*count as f64 / peak as f64) * HISTOGRAM_WIDTH as f64)
                            .round() as usize;
                        histogram_line(theme, index, *count, share, filled, mark(index))
                    })
                    .collect::<Vec<_>>()
            }
            None => vec![Line::from(Span::styled(
                " Scheduler tracing unavailable (requires eBPF privileges)",
                theme.muted_style(),
            ))],
        },
    };

    frame.render_widget(Paragraph::new(lines).block(block), area);
}

fn histogram_line(
    theme: &Theme,
    index: usize,
    count: u64,
    share: f64,
    filled: usize,
    mark: &str,
) -> Line<'static> {
    let color = match index {
        index if index >= 4 => theme.loss(),
        3 => theme.caveat(),
        _ => theme.accent(),
    };
    Line::from(vec![
        Span::styled(
            format!("{:<9} ", DELAY_BUCKET_LABELS[index]),
            theme.muted_style(),
        ),
        Span::styled("█".repeat(filled), theme.value(color)),
        Span::styled(
            "░".repeat(HISTOGRAM_WIDTH.saturating_sub(filled)),
            ratatui::style::Style::default().fg(theme.border_inactive()),
        ),
        Span::styled(format!(" {share:>5.1}% "), theme.value(theme.white())),
        Span::styled(format!("({count})"), theme.muted_style()),
        Span::styled(mark.to_string(), theme.value(theme.caveat())),
    ])
}

pub fn render_evidence_ledger(frame: &mut Frame<'_>, view: &LedgerView, area: Rect, theme: &Theme) {
    let block = theme.panel(
        theme.heading(" Evidence & Anomaly Ledger ", theme.caveat()),
        view.focus == Focus::Evidence,
    );

    let mut lines = Vec::new();
    // A live session's evidence comes from the stream, because its store
    // holds nothing yet: the record is written at finalize.
    if let Some(live) = view.live.as_ref() {
        for event in live.events().iter().rev().take(3) {
            lines.push(Line::from(vec![
                theme.badge(" [EVENT] ", theme.accent(), theme.black()),
                Span::raw(" "),
                Span::styled(
                    format!("Tick {}: {}", event.tick, event.description),
                    theme.value(theme.white()),
                ),
            ]));
        }
        for gap in live.gaps().iter().rev().take(2) {
            lines.push(Line::from(vec![
                theme.badge(" [GAP] ", theme.caveat(), theme.black()),
                Span::raw(" "),
                Span::styled(
                    format!(
                        "tick {}: {:.0} ms of {:.0} ms expected",
                        gap.after_tick,
                        gap.actual_nanos as f64 / 1_000_000.0,
                        gap.expected_nanos as f64 / 1_000_000.0
                    ),
                    theme.value(theme.caveat()),
                ),
            ]));
        }
        if let Some(report) = live.final_report() {
            lines.push(Line::from(vec![
                theme.badge(" [STATUS] ", theme.muted(), theme.black()),
                Span::raw(" "),
                Span::styled(report.outcome.clone(), theme.value(theme.white())),
            ]));
        }
    }
    if let Some(session) = view.sessions.get(view.selected) {
        lines.push(Line::from(vec![
            theme.badge(" [STATUS] ", theme.muted(), theme.black()),
            Span::raw(" "),
            Span::styled(session.meta.outcome.clone(), theme.value(theme.white())),
        ]));

        // A partial filter changes what the wakeup numbers mean, so the
        // ledger states it next to the outcome. Caveat, not loss: the
        // numbers are real, they just do not cover every thread. This reads
        // the displayed summary, not the session record, so the ledger can
        // never describe different numbers than the cards beside it.
        if let Some(reason) = view
            .scheduler
            .as_ref()
            .and_then(|summary| summary.coverage)
            .as_ref()
            .and_then(ryuk_core::scheduler::SchedulerCoverage::limitation)
        {
            lines.push(Line::from(vec![
                theme.badge(" [LIMIT] ", theme.caveat(), theme.black()),
                Span::raw(" "),
                Span::styled(
                    "scheduler coverage incomplete".to_string(),
                    theme.value(theme.caveat()),
                ),
            ]));
            lines.push(Line::from(Span::styled(
                format!("  {reason}"),
                theme.muted_style(),
            )));
        }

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
                theme.badge(" [EVENT] ", theme.accent(), theme.black()),
                Span::raw(" "),
                Span::styled(
                    format!("Tick {}: {}", event.tick, event.description),
                    theme.value(theme.white()),
                ),
            ]));
        }

        // Preserved ranges say which stretches of history retention
        // keeps whole. They are evidence about the run, not decoration:
        // the reason travels with the range so it can be read here.
        for range in session.meta.evidence_ranges.iter().take(2) {
            lines.push(Line::from(vec![
                theme.badge(" [EVIDENCE] ", theme.memory(), theme.black()),
                Span::raw(" "),
                Span::styled(
                    format!(
                        "{} {:.1}s–{:.1}s: {}",
                        range.name, range.start_offset_secs, range.end_offset_secs, range.reason
                    ),
                    theme.value(theme.white()),
                ),
            ]));
        }

        // Notes are what someone learned, pinned to where they learned
        // it. Stored chronologically, rendered that way.
        for note in session.meta.notes.iter().take(3) {
            lines.push(Line::from(vec![
                theme.badge(" [NOTE] ", theme.white(), theme.black()),
                Span::raw(" "),
                Span::styled(
                    format!(
                        "{} {}",
                        note_when(&note.start_offset_secs, &note.end_offset_secs),
                        note_text(note)
                    ),
                    theme.value(theme.white()),
                ),
            ]));
        }
        if session.meta.notes.len() > 3 {
            lines.push(Line::from(Span::styled(
                format!(
                    "  …and {} more (n jumps between them)",
                    session.meta.notes.len() - 3
                ),
                theme.muted_style(),
            )));
        }

        if session.meta.dropped_samples > 0 {
            lines.push(Line::from(vec![
                theme.badge(" [DROP] ", theme.loss(), theme.white()),
                Span::raw(" "),
                Span::styled(
                    format!(
                        "{} pipeline sample(s) dropped under backpressure",
                        session.meta.dropped_samples
                    ),
                    theme.value(theme.loss()),
                ),
            ]));
        }
    }

    if view.corrupt_chunks_skipped > 0 {
        lines.push(Line::from(vec![
            theme.badge(" [WARN] ", theme.loss(), theme.white()),
            Span::raw(" "),
            Span::styled(
                format!(
                    "{} corrupt chunk(s) skipped on disk",
                    view.corrupt_chunks_skipped
                ),
                theme.value(theme.loss()),
            ),
        ]));
    }

    // Scheduler threads, by evidence. Threads with neither data nor a
    // maximum delay do not earn a row — naming zero-wakeup threads would
    // claim coverage the source never attested.
    if let Some(scheduler) = view.scheduler.as_ref()
        && !scheduler.threads.is_empty()
    {
        for thread in scheduler.threads.iter().take(6) {
            let max = thread
                .max_nanos
                .map(|nanos| format!("{:.2}ms", nanos as f64 / 1_000_000.0))
                .unwrap_or_else(|| "—".to_string());
            lines.push(Line::from(vec![
                theme.badge(" [THREAD] ", theme.muted(), theme.black()),
                Span::raw(" "),
                Span::styled(
                    format!(
                        "tid {} · {} paired · {} max",
                        thread.tid, thread.paired_delays, max
                    ),
                    theme.value(theme.white()),
                ),
            ]));
        }
    }
    if lines.is_empty() {
        lines.push(Line::from(Span::styled(
            " No anomalous excursions or errors recorded for this session.",
            theme.value(theme.live()),
        )));
    }

    frame.render_widget(Paragraph::new(lines).block(block), area);
}

/// `42.3` renders as `00:42.3`: the same coordinate shape the CLI uses,
/// so a note pinned here reads identically in `ryuk note --list`.
fn note_offset(total_secs: f64) -> String {
    let total_secs = total_secs.max(0.0);
    let minutes = (total_secs / 60.0).floor() as u64;
    let seconds = total_secs - minutes as f64 * 60.0;
    format!("{minutes:02}:{seconds:04.1}")
}

fn note_when(start_secs: &f64, end_secs: &Option<f64>) -> String {
    match end_secs {
        Some(end) if *end > *start_secs => {
            format!("{}→{}", note_offset(*start_secs), note_offset(*end))
        }
        _ => note_offset(*start_secs),
    }
}

fn note_text(note: &ryuk_storage::SessionNote) -> String {
    match note.label.as_deref() {
        Some(label) => format!("{label} — {}", note.text),
        None => note.text.clone(),
    }
}
