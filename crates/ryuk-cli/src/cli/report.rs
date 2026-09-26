use std::process::ExitCode;

use ryuk_analysis::summarize_range;
use ryuk_collect::clock_ticks_per_second;
use ryuk_core::time::MonotonicTimestamp;
use ryuk_storage::SessionMeta;
use usage::{Args, RunWith};

use super::store::select_single;
use super::{EXIT_OK, EXIT_RUN_FAILED, EXIT_USAGE};
use crate::settings::Settings;
use crate::ui;

#[derive(Args, Debug)]
pub struct Report {
    #[usage(long, setting = "store")]
    pub store: Option<String>,

    #[usage(value_name = "PID")]
    pub target: Option<super::TargetSpec>,

    #[usage(long)]
    pub session: Option<u64>,
}

impl<'a> RunWith<&'a Settings> for Report {
    type Output = ExitCode;

    fn run_with(self, settings: &'a Settings) -> Self::Output {
        run(self, settings)
    }
}

fn run(args: Report, settings: &Settings) -> ExitCode {
    let selected = match select_single(
        args.store.as_deref().or(settings.store.as_deref()),
        args.target,
        args.session,
    ) {
        Ok(selected) => selected,
        Err(error) => {
            eprintln!("ryuk: {error}");
            return ExitCode::from(EXIT_USAGE);
        }
    };
    let path = selected.path;
    let store = selected.store;
    let session = selected.session;
    let (Some(start), Some(end)) = (session.monotonic_start_nanos, session.monotonic_end_nanos)
    else {
        eprintln!(
            "ryuk: session {} has no monotonic anchors; historical range unavailable",
            session.id
        );
        return ExitCode::from(EXIT_RUN_FAILED);
    };
    let analysis = match summarize_range(
        &store,
        MonotonicTimestamp::from_nanos(start),
        MonotonicTimestamp::from_nanos(end),
        clock_ticks_per_second(),
    ) {
        Ok(analysis) => analysis,
        Err(error) => {
            eprintln!("ryuk: cannot read historical range: {error}");
            return ExitCode::from(EXIT_RUN_FAILED);
        }
    };
    print_report(
        &path,
        &session,
        &analysis.summary,
        analysis.corrupt_chunks_skipped,
    );
    ExitCode::from(EXIT_OK)
}

/// Width of the horizontal rules bracketing the dossier.
const RULE: usize = 78;

fn print_report(
    path: &str,
    session: &SessionMeta,
    summary: &ryuk_analysis::WindowSummary,
    corrupt: u64,
) {
    let hz = clock_ticks_per_second() as f64;
    let store = ui::home_relative(std::path::Path::new(path));

    println!(
        "{}",
        ui::paint(
            ui::Style::Emphasis,
            "RYUK REPORT — Process Performance Dossier"
        )
    );
    println!("{}", ui::rule(RULE));

    // The span is derived from the two wall anchors, not from the sample
    // count, so a run with gaps does not claim a duration it did not cover.
    let span = session
        .wall_end_secs
        .saturating_sub(session.wall_start_secs);
    let mut lines = Vec::new();
    lines.push(ui::field(
        "Target",
        8,
        &format!(
            "{} ({})  •  session #{}  •  kernel start tick {}",
            session.pid, session.comm, session.id, session.process_start_time
        ),
        ui::Style::Identity,
    ));
    lines.push(ui::field(
        "Span",
        8,
        &format!(
            "{} ({} samples)  •  {}",
            ui::fmt_duration(std::time::Duration::from_secs(span)),
            summary.samples,
            ui::fmt_civil_time(session.wall_start_secs)
        ),
        ui::Style::Emphasis,
    ));
    lines.push(ui::field("Store", 8, &store, ui::Style::Muted));
    // Provenance is not decoration. A reader has to know whether the numbers
    // came from procfs counters or from an eBPF source before trusting them
    // (AGENTS.md §18).
    lines.push(ui::field(
        "Source",
        8,
        "procfs cumulative counters; scheduler summary persisted",
        ui::Style::Muted,
    ));
    for line in &lines {
        println!("{line}");
    }

    println!("\n{}", ui::section("CPU Utilization"));
    match summary.cpu {
        Some(cpu) => {
            // Ticks are the raw counter; seconds is what a person reads, and
            // the two together let a reader check the conversion.
            let seconds = cpu.ticks as f64 / hz;
            println!(
                "  {}  {}",
                ui::paint(ui::Style::Muted, "Mean "),
                percent(cpu.mean_percent)
            );
            println!(
                "  {}  {}",
                ui::paint(ui::Style::Muted, "Peak "),
                percent(cpu.peak_percent)
            );
            println!(
                "  {}  {}",
                ui::paint(ui::Style::Muted, "Total"),
                ui::paint(
                    ui::Style::Emphasis,
                    &format!(
                        "{} ticks (~{} user+kernel)",
                        cpu.ticks,
                        ui::fmt_duration(std::time::Duration::from_secs_f64(seconds))
                    )
                )
            );
        }
        None => println!(
            "  {}",
            ui::unavailable("not collected, or no usable interval")
        ),
    }

    println!("\n{}", ui::section("Memory Dynamics"));
    print_memory("RSS", summary.memory.rss);
    print_memory("PSS", summary.memory.pss);

    println!("\n{}", ui::section("Scheduler & Latency"));
    match summary.context_switches {
        Some(ctxsw) => println!(
            "  {}  {} ({} peak)  (context-switch proxy, not wakeups)",
            ui::paint(ui::Style::Muted, "Ctx switch"),
            rate(ctxsw.mean_per_second),
            ctxsw.peak_interval
        ),
        None => println!(
            "  {}",
            ui::unavailable("not collected, or no usable interval")
        ),
    }
    match &session.scheduler {
        Some(scheduler) => {
            println!(
                "  {}  {} wakeups ({} paired, {} unpaired)",
                ui::paint(ui::Style::Muted, "Wakeups"),
                ui::paint(ui::Style::Identity, &scheduler.wakeups.to_string()),
                scheduler.paired_delays,
                scheduler.unpaired
            );
            println!(
                "  {}  {}   {}",
                ui::paint(ui::Style::Muted, "Delay"),
                latency(scheduler.p50_nanos, "P50"),
                latency(scheduler.p99_nanos, "P99")
            );
            if scheduler.lost_events > 0 {
                // Loss changes what every total above means, so it is stated
                // where the totals are, not buried.
                println!(
                    "  {}  {}",
                    ui::paint(ui::Style::Muted, "Lost"),
                    ui::paint(
                        ui::Style::Loss,
                        &format!(
                            "{} event(s) — totals below this point are lower bounds",
                            scheduler.lost_events
                        )
                    )
                );
            }
        }
        None => println!(
            "  {}  eBPF unavailable (no scheduler source attached)",
            ui::paint(ui::Style::Muted, "Wakeups")
        ),
    }

    println!("\n{}", ui::section("Telemetry Integrity"));
    // A drop count alone does not say how much was lost; the ratio does, and
    // the count is what makes it actionable.
    let collected = summary.samples + session.dropped_samples;
    if session.dropped_samples == 0 {
        println!(
            "  {}  {}",
            ui::paint(ui::Style::Muted, "Pipeline"),
            ui::paint(ui::Style::Good, "100% (0 drops under backpressure)")
        );
    } else {
        let kept = if collected == 0 {
            0.0
        } else {
            summary.samples as f64 / collected as f64 * 100.0
        };
        println!(
            "  {}  {}",
            ui::paint(ui::Style::Muted, "Pipeline"),
            ui::paint(
                ui::Style::Caveat,
                &format!(
                    "{kept:.1}% ({} of {collected} observation(s) dropped under backpressure)",
                    session.dropped_samples
                )
            )
        );
    }
    if corrupt > 0 {
        println!(
            "  {}  {}",
            ui::paint(ui::Style::Muted, "Storage"),
            ui::paint(
                ui::Style::Loss,
                &format!("{corrupt} corrupt chunk(s) skipped; history is incomplete")
            )
        );
    } else {
        println!(
            "  {}  {}",
            ui::paint(ui::Style::Muted, "Storage"),
            ui::paint(ui::Style::Good, "clean (0 corrupt chunks skipped)")
        );
    }
    println!("{}", ui::rule(RULE));
}

fn print_memory(name: &str, metric: Option<ryuk_analysis::MemoryMetric>) {
    let label = ui::paint(ui::Style::Muted, &format!("{name:<4}"));
    let Some(metric) = metric else {
        println!("  {label}  {}", ui::unavailable("not collected"));
        return;
    };
    println!(
        "  {label}  {}   peak {}   growth {}",
        ui::paint(ui::Style::Memory, &ui::fmt_bytes(metric.last_bytes)),
        ui::paint(ui::Style::Memory, &ui::fmt_bytes(metric.peak_bytes)),
        ui::paint(
            ui::Style::Muted,
            &ui::fmt_growth(metric.growth_percent, metric.growth_bytes)
        )
    );
}

/// A percentage, or an honest absence.
///
/// `0.00%` and "never measured" are different facts, so an unmeasured mean
/// does not become a zero.
fn percent(value: Option<f64>) -> String {
    match value {
        Some(value) => ui::paint(ui::Style::Identity, &format!("{value:.2}%")),
        None => ui::paint(ui::Style::Muted, "unavailable"),
    }
}

fn rate(value: Option<f64>) -> String {
    match value {
        Some(value) => ui::paint(ui::Style::Identity, &format!("{value:.1}/s")),
        None => ui::paint(ui::Style::Muted, "unavailable"),
    }
}

/// A latency in the largest unit that keeps it readable: `840µs`, `4.20ms`.
fn latency(nanos: Option<u64>, label: &str) -> String {
    let Some(nanos) = nanos else {
        return ui::paint(ui::Style::Muted, &format!("{label} unavailable"));
    };
    let text = if nanos < 1_000 {
        format!("{nanos}ns")
    } else if nanos < 1_000_000 {
        format!("{}µs", nanos / 1_000)
    } else {
        format!("{:.2}ms", nanos as f64 / 1_000_000.0)
    };
    ui::paint(ui::Style::Identity, &format!("{label} {text}"))
}
