//! control integration coverage.

use super::*;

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
        stdout.contains("run:"),
        "stored rows carry per-run store refs:\n{stdout}"
    );
    assert!(
        stdout.contains("live"),
        "the live row is referenceable as live:\n{stdout}"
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

/// `--json` is the automation surface for the ledger: every stored run
/// carries a reference that resolves, not a per-file id that restarts at 0.
#[test]
fn list_json_carries_pasteable_run_refs() {
    let dir = std::env::temp_dir().join(format!("ryuk-list-json-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("create temp dir");
    let data_home = dir.join("data");
    let state_home = dir.join("state");
    let env = |command: &mut Command| {
        command
            .env("XDG_DATA_HOME", &data_home)
            .env("XDG_STATE_HOME", &state_home)
            .env("RYUK_INTERVAL_MS", "200")
            .env_remove("RYUK_STORE");
    };

    let mut launched = Command::new(env!("CARGO_BIN_EXE_ryuk"));
    env(&mut launched);
    let launched = launched
        .args([
            "run",
            "--program",
            "json-demo",
            "--program-version",
            "v1",
            "--",
            "sleep",
            "2",
        ])
        .output()
        .expect("seed run");
    assert_eq!(
        launched.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&launched.stderr)
    );

    let mut list = Command::new(env!("CARGO_BIN_EXE_ryuk"));
    env(&mut list);
    let listed = list.args(["list", "--json"]).output().expect("list json");
    let stdout = String::from_utf8_lossy(&listed.stdout);
    assert_eq!(listed.status.code(), Some(0), "{stdout}");
    let value: serde_json::Value = serde_json::from_str(&stdout).expect("valid json");
    let run = &value["runs"][0];
    let reference = run["reference"].as_str().expect("reference");
    assert!(reference.starts_with("run:"), "{reference}");
    assert_eq!(run["program"], "json-demo");
    assert_eq!(run["version"], "v1");
    assert_eq!(run["session_id"], 0);
    assert!(run["store"].as_str().is_some(), "{run}");

    let mut report = Command::new(env!("CARGO_BIN_EXE_ryuk"));
    env(&mut report);
    let reported = report
        .args(["report", reference, "--json"])
        .output()
        .expect("report by run ref");
    assert_eq!(
        reported.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&reported.stderr)
    );
    let _ = std::fs::remove_dir_all(dir);
}

/// A display name must not hide a run from `--program`: the filter reads
/// the logical program identity, not the label shown in the RUN column.
#[test]
fn list_program_filter_uses_identity_not_display_name() {
    let dir = std::env::temp_dir().join(format!("ryuk-list-program-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("create temp dir");
    let data_home = dir.join("data");
    let state_home = dir.join("state");
    let env = |command: &mut Command| {
        command
            .env("XDG_DATA_HOME", &data_home)
            .env("XDG_STATE_HOME", &state_home)
            .env("RYUK_INTERVAL_MS", "200")
            .env_remove("RYUK_STORE");
    };
    let mut launched = Command::new(env!("CARGO_BIN_EXE_ryuk"));
    env(&mut launched);
    let launched = launched
        .args([
            "run",
            "--program",
            "worker",
            "--name",
            "pretty-name",
            "--",
            "sleep",
            "2",
        ])
        .output()
        .expect("seed run");
    assert_eq!(launched.status.code(), Some(0));

    let list = |filter: &str| {
        let mut command = Command::new(env!("CARGO_BIN_EXE_ryuk"));
        env(&mut command);
        let output = command
            .args(["list", "--program", filter])
            .output()
            .expect("list filter");
        String::from_utf8_lossy(&output.stdout).to_string()
    };
    assert!(list("worker").contains("pretty-name"));
    assert!(list("pretty-name").contains("No runs match"));
    let _ = std::fs::remove_dir_all(dir);
}

/// A custom `--store` is listable, not invisible to the default catalog.
#[test]
fn list_store_flag_scans_the_store_directory() {
    let dir = std::env::temp_dir().join(format!("ryuk-list-store-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("create temp dir");
    let store = dir.join("custom").join("history.redb");
    std::fs::create_dir_all(store.parent().expect("parent")).expect("store dir");
    let data_home = dir.join("data");
    let state_home = dir.join("state");
    let mut watch = Command::new(env!("CARGO_BIN_EXE_ryuk"));
    watch
        .env("XDG_DATA_HOME", &data_home)
        .env("XDG_STATE_HOME", &state_home)
        .env("RYUK_INTERVAL_MS", "200")
        .env_remove("RYUK_STORE")
        .args([
            "watch",
            &std::process::id().to_string(),
            "--duration",
            "700ms",
            "--store",
        ])
        .arg(&store)
        .output()
        .expect("seed custom store");
    let mut list = Command::new(env!("CARGO_BIN_EXE_ryuk"));
    let listed = list
        .env("XDG_DATA_HOME", &data_home)
        .env("XDG_STATE_HOME", &state_home)
        .env_remove("RYUK_STORE")
        .args(["list", "--store"])
        .arg(&store)
        .output()
        .expect("list custom store");
    let stdout = String::from_utf8_lossy(&listed.stdout);
    assert_eq!(listed.status.code(), Some(0), "{stdout}");
    assert!(stdout.contains("RUNS (1)"), "{stdout}");
    let _ = std::fs::remove_dir_all(dir);
}
