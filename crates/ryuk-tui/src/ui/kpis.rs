use ratatui::Frame;
use ratatui::layout::{Constraint, Direction, Layout, Rect};
use ratatui::style::Color;
use ratatui::text::{Line, Span};
use ratatui::widgets::{Paragraph, Sparkline};

use crate::format::mib;
use crate::model::LedgerView;
use crate::theme;

pub fn render_kpis(frame: &mut Frame<'_>, view: &LedgerView, area: Rect) {
    let cards = Layout::default()
        .direction(Direction::Horizontal)
        .constraints([
            Constraint::Ratio(1, 4),
            Constraint::Ratio(1, 4),
            Constraint::Ratio(1, 4),
            Constraint::Ratio(1, 4),
        ])
        .split(area);

    render_kpi_card(frame, cards[0], cpu_card(view), theme::CPU);
    render_kpi_card(frame, cards[1], memory_card(view), theme::RSS);
    render_kpi_card(frame, cards[2], scheduler_card(view), theme::ACCENT);
    render_kpi_card(frame, cards[3], io_card(view), theme::LIVE);
}

struct KpiCard {
    title: &'static str,
    primary: String,
    secondary: String,
    spark: Vec<u64>,
}

fn cpu_card(view: &LedgerView) -> KpiCard {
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
        title: "CPU UTILIZATION",
        primary,
        secondary: format!("Peak: {peak:.1}%"),
        spark: view
            .points
            .iter()
            .map(|point| point.cpu_percent.unwrap_or(0.0) as u64)
            .collect(),
    }
}

fn memory_card(view: &LedgerView) -> KpiCard {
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
        title: "RESIDENT MEM (RSS)",
        primary,
        secondary: format!("Drift: {drift}"),
        spark: view
            .points
            .iter()
            .map(|point| point.rss_bytes.unwrap_or(0) / 1_048_576)
            .collect(),
    }
}

fn scheduler_card(view: &LedgerView) -> KpiCard {
    let scheduler = view.scheduler.as_ref();
    let p50 = scheduler.and_then(|summary| summary.p50_nanos).map_or_else(
        || "0 μs".to_string(),
        |nanos| format!("{} μs", nanos / 1_000),
    );
    let p99 = scheduler.and_then(|summary| summary.p99_nanos).map_or_else(
        || "0 ms".to_string(),
        |nanos| format!("{:.1} ms", nanos as f64 / 1_000_000.0),
    );
    KpiCard {
        title: "WAKEUP DELAYS",
        primary: format!("P50: {p50}"),
        secondary: format!("P99: {p99}"),
        spark: scheduler
            .map(|summary| summary.histogram.to_vec())
            .unwrap_or_default(),
    }
}

fn io_card(view: &LedgerView) -> KpiCard {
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
        title: "I/O THROUGHPUT",
        primary: format!("{:.0}K/s", (read_rate + write_rate) / 1024.0),
        secondary: format!("R:{:.0}K W:{:.0}K", read_rate / 1024.0, write_rate / 1024.0),
        spark: Vec::new(),
    }
}

fn render_kpi_card(frame: &mut Frame<'_>, area: Rect, card: KpiCard, color: Color) {
    let block = theme::panel(
        theme::heading(&format!(" {} ", card.title), theme::MUTED),
        false,
    );
    let inner = block.inner(area);
    frame.render_widget(block, area);

    let parts = Layout::default()
        .direction(Direction::Horizontal)
        .constraints([Constraint::Percentage(55), Constraint::Percentage(45)])
        .split(inner);

    let text = vec![
        Line::from(Span::styled(card.primary, theme::value(color))),
        Line::from(Span::styled(card.secondary, theme::muted())),
    ];
    frame.render_widget(Paragraph::new(text), parts[0]);

    if !card.spark.is_empty() {
        frame.render_widget(
            Sparkline::default()
                .data(&card.spark)
                .style(ratatui::style::Style::default().fg(color)),
            parts[1],
        );
    }
}
