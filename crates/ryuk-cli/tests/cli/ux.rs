//! Configuration and capability inspection surfaces.

use super::*;

/// `config --json` must describe the same resolved value a run would see,
/// and say where it came from.
#[test]
fn config_json_reports_values_and_sources() {
    let output = Command::new(env!("CARGO_BIN_EXE_ryuk"))
        .args(["config", "--json"])
        .env_remove("RYUK_INTERVAL_MS")
        .env_remove("RYUK_STORE")
        .output()
        .expect("run config");
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert_eq!(output.status.code(), Some(0), "{stdout}");
    let parsed: serde_json::Value = serde_json::from_str(&stdout).expect("valid json");
    assert_eq!(parsed["format_version"], 1);
    let interval = &parsed["settings"]["interval_ms"];
    assert_eq!(interval["value"], "1000", "{stdout}");
    assert_eq!(interval["kind"], "defaults", "{stdout}");
    assert!(
        !stdout.contains('\u{1b}'),
        "machine output must carry no escapes"
    );

    let one = Command::new(env!("CARGO_BIN_EXE_ryuk"))
        .args(["config", "interval_ms"])
        .env_remove("RYUK_INTERVAL_MS")
        .output()
        .expect("explain one setting");
    assert_eq!(one.status.code(), Some(0));
    let text = String::from_utf8_lossy(&one.stdout);
    assert!(text.contains("interval_ms = 1000"), "{text}");
}

/// `doctor` is the read-only capability probe: it must find procfs.
#[test]
fn doctor_json_reports_procfs() {
    let output = Command::new(env!("CARGO_BIN_EXE_ryuk"))
        .args(["doctor", "--json"])
        .output()
        .expect("run doctor");
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert_eq!(output.status.code(), Some(0), "{stdout}");
    let parsed: serde_json::Value = serde_json::from_str(&stdout).expect("valid json");
    assert_eq!(parsed["format_version"], 1);
    let checks = parsed["checks"].as_array().expect("checks");
    let procfs = checks
        .iter()
        .find(|check| check["name"] == "procfs")
        .expect("procfs check");
    assert_eq!(procfs["status"], "OK", "{stdout}");
    assert!(
        !stdout.contains('\u{1b}'),
        "machine output must carry no escapes"
    );
}
