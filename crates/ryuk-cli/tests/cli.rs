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
    assert!(
        !text.contains("compare"),
        "later-phase command 'compare' must not be stubbed yet:\n{text}"
    );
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
    // Sections are now headed rather than prefixed, so presence is asserted
    // on the heading a reader actually looks for.
    assert!(stdout.contains("CPU Utilization"), "{stdout}");
    assert!(stdout.contains("Memory"), "{stdout}");
    assert!(stdout.contains("Context Switches"), "{stdout}");
    assert!(stdout.contains("I/O"), "{stdout}");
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

/// A capture profile is a real cost switch, not a display preset. The
/// placeholder names used to make `--profile` exit 1 on `watch`, and on
/// the other commands they silently disabled memory collection.
#[test]
fn a_capture_profile_runs_and_collects_memory() {
    let mut fixture = Command::new("sleep")
        .arg("30")
        .spawn()
        .expect("spawn `sleep` fixture");
    let pid = fixture.id().to_string();

    let output = Command::new(env!("CARGO_BIN_EXE_ryuk"))
        .args(["watch", &pid, "--duration", "900ms", "--profile", "light"])
        .output()
        .expect("run ryuk");

    let _ = fixture.kill();
    let _ = fixture.wait();

    let stdout = String::from_utf8_lossy(&output.stdout).to_string();
    let stderr = String::from_utf8_lossy(&output.stderr).to_string();
    assert_eq!(
        output.status.code(),
        Some(0),
        "a profile must be accepted: stdout:\n{stdout}\nstderr:\n{stderr}"
    );
    assert!(
        stdout.contains("Memory"),
        "light must still collect cheap RSS: {stdout}"
    );
}

/// An unknown profile is a usage error, not a silent fall back.
#[test]
fn an_unknown_capture_profile_exits_one() {
    let output = Command::new(env!("CARGO_BIN_EXE_ryuk"))
        .args(["watch", "1", "--duration", "100ms", "--profile", "turbo"])
        .output()
        .expect("run ryuk");
    assert_eq!(output.status.code(), Some(1));
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("unknown capture profile `turbo`"),
        "{stderr}"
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
    // Default cadence is 10: a 600ms run at 300ms intervals only has
    // ~2 ticks, but tick 0 always collects PSS (when readable here). A PSS
    // that could not be read must say so rather than go quiet.
    assert!(
        stdout.contains("PSS") || stdout.contains("smaps_rollup not readable"),
        "pss must be reported or honestly unavailable:\n{stdout}"
    );
    assert!(
        !stdout.contains("CPU Utilization"),
        "cpu section should be gone:\n{stdout}"
    );
    assert!(
        !stdout.contains("Context Switches"),
        "context-switch section should be gone:\n{stdout}"
    );
    assert!(
        !stdout.contains("I/O"),
        "io section should be gone:\n{stdout}"
    );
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
    assert!(stdout.contains("Persistence"), "{stdout}");
    assert!(stdout.contains("session #0"), "{stdout}");
    assert!(stdout.contains("sample(s) persisted"), "{stdout}");
    // A healthy persisted run loses nothing and prunes nothing: no
    // loss line, no degraded-mode line may appear.
    assert!(!stdout.contains("unpersisted"), "{stdout}");
    assert!(!stdout.contains("pruned"), "{stdout}");
    // Metric sections still render — from the read-back.
    assert!(stdout.contains("CPU Utilization"), "{stdout}");
    assert!(stdout.contains("Memory"), "{stdout}");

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

/// `run` launches the workload itself and keeps it as a referenceable run:
/// no PID to remember, identity flags recorded, `report` resolves it later
/// by program name alone.
#[test]
fn run_launches_observes_and_stores_a_referenceable_session() {
    let dir = std::env::temp_dir().join(format!("ryuk-run-cli-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("create temp dir");
    let db = dir.join("history.redb");

    let launched = Command::new(env!("CARGO_BIN_EXE_ryuk"))
        .args([
            "run",
            "--program",
            "my-server",
            "--version",
            "v2.3.0",
            "--tag",
            "release",
            "--store",
        ])
        .arg(&db)
        .args(["--", "sleep", "3"])
        .env("RYUK_INTERVAL_MS", "200")
        .env_remove("RYUK_STORE")
        .output()
        .expect("run ryuk");
    let stderr = String::from_utf8_lossy(&launched.stderr).to_string();
    let stdout = String::from_utf8_lossy(&launched.stdout).to_string();
    assert_eq!(launched.status.code(), Some(0), "{stdout}\n{stderr}");
    assert!(
        stderr.contains("child exited with status"),
        "the run must report the child's exit status:\n{stderr}"
    );

    // The run is referenceable without any PID: program name resolves it.
    let report = Command::new(env!("CARGO_BIN_EXE_ryuk"))
        .args(["report", "--store"])
        .arg(&db)
        .arg("program:my-server@v2.3.0")
        .env_remove("RYUK_STORE")
        .output()
        .expect("run report");
    let stdout = String::from_utf8_lossy(&report.stdout).to_string();
    assert_eq!(report.status.code(), Some(0), "{stdout}");
    assert!(stdout.contains("my-server"), "{stdout}");
    assert!(stdout.contains("v2.3.0 (user)"), "{stdout}");
    assert!(stdout.contains("release"), "{stdout}");

    let _ = std::fs::remove_dir_all(&dir);
}

/// `run` without a command, or with an unlaunchable one, is a usage error:
/// the target never existed, so exit 1, never 2.
#[test]
fn run_without_a_launchable_command_exits_one() {
    let empty = Command::new(env!("CARGO_BIN_EXE_ryuk"))
        .arg("run")
        .env_remove("RYUK_STORE")
        .output()
        .expect("run ryuk");
    assert_eq!(empty.status.code(), Some(1));
    assert!(
        String::from_utf8_lossy(&empty.stderr).contains("needs a command"),
        "must explain itself"
    );

    let missing = Command::new(env!("CARGO_BIN_EXE_ryuk"))
        .args(["run", "--", "ryuk-no-such-executable-xyz"])
        .env_remove("RYUK_STORE")
        .output()
        .expect("run ryuk");
    assert_eq!(missing.status.code(), Some(1));
    assert!(
        String::from_utf8_lossy(&missing.stderr).contains("cannot launch"),
        "must name the launch failure"
    );
}

/// Discovery fills what explicit flags leave open, and never overrides
/// them: `RYUK_VERSION`/`RYUK_TAGS`/`RYUK_EXPERIMENT` flow in as discovered
/// values, while a `--program` flag beats `RYUK_PROGRAM`.
#[test]
fn discovery_fills_gaps_but_never_overrides_explicit_flags() {
    let dir = std::env::temp_dir().join(format!("ryuk-discover-cli-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("create temp dir");
    let db = dir.join("history.redb");

    let launched = Command::new(env!("CARGO_BIN_EXE_ryuk"))
        .args(["run", "--program", "flag-server", "--store"])
        .arg(&db)
        .args(["--", "sleep", "3"])
        .env("RYUK_INTERVAL_MS", "200")
        .env("RYUK_PROGRAM", "env-server")
        .env("RYUK_VERSION", "v9.9.9")
        .env("RYUK_TAGS", "nightly, ci")
        .env("RYUK_EXPERIMENT", "parser-refactor")
        .env_remove("RYUK_STORE")
        .output()
        .expect("run ryuk");
    assert_eq!(
        launched.status.code(),
        Some(0),
        "{}\n{}",
        String::from_utf8_lossy(&launched.stdout),
        String::from_utf8_lossy(&launched.stderr)
    );

    let report = Command::new(env!("CARGO_BIN_EXE_ryuk"))
        .args(["report", "--store"])
        .arg(&db)
        .arg("latest")
        .env_remove("RYUK_STORE")
        .output()
        .expect("run report");
    let stdout = String::from_utf8_lossy(&report.stdout).to_string();
    assert_eq!(report.status.code(), Some(0), "{stdout}");
    // Explicit flag wins over the environment for the program name.
    assert!(stdout.contains("flag-server"), "{stdout}");
    assert!(!stdout.contains("env-server"), "{stdout}");
    // The rest flows in, attributed as discovered rather than user input.
    assert!(stdout.contains("v9.9.9 (discovered)"), "{stdout}");
    assert!(stdout.contains("nightly"), "{stdout}");
    assert!(stdout.contains("parser-refactor"), "{stdout}");
    // Capture context is stated: kernel and creating command at minimum.
    assert!(stdout.contains("kernel"), "{stdout}");
    assert!(stdout.contains("via run"), "{stdout}");

    let _ = std::fs::remove_dir_all(&dir);
}

/// `annotate` layers meaning over evidence: tag a run known-good, join it
/// to an experiment, rename it — then the same run resolves through the
/// new references, with its samples untouched.
#[test]
fn annotate_tags_names_and_groups_a_run_without_touching_evidence() {
    let dir = std::env::temp_dir().join(format!("ryuk-annotate-cli-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("create temp dir");
    let db = dir.join("history.redb");

    let launched = Command::new(env!("CARGO_BIN_EXE_ryuk"))
        .args(["run", "--program", "my-server", "--store"])
        .arg(&db)
        .args(["--", "sleep", "3"])
        .env("RYUK_INTERVAL_MS", "200")
        .env_remove("RYUK_STORE")
        .output()
        .expect("run ryuk");
    assert_eq!(launched.status.code(), Some(0));

    let samples_before = {
        let export = Command::new(env!("CARGO_BIN_EXE_ryuk"))
            .args(["export", "--store"])
            .arg(&db)
            .arg("latest")
            .env_remove("RYUK_STORE")
            .output()
            .expect("run export");
        assert_eq!(export.status.code(), Some(0));
        String::from_utf8_lossy(&export.stdout).to_string()
    };

    let annotated = Command::new(env!("CARGO_BIN_EXE_ryuk"))
        .args(["annotate", "--store"])
        .arg(&db)
        .args([
            "latest",
            "--tag",
            "known-good",
            "--experiment",
            "parser-refactor",
            "--name",
            "the good one",
        ])
        .env_remove("RYUK_STORE")
        .output()
        .expect("run annotate");
    let stdout = String::from_utf8_lossy(&annotated.stdout).to_string();
    assert_eq!(
        annotated.status.code(),
        Some(0),
        "{stdout}{}",
        String::from_utf8_lossy(&annotated.stderr)
    );
    assert!(stdout.contains("the good one"), "{stdout}");

    // The run now resolves through its role and its group.
    for reference in [
        "tag:known-good",
        "experiment:parser-refactor",
        "name:\"the good one\"",
    ] {
        let report = Command::new(env!("CARGO_BIN_EXE_ryuk"))
            .args(["report", "--store"])
            .arg(&db)
            .arg(reference)
            .env_remove("RYUK_STORE")
            .output()
            .expect("run report");
        let stdout = String::from_utf8_lossy(&report.stdout).to_string();
        assert_eq!(report.status.code(), Some(0), "{reference}: {stdout}");
        assert!(stdout.contains("known-good"), "{reference}: {stdout}");
    }

    // Evidence untouched: the export is identical from the samples array
    // onward. (The session record serializes before the samples, so the
    // search starts at the array bracket, not at the first `"samples"` —
    // which is the session's own sample count.)
    let export = Command::new(env!("CARGO_BIN_EXE_ryuk"))
        .args(["export", "--store"])
        .arg(&db)
        .arg("latest")
        .env_remove("RYUK_STORE")
        .output()
        .expect("run export");
    let after = String::from_utf8_lossy(&export.stdout).to_string();
    let samples_tail = &samples_before[samples_before
        .find("\"samples\": [")
        .expect("samples in export")..];
    assert!(
        after.contains(samples_tail),
        "samples must survive annotation byte-for-byte"
    );

    // Annotating with the exact same metadata writes nothing.
    let repeated = Command::new(env!("CARGO_BIN_EXE_ryuk"))
        .args(["annotate", "--store"])
        .arg(&db)
        .args(["latest", "--tag", "known-good"])
        .env_remove("RYUK_STORE")
        .output()
        .expect("run annotate");
    assert_eq!(repeated.status.code(), Some(0));
    assert!(
        String::from_utf8_lossy(&repeated.stdout).contains("nothing written"),
        "idempotent annotate must say so"
    );

    // No edits at all is a usage error, not a silent no-op.
    let empty = Command::new(env!("CARGO_BIN_EXE_ryuk"))
        .args(["annotate", "--store"])
        .arg(&db)
        .arg("latest")
        .env_remove("RYUK_STORE")
        .output()
        .expect("run annotate");
    assert_eq!(empty.status.code(), Some(1));

    let _ = std::fs::remove_dir_all(&dir);
}

/// `list` is a unified ledger: stored runs and recording sessions in one
/// newest-first list with pasteable references, plus the observer control
/// plane below — filterable by program, tag, and experiment.
#[test]
fn list_shows_stored_and_live_runs_with_filters() {
    let dir = std::env::temp_dir().join(format!("ryuk-list-cli-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("create temp dir");
    // Isolate both the sessions catalog and the observer run dir: no
    // --store flag, so runs land where `list` looks by default.
    let data_home = dir.join("data");
    let state_home = dir.join("state");

    let run = |args: &[&str]| {
        let mut command = Command::new(env!("CARGO_BIN_EXE_ryuk"));
        for arg in args {
            command.arg(arg);
        }
        command
            .env("XDG_DATA_HOME", &data_home)
            .env("XDG_STATE_HOME", &state_home)
            .env("RYUK_INTERVAL_MS", "200")
            .env_remove("RYUK_STORE")
            .output()
            .expect("run ryuk")
    };

    for (program, tag) in [("ledger-a", "known-good"), ("ledger-b", "release")] {
        let launched = run(&[
            "run",
            "--program",
            program,
            "--tag",
            tag,
            "--",
            "sleep",
            "2",
        ]);
        assert_eq!(launched.status.code(), Some(0));
    }

    let mut live = Command::new("sleep")
        .arg("30")
        .spawn()
        .expect("spawn live fixture");
    let live_pid = live.id().to_string();
    let attached = run(&["attach", &live_pid, "--program", "ledger-live"]);
    assert_eq!(
        attached.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&attached.stderr)
    );

    let listed = run(&["list"]);
    let stdout = String::from_utf8_lossy(&listed.stdout).to_string();
    assert_eq!(listed.status.code(), Some(0), "{stdout}");
    assert!(stdout.contains("RUNS (3)"), "{stdout}");
    for name in ["ledger-a", "ledger-b", "ledger-live"] {
        assert!(stdout.contains(name), "{stdout}");
    }
    assert!(stdout.contains("known-good"), "{stdout}");
    assert!(
        stdout.contains("session:"),
        "stored rows carry session refs:\n{stdout}"
    );
    assert!(
        stdout.contains(&format!("pid:{live_pid}")),
        "the live row references its process:\n{stdout}"
    );
    assert!(stdout.contains("OBSERVERS (1)"), "{stdout}");

    // Filters narrow the ledger; the control plane below is unaffected.
    let filtered = run(&["list", "--tag", "known-good"]);
    let stdout = String::from_utf8_lossy(&filtered.stdout).to_string();
    assert_eq!(filtered.status.code(), Some(0), "{stdout}");
    assert!(stdout.contains("RUNS (1)"), "{stdout}");
    assert!(stdout.contains("ledger-a"), "{stdout}");

    let limited = run(&["list", "--limit", "1"]);
    let stdout = String::from_utf8_lossy(&limited.stdout).to_string();
    assert!(stdout.contains("showing 1"), "{stdout}");

    let detached = run(&["detach", &live_pid]);
    assert_eq!(detached.status.code(), Some(0));
    let _ = live.kill();
    let _ = live.wait();
    let _ = std::fs::remove_dir_all(&dir);
}

/// `note` pins meaning to run-relative offsets: a point note, an interval
/// note with a label, a listing, and refusals for malformed or
/// out-of-span offsets — all without touching the samples.
#[test]
fn note_pins_lists_and_refuses_cleanly() {
    let dir = std::env::temp_dir().join(format!("ryuk-note-cli-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("create temp dir");
    let db = dir.join("history.redb");

    let launched = Command::new(env!("CARGO_BIN_EXE_ryuk"))
        .args(["run", "--program", "noted", "--store"])
        .arg(&db)
        .args(["--", "sleep", "3"])
        .env("RYUK_INTERVAL_MS", "200")
        .env_remove("RYUK_STORE")
        .output()
        .expect("run ryuk");
    assert_eq!(launched.status.code(), Some(0));

    let note = |args: &[&str]| {
        let mut command = Command::new(env!("CARGO_BIN_EXE_ryuk"));
        command.arg("note").arg("--store").arg(&db);
        for arg in args {
            command.arg(arg);
        }
        command.env_remove("RYUK_STORE").output().expect("run note")
    };

    let added = note(&["latest", "1.5", "cache disabled here"]);
    assert_eq!(
        added.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&added.stderr)
    );
    let added = note(&[
        "latest",
        "01:00",
        "--end",
        "02:00",
        "--label",
        "slow path",
        "parser took its time",
    ]);
    // 01:00→02:00 of a 3s run: past the end, refused.
    assert_eq!(added.status.code(), Some(1));
    assert!(
        String::from_utf8_lossy(&added.stderr).contains("past this run"),
        "out-of-span offsets must be refused"
    );
    let added = note(&[
        "latest",
        "1.0",
        "--end",
        "2.0",
        "--label",
        "slow path",
        "ok",
    ]);
    assert_eq!(added.status.code(), Some(0));

    let listed = note(&["latest", "--list"]);
    let stdout = String::from_utf8_lossy(&listed.stdout).to_string();
    assert_eq!(listed.status.code(), Some(0), "{stdout}");
    assert!(stdout.contains("00:01.5"), "{stdout}");
    assert!(stdout.contains("cache disabled here"), "{stdout}");
    assert!(stdout.contains("slow path"), "{stdout}");

    // The report carries what was learned, pinned to where.
    let report = Command::new(env!("CARGO_BIN_EXE_ryuk"))
        .args(["report", "--store"])
        .arg(&db)
        .arg("latest")
        .env_remove("RYUK_STORE")
        .output()
        .expect("run report");
    let stdout = String::from_utf8_lossy(&report.stdout).to_string();
    assert!(stdout.contains("Notes"), "{stdout}");
    assert!(stdout.contains("cache disabled here"), "{stdout}");

    // Malformed offsets and missing text are usage errors.
    let bad = note(&["latest", "banana", "x"]);
    assert_eq!(bad.status.code(), Some(1));
    let missing = note(&["latest"]);
    assert_eq!(missing.status.code(), Some(1));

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
                "--version",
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

/// Identity is recorded at capture and resolved at read: two runs of one
/// program with different versions, tags, and display names, then `report`
/// and `diff` by reference — plus the ambiguity message when a reference
/// names more than one run.
#[test]
fn identity_is_recorded_once_and_resolved_everywhere() {
    let dir = std::env::temp_dir().join(format!("ryuk-identity-cli-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("create temp dir");
    let db = dir.join("history.redb");

    for (version, tag) in [("v2.2.0", "known-good"), ("v2.3.0", "release")] {
        let mut fixture = Command::new("sleep")
            .arg("30")
            .spawn()
            .expect("spawn fixture");
        let pid = fixture.id().to_string();
        let watch = Command::new(env!("CARGO_BIN_EXE_ryuk"))
            .args(["watch", &pid, "--duration", "700ms", "--store"])
            .arg(&db)
            .args(["--program", "my-server", "--version", version, "--tag", tag])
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

    let report = |args: &[&str]| {
        let mut command = Command::new(env!("CARGO_BIN_EXE_ryuk"));
        command.arg("report").arg("--store").arg(&db);
        for arg in args {
            command.arg(arg);
        }
        command
            .env_remove("RYUK_STORE")
            .output()
            .expect("run report")
    };

    // By qualified version: the run is found without its session id.
    let out = report(&["program:my-server@v2.3.0"]);
    let stdout = String::from_utf8_lossy(&out.stdout).to_string();
    assert_eq!(out.status.code(), Some(0), "{stdout}");
    assert!(stdout.contains("my-server"), "{stdout}");
    assert!(stdout.contains("v2.3.0 (user)"), "{stdout}");
    assert!(stdout.contains("release"), "{stdout}");

    // By tag: the other run answers instead.
    let out = report(&["tag:known-good"]);
    let stdout = String::from_utf8_lossy(&out.stdout).to_string();
    assert_eq!(out.status.code(), Some(0), "{stdout}");
    assert!(stdout.contains("v2.2.0 (user)"), "{stdout}");

    // A bare program names two runs, so it must explain itself rather than
    // pick one.
    let out = report(&["program:my-server"]);
    assert_eq!(out.status.code(), Some(1));
    let stderr = String::from_utf8_lossy(&out.stderr).to_string();
    assert!(stderr.contains("ambiguous run reference"), "{stderr}");
    assert!(stderr.contains("2 runs match"), "{stderr}");

    // An unknown tag is a miss, not a guess.
    let out = report(&["tag:no-such-tag"]);
    assert_eq!(out.status.code(), Some(1));
    assert!(
        String::from_utf8_lossy(&out.stderr).contains("no run matches"),
        "a miss must say so"
    );

    // Diff by qualified reference, both directions of naming.
    let diff = Command::new(env!("CARGO_BIN_EXE_ryuk"))
        .args(["diff", "--store"])
        .arg(&db)
        .args(["program:my-server@v2.2.0", "program:my-server@v2.3.0"])
        .env_remove("RYUK_STORE")
        .output()
        .expect("run diff");
    let stdout = String::from_utf8_lossy(&diff.stdout).to_string();
    assert_eq!(
        diff.status.code(),
        Some(0),
        "{stdout}{}",
        String::from_utf8_lossy(&diff.stderr)
    );
    assert!(stdout.contains("RYUK DIFF"), "{stdout}");

    // The old spellings keep working: --session id and --from/--to ids.
    let out = report(&["--session", "0"]);
    assert_eq!(out.status.code(), Some(0));
    let diff = Command::new(env!("CARGO_BIN_EXE_ryuk"))
        .args(["diff", "--store"])
        .arg(&db)
        .args(["--from", "0", "--to", "1"])
        .env_remove("RYUK_STORE")
        .output()
        .expect("run diff");
    assert_eq!(diff.status.code(), Some(0));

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
    assert!(stdout.contains("\"format_version\": 2"), "{stdout}");
    assert!(stdout.contains("\"kind\": \"store\""), "{stdout}");
    assert!(stdout.contains("\"samples\""), "{stdout}");
    assert!(stdout.contains("\"cpu_ticks\""), "{stdout}");

    let _ = std::fs::remove_dir_all(&dir);
}

/// `export live` reads a running session off its socket.
///
/// The property that matters is honesty about coverage: a live socket
/// carries the observations produced *after* the exporter connected, not
/// the whole run. An export that implied full coverage would be a lie
/// about the evidence, so the record states the window it covers and
/// whether the run finalized while it was listening.
#[test]
fn export_live_captures_the_socket_window_and_says_what_it_covers() {
    let root = std::env::temp_dir().join(format!("ryuk-export-live-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(root.join("data")).expect("create data directory");
    std::fs::create_dir_all(root.join("state")).expect("create state directory");
    let mut fixture = Command::new("sleep")
        .arg("30")
        .spawn()
        .expect("spawn target");
    let pid = fixture.id().to_string();
    let executable = env!("CARGO_BIN_EXE_ryuk");

    let mut attach = Command::new(executable)
        .args(["attach", &pid])
        .env("XDG_DATA_HOME", root.join("data"))
        .env("XDG_STATE_HOME", root.join("state"))
        .env("RYUK_INTERVAL_MS", "100")
        .env_remove("RYUK_STORE")
        .spawn()
        .expect("spawn attach");
    // Wait for the observer to publish its socket, then export. The
    // exporter blocks until the observer finalizes, so the target is
    // stopped afterwards to end the run.
    let socket = root.join("state/ryuk/run/live").join(format!("{pid}.sock"));
    let mut connected = false;
    for _ in 0..100 {
        if socket.exists() {
            connected = true;
            break;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    assert!(connected, "the observer must publish a live socket");

    let export = Command::new(executable)
        .args(["export", "live"])
        .env("XDG_DATA_HOME", root.join("data"))
        .env("XDG_STATE_HOME", root.join("state"))
        .env_remove("RYUK_STORE")
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .expect("spawn export");
    std::thread::sleep(Duration::from_millis(600));
    // Ending the target ends the run, which finalizes the observer and
    // closes the stream — the exporter then has everything to write.
    let _ = fixture.kill();
    let _ = fixture.wait();
    let output = export.wait_with_output().expect("export output");
    let stdout = String::from_utf8_lossy(&output.stdout).to_string();
    assert_eq!(
        output.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(stdout.contains("\"kind\": \"live\""), "{stdout}");
    assert!(stdout.contains("\"coverage_start_nanos\""), "{stdout}");
    assert!(stdout.contains("\"finalized\""), "{stdout}");
    // A live export must not claim to be a store read.
    assert!(!stdout.contains("\"kind\": \"store\""), "{stdout}");

    let _ = attach.kill();
    let _ = attach.wait();
    let _ = std::fs::remove_dir_all(&root);
}

/// A pipe must get plain text.
///
/// This is the whole point of the color gate: `ryuk list | grep kcd` and
/// `ryuk report | jq` are ordinary things to do, and an escape sequence in
/// that stream turns both into noise. Every test in this file captures a pipe,
/// so this assertion is the same condition the rest of the suite runs under —
/// it is stated once, explicitly, so a stray unconditional escape cannot pass
/// unnoticed.
#[test]
fn piped_output_carries_no_escape_sequences() {
    let dir = std::env::temp_dir().join(format!("ryuk-nocolor-cli-{}", std::process::id()));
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
    let report = Command::new(env!("CARGO_BIN_EXE_ryuk"))
        .args(["report", "--store"])
        .arg(&db)
        .env_remove("RYUK_STORE")
        .output()
        .expect("run report");
    let list = Command::new(env!("CARGO_BIN_EXE_ryuk"))
        .arg("list")
        .env("XDG_STATE_HOME", dir.join("state"))
        .output()
        .expect("run list");

    for (name, output) in [("watch", &watch), ("report", &report), ("list", &list)] {
        let stdout = String::from_utf8_lossy(&output.stdout).to_string();
        assert!(
            !stdout.contains('\u{1b}'),
            "{name} leaked an escape sequence into a pipe:\n{stdout:?}"
        );
    }

    // The human-readable surfaces still carry their content, so "no color"
    // does not degrade into "no output".
    let report_text = String::from_utf8_lossy(&report.stdout).to_string();
    assert!(
        report_text.contains("Process Performance Dossier"),
        "{report_text}"
    );

    let _ = std::fs::remove_dir_all(&dir);
}

/// `NO_COLOR` must be honored even when stdout looks like a terminal.
///
/// The convention exists so a person can turn color off for one command
/// without changing how the terminal is wired, and a tool that ignores it
/// forces that choice onto an alias.
#[test]
fn no_color_is_honored() {
    let output = Command::new(env!("CARGO_BIN_EXE_ryuk"))
        .arg("list")
        .env("NO_COLOR", "1")
        .env(
            "XDG_STATE_HOME",
            std::env::temp_dir().join("ryuk-nocolor-empty"),
        )
        .output()
        .expect("run list");
    let stdout = String::from_utf8_lossy(&output.stdout).to_string();
    assert!(!stdout.contains('\u{1b}'), "{stdout:?}");
}

/// Machine output stays raw.
///
/// `ryuk export` is consumed by other programs, so it must not pick up
/// units, rules, or symbols on the way. This guards the boundary between the
/// two audiences: the CLI formats for people, and never for machines.
#[test]
fn export_stays_machine_readable() {
    let dir = std::env::temp_dir().join(format!("ryuk-export-raw-{}", std::process::id()));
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
    assert!(
        !stdout.contains('\u{1b}'),
        "export leaked color: {stdout:?}"
    );
    // Bytes stay as integers, not as "3.8 MiB".
    assert!(
        !stdout.contains("MiB") && !stdout.contains("KiB"),
        "export must not carry human units:\n{stdout}"
    );
    let parsed: serde_json::Value =
        serde_json::from_str(&stdout).expect("export must remain valid JSON");
    assert!(parsed.get("samples").is_some(), "{stdout}");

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
    assert!(!stdout.contains("Persistence"), "{stdout}");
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

/// Exit codes are a contract: 0 success, 1 usage, 2 run failed,
/// 3 threshold exceeded. There is deliberately no 4. These tests pin
/// each reachable value rather than only asserting the happy path.
#[test]
fn exit_code_contract_covers_zero_one_two_and_three() {
    let root = std::env::temp_dir().join(format!("ryuk-exit-contract-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).expect("root");

    // 0 — a question answered successfully.
    let ok = Command::new(env!("CARGO_BIN_EXE_ryuk"))
        .arg("--version")
        .output()
        .expect("version");
    assert_eq!(ok.status.code(), Some(0));

    // 1 — the operator typed a subcommand that does not exist.
    let usage = Command::new(env!("CARGO_BIN_EXE_ryuk"))
        .arg("not-a-command")
        .output()
        .expect("unknown command");
    assert_eq!(usage.status.code(), Some(1));

    // 2 — a session record with no monotonic anchors cannot be
    // summarized, which is a run/read failure, not a usage error.
    let db = root.join("no-anchors.redb");
    {
        use ryuk_storage::{ChunkStore, RedbStore};
        let store = RedbStore::open(&db).expect("open store");
        store
            .store_session(&ryuk_storage::SessionMeta::provisional(
                7,
                1,
                "worker",
                "worker",
                None,
                1_700_000_000,
                0,
            ))
            .expect("store session");
    }
    let failed = Command::new(env!("CARGO_BIN_EXE_ryuk"))
        .args(["report", "latest", "--store"])
        .arg(&db)
        .output()
        .expect("report");
    assert_eq!(
        failed.status.code(),
        Some(2),
        "{}",
        String::from_utf8_lossy(&failed.stderr)
    );

    // 3 — a configured threshold was exceeded by `check`.
    let db3 = root.join("threshold.redb");
    let dir = root.join("runs");
    std::fs::create_dir_all(&dir).expect("runs dir");
    let mut fixture = Command::new("sleep")
        .arg("30")
        .spawn()
        .expect("spawn `sleep` fixture");
    let pid = fixture.id().to_string();
    let seeded = Command::new(env!("CARGO_BIN_EXE_ryuk"))
        .args(["watch", &pid, "--duration", "900ms", "--store"])
        .arg(&db3)
        .env("RYUK_INTERVAL_MS", "300")
        .output()
        .expect("seed run");
    let _ = fixture.kill();
    let _ = fixture.wait();
    assert_eq!(seeded.status.code(), Some(0));
    let threshold = Command::new(env!("CARGO_BIN_EXE_ryuk"))
        .args([
            "check",
            "latest",
            "--store",
            db3.to_str().expect("utf8 path"),
            "--against",
            "latest",
            "--cpu-threshold=-1",
            "--rss-threshold=-1",
        ])
        .output()
        .expect("check");
    assert_eq!(
        threshold.status.code(),
        Some(3),
        "stderr: {}",
        String::from_utf8_lossy(&threshold.stderr)
    );

    let _ = std::fs::remove_dir_all(root);
}

/// Seed one persisted session in an isolated XDG tree. Both history
/// commands need one; without it they would exit 1 before reaching the
/// output under test.
fn seed_one_session(label: &str) -> (std::path::PathBuf, std::path::PathBuf) {
    let root = std::env::temp_dir().join(format!("ryuk-history-{label}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    let sessions = root.join("data").join("ryuk").join("sessions");
    std::fs::create_dir_all(&sessions).expect("sessions dir");
    let db = sessions.join("history.redb");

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
        .expect("seed session");
    let _ = fixture.kill();
    let _ = fixture.wait();
    assert_eq!(
        output.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    (root, db)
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
