//! CLI-level integration tests: the compiled `ryuk` binary, end to end.
//!
//! These exercise the exit-code table as much as the features: `1` for
//! anything the operator typed wrong, `2` reserved for a run that failed
//! mid-way, `0` for a run that produced a report.

use std::process::Command;
use std::time::Duration;

/// Checklist: `usage::test::command!("ryuk", "watch", "--help")` succeeds
/// and documents the `watch` subcommand.
#[test]
fn watch_help_documents_the_subcommand() {
    let output = usage::test::command!("ryuk", "watch", "--help").assert_success();
    let text = output.stdout_text();
    assert!(
        text.contains("watch"),
        "help should name the subcommand:\n{text}"
    );
    assert!(
        text.contains("--duration"),
        "help should document --duration:\n{text}"
    );
}

/// Root help lists `watch` — and nothing stubbed from later phases.
#[test]
fn root_help_lists_only_real_subcommands() {
    let output = usage::test::command!("ryuk", "--help").assert_success();
    let text = output.stdout_text();
    assert!(text.contains("watch"), "{text}");
    assert!(text.contains("report"), "{text}");
    assert!(text.contains("diff"), "{text}");
    assert!(text.contains("export"), "{text}");
    assert!(text.contains("timeline"), "{text}");
    for later_phase in ["compare", "baseline"] {
        assert!(
            !text.contains(later_phase),
            "later-phase command '{later_phase}' must not be stubbed yet:\n{text}"
        );
    }
}

/// `--version` answers on stdout and exits 0, like any other question.
#[test]
fn version_answers_and_exits_zero() {
    let output = usage::test::command!("ryuk", "--version").assert_success();
    assert!(
        output.stdout_text().starts_with("ryuk "),
        "{}",
        output.stdout_text()
    );
}

/// An unknown subcommand is a usage error and exits `1` — `2` is
/// reserved for a run that failed mid-way (AGENT.md exit table).
#[test]
fn unknown_subcommand_exits_one() {
    let output = usage::test::command!("ryuk", "frobnicate");
    assert_eq!(output.status.code(), Some(1));
    assert!(
        !output.stderr.is_empty(),
        "a usage error must explain itself on stderr"
    );
}

/// A malformed flag value is likewise exit `1`.
#[test]
fn malformed_flag_value_exits_one() {
    let pid = std::process::id().to_string();
    let output = usage::test::command!("ryuk", "watch", &pid, "--duration", "banana");
    assert_eq!(output.status.code(), Some(1));
    assert!(
        output.stderr_text().contains("banana"),
        "the bad value should be named:\n{}",
        output.stderr_text()
    );
}

/// No duration anywhere is a usage error that explains both places it
/// could have come from — never a silent hang.
#[test]
fn missing_duration_exits_one() {
    let pid = std::process::id().to_string();
    let output = usage::test::command!("ryuk", "watch", &pid);
    assert_eq!(output.status.code(), Some(1));
    assert!(
        output.stderr_text().contains("--duration"),
        "{}",
        output.stderr_text()
    );
}

/// A PID that cannot exist is a usage error: target not found at start.
#[test]
fn missing_target_exits_one() {
    let pid_max = std::fs::read_to_string("/proc/sys/kernel/pid_max").expect("read pid_max");
    let output = Command::new(env!("CARGO_BIN_EXE_ryuk"))
        .args(["watch", pid_max.trim(), "--duration", "1s"])
        .output()
        .expect("run ryuk");
    assert_eq!(output.status.code(), Some(1));
    assert!(
        String::from_utf8_lossy(&output.stderr).contains("no process with pid"),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
}

/// Phase 1 acceptance, as a test: watch a real process briefly, get a
/// plain-text report with CPU and memory numbers, exit 0.
#[test]
fn watches_a_real_process_to_completion() {
    let mut fixture = Command::new("sleep")
        .arg("30")
        .spawn()
        .expect("spawn `sleep` fixture");
    let pid = fixture.id().to_string();

    let output = Command::new(env!("CARGO_BIN_EXE_ryuk"))
        .args(["watch", &pid, "--duration", "900ms"])
        .env("RYUK_INTERVAL_MS", "300")
        .output()
        .expect("run ryuk");

    let _ = fixture.kill();
    let _ = fixture.wait();

    let stdout = String::from_utf8_lossy(&output.stdout).to_string();
    let stderr = String::from_utf8_lossy(&output.stderr).to_string();
    assert_eq!(
        output.status.code(),
        Some(0),
        "stdout:\n{stdout}\nstderr:\n{stderr}"
    );
    assert!(stdout.contains("cpu"), "{stdout}");
    assert!(stdout.contains("memory rss"), "{stdout}");
    assert!(stdout.contains("ctxsw"), "{stdout}");
    assert!(stdout.contains("io "), "{stdout}");
    // A healthy run with a fast sink loses nothing: no telemetry-loss
    // line may appear.
    assert!(
        !stdout.contains("dropped under backpressure"),
        "a healthy run must not report loss:\n{stdout}"
    );
    assert!(
        stdout.contains("target still running at duration end"),
        "{stdout}"
    );
}

/// A target that dies mid-run finalizes with a report and exit 0 — the
/// ROADMAP's "not a crash" criterion, verified against a real process.
#[test]
fn target_exiting_mid_run_finalizes_cleanly() {
    let mut fixture = Command::new("sleep")
        .arg("30")
        .spawn()
        .expect("spawn `sleep` fixture");
    let pid = fixture.id().to_string();

    let killer = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(250));
        let _ = fixture.kill();
        let _ = fixture.wait();
    });

    let output = Command::new(env!("CARGO_BIN_EXE_ryuk"))
        .args(["watch", &pid, "--duration", "3s"])
        .env("RYUK_INTERVAL_MS", "200")
        .output()
        .expect("run ryuk");
    killer.join().expect("killer thread");

    let stdout = String::from_utf8_lossy(&output.stdout).to_string();
    let stderr = String::from_utf8_lossy(&output.stderr).to_string();
    assert_eq!(
        output.status.code(),
        Some(0),
        "stdout:\n{stdout}\nstderr:\n{stderr}"
    );
    assert!(stdout.contains("target exited after tick"), "{stdout}");
}

/// Settings reach the run through the environment, and a watcher name
/// the phase does not know is a config error rather than a silent no-op.
#[test]
fn unknown_watcher_name_exits_one() {
    let pid = std::process::id().to_string();
    let output = Command::new(env!("CARGO_BIN_EXE_ryuk"))
        .args(["watch", &pid, "--duration", "1s"])
        .env("RYUK_WATCHERS", "cpu,cpui")
        .output()
        .expect("run ryuk");
    assert_eq!(output.status.code(), Some(1));
    assert!(
        String::from_utf8_lossy(&output.stderr).contains("unknown watcher"),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
}

/// Disabling a watcher removes its line from the report — settings
/// really do drive behavior, not just documentation.
#[test]
fn disabled_watcher_is_absent_from_the_report() {
    let mut fixture = Command::new("sleep")
        .arg("30")
        .spawn()
        .expect("spawn `sleep` fixture");
    let pid = fixture.id().to_string();

    let output = Command::new(env!("CARGO_BIN_EXE_ryuk"))
        .args(["watch", &pid, "--duration", "600ms"])
        .env("RYUK_INTERVAL_MS", "300")
        .env("RYUK_WATCHERS", "memory")
        .output()
        .expect("run ryuk");

    let _ = fixture.kill();
    let _ = fixture.wait();

    let stdout = String::from_utf8_lossy(&output.stdout).to_string();
    assert_eq!(output.status.code(), Some(0), "{stdout}");
    assert!(stdout.contains("memory rss"), "{stdout}");
    // Default cadence is 10: a 600ms run at 300ms intervals only has
    // ~2 ticks, but tick 0 always collects PSS (when readable here).
    assert!(
        stdout.contains("memory pss  mean") || stdout.contains("memory pss  unavailable"),
        "pss line must be present or honestly unavailable:\n{stdout}"
    );
    assert!(
        !stdout.contains("cpu "),
        "cpu line should be gone:\n{stdout}"
    );
    assert!(
        !stdout.contains("ctxsw"),
        "ctxsw line should be gone:\n{stdout}"
    );
    assert!(!stdout.contains("io "), "io line should be gone:\n{stdout}");
}

/// A busy target registers real CPU: a tight loop over several
/// intervals must not report a 0.00% mean.
#[test]
fn busy_process_registers_cpu() {
    let mut fixture = Command::new("sh")
        .args(["-c", "while true; do :; done"])
        .spawn()
        .expect("spawn busy fixture");
    let pid = fixture.id().to_string();

    let output = Command::new(env!("CARGO_BIN_EXE_ryuk"))
        .args(["watch", &pid, "--duration", "900ms"])
        .env("RYUK_INTERVAL_MS", "300")
        .output()
        .expect("run ryuk");

    let _ = fixture.kill();
    let _ = fixture.wait();

    let stdout = String::from_utf8_lossy(&output.stdout).to_string();
    assert_eq!(output.status.code(), Some(0), "{stdout}");
    assert!(
        !stdout.contains("mean 0.00%"),
        "a busy loop must register CPU:\n{stdout}"
    );
}

/// An I/O-heavy target registers storage bytes: the shell's own
/// redirected writes (a builtin loop, so the writes belong to the
/// watched PID, not a child) show up on the io line when every tick
/// collects. A trailing `sleep` keeps the PID alive for the whole run
/// so the test never races the writer finishing early.
#[test]
fn io_heavy_process_registers_bytes() {
    let dir = std::env::temp_dir().join(format!("ryuk-io-test-{}", std::process::id()));
    std::fs::create_dir_all(&dir).expect("create temp dir");
    let file = dir.join("out.txt");
    let mut fixture = Command::new("sh")
        .args([
            "-c",
            &format!(
                "for i in $(seq 1 3000); do echo line-$i-content-padding; done > {}; sleep 30",
                file.display()
            ),
        ])
        .spawn()
        .expect("spawn io fixture");
    let pid = fixture.id().to_string();

    let output = Command::new(env!("CARGO_BIN_EXE_ryuk"))
        .args(["watch", &pid, "--duration", "1s"])
        .env("RYUK_INTERVAL_MS", "200")
        .env("RYUK_WATCHERS", "io")
        .env("RYUK_IO_EVERY_N_TICKS", "1")
        .output()
        .expect("run ryuk");

    let _ = fixture.kill();
    let _ = fixture.wait();
    let _ = std::fs::remove_dir_all(&dir);

    let stdout = String::from_utf8_lossy(&output.stdout).to_string();
    let stderr = String::from_utf8_lossy(&output.stderr).to_string();
    assert_eq!(
        output.status.code(),
        Some(0),
        "stdout:\n{stdout}\nstderr:\n{stderr}"
    );
    assert!(stdout.contains("written"), "{stdout}");
    assert!(
        !stdout.contains("no collected intervals"),
        "every-tick I/O must produce evidence:\n{stdout}"
    );
    // 3000 redirected lines are tens of KiB of write-syscall traffic in
    // the watched shell itself: the traffic figure must show evidence,
    // not zeros. (The *storage* figure may still read zero — buffered
    // writes reach the disk layer on writeback, not on write().)
    assert!(
        !stdout.contains("written 0 B ("),
        "the writer's syscall traffic must register:\n{stdout}"
    );
}

/// A target that execs mid-run surfaces a lifecycle event: `sh` becomes
/// `sleep` in the same PID, and the report says so (as a suspicion —
/// comm-change is a heuristic, not proof).
#[test]
fn exec_mid_run_surfaces_an_event() {
    let mut fixture = Command::new("sh")
        .args(["-c", "sleep 0.6; exec sleep 30"])
        .spawn()
        .expect("spawn exec fixture");
    let pid = fixture.id().to_string();

    let output = Command::new(env!("CARGO_BIN_EXE_ryuk"))
        .args(["watch", &pid, "--duration", "1500ms"])
        .env("RYUK_INTERVAL_MS", "200")
        .output()
        .expect("run ryuk");

    let _ = fixture.kill();
    let _ = fixture.wait();

    let stdout = String::from_utf8_lossy(&output.stdout).to_string();
    let stderr = String::from_utf8_lossy(&output.stderr).to_string();
    assert_eq!(
        output.status.code(),
        Some(0),
        "stdout:\n{stdout}\nstderr:\n{stderr}"
    );
    assert!(
        stdout.contains("possible exec"),
        "comm sh → sleep should surface:\n{stdout}"
    );
}

/// `watch --store` persists chunked history and reports from it: the
/// store file exists afterwards, the report carries a storage section
/// with a session id, and the metric lines still render — derived from
/// the read-back, not a shadow copy.
#[test]
fn store_flag_persists_history_and_reports_from_it() {
    let dir = std::env::temp_dir().join(format!("ryuk-store-cli-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("create temp dir");
    let db = dir.join("history.redb");

    let mut fixture = Command::new("sleep")
        .arg("30")
        .spawn()
        .expect("spawn `sleep` fixture");
    let pid = fixture.id().to_string();

    let output = Command::new(env!("CARGO_BIN_EXE_ryuk"))
        .args(["watch", &pid, "--duration", "900ms", "--store"])
        .arg(&db)
        .env("RYUK_INTERVAL_MS", "300")
        .env_remove("RYUK_STORE")
        .output()
        .expect("run ryuk");

    let _ = fixture.kill();
    let _ = fixture.wait();

    let stdout = String::from_utf8_lossy(&output.stdout).to_string();
    let stderr = String::from_utf8_lossy(&output.stderr).to_string();
    assert_eq!(
        output.status.code(),
        Some(0),
        "stdout:\n{stdout}\nstderr:\n{stderr}"
    );
    // The storage section: two-space header indent distinguishes it from
    // the io section's `storage read …` continuation lines.
    assert!(stdout.contains("  storage     "), "{stdout}");
    assert!(stdout.contains("session 0"), "{stdout}");
    assert!(stdout.contains("sample(s) persisted"), "{stdout}");
    // A healthy persisted run loses nothing and prunes nothing: no
    // loss line, no degraded-mode line may appear.
    assert!(!stdout.contains("unpersisted"), "{stdout}");
    assert!(!stdout.contains("pruned"), "{stdout}");
    // Metric lines still render — from the read-back.
    assert!(stdout.contains("cpu"), "{stdout}");

    let meta = std::fs::metadata(&db).expect("store file exists");
    assert!(meta.len() > 0, "the store file must hold history");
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
    assert!(stdout.contains("plain historical report"), "{stdout}");
    assert!(stdout.contains("session     0"), "{stdout}");
    assert!(
        stdout.contains("source      procfs cumulative counters"),
        "{stdout}"
    );
    assert!(stdout.contains("scheduler   unavailable"), "{stdout}");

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
    assert!(stdout.contains("measurement comparison"), "{stdout}");
    assert!(stdout.contains("baseline    session 0"), "{stdout}");
    assert!(stdout.contains("comparison  session 1"), "{stdout}");
    assert!(stdout.contains("cpu mean"), "{stdout}");
    assert!(
        stdout.contains("scheduler   baseline unavailable"),
        "{stdout}"
    );

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn export_writes_raw_session_json() {
    let dir = std::env::temp_dir().join(format!("ryuk-export-cli-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("create temp dir");
    let db = dir.join("history.redb");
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

    let export = Command::new(env!("CARGO_BIN_EXE_ryuk"))
        .args(["export", "--store"])
        .arg(&db)
        .env_remove("RYUK_STORE")
        .output()
        .expect("run export");
    let stdout = String::from_utf8_lossy(&export.stdout).to_string();
    assert_eq!(
        export.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&export.stderr)
    );
    assert!(stdout.contains("\"format_version\": 1"), "{stdout}");
    assert!(stdout.contains("\"samples\""), "{stdout}");
    assert!(stdout.contains("\"cpu_ticks\""), "{stdout}");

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
    assert!(
        stdout.contains("points      1 (truncated by limit)"),
        "{stdout}"
    );
    assert!(stdout.contains("+0.000s"), "{stdout}");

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

/// Without `--store` (and no `RYUK_STORE` in the environment) no
/// history is written and no storage section appears: observation
/// without persistence is the default.
#[test]
fn no_store_flag_means_no_storage_section() {
    let mut fixture = Command::new("sleep")
        .arg("30")
        .spawn()
        .expect("spawn `sleep` fixture");
    let pid = fixture.id().to_string();

    let output = Command::new(env!("CARGO_BIN_EXE_ryuk"))
        .args(["watch", &pid, "--duration", "600ms"])
        .env("RYUK_INTERVAL_MS", "300")
        .env_remove("RYUK_STORE")
        .output()
        .expect("run ryuk");

    let _ = fixture.kill();
    let _ = fixture.wait();

    let stdout = String::from_utf8_lossy(&output.stdout).to_string();
    assert_eq!(output.status.code(), Some(0), "{stdout}");
    assert!(!stdout.contains("  storage     "), "{stdout}");
}

/// A store path that cannot be opened is a usage error (exit 1): bad
/// config, reported before any observation runs.
#[test]
fn unopenable_store_path_exits_one() {
    let dir = std::env::temp_dir().join(format!("ryuk-store-bad-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("create temp dir");
    let blocker = dir.join("blocker");
    std::fs::write(&blocker, b"a file, not a directory").expect("write blocker");
    let bad = blocker.join("history.redb");

    // Our own PID always exists, so the failure is the store, not the
    // target.
    let pid = std::process::id().to_string();
    let output = Command::new(env!("CARGO_BIN_EXE_ryuk"))
        .args(["watch", &pid, "--duration", "1s", "--store"])
        .arg(&bad)
        .env_remove("RYUK_STORE")
        .output()
        .expect("run ryuk");

    let _ = std::fs::remove_dir_all(&dir);

    assert_eq!(output.status.code(), Some(1), "{:?}", output.status);
    assert!(
        String::from_utf8_lossy(&output.stderr).contains("cannot open store"),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
}

/// The scheduler watcher without an event source degrades honestly:
/// exit 0 with an "unavailable" scheduler section — absent data, never
/// zeroed wakeups, and basic profiling continues around it.
#[test]
fn scheduler_watcher_without_source_reports_unavailable() {
    let mut fixture = Command::new("sleep")
        .arg("30")
        .spawn()
        .expect("spawn `sleep` fixture");
    let pid = fixture.id().to_string();

    let output = Command::new(env!("CARGO_BIN_EXE_ryuk"))
        .args(["watch", &pid, "--duration", "600ms"])
        .env("RYUK_INTERVAL_MS", "300")
        .env("RYUK_WATCHERS", "scheduler")
        .env_remove("RYUK_STORE")
        .output()
        .expect("run ryuk");

    let _ = fixture.kill();
    let _ = fixture.wait();

    let stdout = String::from_utf8_lossy(&output.stdout).to_string();
    let stderr = String::from_utf8_lossy(&output.stderr).to_string();
    assert_eq!(
        output.status.code(),
        Some(0),
        "stdout:\n{stdout}\nstderr:\n{stderr}"
    );
    assert!(stdout.contains("scheduler"), "{stdout}");
    assert!(stdout.contains("unavailable"), "{stdout}");
    assert!(
        stdout.contains("no event source"),
        "the reason must be named:\n{stdout}"
    );
    // The degrade-and-warn contract: exactly one stderr line explains
    // why; the parenthetical differs by binary under test (missing
    // `ebpf` feature vs refused load).
    assert!(
        stderr.contains("scheduler tracing unavailable"),
        "one warning must explain the fallback:\n{stderr}"
    );
    // The other watchers stay off: selection drives the report.
    assert!(!stdout.contains("cpu "), "{stdout}");
}

#[test]
fn attach_list_and_detach_manage_a_background_observer() {
    let root = std::env::temp_dir().join(format!("ryuk-attach-test-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(root.join("data")).expect("create data directory");
    std::fs::create_dir_all(root.join("state")).expect("create state directory");
    let mut fixture = Command::new("sleep")
        .arg("30")
        .spawn()
        .expect("spawn target");
    let pid = fixture.id().to_string();
    let executable = env!("CARGO_BIN_EXE_ryuk");
    let attach = Command::new(executable)
        .args(["attach", &pid])
        .env("XDG_DATA_HOME", root.join("data"))
        .env("XDG_STATE_HOME", root.join("state"))
        .output()
        .expect("run attach");
    assert_eq!(attach.status.code(), Some(0));
    assert!(String::from_utf8_lossy(&attach.stdout).contains("in background"));

    let list = Command::new(executable)
        .arg("list")
        .env("XDG_DATA_HOME", root.join("data"))
        .env("XDG_STATE_HOME", root.join("state"))
        .output()
        .expect("run list");
    assert_eq!(list.status.code(), Some(0));
    let list_text = String::from_utf8_lossy(&list.stdout);
    assert!(list_text.contains(&pid), "{list_text}");
    assert!(list_text.contains("indef"), "{list_text}");

    let detach = Command::new(executable)
        .args(["detach", &pid])
        .env("XDG_DATA_HOME", root.join("data"))
        .env("XDG_STATE_HOME", root.join("state"))
        .output()
        .expect("run detach");
    assert_eq!(detach.status.code(), Some(0));
    assert!(String::from_utf8_lossy(&detach.stdout).contains("finalized"));
    assert!(
        !root
            .join("state/ryuk/run")
            .join(format!("{pid}.pid"))
            .exists()
    );

    let _ = fixture.kill();
    let _ = fixture.wait();
    let _ = std::fs::remove_dir_all(root);
}

/// The acceptance test for live streaming: a viewer connected to a running
/// observer receives observations *while it runs*, not a summary after it
/// exits.
///
/// This is the property the whole live feed exists for. A test that only
/// checked "the socket exists" or "something arrived eventually" would pass
/// against a design that buffered a whole session and flushed at the end —
/// which is the 60-second chunk lag the feed was built to remove.
#[test]
fn a_connected_viewer_receives_samples_before_the_observer_exits() {
    use std::io::{BufRead, BufReader};
    use std::os::unix::net::UnixStream;

    let root = std::env::temp_dir().join(format!("ryuk-live-test-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(root.join("data")).expect("create data directory");
    std::fs::create_dir_all(root.join("state")).expect("create state directory");
    let mut fixture = Command::new("sleep")
        .arg("30")
        .spawn()
        .expect("spawn target");
    let pid = fixture.id().to_string();
    let executable = env!("CARGO_BIN_EXE_ryuk");
    // A fast cadence keeps the test quick and makes "live" a much stronger
    // claim: several samples must cross the socket while the observer is
    // still attached.
    fn environment<'a>(root: &std::path::Path, command: &'a mut Command) -> &'a mut Command {
        command
            .env("XDG_DATA_HOME", root.join("data"))
            .env("XDG_STATE_HOME", root.join("state"))
            .env("RYUK_INTERVAL_MS", "100")
    }

    let attach = environment(&root, Command::new(executable).args(["attach", &pid]))
        .output()
        .expect("run attach");
    assert_eq!(attach.status.code(), Some(0));

    // The socket is derived from the target PID, so a viewer needs no
    // handshake: it connects, or concludes the session is not publishing.
    let socket = root.join("state/ryuk/run/live").join(format!("{pid}.sock"));
    let mut stream = None;
    for _ in 0..100 {
        if socket.exists() {
            stream = UnixStream::connect(&socket).ok();
            if stream.is_some() {
                break;
            }
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    let stream = stream.expect("the observer must publish a live socket");
    stream
        .set_read_timeout(Some(Duration::from_secs(10)))
        .expect("read timeout");

    let mut reader = BufReader::new(stream);
    let mut header: Option<ryuk_core::live::LiveHeader> = None;
    let mut sample_ticks = 0_u64;
    let mut saw_final = false;
    for _ in 0..40 {
        let mut line = String::new();
        match reader.read_line(&mut line) {
            Ok(0) => break,
            Ok(_) => {}
            Err(error) => panic!("reading the live stream failed: {error}"),
        }
        match ryuk_core::live::decode(line.as_bytes()).expect("decode a live line") {
            ryuk_core::live::LiveMessage::Header(received) => {
                assert_eq!(
                    received.pid.to_string(),
                    pid,
                    "the header must name the target"
                );
                assert!(received.clock_ticks_per_second > 0);
                header = Some(received);
            }
            ryuk_core::live::LiveMessage::Samples(batch) => {
                sample_ticks += batch.samples.len() as u64
            }
            ryuk_core::live::LiveMessage::Final(_) => {
                saw_final = true;
                break;
            }
            _ => {}
        }
    }

    assert!(
        header.is_some(),
        "a viewer must be told what it is watching"
    );
    assert!(
        sample_ticks > 1,
        "expected several live samples, got {sample_ticks}"
    );

    let detach = environment(&root, Command::new(executable).args(["detach", &pid]))
        .output()
        .expect("run detach");
    assert_eq!(detach.status.code(), Some(0));

    // The finalize report closes the stream, so a viewer can tell
    // "finished" from "stopped hearing from it". When the loop already saw
    // it, the stream is expected to end here instead.
    if saw_final {
        let mut line = String::new();
        assert_eq!(
            reader
                .read_line(&mut line)
                .expect("read after the final report"),
            0,
            "the observer must close the stream after its final report"
        );
    } else {
        let mut line = String::new();
        reader.read_line(&mut line).expect("read the final report");
        let final_message =
            ryuk_core::live::decode(line.as_bytes()).expect("decode the final report");
        assert!(
            matches!(final_message, ryuk_core::live::LiveMessage::Final(_)),
            "the last message must be a final report, got {final_message:?}"
        );
    }

    let _ = fixture.kill();
    let _ = fixture.wait();
    let _ = std::fs::remove_dir_all(root);
}

/// `--live false` must actually stop the publishing, not merely hide it:
/// no socket means no viewer, which is the whole point of the switch.
#[test]
fn live_streaming_can_be_turned_off() {
    let root = std::env::temp_dir().join(format!("ryuk-nolive-test-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(root.join("data")).expect("create data directory");
    std::fs::create_dir_all(root.join("state")).expect("create state directory");
    let mut fixture = Command::new("sleep")
        .arg("30")
        .spawn()
        .expect("spawn target");
    let pid = fixture.id().to_string();
    let executable = env!("CARGO_BIN_EXE_ryuk");

    let attach = Command::new(executable)
        .args(["attach", &pid, "--live", "false"])
        .env("XDG_DATA_HOME", root.join("data"))
        .env("XDG_STATE_HOME", root.join("state"))
        .env("RYUK_INTERVAL_MS", "100")
        .output()
        .expect("run attach");
    assert_eq!(attach.status.code(), Some(0));

    // Give a socket every chance to appear before concluding it did not.
    std::thread::sleep(Duration::from_millis(500));
    let socket = root.join("state/ryuk/run/live").join(format!("{pid}.sock"));
    assert!(
        !socket.exists(),
        "live streaming was disabled, so no socket may exist"
    );

    let list = Command::new(executable)
        .arg("list")
        .env("XDG_DATA_HOME", root.join("data"))
        .env("XDG_STATE_HOME", root.join("state"))
        .output()
        .expect("run list");
    let list_text = String::from_utf8_lossy(&list.stdout);
    assert!(
        list_text.contains("off"),
        "`list` must say live is off: {list_text}"
    );

    let detach = Command::new(executable)
        .args(["detach", &pid])
        .env("XDG_DATA_HOME", root.join("data"))
        .env("XDG_STATE_HOME", root.join("state"))
        .output()
        .expect("run detach");
    assert_eq!(detach.status.code(), Some(0));

    let _ = fixture.kill();
    let _ = fixture.wait();
    let _ = std::fs::remove_dir_all(root);
}
