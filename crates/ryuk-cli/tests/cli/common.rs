//! Fixtures shared by CLI integration tests.

use std::process::Command;

/// Seed one persisted session in an isolated XDG tree. Both history
/// commands need one; without it they would exit 1 before reaching the
/// output under test.
pub fn seed_one_session(label: &str) -> (std::path::PathBuf, std::path::PathBuf) {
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
