use ratatui::Frame;
use ratatui::layout::{Constraint, Direction, Layout, Rect};
use ratatui::style::Color;
use ratatui::text::{Line, Span};
use ratatui::widgets::{Paragraph, Sparkline};

use ryuk_core::time::fmt_latency;

use crate::format::mib;
use crate::live::LiveSession;
use crate::model::LedgerView;
use crate::theme::Theme;

pub fn render_kpis(frame: &mut Frame<'_>, view: &LedgerView, area: Rect, theme: &Theme) {
    let cards = Layout::default()
        .direction(Direction::Horizontal)
        .constraints([
            Constraint::Ratio(1, 4),
            Constraint::Ratio(1, 4),
            Constraint::Ratio(1, 4),
            Constraint::Ratio(1, 4),
        ])
        .split(area);

    let live = view.live.is_some();
    let stored = if live { "LIVE" } else { "STORED" };
    render_kpi_card(frame, cards[0], cpu_card(view, stored), theme.cpu(), theme);
    render_kpi_card(
        frame,
        cards[1],
        memory_card(view, stored),
        theme.memory(),
        theme,
    );
    render_kpi_card(frame, cards[2], scheduler_card(view), theme.accent(), theme);
    render_kpi_card(frame, cards[3], io_card(view, stored), theme.live(), theme);
}

struct KpiCard {
    title: &'static str,
    status: &'static str,
    primary: String,
    secondary: String,
    spark: Vec<u64>,
}

fn cpu_card(view: &LedgerView, status: &'static str) -> KpiCard {
    let primary = view
        .summary
        .cpu
        .and_then(|cpu| cpu.mean_percent)
        .map_or_else(|| "0.0%".to_string(), |value| format!("{value:.1}%"));
    let peak = view
        .summary
        .cpu
        .and_then(|cpu| cpu.peak_percent)
        .unwrap_or(0.0);
    KpiCard {
        title: "CPU",
        status,
        primary,
        secondary: format!("Peak: {peak:.1}%"),
        spark: view
            .points
            .iter()
            .map(|point| point.cpu_percent.unwrap_or(0.0) as u64)
            .collect(),
    }
}

fn memory_card(view: &LedgerView, status: &'static str) -> KpiCard {
    let primary = view.summary.memory.rss.map_or_else(
        || "0 MiB".to_string(),
        |rss| format!("{:.1} MiB", mib(rss.last_bytes)),
    );
    let drift = view
        .summary
        .memory
        .rss
        .and_then(|rss| rss.growth_percent)
        .map_or_else(|| "0.0%".to_string(), |growth| format!("{growth:+.1}%"));
    KpiCard {
        title: "RSS",
        status,
        primary,
        secondary: format!("Drift: {drift}"),
        spark: view
            .points
            .iter()
            .map(|point| point.rss_bytes.unwrap_or(0) / 1_048_576)
            .collect(),
    }
}

/// A session's wakeup-delay numbers, from whichever source has them.
struct Delays {
    p50_nanos: Option<u64>,
    p99_nanos: Option<u64>,
    histogram: Vec<u64>,
    /// The figures come from a sliding reservoir rather than the full run,
    /// so they are estimates and are marked as such.
    approximate: bool,
}

fn scheduler_card(view: &LedgerView) -> KpiCard {
    // A live session has no stored summary yet, so the live snapshot is the
    // only source. Absent data stays absent: no pairing yet is not zero
    // delay, so this shows "—" rather than a fabricated "0 µs".
    let delays = match (
        &view.scheduler,
        view.live.as_ref().and_then(LiveSession::scheduler),
    ) {
        (Some(summary), _) => Delays {
            p50_nanos: summary.p50_nanos,
            p99_nanos: summary.p99_nanos,
            histogram: summary.histogram.to_vec(),
            approximate: false,
        },
        (None, Some(snapshot)) => Delays {
            p50_nanos: snapshot.p50_nanos,
            p99_nanos: snapshot.p99_nanos,
            histogram: snapshot.buckets.to_vec(),
            approximate: true,
        },
        (None, None) => Delays {
            p50_nanos: None,
            p99_nanos: None,
            histogram: Vec::new(),
            approximate: false,
        },
    };
    // Value formatting is shared with the CLI: the same latency must read
    // the same in a report and in a card. Only the absence is local — a
    // dash, because a fixed-width card has no room for a reason.
    let format = |nanos: Option<u64>| match nanos {
        None => "\u{2014}".to_string(),
        Some(nanos) => fmt_latency(nanos),
    };
    // The `≈` is the whole point: a viewer must not read a live P99 as the
    // final one.
    let mark = if delays.approximate { "≈" } else { "" };
    KpiCard {
        title: "LATENCY",
        status: if view.scheduler.is_some() {
            "STORED"
        } else if view
            .live
            .as_ref()
            .and_then(LiveSession::scheduler)
            .is_some()
        {
            "LIVE"
        } else {
            "NO DATA"
        },
        primary: format!("{mark}P50: {}", format(delays.p50_nanos)),
        secondary: format!("{mark}P99: {}", format(delays.p99_nanos)),
        spark: delays.histogram,
    }
}

fn io_card(view: &LedgerView, status: &'static str) -> KpiCard {
    let (read_rate, write_rate) = view
        .summary
        .io
        .map(|io| {
            (
                io.read_bytes.bytes_per_second.unwrap_or(0.0),
                io.write_bytes.bytes_per_second.unwrap_or(0.0),
            )
        })
        .unwrap_or((0.0, 0.0));
    KpiCard {
        title: "I/O",
        status,
        primary: format!("{:.0}K/s", (read_rate + write_rate) / 1024.0),
        secondary: format!("R:{:.0}K W:{:.0}K", read_rate / 1024.0, write_rate / 1024.0),
        spark: Vec::new(),
    }
}

fn render_kpi_card(frame: &mut Frame<'_>, area: Rect, card: KpiCard, color: Color, theme: &Theme) {
    let block = theme.panel(
        theme.heading(
            &format!(" {} [{}] ", card.title, card.status),
            theme.muted(),
        ),
        false,
    );
    let inner = block.inner(area);
    frame.render_widget(block, area);

    let parts = Layout::default()
        .direction(Direction::Horizontal)
        .constraints([Constraint::Percentage(55), Constraint::Percentage(45)])
        .split(inner);

    let text = vec![
        Line::from(Span::styled(card.primary, theme.value(color))),
        Line::from(Span::styled(card.secondary, theme.muted_style())),
    ];
    frame.render_widget(Paragraph::new(text), parts[0]);

    if !card.spark.is_empty() {
        frame.render_widget(
            Sparkline::default()
                .data(&card.spark)
                .style(theme.value(color)),
            parts[1],
        );
    }
}
