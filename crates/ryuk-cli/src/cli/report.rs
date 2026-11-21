use std::process::ExitCode;

use ryuk_analysis::summarize_range;
use ryuk_core::time::MonotonicTimestamp;
use ryuk_storage::SessionMeta;
use usage::{Args, RunWith};

use super::store::select_single_ref;
use super::{EXIT_OK, EXIT_RUN_FAILED, EXIT_USAGE};
use crate::settings::Settings;
use crate::ui;
use ryuk_core::time::fmt_latency;

#[derive(Args, Debug)]
pub struct Report {
    #[usage(long, setting = "store")]
    pub store: Option<String>,

    /// Run reference: `latest`, `session:142`, a bare session id,
    /// `program:my-server`, `program:my-server@v2.3.0`, `tag:known-good`,
    /// `experiment:parser-refactor`, or `name:"the good one"`. A bare
    /// number that matches no session id falls back to the newest run for
    /// that PID, preserving the old positional.
    #[usage(value_name = "RUN")]
    pub run: Option<String>,

    /// Deprecated alias for `--run session:<id>`. Kept so scripts that
    /// selected by id keep working.
    #[usage(long)]
    pub session: Option<u64>,

    /// Machine-readable JSON instead of the dossier.
    #[usage(long)]
    pub json: bool,
}

impl<'a> RunWith<&'a Settings> for Report {
    type Output = ExitCode;

    fn run_with(self, settings: &'a Settings) -> Self::Output {
        run(self, settings)
    }
}

fn run(args: Report, settings: &Settings) -> ExitCode {
    // `--session 142` and `--run session:142` are the same run; a caller
    // that passes both must mean the same one twice, not two different
    // selections silently resolved to one.
    if let (Some(id), Some(run)) = (args.session, args.run.as_deref())
        && run.trim() != id.to_string()
        && run.trim() != format!("session:{id}")
    {
        eprintln!("ryuk: --session and --run name different runs; pass one");
        return ExitCode::from(EXIT_USAGE);
    }
    let reference = args
        .run
        .or_else(|| args.session.map(|id| format!("session:{id}")));
    // A live session is not a finalized record: it has no range to read and
    // no final outcome. Report what is knowable (identity, observer, live
    // socket) and say so rather than fabricating numbers.
    if reference.as_deref() == Some("live") {
        if args.json {
            // A live observer has no finalized range to serialize, and
            // silently printing the human dossier would break a machine
            // consumer (§36.4). Fail loudly instead of inventing a JSON
            // shape for data that does not exist yet.
            eprintln!(
                "ryuk: `report live --json` is unavailable — no finalized range exists; \
                 wait for finalization or use `ryuk export live`"
            );
            return ExitCode::from(EXIT_USAGE);
        }
        let paths = ryuk_storage::StoragePaths::from_environment();
        let trackers = ryuk_storage::read_trackers(&paths);
        let alive: Vec<_> = trackers
            .into_iter()
            .filter(|tracker| {
                rustix::process::Pid::from_raw(tracker.observer_pid)
                    .is_some_and(|pid| rustix::process::test_kill_process(pid).is_ok())
            })
            .collect();
        // helper may not exist; keep simple:
        if alive.is_empty() {
            eprintln!("ryuk: no active observer: nothing to report as `live`");
            return ExitCode::from(EXIT_USAGE);
        }
        println!(
            "{}",
            ui::paint(ui::Style::Emphasis, "RYUK REPORT — LIVE SESSION")
        );
        println!("{}", ui::rule(78));
        for tracker in alive {
            println!(
                "{}",
                ui::field(
                    "PID",
                    8,
                    &tracker.target_pid.to_string(),
                    ui::Style::Identity
                )
            );
            println!(
                "{}",
                ui::field("Comm", 8, &tracker.comm, ui::Style::Identity)
            );
            println!(
                "{}",
                ui::field(
                    "Observer",
                    8,
                    &tracker.observer_pid.to_string(),
                    ui::Style::Identity
                )
            );
            if let Some(live) = tracker.identity.program_version.as_ref() {
                println!(
                    "{}",
                    ui::field(
                        "Version",
                        8,
                        &format!("{} ({})", live.value, live.source.label()),
                        ui::Style::Emphasis
                    )
                );
            }
            println!(
                "{}",
                ui::field("Run", 8, &tracker.identity.label(), ui::Style::Identity)
            );
            println!(
                "{}",
                ui::field(
                    "Attached",
                    8,
                    &ui::fmt_relative_from(tracker.started_at, ui::unix_secs_now()),
                    ui::Style::Muted
                )
            );
            println!(
                "{}",
                ui::field(
                    "Status",
                    8,
                    &ui::paint(ui::Style::Caveat, "live — finalize (detach) before metrics"),
                    ui::Style::Caveat
                )
            );
            println!(
                "{}",
                ui::field(
                    "Store",
                    8,
                    &ui::home_relative(&tracker.session_file),
                    ui::Style::Muted
                )
            );
            if let Some(socket) = tracker.live_socket {
                println!(
                    "{}",
                    ui::field("Socket", 8, &ui::home_relative(&socket), ui::Style::Muted)
                );
            }
        }
        return ExitCode::from(EXIT_OK);
    }
    let selected = match select_single_ref(
        args.store.as_deref().or(settings.store.as_deref()),
        reference.as_deref(),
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
    let Some(hz) = session.recording_hz() else {
        eprintln!(
            "ryuk: session {} did not record its clock rate; CPU evidence unavailable",
            session.id
        );
        return ExitCode::from(EXIT_RUN_FAILED);
    };
    let analysis = match summarize_range(
        &store,
        MonotonicTimestamp::from_nanos(start),
        MonotonicTimestamp::from_nanos(end),
        hz,
    ) {
        Ok(analysis) => analysis,
        Err(error) => {
            eprintln!("ryuk: cannot read historical range: {error}");
            return ExitCode::from(EXIT_RUN_FAILED);
        }
    };
    if args.json {
        print_report_json(
            &path,
            &session,
            &analysis.summary,
            analysis.corrupt_chunks_skipped,
        );
    } else {
        print_report(
            &path,
            &session,
            &analysis.summary,
            analysis.corrupt_chunks_skipped,
            hz,
        );
    }
    ExitCode::from(EXIT_OK)
}

/// Machine-readable counterpart to [`print_report`]. Absent data is `null`.
fn print_report_json(
    path: &str,
    session: &SessionMeta,
    summary: &ryuk_analysis::WindowSummary,
    corrupt: u64,
) {
    let output = serde_json::json!({
        "format_version": 1,
        "store": path,
        "session": session,
        "summary": summary,
        "corrupt_chunks_skipped": corrupt,
    });
    println!(
        "{}",
        serde_json::to_string(&output).expect("report json is always serializable")
    );
}

/// Width of the horizontal rules bracketing the dossier.
const RULE: usize = 78;

fn print_report(
    path: &str,
    session: &SessionMeta,
    summary: &ryuk_analysis::WindowSummary,
    corrupt: u64,
    hz: u64,
) {
    let hz = hz as f64;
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
            "{} ({} samples)  •  {} → {}",
            ui::fmt_duration(std::time::Duration::from_secs(span)),
            summary.samples,
            ui::fmt_civil_time(session.wall_start_secs),
            ui::fmt_civil_time(session.wall_end_secs)
        ),
        ui::Style::Emphasis,
    ));
    // How the run ended is part of the session's identity as evidence: a
    // run whose target exited mid-way reads differently from one observed
    // for its full duration, and the report must not leave that implicit.
    lines.push(ui::field(
        "Outcome",
        8,
        &session.outcome,
        ui::Style::Emphasis,
    ));
    lines.push(ui::field("Store", 8, &store, ui::Style::Muted));
    // Run identity: what was measured as a logical workload, not the process
    // instance that happened to execute. Pre-identity records read as
    // unknown rather than inventing a program name.
    lines.push(ui::field("Run", 8, &session.label(), ui::Style::Identity));
    if let Some(version) = session
        .identity
        .program_version
        .as_ref()
        .map(|version| version.value.trim())
        .filter(|version| !version.is_empty())
    {
        let source = session
            .identity
            .program_version
            .as_ref()
            .map(|version| version.source.label())
            .unwrap_or("unknown");
        lines.push(ui::field(
            "Version",
            8,
            &format!("{version} ({source})"),
            ui::Style::Emphasis,
        ));
    }
    if !session.identity.tags.is_empty() {
        lines.push(ui::field(
            "Tags",
            8,
            &session.identity.tags.display(),
            ui::Style::Emphasis,
        ));
    }
    if let Some(experiment) = session
        .identity
        .experiment
        .as_ref()
        .map(|experiment| experiment.value.trim())
        .filter(|experiment| !experiment.is_empty())
    {
        lines.push(ui::field("Experiment", 8, experiment, ui::Style::Emphasis));
    }
    // Environment: what the numbers were measured under. A comparison is
    // only as trustworthy as the contexts match, so the kernel, the
    // repository state, and the capturing ryuk are stated outright — and a
    // record that predates environment capture says it knows nothing
    // rather than implying "same machine".
    let environment = &session.environment;
    if environment.is_empty() {
        lines.push(ui::field(
            "Environment",
            11,
            &ui::unavailable("pre-environment record; capture context unknown"),
            ui::Style::Muted,
        ));
    } else {
        let mut context = Vec::new();
        if let Some(kernel) = environment.kernel_release.as_deref() {
            context.push(format!("kernel {kernel}"));
        }
        if let Some(ms) = environment.interval_ms {
            context.push(format!(
                "every {}",
                ui::fmt_duration(std::time::Duration::from_millis(ms))
            ));
        }
        if let Some(launcher) = environment.launcher.as_deref() {
            context.push(format!("via {launcher}"));
        }
        if let Some(ryuk) = environment.ryuk_version.as_deref() {
            context.push(format!("ryuk {ryuk}"));
        }
        lines.push(ui::field(
            "Environment",
            11,
            &context.join(" · "),
            ui::Style::Muted,
        ));
        if environment.git_commit.is_some() {
            let mut git = environment.short_commit().unwrap_or("?").to_string();
            match environment.git_branch.as_deref() {
                Some(branch) => git.push_str(&format!(" ({branch})")),
                None => git.push_str(" (detached)"),
            }
            match environment.git_clean {
                Some(true) => git.push_str(", clean"),
                Some(false) => git.push_str(", dirty"),
                None => {}
            }
            lines.push(ui::field("Git", 11, &git, ui::Style::Muted));
        }
    }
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
            // A partial filter changes what the percentiles above mean, so
            // it is stated where they are. Caveat, not loss: the numbers are
            // real, they just do not cover every thread.
            if let Some(reason) = scheduler_limitation(scheduler) {
                println!(
                    "  {}  {}",
                    ui::paint(ui::Style::Muted, "Coverage"),
                    ui::paint(
                        ui::Style::Caveat,
                        &format!("incomplete ({reason}) — percentiles cover only filtered threads")
                    )
                );
            }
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
    if let Some(scheduler) = &session.scheduler
        && !scheduler.threads.is_empty()
    {
        println!("  {}", ui::paint(ui::Style::Muted, "Threads"));
        for thread in scheduler.threads.iter().take(12) {
            println!(
                "    tid {}  {} paired  {} max",
                ui::paint(ui::Style::Identity, &thread.tid.to_string()),
                thread.paired_delays,
                thread.max_nanos.map_or_else(
                    || "—".to_string(),
                    |nanos| format!("{:.2}ms", nanos as f64 / 1_000_000.0)
                ),
            );
        }
        if scheduler.threads.len() > 12 {
            println!(
                "    {}",
                ui::paint(
                    ui::Style::Muted,
                    &format!("… plus {} more thread(s)", scheduler.threads.len() - 12)
                )
            );
        }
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

    // Lifecycle events are evidence, not decoration: a comm change or an
    // exec mid-run reframes every number above it. Persisted records are
    // bounded (256), so a dropped count rides along — a run that lost
    // events must not read as one that had none.
    println!("\n{}", ui::section("Events"));
    if session.events.is_empty() && session.events_dropped == 0 {
        println!("  {}", ui::paint(ui::Style::Muted, "none recorded"));
    } else {
        for event in &session.events {
            println!(
                "  {}  {}  {}",
                ui::paint(ui::Style::Muted, &format!("tick {}", event.tick)),
                ui::paint(ui::Style::Emphasis, &event.kind),
                event.description
            );
        }
        if session.events_dropped > 0 {
            println!(
                "  {}",
                ui::paint(
                    ui::Style::Caveat,
                    &format!(
                        "… plus {} further event(s) not persisted; the list above is incomplete",
                        session.events_dropped
                    )
                )
            );
        }
    }
    // Preserved evidence ranges name the intervals retention keeps.
    // Without this the chunks survive but the reader has no idea why,
    // or where to look for what the anomaly marker was about.
    if !session.evidence_ranges.is_empty() {
        println!("\n{}", ui::section("Preserved evidence"));
        for range in &session.evidence_ranges {
            println!(
                "  {}  {:.1}s → {:.1}s of run  {}",
                ui::paint(ui::Style::Emphasis, &range.name),
                range.start_offset_secs,
                range.end_offset_secs,
                range.reason
            );
        }
        println!(
            "  {}",
            ui::paint(
                ui::Style::Muted,
                "kept whole across retention; no extra samples were collected"
            )
        );
    }
    // Notes are what someone learned, pinned to where they learned it.
    // Stored chronologically, rendered as-is: interpretation, not data.
    if !session.notes.is_empty() {
        println!("\n{}", ui::section("Notes"));
        for note in &session.notes {
            let when = match note.end_offset_secs {
                Some(end) if end > note.start_offset_secs => {
                    format!(
                        "{}→{}",
                        super::note::format_offset(note.start_offset_secs),
                        super::note::format_offset(end)
                    )
                }
                _ => super::note::format_offset(note.start_offset_secs),
            };
            match note.label.as_deref() {
                Some(label) => println!(
                    "  {}  {}  {}",
                    ui::paint(ui::Style::Muted, &when),
                    ui::paint(ui::Style::Emphasis, label),
                    note.text
                ),
                None => println!("  {}  {}", ui::paint(ui::Style::Muted, &when), note.text),
            }
        }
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

/// A latency, or an honest absence.
///
/// The value formatting is [`fmt_latency`]'s, shared with `watch` and the
/// TUI so the same measurement reads the same everywhere. Only the
/// absence differs per surface, and that difference is deliberate: a report
/// has room to say *why* a percentile is missing (§36.5), while a
/// fixed-width TUI card uses a dash.
fn latency(nanos: Option<u64>, label: &str) -> String {
    let Some(nanos) = nanos else {
        return ui::paint(ui::Style::Muted, &format!("{label} unavailable"));
    };
    ui::paint(
        ui::Style::Identity,
        &format!("{label} {}", fmt_latency(nanos)),
    )
}

/// The scheduler summary's coverage limitation, if it has one to state.
/// `None` covers three honest states alike: no filter, unknown coverage,
/// and complete coverage — none of which is a limitation.
fn scheduler_limitation(summary: &ryuk_storage::SchedulerSummary) -> Option<String> {
    summary
        .coverage
        .as_ref()
        .and_then(ryuk_core::scheduler::SchedulerCoverage::limitation)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The report's latency must be the shared formatter's, so a number
    /// reads the same here as it does in `watch` and the TUI. It used to
    /// pick its own scale and precision, and `watch` used yet another (std's
    /// `Duration` `Debug`), so the same measurement appeared as `8µs` in
    /// one place and `8.876µs` in another.
    #[test]
    fn latency_uses_the_shared_formatter() {
        assert!(
            latency(Some(8_876), "P50").contains("8.9 µs"),
            "{}",
            latency(Some(8_876), "P50")
        );
        assert!(
            latency(Some(4_200_000), "P99").contains("4.2 ms"),
            "{}",
            latency(Some(4_200_000), "P99")
        );
    }

    /// An unmeasured percentile stays absent, and says so: `0 µs` would be
    /// a real measurement this session never made (AGENTS.md §3.5).
    #[test]
    fn an_unmeasured_latency_is_absent_not_zero() {
        let rendered = latency(None, "P50");
        assert!(rendered.contains("unavailable"), "{rendered}");
        assert!(!rendered.contains("0 µs"), "{rendered}");
    }

    fn summary_with(
        coverage: Option<ryuk_core::scheduler::SchedulerCoverage>,
    ) -> ryuk_storage::SchedulerSummary {
        ryuk_storage::SchedulerSummary {
            threads: Vec::new(),
            source_attached: true,
            coverage,
            wakeups: 10,
            paired_delays: 9,
            unpaired: 1,
            lost_events: 0,
            delays_dropped: 0,
            p50_nanos: Some(25_000),
            p99_nanos: Some(4_000_000),
            histogram: [0, 9, 0, 0, 0, 0],
        }
    }

    /// No filter, unknown, and complete coverage are all "nothing to state":
    /// only a partial filter produces a limitation.
    #[test]
    fn coverage_limitation_speaks_only_for_partial_filters() {
        assert_eq!(scheduler_limitation(&summary_with(None)), None);
        assert_eq!(
            scheduler_limitation(&summary_with(Some(
                ryuk_core::scheduler::SchedulerCoverage {
                    discovered: 8,
                    registered: 8,
                    ..ryuk_core::scheduler::SchedulerCoverage::default()
                }
            ))),
            None
        );
        assert_eq!(
            scheduler_limitation(&summary_with(Some(
                ryuk_core::scheduler::SchedulerCoverage {
                    discovered: 8,
                    registered: 7,
                    unregistered: 1,
                    ..ryuk_core::scheduler::SchedulerCoverage::default()
                }
            ))),
            Some("1 thread(s) not yet in the filter".to_string())
        );
    }
}
