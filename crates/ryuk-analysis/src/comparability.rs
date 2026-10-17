//! Comparability and provenance: whether two runs deserve comparison.
//!
//! Every comparison answers "what changed?" — this module answers the
//! second question, "how trustworthy is this comparison?", as structured
//! facts rather than one opaque score. A presentation layer may render the
//! qualitative [`Stance`]; it must not invent precision the facts do not
//! carry, so there is deliberately no 0–100 score here.
//!
//! Language discipline (RYUK_FEATURE_GUIDE §2.1) applies throughout: the
//! checks say what matches and what does not, never what *caused* a delta.

use ryuk_storage::SessionMeta;
use serde::Serialize;

/// One provenance fact across two runs: what each side recorded, and
/// whether they agree. Unknown on either side is a third state — never
/// silently "same", never silently "different".
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ProvenanceFact {
    /// What the fact is about: `program`, `version`, `tags`,
    /// `experiment`, `kernel`, `source tree`, `collection`, `ryuk`.
    pub field: &'static str,
    /// Rendered value, or `"unknown"` when the record predates the capture.
    pub baseline: String,
    /// Rendered value, or `"unknown"` when the record predates the capture.
    pub comparison: String,
    /// Whether the two sides agree. `None` when either side is unknown —
    /// a comparison that cannot see the kernel must say so, not assume it
    /// matched.
    pub same: Option<bool>,
}

/// What each side recorded about its origins, fact by fact.
///
/// Identity facts come first (they decide what the comparison *means*),
/// then the measurement context (which decides what it is *worth*).
pub fn diff_provenance(baseline: &SessionMeta, comparison: &SessionMeta) -> Vec<ProvenanceFact> {
    let known = |value: &str| {
        let value = value.trim();
        if value.is_empty() {
            "unknown".to_string()
        } else {
            value.to_string()
        }
    };
    let mut facts = Vec::new();
    let mut fact = |field: &'static str, base: String, other: String| {
        let same = if base == "unknown" || other == "unknown" {
            None
        } else {
            Some(base == other)
        };
        facts.push(ProvenanceFact {
            field,
            baseline: base,
            comparison: other,
            same,
        });
    };

    fact(
        "program",
        known(&baseline.identity.program.value),
        known(&comparison.identity.program.value),
    );
    fact(
        "version",
        baseline
            .identity
            .program_version
            .as_ref()
            .map(|version| version.value.trim())
            .filter(|version| !version.is_empty())
            .map_or_else(|| "none".to_string(), str::to_string),
        comparison
            .identity
            .program_version
            .as_ref()
            .map(|version| version.value.trim())
            .filter(|version| !version.is_empty())
            .map_or_else(|| "none".to_string(), str::to_string),
    );
    fact(
        "tags",
        if baseline.identity.tags.is_empty() {
            "none".to_string()
        } else {
            baseline.identity.tags.display()
        },
        if comparison.identity.tags.is_empty() {
            "none".to_string()
        } else {
            comparison.identity.tags.display()
        },
    );
    fact(
        "experiment",
        baseline
            .identity
            .experiment
            .as_ref()
            .map(|experiment| experiment.value.trim())
            .filter(|experiment| !experiment.is_empty())
            .map_or_else(|| "none".to_string(), str::to_string),
        comparison
            .identity
            .experiment
            .as_ref()
            .map(|experiment| experiment.value.trim())
            .filter(|experiment| !experiment.is_empty())
            .map_or_else(|| "none".to_string(), str::to_string),
    );
    fact(
        "kernel",
        baseline
            .environment
            .kernel_release
            .as_deref()
            .map_or_else(|| "unknown".to_string(), str::to_string),
        comparison
            .environment
            .kernel_release
            .as_deref()
            .map_or_else(|| "unknown".to_string(), str::to_string),
    );
    fact(
        "source tree",
        render_source_tree(&baseline.environment),
        render_source_tree(&comparison.environment),
    );
    fact(
        "collection",
        render_collection(&baseline.environment),
        render_collection(&comparison.environment),
    );
    fact(
        "ryuk",
        baseline
            .environment
            .ryuk_version
            .as_deref()
            .map_or_else(|| "unknown".to_string(), str::to_string),
        comparison
            .environment
            .ryuk_version
            .as_deref()
            .map_or_else(|| "unknown".to_string(), str::to_string),
    );
    facts
}

/// `8c1f2a9b (main, clean)`, or `unknown` when the run predates git
/// capture or ran outside a repository. Cleanliness is part of the fact:
/// a dirty tree means the measured source is not exactly the commit.
fn render_source_tree(environment: &ryuk_core::identity::RunEnvironment) -> String {
    let Some(commit) = environment.short_commit() else {
        return "unknown".to_string();
    };
    let mut rendered = commit.to_string();
    match environment.git_branch.as_deref() {
        Some(branch) => rendered.push_str(&format!(" ({branch})")),
        None => rendered.push_str(" (detached)"),
    }
    match environment.git_clean {
        Some(true) => rendered.push_str(", clean"),
        Some(false) => rendered.push_str(", dirty"),
        None => {}
    }
    rendered
}

/// `200ms cpu,io,rss`, or `unknown` for a record that predates profile
/// capture. Cadence and watcher set together decide whether two runs
/// sampled the same reality — and an unrecorded profile is unknown, not
/// "the same default", so two unknowns must not render as agreement.
fn render_collection(environment: &ryuk_core::identity::RunEnvironment) -> String {
    let Some(ms) = environment.interval_ms else {
        return "unknown".to_string();
    };
    match environment.watchers.as_deref() {
        Some(watchers) if !watchers.is_empty() => {
            format!("{ms}ms {}", watchers.join(","))
        }
        _ => format!("{ms}ms"),
    }
}

/// How one comparability check came out.
///
/// `ExpectedDifference` is the version-comparison case: the runs *should*
/// differ here, and the difference scopes the deltas rather than
/// undermining them. Collapsing it into `Caution` would warn the user
/// about the very thing they asked for.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub enum Verdict {
    Same,
    ExpectedDifference,
    Caution,
    Mismatch,
}

/// One line of the trust assessment.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ComparabilityCheck {
    pub topic: &'static str,
    pub verdict: Verdict,
    pub detail: String,
}

/// The overall reading. Qualitative on purpose: the checks carry the
/// evidence, this carries the summary judgment.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub enum Stance {
    High,
    Medium,
    Low,
}

impl Stance {
    pub fn label(self) -> &'static str {
        match self {
            Stance::High => "HIGH",
            Stance::Medium => "MEDIUM",
            Stance::Low => "LOW",
        }
    }
}

/// Per-metric trust. A whole-run comparison can be fairly comparable
/// while one metric is weak — scheduler percentiles over a partial
/// filter are not the same measurement as ones over every thread.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct MetricConfidence {
    pub metric: &'static str,
    pub level: Stance,
    pub reason: String,
}

/// The full assessment: provenance, checks, stance, and per-metric
/// confidence. Built from the two session records alone — no sample
/// reads, so it stays cheap no matter how long the runs are.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Comparability {
    pub provenance: Vec<ProvenanceFact>,
    pub checks: Vec<ComparabilityCheck>,
    pub stance: Stance,
    pub confidence: Vec<MetricConfidence>,
}

pub fn assess(baseline: &SessionMeta, comparison: &SessionMeta) -> Comparability {
    let provenance = diff_provenance(baseline, comparison);
    let mut checks = Vec::new();
    let mut check = |topic: &'static str, verdict: Verdict, detail: String| {
        checks.push(ComparabilityCheck {
            topic,
            verdict,
            detail,
        });
    };

    let program = |session: &SessionMeta| session.identity.program.value.trim().to_string();
    if program(baseline) == program(comparison) && !program(baseline).is_empty() {
        check(
            "workload",
            Verdict::Same,
            format!("same program ({})", program(baseline)),
        );
    } else {
        check(
            "workload",
            Verdict::Mismatch,
            "different programs — the numbers compare different workloads".to_string(),
        );
    }

    let version = |session: &SessionMeta| {
        session
            .identity
            .program_version
            .as_ref()
            .map(|version| version.value.trim().to_string())
            .filter(|version| !version.is_empty())
    };
    match (version(baseline), version(comparison)) {
        (Some(base), Some(other)) if base == other => {
            check("version", Verdict::Same, format!("same version ({base})"));
        }
        (Some(base), Some(other)) => {
            check(
                "version",
                Verdict::ExpectedDifference,
                format!("{base} vs {other} — deltas are version effects, not noise"),
            );
        }
        (None, None) => {
            check(
                "version",
                Verdict::Same,
                "no version labels on either side".to_string(),
            );
        }
        _ => {
            check(
                "version",
                Verdict::Caution,
                "a version label on one side only — scope the deltas accordingly".to_string(),
            );
        }
    }

    let commit = |session: &SessionMeta| session.environment.git_commit.clone();
    match (commit(baseline), commit(comparison)) {
        (Some(base), Some(other)) if base == other => {
            check("source tree", Verdict::Same, "same commit".to_string());
        }
        (Some(_), Some(_)) if version(baseline) == version(comparison) => {
            check(
                "source tree",
                Verdict::Caution,
                "same version label, different commits — the label hides a change".to_string(),
            );
        }
        (Some(_), Some(_)) => {
            check(
                "source tree",
                Verdict::ExpectedDifference,
                "different commits, as expected across versions".to_string(),
            );
        }
        _ => {
            check(
                "source tree",
                Verdict::Caution,
                "repository state unknown on at least one side".to_string(),
            );
        }
    }
    let dirty = |session: &SessionMeta| session.environment.git_clean == Some(false);
    if dirty(baseline) || dirty(comparison) {
        check(
            "working tree",
            Verdict::Caution,
            "dirty on at least one side — the measured source is not exactly the commit"
                .to_string(),
        );
    }

    let kernel = |session: &SessionMeta| session.environment.kernel_release.clone();
    match (kernel(baseline), kernel(comparison)) {
        (Some(base), Some(other)) if base == other => {
            check("kernel", Verdict::Same, format!("same kernel ({base})"));
        }
        (Some(_), Some(_)) => {
            check(
                "kernel",
                Verdict::Caution,
                "different kernels — scheduler behavior follows the kernel".to_string(),
            );
        }
        _ => {
            check(
                "kernel",
                Verdict::Caution,
                "kernel unknown on at least one side".to_string(),
            );
        }
    }

    match (
        baseline.environment.interval_ms,
        comparison.environment.interval_ms,
    ) {
        (Some(base), Some(other))
            if base == other
                && baseline.environment.watchers == comparison.environment.watchers =>
        {
            check(
                "collection",
                Verdict::Same,
                format!(
                    "same profile ({})",
                    render_collection(&baseline.environment)
                ),
            );
        }
        (None, None) => {
            check(
                "collection",
                Verdict::Caution,
                "collection profile unrecorded on both sides".to_string(),
            );
        }
        _ => {
            check(
                "collection",
                Verdict::Caution,
                format!(
                    "different sampling ({} vs {}) — cadence shapes every rate",
                    render_collection(&baseline.environment),
                    render_collection(&comparison.environment)
                ),
            );
        }
    }

    match (
        &baseline.environment.ryuk_version,
        &comparison.environment.ryuk_version,
    ) {
        (Some(base), Some(other)) if base == other => {
            check("ryuk", Verdict::Same, format!("same observer ({base})"));
        }
        (Some(base), Some(other)) => {
            check(
                "ryuk",
                Verdict::Caution,
                format!("observer {base} vs {other} — the measurer changed too"),
            );
        }
        _ => {
            check(
                "ryuk",
                Verdict::Caution,
                "observer version unrecorded on at least one side".to_string(),
            );
        }
    }

    // Scheduler evidence is presence, not quantity: percentiles need both
    // sides measured, and loss on either side makes every total there a
    // lower bound.
    let sched = |session: &SessionMeta| session.scheduler.is_some();
    match (sched(baseline), sched(comparison)) {
        (true, true) => {
            check(
                "scheduler",
                Verdict::Same,
                "scheduler data on both sides".to_string(),
            );
        }
        (false, false) => {
            check(
                "scheduler",
                Verdict::Same,
                "no scheduler data on either side — wakeup comparison unavailable on both"
                    .to_string(),
            );
        }
        _ => {
            check(
                "scheduler",
                Verdict::Caution,
                "scheduler data is one-sided — wakeup comparison is one-sided too".to_string(),
            );
        }
    }

    let loss = |session: &SessionMeta| {
        session.dropped_samples
            + session.events_dropped
            + session
                .scheduler
                .as_ref()
                .map_or(0, |sched| sched.lost_events)
    };
    match (loss(baseline), loss(comparison)) {
        (0, 0) => {
            check(
                "loss",
                Verdict::Same,
                "no recorded drops on either side".to_string(),
            );
        }
        _ => {
            check(
                "loss",
                Verdict::Caution,
                "dropped observations on at least one side — totals there are lower bounds"
                    .to_string(),
            );
        }
    }

    let span = |session: &SessionMeta| {
        session
            .wall_end_secs
            .saturating_sub(session.wall_start_secs)
    };
    match (span(baseline), span(comparison)) {
        (0, _) | (_, 0) => {
            check(
                "span",
                Verdict::Caution,
                "a zero-length span — rates divide by almost nothing".to_string(),
            );
        }
        (base, other) => {
            let (shorter, longer) = if base < other {
                (base, other)
            } else {
                (other, base)
            };
            if longer <= shorter.saturating_mul(2) {
                check(
                    "span",
                    Verdict::Same,
                    "comparable run lengths — totals cover comparable spans".to_string(),
                );
            } else {
                check(
                    "span",
                    Verdict::Caution,
                    "run lengths differ widely — rates compare, totals cover different spans"
                        .to_string(),
                );
            }
        }
    }

    let stance = if checks
        .iter()
        .any(|check| check.verdict == Verdict::Mismatch)
    {
        Stance::Low
    } else if checks.iter().any(|check| check.verdict == Verdict::Caution) {
        Stance::Medium
    } else {
        Stance::High
    };

    let confidence = vec![
        MetricConfidence {
            metric: "CPU",
            level: level_for_counters(baseline, comparison),
            reason: counter_reason(baseline, comparison),
        },
        MetricConfidence {
            metric: "memory",
            level: level_for_counters(baseline, comparison),
            reason: counter_reason(baseline, comparison),
        },
        MetricConfidence {
            metric: "wakeups",
            level: level_for_wakeups(baseline, comparison),
            reason: wakeup_reason(baseline, comparison),
        },
    ];

    Comparability {
        provenance,
        checks,
        stance,
        confidence,
    }
}

/// Counter-derived metrics (CPU, RSS, ctxsw) trust the pipeline: drops on
/// either side cap confidence at MEDIUM, because a mean over missing
/// samples is a mean over what survived.
fn level_for_counters(baseline: &SessionMeta, comparison: &SessionMeta) -> Stance {
    if baseline.dropped_samples + comparison.dropped_samples > 0 {
        Stance::Medium
    } else {
        Stance::High
    }
}

fn counter_reason(baseline: &SessionMeta, comparison: &SessionMeta) -> String {
    if baseline.dropped_samples + comparison.dropped_samples > 0 {
        "dropped samples on at least one side".to_string()
    } else {
        "complete pipeline on both sides".to_string()
    }
}

/// Wakeup confidence follows the scheduler evidence: absent on both sides
/// is not LOW confidence in a number — there is no number, and the report
/// already says so. LOW is reserved for one-sided or lossy evidence that
/// could mislead.
fn level_for_wakeups(baseline: &SessionMeta, comparison: &SessionMeta) -> Stance {
    match (baseline.scheduler.as_ref(), comparison.scheduler.as_ref()) {
        (None, None) => Stance::High,
        (Some(_), None) | (None, Some(_)) => Stance::Low,
        (Some(base), Some(other)) => {
            if base.lost_events + other.lost_events > 0 {
                Stance::Low
            } else {
                Stance::High
            }
        }
    }
}

fn wakeup_reason(baseline: &SessionMeta, comparison: &SessionMeta) -> String {
    match (baseline.scheduler.as_ref(), comparison.scheduler.as_ref()) {
        (None, None) => "no scheduler data on either side — nothing to misread".to_string(),
        (Some(_), None) | (None, Some(_)) => "one-sided scheduler data".to_string(),
        (Some(base), Some(other)) => {
            if base.lost_events + other.lost_events > 0 {
                "lost scheduler events — totals are lower bounds".to_string()
            } else {
                "scheduler data on both sides, no loss".to_string()
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ryuk_core::identity::RunEnvironment;

    fn session(program: &str) -> SessionMeta {
        SessionMeta::provisional(1, 1, program, program, None, 1_700_000_000, 0)
    }

    fn with_environment(session: &mut SessionMeta) {
        session.wall_end_secs = session.wall_start_secs + 60;
        session.monotonic_end_nanos = Some(60_000_000_000);
        session.environment = RunEnvironment {
            kernel_release: Some("6.8.0".to_string()),
            git_commit: Some("8c1f2a9b4d3e5f60718293a4b5c6d7e8f90a1b2c".to_string()),
            git_branch: Some("main".to_string()),
            git_clean: Some(true),
            launcher: Some("run".to_string()),
            ryuk_version: Some("0.1.0".to_string()),
            interval_ms: Some(200),
            watchers: Some(vec!["cpu".to_string(), "rss".to_string()]),
        };
    }

    #[test]
    fn identical_runs_are_fully_comparable() {
        let mut base = session("my-server");
        with_environment(&mut base);
        let mut other = session("my-server");
        with_environment(&mut other);
        let result = assess(&base, &other);
        assert_eq!(result.stance, Stance::High);
        assert!(
            result
                .checks
                .iter()
                .all(|check| check.verdict == Verdict::Same),
            "{:?}",
            result.checks
        );
        assert!(
            result.provenance.iter().all(|fact| fact.same == Some(true)),
            "{:?}",
            result.provenance
        );
    }

    #[test]
    fn version_differences_scope_rather_than_undermine() {
        let mut base = session("my-server");
        with_environment(&mut base);
        let mut other = session("my-server");
        with_environment(&mut other);
        other.set_version("v2.3.0");
        base.set_version("v2.2.0");
        // Different commits, as expected across versions.
        other.environment.git_commit = Some("deadbeefdeadbeefdeadbeefdeadbeefdeadbeef".to_string());
        let result = assess(&base, &other);
        // The version difference is the point of the comparison, and the
        // commit difference follows it — neither is a caution.
        assert_eq!(result.stance, Stance::High);
        let version = result
            .checks
            .iter()
            .find(|check| check.topic == "version")
            .expect("version check");
        assert_eq!(version.verdict, Verdict::ExpectedDifference);
    }

    #[test]
    fn different_workloads_refuse_comparison() {
        let mut base = session("my-server");
        with_environment(&mut base);
        let mut other = session("postgres");
        with_environment(&mut other);
        let result = assess(&base, &other);
        assert_eq!(result.stance, Stance::Low);
    }

    #[test]
    fn unknown_context_is_a_caution_not_a_match() {
        // A pre-environment record against a captured one: the kernel fact
        // must read unknown, and the stance must not claim HIGH.
        let mut base = session("my-server");
        with_environment(&mut base);
        let mut other = session("my-server");
        other.wall_end_secs = other.wall_start_secs + 60;
        other.monotonic_end_nanos = Some(60_000_000_000);
        let result = assess(&base, &other);
        let kernel = result
            .provenance
            .iter()
            .find(|fact| fact.field == "kernel")
            .expect("kernel fact");
        assert_eq!(kernel.same, None);
        assert_eq!(kernel.comparison, "unknown");
        assert_eq!(result.stance, Stance::Medium);
    }

    #[test]
    fn one_sided_scheduler_data_marks_wakeups_low() {
        let mut base = session("my-server");
        with_environment(&mut base);
        let mut other = session("my-server");
        with_environment(&mut other);
        base.scheduler = Some(ryuk_storage::SchedulerSummary::default());
        let result = assess(&base, &other);
        let wakeups = result
            .confidence
            .iter()
            .find(|metric| metric.metric == "wakeups")
            .expect("wakeup confidence");
        assert_eq!(wakeups.level, Stance::Low);
        // Counter metrics are unaffected by scheduler one-sidedness.
        let cpu = result
            .confidence
            .iter()
            .find(|metric| metric.metric == "CPU")
            .expect("cpu confidence");
        assert_eq!(cpu.level, Stance::High);
    }

    #[test]
    fn same_label_on_different_commits_is_flagged() {
        let mut base = session("my-server");
        with_environment(&mut base);
        let mut other = session("my-server");
        with_environment(&mut other);
        other.environment.git_commit = Some("deadbeefdeadbeefdeadbeefdeadbeefdeadbeef".to_string());
        // Same version (none on either side... give both one label).
        base.set_version("v1");
        other.set_version("v1");
        let result = assess(&base, &other);
        let tree = result
            .checks
            .iter()
            .find(|check| check.topic == "source tree")
            .expect("tree check");
        assert_eq!(tree.verdict, Verdict::Caution);
        assert_eq!(result.stance, Stance::Medium);
    }
}
