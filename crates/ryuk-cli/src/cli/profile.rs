//! Capture-profile resolution against CLI settings.
//!
//! The profile data lives in `ryuk_core::plan`; this is the edge that folds
//! it into the settings a run actually uses.

use ryuk_core::plan::{
    WATCHER_CONTEXT_SWITCHES, WATCHER_CPU, WATCHER_IO, WATCHER_MEMORY, WATCHER_SCHEDULER,
};

use crate::settings::Settings;

/// The watcher names this phase knows. Validated so a typo in
/// `watchers` fails loudly instead of silently reporting nothing.
pub(crate) const KNOWN_WATCHERS: [&str; 5] = [
    WATCHER_CPU,
    WATCHER_MEMORY,
    WATCHER_CONTEXT_SWITCHES,
    WATCHER_IO,
    WATCHER_SCHEDULER,
];

/// Reject watcher names this phase does not know, so a typo is a loud
/// config error rather than a silently empty report.
pub(crate) fn validate_watchers(settings: &Settings) -> Result<(), String> {
    for name in &settings.watchers {
        if !KNOWN_WATCHERS.contains(&name.as_str()) {
            return Err(format!(
                "unknown watcher '{name}' in `watchers` (known: {})",
                KNOWN_WATCHERS.join(", ")
            ));
        }
    }
    Ok(())
}

/// Whether a watcher is enabled in the resolved settings.
pub(crate) fn watcher_enabled(settings: &Settings, name: &str) -> bool {
    settings.watchers.iter().any(|watcher| watcher == name)
}

/// Apply a profile to settings, leaving an explicitly requested interval
/// in place.
///
/// `explicit_interval_ms` is the per-invocation `--interval-ms` flag. The
/// settings registry has already folded it into `settings.interval_ms`,
/// but applying the profile overwrites that value — so it is restored
/// here. There is no watcher flag, so a profile owns the watcher set and
/// the PSS/I/O cadences outright (guide §21: explicit config wins over a
/// profile for the knobs it names).
pub(crate) fn apply_profile(
    settings: &mut crate::settings::Settings,
    profile: &str,
    explicit_interval_ms: Option<u64>,
) -> Result<(), String> {
    let spec = ryuk_core::plan::CaptureProfile::parse(profile)?;
    settings.interval_ms = explicit_interval_ms.unwrap_or(spec.interval_ms);
    settings.watchers = spec
        .watchers
        .iter()
        .map(|name| (*name).to_string())
        .collect();
    settings.pss_every_n_ticks = spec.pss_every_n_ticks;
    settings.io_every_n_ticks = spec.io_every_n_ticks;
    // A profile can turn detection on; it never turns off an explicit
    // request. There is no "no anomaly detection" flag because a profile
    // that wants evidence needs it and the other profiles do no detection
    // work at all.
    settings.anomaly_detection |= spec.detect_anomalies;
    settings.adaptive |= spec.adaptive;
    Ok(())
}
