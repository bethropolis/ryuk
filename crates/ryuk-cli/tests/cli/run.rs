//! run integration coverage.

use super::*;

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
            "--program-version",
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
