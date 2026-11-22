//! exit_codes integration coverage.

use super::*;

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
        !text
            .lines()
            .any(|line| line.trim_start().starts_with("compare")),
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
