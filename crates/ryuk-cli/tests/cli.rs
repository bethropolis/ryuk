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
}
