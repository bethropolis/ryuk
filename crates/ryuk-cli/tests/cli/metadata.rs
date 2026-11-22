//! metadata integration coverage.

use super::*;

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
            .args([
                "--program",
                "my-server",
                "--program-version",
                version,
                "--tag",
                tag,
            ])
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
