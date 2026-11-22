//! output integration coverage.

use super::*;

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
