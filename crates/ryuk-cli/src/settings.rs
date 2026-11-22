//! ryuk's settings — one declaration, many sources (AGENT.md rule 7).
//!
//! Environment variables, `ryuk.toml`, and declared defaults resolve
//! through [`Settings::SETTINGS_REGISTRY`]; flags bind to these same
//! keys via `#[usage(setting = ...)]` on the command side. `main`
//! builds the layers (highest precedence first) and calls
//! [`Settings::read`].

use usage::Config;
use usage::config::{EnvLayer, FileLayer, FileScope, Format, Layers, XdgBase, resolve};

/// Every configurable knob ryuk has, with a documented default.
///
/// Precedence is fixed by `usage-config`: flags > env > project file
/// (nearest `ryuk.toml` upward) > declared defaults.
#[derive(Config, Debug, Clone)]
#[usage(file(path = "ryuk.toml", findup, scope = "project", format = "toml"))]
pub struct Settings {
    /// Milliseconds between samples (the sampler's cadence).
    ///
    /// The sample loop anchors on `Instant` deadlines built from this
    /// interval, so cadence drift does not accumulate over long runs
    /// (PROJECT_GUIDE §1, key concept 1).
    #[usage(env = "RYUK_INTERVAL_MS", default = 1000, cli("--interval-ms"))]
    pub interval_ms: u64,

    /// Default run duration (e.g. "30s", "5m", "1h30m"), used when the
    /// command line omits `--duration`.
    #[usage(env = "RYUK_DURATION")]
    pub duration: Option<String>,

    /// Which watchers run and report: any of `cpu`, `memory`,
    /// `context-switches`, `io`, `scheduler`.
    ///
    /// `scheduler` is opt-in and cost-gated: it arms the wakeup-event
    /// source (an eBPF attach in the full backend), so it stays out of
    /// the default set. Without an attached source its data is absent,
    /// never zeroed.
    ///
    /// A higher layer *replaces* the default list (no union): setting
    /// `RYUK_WATCHERS=memory` must be able to narrow the report, not be
    /// unioned back up to every watcher by the declared default.
    ///
    /// Selection drives collection, not just display: the run builds an
    /// [`ObservationPlan`][ryuk_core::plan::ObservationPlan] from this
    /// list, and disabled metrics are never read.
    #[usage(
        env = "RYUK_WATCHERS",
        default("cpu", "memory", "context-switches", "io"),
        parse = "list_by_comma"
    )]
    pub watchers: Vec<String>,

    /// Collect PSS on every Nth tick (the expensive `smaps_rollup` read).
    /// `1` means every tick, `0` disables PSS collection entirely.
    #[usage(env = "RYUK_PSS_EVERY_N_TICKS", default = 10)]
    pub pss_every_n_ticks: u64,

    /// Collect `/proc/<pid>/io` bytes on every Nth tick. `1` means every
    /// tick, `0` disables I/O collection entirely.
    #[usage(env = "RYUK_IO_EVERY_N_TICKS", default = 5)]
    pub io_every_n_ticks: u64,

    /// Publish a running session's observations to a local socket, so
    /// `ryuk tui` can watch one live.
    ///
    /// This is a real cost switch, not a display flag: with it off, no
    /// socket is bound and no message is ever built. On, an unwatched
    /// session still costs one non-blocking `accept` per sample tick and
    /// nothing else, so the default costs a target nothing until somebody
    /// actually watches.
    ///
    /// Measured on a busy-loop target over 8s windows: the target's
    /// voluntary context switches were +0 with live on and off, at 1s and
    /// 100ms cadence, unwatched and with a client attached. The observer
    /// itself spent 5-7 jiffies either way, so publishing costs about
    /// 0.7ms per wake. Context switches are the honest currency here -- a
    /// busy target's CPU is too noisy to attribute, but a wakeup the
    /// profiler caused would show up.
    ///
    /// Turn it off with `--no-live`, `--live false`, `RYUK_LIVE=false`, or
    /// `live = false` in `ryuk.toml`.
    #[usage(env = "RYUK_LIVE", default = true, cli("--live"))]
    pub live: bool,

    /// Persist chunked history to this redb file (e.g.
    /// `~/.local/share/ryuk/history.redb`). Unset by default: `watch`
    /// without `--store` observes and reports without writing history.
    ///
    /// Retention inside the file is bounded (1 GiB payload, 7-day age,
    /// 256 MiB free-space floor) — v1 compiled defaults, documented in
    /// the storage crate; per-policy knobs arrive with `report`/`diff`.
    #[usage(env = "RYUK_STORE", cli("--store"))]
    pub store: Option<String>,

    /// Run the streaming anomaly detector over each observation.
    ///
    /// Detection emits named events; it does not change cadence or
    /// collection by itself. The `evidence` and `forensic` capture
    /// profiles enable it; this setting can enable it for any profile.
    #[usage(env = "RYUK_ANOMALY_DETECTION", default = false)]
    pub anomaly_detection: bool,

    /// Change cadence around anomalies under the explicit adaptive
    /// policy. The `evidence` and `forensic` profiles enable it; a
    /// run-wide dense-tick cap bounds the extra cost.
    #[usage(env = "RYUK_ADAPTIVE", default = false)]
    pub adaptive: bool,
}

/// Build the config layers in precedence order — flags > environment >
/// nearest `ryuk.toml` > user config > declared defaults — and read
/// [`Settings`] out.
///
/// The `#[usage(file(...))]` attribute on [`Settings`] documents the same
/// chain in the emitted spec; this runtime half lives adjacent so the two
/// cannot drift apart unnoticed. The resolved value is returned with the
/// typed settings so `ryuk config` can explain where each value came from.
pub fn resolve_settings(
    cli_layer: usage::config::CliLayer,
) -> Result<(Settings, usage::config::Resolved), String> {
    let env = EnvLayer::from_process();
    let cwd =
        std::env::current_dir().map_err(|e| format!("cannot read the working directory: {e}"))?;
    let file =
        FileLayer::find_up("ryuk.toml", cwd, None, FileScope::Project).as_format(Format::Toml);
    let user = FileLayer::xdg(XdgBase::Config, "ryuk/ryuk.toml").as_format(Format::Toml);

    let resolved = resolve(
        Settings::SETTINGS_REGISTRY,
        Layers::new()
            .then(&cli_layer)
            .then(&env)
            .then(&file)
            .then(&user),
    )
    .map_err(|e| format!("configuration could not be resolved: {e}"))?;

    let settings = Settings::read(&resolved).map_err(|e| format!("invalid configuration: {e}"))?;
    Ok((settings, resolved))
}

#[cfg(test)]
mod tests {
    use super::*;
    use usage::config::{EnvLayer, FileLayer, FileScope, Format, Layers, resolve};

    /// An env layer that describes nothing: a test never reaches into
    /// the process environment, so these assertions hold anywhere —
    /// even if the developer's shell exports `RYUK_*` variables.
    fn empty_env() -> EnvLayer {
        EnvLayer::new(Vec::<(String, String)>::new())
    }

    /// Checklist: `Settings::read` resolves defaults with no config
    /// file present.
    #[test]
    fn defaults_without_config_file() {
        let env = empty_env();
        let resolved = resolve(Settings::SETTINGS_REGISTRY, Layers::new().then(&env))
            .expect("resolve with only declared defaults");
        let settings = Settings::read(&resolved).expect("read defaults");
        assert_eq!(settings.interval_ms, 1000);
        assert_eq!(settings.duration, None);
        assert_eq!(
            settings.watchers,
            ["cpu", "memory", "context-switches", "io"]
        );
        assert_eq!(settings.pss_every_n_ticks, 10);
        assert_eq!(settings.io_every_n_ticks, 5);
        assert!(settings.live, "live streaming defaults on");
    }

    /// Checklist: a `ryuk.toml` fixture overrides `interval_ms`.
    #[test]
    fn ryuk_toml_overrides_interval_ms() {
        let dir = std::env::temp_dir().join(format!("ryuk-settings-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("create temp dir");
        let path = dir.join("ryuk.toml");
        std::fs::write(&path, "interval_ms = 250\n").expect("write fixture");

        let env = empty_env();
        let file = FileLayer::at(&path, FileScope::Project).as_format(Format::Toml);
        let resolved = resolve(
            Settings::SETTINGS_REGISTRY,
            Layers::new().then(&env).then(&file),
        )
        .expect("resolve with file layer");
        let settings = Settings::read(&resolved).expect("read with file");
        assert_eq!(settings.interval_ms, 250);
        // Keys the fixture didn't mention keep their declared defaults.
        assert_eq!(settings.duration, None);
        assert_eq!(
            settings.watchers,
            ["cpu", "memory", "context-switches", "io"]
        );
        assert_eq!(settings.pss_every_n_ticks, 10);
        assert_eq!(settings.io_every_n_ticks, 5);

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The one-line drift test from usage's config docs: every flag that
    /// claims to set a setting must spell it the way the registry
    /// documents. This is what keeps `--help` and the config reference
    /// from disagreeing with the parser.
    #[test]
    fn settings_registry_does_not_drift_from_cli_bindings() {
        assert_eq!(
            Settings::SETTINGS_REGISTRY.drift(crate::cli::Ryuk::SETTINGS_BINDINGS),
            Vec::<String>::new()
        );
    }
}
