//! `ryuk config` — show the effective settings and where each one came from.

use std::process::ExitCode;

use usage::{Args, RunWith};

use super::{EXIT_OK, EXIT_USAGE};
use crate::settings::Settings;
use crate::ui;

#[derive(Args, Debug)]
/// Print the resolved configuration and the source of each value.
///
/// The chain is fixed: command line > environment > nearest `ryuk.toml` >
/// user config > declared defaults. This command reads the same resolution
/// the profiler uses, so it cannot describe a different value than the one
/// a run would see.
///
/// ```bash
/// ryuk config
/// ryuk config interval_ms
/// ryuk config --json
/// ```
pub struct Config {
    /// Explain one setting (for example `interval_ms`) instead of all of them.
    #[usage(value_name = "KEY")]
    pub key: Option<String>,

    /// Machine-readable JSON.
    #[usage(long)]
    pub json: bool,
}

impl<'a> RunWith<&'a Settings> for Config {
    type Output = ExitCode;

    fn run_with(self, _settings: &'a Settings) -> Self::Output {
        run(self)
    }
}

fn run(args: Config) -> ExitCode {
    // `config` deliberately re-resolves with an empty command-line layer:
    // its own flags are not settings bindings, and showing the values a
    // different command's flags would have set would be fiction.
    let empty = usage::config::CliLayer::new(Vec::<(String, String)>::new());
    let (_settings, resolved) = match crate::settings::resolve_settings(empty) {
        Ok(resolved) => resolved,
        Err(message) => {
            eprintln!("ryuk: {message}");
            return ExitCode::from(EXIT_USAGE);
        }
    };
    let registry = resolved.registry();

    if let Some(key) = args.key.as_deref() {
        if args.json {
            let Some(id) = registry.lookup(key).map(|found| found.id) else {
                eprintln!("ryuk: no setting named `{key}`");
                return ExitCode::from(EXIT_USAGE);
            };
            let output = serde_json::json!({
                "format_version": 1,
                "settings": settings_object(&resolved, std::iter::once(id)),
                "warnings": usage::config::explain::warnings(&resolved),
            });
            match serde_json::to_string(&output) {
                Ok(json) => println!("{json}"),
                Err(error) => {
                    eprintln!("ryuk: cannot serialize config: {error}");
                    return ExitCode::from(EXIT_USAGE);
                }
            }
            return ExitCode::from(EXIT_OK);
        }
        match usage::config::explain(&resolved, key) {
            Some(text) => {
                print!("{text}");
                ExitCode::from(EXIT_OK)
            }
            None => {
                eprintln!("ryuk: no setting named `{key}`");
                ExitCode::from(EXIT_USAGE)
            }
        }
    } else {
        let mut ids: Vec<_> = registry
            .ids()
            .filter(|id| {
                let meta = registry.get(*id);
                !meta.hide && meta.renamed_to.is_none()
            })
            .collect();
        ids.sort_by_key(|id| registry.get(*id).key);

        if args.json {
            let output = serde_json::json!({
                "format_version": 1,
                "settings": settings_object(&resolved, ids.into_iter()),
                "warnings": usage::config::explain::warnings(&resolved),
            });
            match serde_json::to_string(&output) {
                Ok(json) => println!("{json}"),
                Err(error) => {
                    eprintln!("ryuk: cannot serialize config: {error}");
                    return ExitCode::from(EXIT_USAGE);
                }
            }
            return ExitCode::from(EXIT_OK);
        }

        println!("{}", ui::paint(ui::Style::Emphasis, "RYUK CONFIGURATION"));
        println!("{}", ui::rule(72));
        for id in ids {
            let meta = registry.get(id);
            let value = resolved
                .get(id)
                .map(format_value)
                .unwrap_or_else(|| "unset".to_string());
            println!(
                "  {} {}",
                ui::paint(ui::Style::Identity, meta.key),
                ui::paint(ui::Style::Emphasis, &format!("= {value}"))
            );
            match resolved.origin(id) {
                Some(origin) if origin.kind == usage::config::SourceKind::DEFAULTS => {
                    println!("    from {}", ui::paint(ui::Style::Muted, "the default"))
                }
                Some(origin) => println!(
                    "    from {}",
                    ui::paint(
                        ui::Style::Muted,
                        &format!("{} ({})", origin.describe(), origin.kind.name())
                    )
                ),
                None => println!("    {}", ui::paint(ui::Style::Muted, "not set")),
            }
        }
        let warnings = usage::config::explain::warnings(&resolved);
        if !warnings.is_empty() {
            println!("\n{}", ui::section("Warnings"));
            for warning in warnings {
                println!("  {}", ui::paint(ui::Style::Caveat, &warning));
            }
        }
        ExitCode::from(EXIT_OK)
    }
}

/// A value as one line, spelling an empty value the way its own format
/// would (`""`, `[]`, `{}`) instead of leaving a blank after the `=`.
fn format_value(value: &usage::config::Value) -> String {
    match value {
        usage::config::Value::String(text) if text.is_empty() => "\"\"".to_string(),
        usage::config::Value::List(items) if items.is_empty() => "[]".to_string(),
        usage::config::Value::Map(entries) if entries.is_empty() => "{}".to_string(),
        other => other.display(),
    }
}

fn settings_object(
    resolved: &usage::config::Resolved,
    ids: impl Iterator<Item = usage::config::PropId>,
) -> serde_json::Value {
    let registry = resolved.registry();
    let mut settings = serde_json::Map::new();
    for id in ids {
        let meta = registry.get(id);
        let value = resolved
            .get(id)
            .map(format_value)
            .unwrap_or_else(|| "unset".to_string());
        let (source, kind) = resolved.origin(id).map_or_else(
            || ("not set".to_string(), "unset".to_string()),
            |origin| {
                (
                    origin.describe().to_string(),
                    origin.kind.name().to_string(),
                )
            },
        );
        settings.insert(
            meta.key.to_string(),
            serde_json::json!({ "value": value, "source": source, "kind": kind }),
        );
    }
    serde_json::Value::Object(settings)
}
