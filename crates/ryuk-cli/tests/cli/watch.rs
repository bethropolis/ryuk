//! watch integration coverage.

use super::*;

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
