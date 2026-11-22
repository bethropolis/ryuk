//! ryuk's process entry point: parse, resolve settings, dispatch.
//!
//! Deliberately *not* `Ryuk::parse_with_settings()`: that path exits `2`
//! for a malformed command line, and ryuk's documented table reserves
//! `2` for a run that failed mid-way. Handling the outcome here lets
//! usage's own rendering be reused while our exit codes stay stable.

mod cli;
mod settings;
mod ui;

use std::ffi::{OsStr, OsString};
use std::process::ExitCode;

use usage::RunWith;
use usage::config::{EnvLayer, FileLayer, FileScope, Format, Layers, XdgBase, resolve};

use cli::{EXIT_OK, EXIT_USAGE, Ryuk};
use settings::Settings;

fn main() -> ExitCode {
    let argv: Vec<OsString> = std::env::args_os().collect();
    let refs: Vec<&OsStr> = argv.iter().map(OsString::as_os_str).collect();

    let (cli, cli_layer) = match Ryuk::parse_from_argv_with_settings(&refs) {
        Ok(parsed) => parsed,
        Err(error) => return report_parse_outcome(&refs, &error),
    };
    init_tracing(cli.verbose, cli.quiet);

    let settings = match resolve_settings(cli_layer) {
        Ok(settings) => settings,
        Err(message) => {
            eprintln!("ryuk: {message}");
            return ExitCode::from(EXIT_USAGE);
        }
    };

    cli.command.run_with(&settings)
}

/// `RYUK_LOG` drives verbosity (PROJECT_GUIDE §5) — deliberately not
/// `RUST_LOG`, so other tools' log levels do not bleed in. The default is
/// `warn`: a successful watch is a report, not a log. `-v` opts into
/// `info`; `-q` narrows to errors. `RYUK_LOG` still wins when set, and
/// logs always go to stderr so a report on stdout stays machine-readable.
fn init_tracing(verbose: u8, quiet: bool) {
    let default = if quiet {
        "error"
    } else if verbose > 0 {
        "info"
    } else {
        "warn"
    };
    let filter = tracing_subscriber::EnvFilter::try_from_env("RYUK_LOG")
        .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new(default));
    // `try_init`, not `init`: a second initialisation (a test harness,
    // an embedder) must not panic.
    let _ = tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_writer(std::io::stderr)
        .try_init();
}

/// Build the config layers in precedence order — flags > environment >
/// nearest `ryuk.toml` > declared defaults — and read [`Settings`] out.
///
/// The `#[usage(file(...))]` attribute on `Settings` documents this same
/// chain in the emitted spec; the runtime half lives here, adjacent, so
/// the two cannot drift apart unnoticed.
fn resolve_settings(cli_layer: usage::config::CliLayer) -> Result<Settings, String> {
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

    Settings::read(&resolved).map_err(|e| format!("invalid configuration: {e}"))
}

/// Turn a parse outcome into process output and an exit code.
///
/// Help and version requests are not failures: they answer on stdout and
/// exit `0`, exactly as usage's own entry points do. Everything else is
/// a usage error, which this project documents as exit `1`.
fn report_parse_outcome<'v>(argv: &[&'v OsStr], error: &usage::Error<'static, 'v>) -> ExitCode {
    match error {
        usage::Error::Version { .. } => {
            println!("ryuk {}", env!("CARGO_PKG_VERSION"));
            ExitCode::from(EXIT_OK)
        }
        usage::Error::Help { cmd, long } => {
            if let Some(page) = Ryuk::render_help(cmd, *long) {
                print!("{page}");
            }
            ExitCode::from(EXIT_OK)
        }
        usage::Error::HelpAll { cmd } => {
            if let Some(page) = Ryuk::render_help(cmd, true) {
                print!("{page}");
            }
            ExitCode::from(EXIT_OK)
        }
        // Invoked with required arguments missing: usage shows the short
        // page on stderr. Still a usage error here, so exit 1.
        usage::Error::MissingArgsHelp { cmd } => {
            if let Some(page) = Ryuk::render_help(cmd, false) {
                eprint!("{page}");
            }
            ExitCode::from(EXIT_USAGE)
        }
        _ => {
            eprint!("{}", Ryuk::render_failure(argv, error));
            ExitCode::from(EXIT_USAGE)
        }
    }
}
