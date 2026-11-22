//! analysis integration coverage.

use super::*;

/// The stored report names how the run ended, bounds the span in civil
/// time, and lists lifecycle events: an exec mid-run must be visible in
/// the read-back report, not only in the live one.
#[test]
fn stored_report_shows_outcome_span_and_lifecycle_events() {
    let dir = std::env::temp_dir().join(format!("ryuk-report-events-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("create temp dir");
    let db = dir.join("history.redb");

    let mut fixture = Command::new("sh")
        .args(["-c", "sleep 0.6; exec sleep 30"])
        .spawn()
        .expect("spawn exec fixture");
    let pid = fixture.id().to_string();
    let watch = Command::new(env!("CARGO_BIN_EXE_ryuk"))
        .args(["watch", &pid, "--duration", "1500ms", "--store"])
        .arg(&db)
        .env("RYUK_INTERVAL_MS", "200")
        .env_remove("RYUK_STORE")
        .output()
        .expect("run watch");
    let _ = fixture.kill();
    let _ = fixture.wait();
    assert_eq!(watch.status.code(), Some(0));

    let report = Command::new(env!("CARGO_BIN_EXE_ryuk"))
        .args(["report", "--store"])
        .arg(&db)
        .arg("latest")
        .env_remove("RYUK_STORE")
        .output()
        .expect("run report");
    let stdout = String::from_utf8_lossy(&report.stdout).to_string();
    assert_eq!(report.status.code(), Some(0), "{stdout}");
    assert!(stdout.contains("Outcome"), "{stdout}");
    assert!(
        stdout.contains("target still running at duration end"),
        "the target outlived the duration:\n{stdout}"
    );
    assert!(
        stdout.contains("→"),
        "span must bound civil start and end:\n{stdout}"
    );
    assert!(stdout.contains("Events"), "{stdout}");
    assert!(
        stdout.contains("possible exec"),
        "the exec must survive the store round trip:\n{stdout}"
    );

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn report_reads_latest_persisted_session_without_attaching() {
    let dir = std::env::temp_dir().join(format!("ryuk-report-cli-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("create temp dir");
    let db = dir.join("history.redb");

    let mut fixture = Command::new("sleep")
        .arg("30")
        .spawn()
        .expect("spawn fixture");
    let pid = fixture.id().to_string();
    let watch = Command::new(env!("CARGO_BIN_EXE_ryuk"))
        .args(["watch", &pid, "--duration", "900ms", "--store"])
        .arg(&db)
        .env("RYUK_INTERVAL_MS", "300")
        .env_remove("RYUK_STORE")
        .output()
        .expect("run watch");
    let _ = fixture.kill();
    let _ = fixture.wait();
    assert_eq!(
        watch.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&watch.stderr)
    );

    let report = Command::new(env!("CARGO_BIN_EXE_ryuk"))
        .args(["report", "--store"])
        .arg(&db)
        .env_remove("RYUK_STORE")
        .output()
        .expect("run report");
    let stdout = String::from_utf8_lossy(&report.stdout).to_string();
    assert_eq!(report.status.code(), Some(0), "{stdout}");
    assert!(
        stdout.contains("RYUK REPORT — Process Performance Dossier"),
        "{stdout}"
    );
    assert!(stdout.contains("session #0"), "{stdout}");
    // Provenance stays on the report: a reader has to know where the
    // numbers came from before trusting them (AGENTS.md §18).
    assert!(
        stdout.contains("procfs cumulative counters"),
        "the report must state its measurement source:\n{stdout}"
    );
    assert!(
        stdout.contains("eBPF unavailable"),
        "a session with no scheduler source must say so:\n{stdout}"
    );

    let missing = Command::new(env!("CARGO_BIN_EXE_ryuk"))
        .arg("report")
        .env("XDG_DATA_HOME", dir.join("empty-data"))
        .env_remove("RYUK_STORE")
        .output()
        .expect("run report without store");
    assert_eq!(missing.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&missing.stderr).contains("no persisted sessions found"));
    let _ = std::fs::remove_dir_all(&dir);
}

/// `diff` explains both what changed and whether the comparison deserves
/// trust: provenance facts, a structured comparability assessment, and
/// per-metric confidence — for two versions of one program.
#[test]
fn diff_explains_provenance_and_trust() {
    let dir = std::env::temp_dir().join(format!("ryuk-diff-trust-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("create temp dir");
    let db = dir.join("history.redb");

    for version in ["v1", "v2"] {
        let launched = Command::new(env!("CARGO_BIN_EXE_ryuk"))
            .args([
                "run",
                "--program",
                "diffme",
                "--program-version",
                version,
                "--store",
            ])
            .arg(&db)
            .args(["--", "sleep", "2"])
            .env("RYUK_INTERVAL_MS", "200")
            .env_remove("RYUK_STORE")
            .output()
            .expect("run ryuk");
        assert_eq!(launched.status.code(), Some(0));
    }

    let diff = Command::new(env!("CARGO_BIN_EXE_ryuk"))
        .args(["diff", "--store"])
        .arg(&db)
        .args(["program:diffme@v1", "program:diffme@v2"])
        .env_remove("RYUK_STORE")
        .output()
        .expect("run diff");
    let stdout = String::from_utf8_lossy(&diff.stdout).to_string();
    assert_eq!(diff.status.code(), Some(0), "{stdout}");
    // Provenance: the version difference is stated as a fact.
    assert!(stdout.contains("Provenance"), "{stdout}");
    assert!(stdout.contains("v1"), "{stdout}");
    assert!(stdout.contains("v2"), "{stdout}");
    // Comparability: the version difference scopes rather than undermines.
    assert!(stdout.contains("Comparability"), "{stdout}");
    assert!(stdout.contains("stance"), "{stdout}");
    assert!(stdout.contains("version effects, not noise"), "{stdout}");
    // Confidence is metric-specific, not one opaque score.
    assert!(stdout.contains("Confidence"), "{stdout}");
    assert!(stdout.contains("wakeups"), "{stdout}");

    let _ = std::fs::remove_dir_all(&dir);
}

/// `diff --store <file>` with no positional refs must pick the two newest
/// distinct sessions, not diff the newest against itself (REVIEW §2.5).
#[test]
fn diff_with_store_and_no_refs_compares_two_distinct_runs() {
    let dir = std::env::temp_dir().join(format!("ryuk-diff-default-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("create temp dir");
    let db = dir.join("history.redb");
    for _ in 0..2 {
        let mut fixture = Command::new("sleep")
            .arg("30")
            .spawn()
            .expect("spawn `sleep` fixture");
        let pid = fixture.id().to_string();
        let seeded = Command::new(env!("CARGO_BIN_EXE_ryuk"))
            .args(["watch", &pid, "--duration", "600ms", "--store"])
            .arg(&db)
            .env("RYUK_INTERVAL_MS", "300")
            .env_remove("RYUK_STORE")
            .output()
            .expect("seed session");
        let _ = fixture.kill();
        let _ = fixture.wait();
        assert_eq!(seeded.status.code(), Some(0));
    }
    let diff = Command::new(env!("CARGO_BIN_EXE_ryuk"))
        .args(["diff", "--store"])
        .arg(&db)
        .env_remove("RYUK_STORE")
        .output()
        .expect("run diff");
    let stdout = String::from_utf8_lossy(&diff.stdout).to_string();
    let stderr = String::from_utf8_lossy(&diff.stderr).to_string();
    assert_eq!(diff.status.code(), Some(0), "{stdout}\n{stderr}");
    assert!(
        stdout.contains("session #0") && stdout.contains("session #1"),
        "two different runs must be compared: {stdout}"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// `diff` finds where runs part ways: a CPU burner against an idle sleeper
/// diverges across the whole run, with per-metric deltas naming the move.
#[test]
fn diff_finds_divergence_regions_between_different_workloads() {
    let dir = std::env::temp_dir().join(format!("ryuk-diff-div-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("create temp dir");
    let db = dir.join("history.redb");

    let burn = Command::new(env!("CARGO_BIN_EXE_ryuk"))
        .args(["run", "--program", "burn", "--store"])
        .arg(&db)
        .args([
            "--",
            "sh",
            "-c",
            "end=$((SECONDS+4)); while [ $SECONDS -lt $end ]; do :; done",
        ])
        .env("RYUK_INTERVAL_MS", "200")
        .env_remove("RYUK_STORE")
        .output()
        .expect("run burner");
    assert_eq!(burn.status.code(), Some(0));
    let idle = Command::new(env!("CARGO_BIN_EXE_ryuk"))
        .args(["run", "--program", "idle", "--store"])
        .arg(&db)
        .args(["--", "sleep", "4"])
        .env("RYUK_INTERVAL_MS", "200")
        .env_remove("RYUK_STORE")
        .output()
        .expect("run sleeper");
    assert_eq!(idle.status.code(), Some(0));

    let diff = Command::new(env!("CARGO_BIN_EXE_ryuk"))
        .args(["diff", "--store"])
        .arg(&db)
        .args(["program:burn", "program:idle"])
        .env_remove("RYUK_STORE")
        .output()
        .expect("run diff");
    let stdout = String::from_utf8_lossy(&diff.stdout).to_string();
    assert_eq!(diff.status.code(), Some(0), "{stdout}");
    assert!(stdout.contains("Divergence"), "{stdout}");
    assert!(stdout.contains("region(s) diverged"), "{stdout}");
    assert!(
        stdout.contains("of run"),
        "regions are run-relative:\n{stdout}"
    );
    // The CPU move dominates, in percentage points with both ends shown.
    assert!(stdout.contains("pp"), "{stdout}");

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn diff_comparisons_render_measurements_from_two_sessions() {
    let dir = std::env::temp_dir().join(format!("ryuk-diff-cli-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("create temp dir");
    let db = dir.join("history.redb");

    for _ in 0..2 {
        let mut fixture = Command::new("sleep")
            .arg("30")
            .spawn()
            .expect("spawn fixture");
        let pid = fixture.id().to_string();
        let watch = Command::new(env!("CARGO_BIN_EXE_ryuk"))
            .args(["watch", &pid, "--duration", "700ms", "--store"])
            .arg(&db)
            .env("RYUK_INTERVAL_MS", "200")
            .env_remove("RYUK_STORE")
            .output()
            .expect("run watch");
        let _ = fixture.kill();
        let _ = fixture.wait();
        assert_eq!(
            watch.status.code(),
            Some(0),
            "{}",
            String::from_utf8_lossy(&watch.stderr)
        );
    }

    let diff = Command::new(env!("CARGO_BIN_EXE_ryuk"))
        .args(["diff", "--store"])
        .arg(&db)
        .args(["--from", "0", "--to", "1"])
        .env_remove("RYUK_STORE")
        .output()
        .expect("run diff");
    let stdout = String::from_utf8_lossy(&diff.stdout).to_string();
    assert_eq!(
        diff.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&diff.stderr)
    );
    assert!(
        stdout.contains("RYUK DIFF — Session Comparison"),
        "{stdout}"
    );
    assert!(stdout.contains("session #0"), "{stdout}");
    assert!(stdout.contains("session #1"), "{stdout}");
    assert!(stdout.contains("CPU mean"), "{stdout}");
    assert!(stdout.contains("RSS last"), "{stdout}");
    assert!(
        stdout.contains("baseline  unavailable"),
        "both sessions had no scheduler source, and that must read as an absence:\n{stdout}"
    );

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn timeline_is_bounded_and_reports_truncation() {
    let dir = std::env::temp_dir().join(format!("ryuk-timeline-cli-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("create temp dir");
    let db = dir.join("history.redb");
    let mut fixture = Command::new("sleep")
        .arg("30")
        .spawn()
        .expect("spawn fixture");
    let pid = fixture.id().to_string();
    let watch = Command::new(env!("CARGO_BIN_EXE_ryuk"))
        .args(["watch", &pid, "--duration", "900ms", "--store"])
        .arg(&db)
        .env("RYUK_INTERVAL_MS", "200")
        .env_remove("RYUK_STORE")
        .output()
        .expect("run watch");
    let _ = fixture.kill();
    let _ = fixture.wait();
    assert_eq!(
        watch.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&watch.stderr)
    );

    let timeline = Command::new(env!("CARGO_BIN_EXE_ryuk"))
        .args(["timeline", "--store"])
        .arg(&db)
        .args(["--limit", "1"])
        .env_remove("RYUK_STORE")
        .output()
        .expect("run timeline");
    let stdout = String::from_utf8_lossy(&timeline.stdout).to_string();
    assert_eq!(
        timeline.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&timeline.stderr)
    );
    // Truncation has to be visible, and it now names the flag that caused it.
    assert!(stdout.contains("1 (truncated by --limit)"), "{stdout}");
    // The elapsed column is a human duration, not a raw float of seconds.
    assert!(stdout.contains("ELAPSED"), "{stdout}");
    assert!(stdout.contains("0s"), "{stdout}");

    let invalid = Command::new(env!("CARGO_BIN_EXE_ryuk"))
        .args(["timeline", "--store"])
        .arg(&db)
        .args(["--limit", "0"])
        .env_remove("RYUK_STORE")
        .output()
        .expect("run invalid timeline");
    assert_eq!(invalid.status.code(), Some(1));

    let _ = std::fs::remove_dir_all(&dir);
}

/// Each catalog row carries its own store path, so `trend` renders real
/// sample-derived metrics even without a global `--store`. It must not
/// print a column of dashes that reads as "nothing happened" (§3.5).
#[test]
fn trend_without_store_reads_each_sessions_own_file() {
    let (root, _) = seed_one_session("trend-no-store");
    let output = Command::new(env!("CARGO_BIN_EXE_ryuk"))
        .arg("trend")
        .env("XDG_DATA_HOME", root.join("data"))
        .env_remove("RYUK_STORE")
        .output()
        .expect("run trend");
    let stdout = String::from_utf8_lossy(&output.stdout).to_string();
    assert_eq!(output.status.code(), Some(0), "{stdout}");
    assert!(
        !stdout.contains("no --store"),
        "per-session paths make the caveat obsolete: {stdout}"
    );
    assert!(
        !stdout.contains("NaN"),
        "absence must not print as NaN: {stdout}"
    );
    // A real CPU percentage, with its decimals intact — `.2` on a
    // preformatted String used to truncate "12.34%" to "12%".
    assert!(
        stdout
            .lines()
            .any(|line| line.contains('%') && line.chars().any(|c| c.is_ascii_digit())),
        "{stdout}"
    );
    let _ = std::fs::remove_dir_all(root);
}

/// `similar` also uses each session's own file. With a single seeded run
/// there are no neighbors, which must be said plainly instead of blaming
/// a missing `--store` or scoring an empty fingerprint as zero.
#[test]
fn similar_without_store_uses_each_sessions_own_file() {
    let (root, _) = seed_one_session("similar-no-store");
    let output = Command::new(env!("CARGO_BIN_EXE_ryuk"))
        .arg("similar")
        .env("XDG_DATA_HOME", root.join("data"))
        .env_remove("RYUK_STORE")
        .output()
        .expect("run similar");
    let stdout = String::from_utf8_lossy(&output.stdout).to_string();
    assert_eq!(output.status.code(), Some(0), "{stdout}");
    assert!(
        !stdout.contains("cannot be ranked"),
        "samples are reachable without --store: {stdout}"
    );
    assert!(
        stdout.contains("no other runs in history"),
        "the only run is the reference itself: {stdout}"
    );
    assert!(
        !stdout.contains("placeholder irrelevant"),
        "debug placeholder must be gone: {stdout}"
    );
    let _ = std::fs::remove_dir_all(root);
}

/// `check` must read each run from the path its `RunRef` resolved to.
/// Dropping that handle and falling back to the CLI `--store` made every
/// catalog-mode invocation fail with "no store configured" (REVIEW §2.4).
#[test]
fn check_without_store_uses_the_catalog_paths() {
    let (root, _) = seed_one_session("check-catalog");
    let output = Command::new(env!("CARGO_BIN_EXE_ryuk"))
        .args(["check", "latest", "--against", "latest"])
        .env("XDG_DATA_HOME", root.join("data"))
        .env_remove("RYUK_STORE")
        .output()
        .expect("run check");
    let stdout = String::from_utf8_lossy(&output.stdout).to_string();
    let stderr = String::from_utf8_lossy(&output.stderr).to_string();
    assert_eq!(
        output.status.code(),
        Some(0),
        "stdout: {stdout}\nstderr: {stderr}"
    );
    assert!(!stderr.contains("no store configured"), "{stderr}");
    assert!(stdout.contains("RYUK REGRESSION CHECK"), "{stdout}");
    assert!(
        stdout.contains("P99 latency") && stdout.contains("2.0ms"),
        "latency uses its millisecond limit, not a percent: {stdout}"
    );
    let _ = std::fs::remove_dir_all(root);
}

/// Session files accumulate one per run. `store prune` is the explicit,
/// user-invoked bound; it must report what it removed and never delete
/// without a limit (REVIEW §4).
#[test]
fn store_prune_bounds_session_files_explicitly() {
    let root = std::env::temp_dir().join(format!("ryuk-store-prune-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    let sessions = root.join("data/ryuk/sessions");
    std::fs::create_dir_all(&sessions).expect("sessions dir");
    for index in 0..3 {
        let mut fixture = Command::new("sleep")
            .arg("30")
            .spawn()
            .expect("spawn `sleep` fixture");
        let pid = fixture.id().to_string();
        let db = sessions.join(format!("s{index}.redb"));
        let output = Command::new(env!("CARGO_BIN_EXE_ryuk"))
            .args(["watch", &pid, "--duration", "600ms", "--store"])
            .arg(&db)
            .env("RYUK_INTERVAL_MS", "300")
            .env_remove("RYUK_STORE")
            .output()
            .expect("seed session");
        let _ = fixture.kill();
        let _ = fixture.wait();
        assert_eq!(output.status.code(), Some(0));
    }
    let count = || {
        std::fs::read_dir(&sessions)
            .expect("read sessions")
            .filter(|entry| {
                entry
                    .as_ref()
                    .is_ok_and(|entry| entry.path().extension().is_some_and(|ext| ext == "redb"))
            })
            .count()
    };
    assert_eq!(count(), 3);

    let no_bound = Command::new(env!("CARGO_BIN_EXE_ryuk"))
        .args(["store", "prune"])
        .env("XDG_DATA_HOME", root.join("data"))
        .env_remove("RYUK_STORE")
        .output()
        .expect("prune without a bound");
    assert_eq!(no_bound.status.code(), Some(1));
    assert_eq!(count(), 3, "no bound must never delete");

    let prune = Command::new(env!("CARGO_BIN_EXE_ryuk"))
        .args(["store", "prune", "--max-files", "1"])
        .env("XDG_DATA_HOME", root.join("data"))
        .env_remove("RYUK_STORE")
        .output()
        .expect("prune with a bound");
    let stdout = String::from_utf8_lossy(&prune.stdout).to_string();
    assert_eq!(prune.status.code(), Some(0), "{stdout}");
    assert!(
        stdout.contains("Removed") && stdout.contains("2 file(s)"),
        "{stdout}"
    );
    assert_eq!(count(), 1);
    let _ = std::fs::remove_dir_all(root);
}

/// With a store, both commands render real numbers and no placeholders.
#[test]
fn history_commands_with_a_store_render_real_metrics() {
    let (root, db) = seed_one_session("with-store");

    let trend = Command::new(env!("CARGO_BIN_EXE_ryuk"))
        .args(["trend", "--store"])
        .arg(&db)
        .output()
        .expect("run trend");
    let trend_text = String::from_utf8_lossy(&trend.stdout).to_string();
    assert_eq!(trend.status.code(), Some(0), "{trend_text}");
    assert!(!trend_text.contains("NaN"), "{trend_text}");
    assert!(trend_text.contains("CPU%"), "{trend_text}");

    let similar = Command::new(env!("CARGO_BIN_EXE_ryuk"))
        .args(["similar", "--store"])
        .arg(&db)
        .output()
        .expect("run similar");
    let similar_text = String::from_utf8_lossy(&similar.stdout).to_string();
    let similar_stderr = String::from_utf8_lossy(&similar.stderr).to_string();
    assert_eq!(
        similar.status.code(),
        Some(0),
        "stdout:\n{similar_text}\nstderr:\n{similar_stderr}"
    );
    assert!(
        similar_text.contains("(no other runs in history)"),
        "{similar_text}"
    );
    assert!(!similar_text.contains("placeholder"), "{similar_text}");

    let json = Command::new(env!("CARGO_BIN_EXE_ryuk"))
        .args(["similar", "--json", "--store"])
        .arg(&db)
        .output()
        .expect("similar --json");
    let json_text = String::from_utf8_lossy(&json.stdout).to_string();
    assert_eq!(json.status.code(), Some(0), "{json_text}");
    let parsed: serde_json::Value = serde_json::from_str(&json_text).expect("valid JSON");
    assert_eq!(parsed["format_version"], 1);
    assert!(parsed["neighbors"].is_array());
    assert!(
        !json_text.contains("\u{1b}"),
        "machine output must carry no escapes"
    );
    let _ = std::fs::remove_dir_all(root);
}

/// Missing evidence is reported as `NOT_COMPARED`, never as a pass:
/// automation must be able to tell "within threshold" from "no data".
#[test]
fn check_json_distinguishes_skipped_metrics_from_passes() {
    let (root, _) = seed_one_session("check-missing");
    let output = Command::new(env!("CARGO_BIN_EXE_ryuk"))
        .args(["check", "latest", "--against", "latest", "--json"])
        .env("XDG_DATA_HOME", root.join("data"))
        .env_remove("RYUK_STORE")
        .output()
        .expect("run check");
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert_eq!(output.status.code(), Some(0), "{stdout}");
    let parsed: serde_json::Value = serde_json::from_str(&stdout).expect("valid json");
    let rows = parsed["rows"].as_array().expect("rows");
    assert!(
        rows.iter().any(|row| {
            row["status"] == "NOT_COMPARED" && row["pass"].is_null() && row["delta"].is_null()
        }),
        "a missing metric must be null, not true: {stdout}"
    );
    assert_eq!(parsed["status"], "INCOMPLETE", "{stdout}");

    let strict = Command::new(env!("CARGO_BIN_EXE_ryuk"))
        .args(["check", "latest", "--against", "latest", "--require-all"])
        .env("XDG_DATA_HOME", root.join("data"))
        .env_remove("RYUK_STORE")
        .output()
        .expect("run strict check");
    assert_eq!(strict.status.code(), Some(2), "--require-all must fail");
    let _ = std::fs::remove_dir_all(root);
}
