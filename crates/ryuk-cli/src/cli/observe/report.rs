//! The ephemeral watch report: terminal dossier formatting.

use std::time::Duration;

use ryuk_core::sample::RawSample;
use ryuk_core::scheduler::{SchedulerCoverage, WakeupDelay};
use ryuk_runtime::{SamplingGap, SessionEvent, TelemetryLoss};
use ryuk_storage::SinkSummary;

use super::RunOutcome;
use crate::cli::profile::watcher_enabled;
use crate::settings::Settings;
use crate::ui;
use ryuk_core::time::fmt_latency;

/// Percent conversion factor for CPU ratios.
const PERCENT: f64 = 100.0;

/// What the report's storage section renders: where history went, what
/// the session record says, and exactly what did not persist.
#[derive(Clone)]
pub(crate) struct StorageSection {
    /// The store file, as given on the flag or in settings.
    pub(crate) path: String,
    /// Store-assigned session id. `None` when the record write failed —
    /// then `session_error` names the cause.
    pub(crate) session_id: Option<u64>,
    /// Why the session record is missing, when it is.
    pub(crate) session_error: Option<String>,
    /// Chunk/persistence accounting from the sink.
    pub(crate) summary: SinkSummary,
    /// Stored chunks skipped as corrupt during the read-back. Zero is
    /// the common case; nonzero is evidence about the *store file*.
    pub(crate) corrupt_chunks_skipped: u64,
    /// The live socket this run published to, when it published at all.
    pub(crate) live_socket: Option<std::path::PathBuf>,
    /// Viewers connected at the end of the run.
    pub(crate) live_clients: usize,
    /// Live frames a viewer was too slow to accept.
    pub(crate) live_dropped: u64,
}

impl StorageSection {
    /// Print the storage section: where history went and what did not
    /// persist. Every nonzero loss is named — a silent gap between
    /// "observed" and "stored" would be fabricated completeness.
    pub(crate) fn print(&self, dropped_samples: u64) {
        // This block is a "what persisted" ledger, so every line here is
        // about durability. A loss or a refusal is the one place in a
        // session report that earns red.
        println!("\n{}", ui::section("Persistence"));
        let path = std::path::Path::new(&self.path);
        println!(
            "{}{}",
            ui::row("Store", 8),
            ui::paint(
                ui::Style::Muted,
                &format!(
                    "{}{}",
                    ui::home_relative(path),
                    self.session_id
                        .map_or_else(String::new, |id| format!("  (session #{id})"))
                )
            )
        );
        println!(
            "{}{} chunk(s), {} sample(s) persisted",
            ui::row("Written", 8),
            ui::paint(
                ui::Style::Identity,
                &self.summary.chunks_written.to_string()
            ),
            ui::paint(
                ui::Style::Identity,
                &self.summary.samples_persisted.to_string()
            )
        );
        if let Some(bytes) = self.summary.payload_bytes_written {
            println!(
                "{}{} of payload",
                ui::row("Payload", 8),
                ui::paint(ui::Style::Identity, &ui::fmt_bytes(bytes))
            );
        }
        if let Some(error) = &self.session_error {
            println!(
                "{}{}",
                ui::row("Record", 8),
                ui::paint(ui::Style::Loss, &format!("not written: {error}"))
            );
        }
        // Live streaming is reported whether or not anyone watched: a
        // session that published to nobody is a fact, and a viewer that
        // fell behind is a loss the operator should know about even though
        // nothing durable is missing.
        if let Some(socket) = &self.live_socket {
            println!(
                "{}{}  {} viewer(s) at end",
                ui::row("Live", 8),
                ui::paint(
                    ui::Style::Muted,
                    &ui::home_relative(std::path::Path::new(socket))
                ),
                ui::paint(
                    if self.live_clients > 0 {
                        ui::Style::Good
                    } else {
                        ui::Style::Muted
                    },
                    &self.live_clients.to_string()
                )
            );
            if self.live_dropped > 0 {
                println!(
                    "{}{} live frame(s) dropped by a slow viewer (storage unaffected)",
                    ui::row("Live loss", 8),
                    ui::paint(ui::Style::Caveat, &self.live_dropped.to_string())
                );
            }
        }
        let pruned = &self.summary.pruned;
        if pruned.chunks_removed > 0 {
            println!(
                "{}{} chunk(s) and {} sample(s) pruned, reclaiming {}",
                ui::row("Retention", 8),
                pruned.chunks_removed,
                pruned.samples_removed,
                ui::paint(ui::Style::Identity, &ui::fmt_bytes(pruned.bytes_reclaimed))
            );
        }
        if self.summary.failed_chunk_writes > 0 {
            // A refused write is not a loss: the chunk is held and retried,
            // so the two numbers are reported separately rather than being
            // folded into one misleading "N unpersisted".
            println!(
                "{}{} chunk write(s) refused and retried",
                ui::row("Write fail", 8),
                ui::paint(
                    ui::Style::Caveat,
                    &self.summary.failed_chunk_writes.to_string()
                )
            );
        }
        if self.summary.pending_samples > 0 {
            println!(
                "{}{} sample(s) still held for retry at exit (never written)",
                ui::row("Pending", 8),
                ui::paint(ui::Style::Loss, &self.summary.pending_samples.to_string())
            );
        }
        if self.summary.unpersisted_samples > 0 {
            println!(
                "{}{} sample(s) given up on (refused with no room to wait)",
                ui::row("Unpersisted", 8),
                ui::paint(
                    ui::Style::Loss,
                    &self.summary.unpersisted_samples.to_string()
                )
            );
        }
        if self.corrupt_chunks_skipped > 0 {
            println!(
                "{}{} stored chunk(s) skipped as corrupt at read-back (store-file evidence, not target behavior)",
                ui::row("Corrupt", 8),
                ui::paint(ui::Style::Loss, &self.corrupt_chunks_skipped.to_string())
            );
        }
        if self.summary.unpersisted_samples > 0 || dropped_samples > 0 {
            println!(
                "  {}",
                ui::paint(
                    ui::Style::Muted,
                    &format!(
                        "figures above derive from persisted samples only: {} given up on, {} dropped under backpressure",
                        self.summary.unpersisted_samples, dropped_samples
                    )
                )
            );
        }
    }
}

/// Everything the plain report needs, computed once at finalize.
#[derive(Clone)]
pub(crate) struct Report<'a> {
    pub(crate) pid: i32,
    pub(crate) start_time: u64,
    /// The configured sampling interval. Display-only context for the
    /// header line: every rate divides cumulative deltas by per-pair
    /// monotonic elapsed time, never by this value.
    pub(crate) interval: Duration,
    /// Wall-clock time the run lasted. Display-only, like `interval`.
    pub(crate) elapsed_secs: f64,
    pub(crate) samples: &'a [RawSample],
    pub(crate) gaps: &'a [SamplingGap],
    pub(crate) events: &'a [SessionEvent],
    pub(crate) loss: TelemetryLoss,
    pub(crate) outcome: RunOutcome,
    pub(crate) hz: u64,
    pub(crate) settings: &'a Settings,
    /// Scheduler telemetry for the report section: what was wanted,
    /// what was attached, what arrived.
    pub(crate) scheduler: SchedulerReport<'a>,
    /// Persistence accounting, present only for `watch --store` runs.
    /// `None` means history was never written — not that writing failed.
    pub(crate) storage: Option<StorageSection>,
}

/// Scheduler telemetry for the report's scheduler section.
#[derive(Clone)]
pub(crate) struct SchedulerReport<'a> {
    /// The plan enabled the scheduler watcher.
    pub(crate) wanted: bool,
    /// An event source was attached for the run.
    pub(crate) attached: bool,
    /// How much of the target's thread group the source covered. `None`
    /// means the source has no filter or coverage is unknown — never
    /// "complete".
    pub(crate) coverage: Option<SchedulerCoverage>,
    /// Wakeup events observed (paired, coalesced, and unpaired alike).
    pub(crate) wakeups: u64,
    /// Paired wakeup delays, in completion order.
    pub(crate) delays: &'a [WakeupDelay],
    pub(crate) delays_dropped: u64,
    /// Wakeups still unanswered at finalize.
    pub(crate) unpaired: u64,
    /// Events the source observed but could not deliver.
    pub(crate) lost_events: u64,
}

impl SchedulerReport<'_> {
    /// No scheduler telemetry wanted: the section stays silent.
    /// Test-only constructor — production always builds the full value
    /// from the run summary.
    #[cfg(test)]
    pub(crate) fn empty() -> Self {
        Self {
            wanted: false,
            attached: false,
            coverage: None,
            wakeups: 0,
            delays: &[],
            delays_dropped: 0,
            unpaired: 0,
            lost_events: 0,
        }
    }
}

impl Report<'_> {
    /// Print the report.
    ///
    /// Shares the formatters and palette in [`crate::ui`] with every other
    /// human-facing surface, so a `watch` run and a later `report` of the
    /// same session read as the same instrument. Content stays exactly as
    /// flavorless as before: this is evidence, and the styling is there to
    /// make the evidence legible, not to editorialise it.
    pub(crate) fn print(&self) {
        let n = self.samples.len();
        println!(
            "{}",
            ui::paint(ui::Style::Emphasis, "RYUK WATCH — Live Session Report")
        );
        println!("{}", ui::rule(78));
        println!(
            "{}",
            ui::field(
                "Target",
                8,
                &format!(
                    "{}  •  kernel start tick {}",
                    ui::paint(ui::Style::Identity, &self.pid.to_string()),
                    self.start_time
                ),
                ui::Style::Identity
            )
        );
        println!(
            "{}",
            ui::field(
                "Run",
                8,
                &format!(
                    "{n} sample(s) over {} at a {} interval",
                    ui::fmt_duration(Duration::from_secs_f64(self.elapsed_secs)),
                    ui::fmt_duration(self.interval)
                ),
                ui::Style::Emphasis
            )
        );
        println!(
            "{}",
            ui::field("Outcome", 8, &self.outcome.describe(), ui::Style::Emphasis)
        );

        if watcher_enabled(self.settings, "cpu") {
            println!("\n{}", ui::section("CPU Utilization"));
            println!(
                "{}{}",
                ui::row("Mean", 4),
                ui::paint(ui::Style::Identity, &format!("{:.2}%", self.mean_cpu_pct()))
            );
            println!(
                "{}{}",
                ui::row("Peak", 4),
                ui::paint(ui::Style::Identity, &format!("{:.2}%", self.peak_cpu_pct()))
            );
        }
        if watcher_enabled(self.settings, "memory") {
            println!("\n{}", ui::section("Memory"));
            let rss: Vec<f64> = self
                .samples
                .iter()
                .filter_map(|s| s.rss_bytes)
                .map(|b| b as f64)
                .collect();
            if rss.is_empty() {
                println!(
                    "  {}  {}",
                    ui::row("RSS", 4),
                    ui::unavailable("not collected")
                );
            } else {
                println!(
                    "{}mean {}   peak {}",
                    ui::row("RSS", 4),
                    ui::paint(ui::Style::Memory, &ui::fmt_bytes_f64(mean(&rss))),
                    ui::paint(ui::Style::Memory, &ui::fmt_bytes_f64(peak(&rss)))
                );
            }
            let pss: Vec<f64> = self
                .samples
                .iter()
                .filter_map(|s| s.pss_bytes)
                .map(|bytes| bytes as f64)
                .collect();
            if pss.is_empty() {
                println!(
                    "  {}  {}",
                    ui::row("PSS", 4),
                    ui::unavailable("smaps_rollup not readable here")
                );
            } else {
                println!(
                    "{}mean {}   peak {}",
                    ui::row("PSS", 4),
                    ui::paint(ui::Style::Memory, &ui::fmt_bytes_f64(mean(&pss))),
                    ui::paint(ui::Style::Memory, &ui::fmt_bytes_f64(peak(&pss)))
                );
            }
        }
        if watcher_enabled(self.settings, "context-switches") {
            println!("\n{}", ui::section("Context Switches"));
            println!(
                "{}{}   peak {} in one interval",
                ui::row("Mean", 4),
                ui::paint(
                    ui::Style::Identity,
                    &format!("{:.1}/s", self.mean_ctxsw_per_sec())
                ),
                self.peak_ctxsw()
            );
            println!(
                "{}",
                ui::paint(
                    ui::Style::Muted,
                    "  context-switch proxy; not wakeups (see `ryuk report` for the eBPF source)"
                )
            );
        }
        if watcher_enabled(self.settings, "io") {
            println!("\n{}", ui::section("I/O"));
            let (read, written, rchar, wchar, secs) = self.io_totals();
            if secs <= 0.0 {
                println!(
                    "{}{}",
                    ui::row("Read", 8),
                    ui::unavailable("no collected intervals")
                );
            } else {
                // Syscall traffic (rchar/wchar) is the responsive signal —
                // it counts pipes, sockets, and pagecache too. Storage bytes
                // are the disk-pressure truth, and can lag behind buffered
                // bursts.
                println!(
                    "{}{}   written {}",
                    ui::row("Read", 8),
                    ui::fmt_bytes(rchar),
                    ui::fmt_bytes(wchar)
                );
                println!(
                    "{}{}   written {}",
                    ui::row("Storage", 8),
                    ui::paint(ui::Style::Identity, &ui::fmt_bytes(read)),
                    ui::paint(ui::Style::Identity, &ui::fmt_bytes(written))
                );
                println!(
                    "{}read {}   written {}",
                    ui::row("Rate", 8),
                    ui::fmt_bytes_per_second(rchar as f64 / secs),
                    ui::fmt_bytes_per_second(wchar as f64 / secs)
                );
            }
        }
        self.print_scheduler();
        if !self.gaps.is_empty() {
            let worst = self
                .gaps
                .iter()
                .map(|gap| gap.actual)
                .max()
                .unwrap_or(Duration::ZERO);
            println!("\n{}", ui::section("Sampling Gaps"));
            println!(
                "  {} stretched interval(s), worst {} against a {} expectation",
                ui::paint(ui::Style::Caveat, &self.gaps.len().to_string()),
                ui::fmt_duration(worst),
                ui::fmt_duration(self.interval)
            );
            println!(
                "  {}",
                ui::paint(
                    ui::Style::Muted,
                    "no samples were fabricated for the missing time"
                )
            );
        }
        if !self.events.is_empty() {
            println!("\n{}", ui::section("Events"));
            for event in self.events {
                println!(
                    "  {}  {}",
                    ui::paint(ui::Style::Identity, "•"),
                    event.describe()
                );
            }
        }
        if self.loss.dropped_samples > 0 {
            println!("\n{}", ui::section("Telemetry Integrity"));
            println!(
                "{}{}",
                ui::row("Pipeline", 8),
                ui::paint(
                    ui::Style::Caveat,
                    &format!(
                        "{} sample(s) dropped under backpressure (slow sink; oldest first)",
                        self.loss.dropped_samples
                    )
                )
            );
            println!(
                "  {}",
                ui::paint(
                    ui::Style::Muted,
                    "profiler loss, not target behavior — recent history is preserved first"
                )
            );
        }
        if let Some(storage) = &self.storage {
            storage.print(self.loss.dropped_samples);
        }
    }

    /// Per-interval CPU percentages: each consecutive pair's tick delta
    /// over its own monotonic elapsed time. A delayed sample widens its
    /// own window instead of pretending the configured interval held.
    fn cpu_pcts(&self) -> Vec<f64> {
        self.samples
            .windows(2)
            .filter_map(|pair| {
                let ticks = pair[1].cpu_ticks_since(&pair[0])?;
                let secs = pair[1].elapsed_since(&pair[0]).as_secs_f64();
                if secs <= 0.0 {
                    return None;
                }
                Some((ticks as f64 / self.hz as f64) / secs * PERCENT)
            })
            .collect()
    }

    /// Mean CPU across the run: the sum of tick deltas over the sum of
    /// monotonic elapsed time.
    pub(crate) fn mean_cpu_pct(&self) -> f64 {
        let mut ticks: u64 = 0;
        let mut secs = 0.0;
        for pair in self.samples.windows(2) {
            let Some(delta) = pair[1].cpu_ticks_since(&pair[0]) else {
                continue;
            };
            ticks += delta;
            secs += pair[1].elapsed_since(&pair[0]).as_secs_f64();
        }
        if secs <= 0.0 {
            return 0.0;
        }
        (ticks as f64 / self.hz as f64) / secs * PERCENT
    }

    /// Worst single-interval CPU — a spike hides inside a mean.
    pub(crate) fn peak_cpu_pct(&self) -> f64 {
        peak(&self.cpu_pcts())
    }

    /// Average context switches per second: the sum of counter deltas
    /// over the sum of monotonic elapsed time. A proxy, reported under
    /// its honest name (PLAN.md section 4, task 0.3).
    pub(crate) fn mean_ctxsw_per_sec(&self) -> f64 {
        let (total, secs) = self.ctxsw_totals();
        if secs <= 0.0 {
            return 0.0;
        }
        total as f64 / secs
    }

    /// Largest single-interval context-switch delta.
    pub(crate) fn peak_ctxsw(&self) -> u64 {
        self.samples
            .windows(2)
            .filter_map(|pair| pair[1].ctxsw_since(&pair[0]))
            .max()
            .unwrap_or(0)
    }

    /// Sum of context-switch deltas plus the monotonic seconds they
    /// span. One shared walk so mean and peak cannot disagree on what
    /// "an interval" means.
    fn ctxsw_totals(&self) -> (u64, f64) {
        let mut total: u64 = 0;
        let mut secs = 0.0;
        for pair in self.samples.windows(2) {
            let Some(delta) = pair[1].ctxsw_since(&pair[0]) else {
                continue;
            };
            total += delta;
            secs += pair[1].elapsed_since(&pair[0]).as_secs_f64();
        }
        (total, secs)
    }

    /// Storage-layer bytes read and written over the run, plus the
    /// syscall-traffic bytes (rchar/wchar), plus the monotonic seconds
    /// the collected intervals span. Uncollected intervals (I/O disabled
    /// or off-cadence) contribute nothing — unknown is skipped, never
    /// zeroed.
    pub(crate) fn io_totals(&self) -> (u64, u64, u64, u64, f64) {
        let mut read: u64 = 0;
        let mut written: u64 = 0;
        let mut rchar: u64 = 0;
        let mut wchar: u64 = 0;
        let mut secs = 0.0;
        for pair in self.samples.windows(2) {
            let (Some(delta_r), Some(delta_w), Some(delta_rc), Some(delta_wc)) = (
                pair[1].io_read_since(&pair[0]),
                pair[1].io_write_since(&pair[0]),
                pair[1].io_rchar_since(&pair[0]),
                pair[1].io_wchar_since(&pair[0]),
            ) else {
                continue;
            };
            read += delta_r;
            written += delta_w;
            rchar += delta_rc;
            wchar += delta_wc;
            secs += pair[1].elapsed_since(&pair[0]).as_secs_f64();
        }
        (read, written, rchar, wchar, secs)
    }

    /// Print the scheduler section: wakeup rate, paired-delay
    /// percentiles, and loss — or honest absence.
    ///
    /// Silent when the watcher is off. "Unavailable" means no source
    /// was attached; "0 wakeups" with a source attached means the
    /// target never woke — data, not absence.
    fn print_scheduler(&self) {
        let sched = &self.scheduler;
        if !sched.wanted {
            return;
        }
        if !sched.attached {
            println!(
                "  scheduler   unavailable (no event source attached — needs the `ebpf` build plus privileges to load it)"
            );
            return;
        }
        if sched.wakeups == 0 && sched.lost_events == 0 {
            println!(
                "  scheduler   0 wakeup(s) — target never woke while observed (source attached)"
            );
            return;
        }
        let paired = sched.delays.len() as u64;
        if self.elapsed_secs > 0.0 {
            println!(
                "  scheduler   {} wakeup(s) ({:.1}/s) — {paired} paired, {} unpaired",
                sched.wakeups,
                sched.wakeups as f64 / self.elapsed_secs,
                sched.unpaired
            );
        } else {
            println!(
                "  scheduler   {} wakeup(s) — {paired} paired, {} unpaired",
                sched.wakeups, sched.unpaired
            );
        }
        if !sched.delays.is_empty() {
            let mut sorted: Vec<Duration> = sched.delays.iter().map(WakeupDelay::delay).collect();
            sorted.sort();
            // Computed once and clamped once: `Duration::as_nanos` is u128
            // and the wire format is u64, and the clamp the storage layer
            // already applies is the one to apply here — a bare cast would
            // silently truncate. Formatted through the shared
            // `fmt_latency` so this reads the same as `ryuk report` and the
            // TUI; it used to print `{:?}` on the `Duration`, which meant
            // std chose the scale and precision instead of us.
            let nanos = |pct: f64| -> u64 {
                percentile(&sorted, pct).as_nanos().min(u64::MAX as u128) as u64
            };
            let (p50, p99) = (fmt_latency(nanos(50.0)), fmt_latency(nanos(99.0)));
            if sched.delays_dropped == 0 {
                println!("              wakeup delay  p50 {p50}  p99 {p99}");
            } else {
                println!(
                    "              wakeup delay  p50 {p50}  p99 {p99} ({} retained, {} older discarded)",
                    sched.delays.len(),
                    sched.delays_dropped
                );
            }
        }
        if sched.lost_events > 0 {
            println!(
                "              {} scheduler event(s) lost (at least {} wakeup(s) total — exact count unknown after loss)",
                sched.lost_events,
                sched.wakeups.saturating_add(sched.lost_events)
            );
        }
        // A partial filter changes what every percentile above means, so it
        // is stated where the percentiles are, not buried.
        if let Some(reason) = sched
            .coverage
            .as_ref()
            .and_then(SchedulerCoverage::limitation)
        {
            println!(
                "              coverage    incomplete ({reason}) — percentiles cover only filtered threads"
            );
        }
        println!(
            "              (tracepoint wakeups; context-switch counters are reported separately as ctxsw)"
        );
    }
}

/// Nearest-rank percentile over ascending `sorted`; `Duration::ZERO`
/// when empty (a report must never index an empty slice).
pub(crate) fn percentile(sorted: &[Duration], pct: f64) -> Duration {
    // The rank formula lives in `ryuk-core`; this only adapts Duration to
    // the shared u64 definition. The old local formula happened to match,
    // but a second copy is how the broadcaster's drift began.
    let nanos: Vec<u64> = sorted
        .iter()
        .map(|value| value.as_nanos().min(u64::MAX as u128) as u64)
        .collect();
    ryuk_core::stats::percentile_sorted(&nanos, pct)
        .map(Duration::from_nanos)
        .unwrap_or(Duration::ZERO)
}

/// Mean of a slice; `0.0` when empty (a report must never divide by zero).
pub(crate) fn mean(values: &[f64]) -> f64 {
    if values.is_empty() {
        return 0.0;
    }
    values.iter().sum::<f64>() / values.len() as f64
}

/// Largest value in a slice; `0.0` when empty.
pub(crate) fn peak(values: &[f64]) -> f64 {
    values.iter().copied().fold(0.0, f64::max)
}
