//! Explicit session-file retention. Chunk retention is enforced while
//! writing; this command is the separate, user-invoked bound on the number
//! of session files the catalog accumulates (AGENTS.md §13).

use std::process::ExitCode;
use std::time::{Duration, SystemTime};

use usage::{Args, RunWith, Subcommands};

use super::{EXIT_OK, EXIT_RUN_FAILED, EXIT_USAGE};
use crate::settings::Settings;
use crate::ui;

#[derive(Args, Debug)]
/// Manage persisted session files.
pub struct Store {
    #[usage(subcommand)]
    pub command: StoreCommands,
}

#[derive(Subcommands, Debug)]
#[usage(run_with)]
pub enum StoreCommands {
    /// Remove old session files. Deletion never happens without a bound.
    Prune(Prune),
}

#[derive(Args, Debug)]
pub struct Prune {
    /// Keep at most this many session files, newest first. At least 1.
    #[usage(long)]
    pub max_files: Option<u64>,

    /// Remove files whose newest session is older than this many days.
    #[usage(long)]
    pub max_age_days: Option<u64>,

    /// Scan the directory holding this store file (default: the sessions
    /// directory). Observer-written files are always protected.
    #[usage(long, setting = "store")]
    pub store: Option<String>,
}

impl<'a> RunWith<&'a Settings> for Store {
    type Output = ExitCode;

    fn run_with(self, settings: &'a Settings) -> Self::Output {
        let StoreCommands::Prune(args) = self.command;
        run(args, settings)
    }
}

fn run(args: Prune, settings: &Settings) -> ExitCode {
    if args.max_files.is_none() && args.max_age_days.is_none() {
        eprintln!(
            "ryuk: pass --max-files or --max-age-days; session files are never deleted without an explicit bound"
        );
        return ExitCode::from(EXIT_USAGE);
    }
    let max_files = match args.max_files {
        Some(0) => {
            eprintln!("ryuk: --max-files must be at least 1");
            return ExitCode::from(EXIT_USAGE);
        }
        Some(value) => match usize::try_from(value) {
            Ok(value) => Some(value),
            Err(_) => {
                eprintln!("ryuk: --max-files does not fit in memory");
                return ExitCode::from(EXIT_USAGE);
            }
        },
        None => None,
    };
    let max_age = args
        .max_age_days
        .map(|days| Duration::from_secs(days.saturating_mul(86_400)));

    let paths = ryuk_storage::StoragePaths::from_environment();
    let directory = args
        .store
        .as_deref()
        .or(settings.store.as_deref())
        .and_then(|path| std::path::Path::new(path).parent())
        .filter(|parent| !parent.as_os_str().is_empty())
        .map(std::path::Path::to_path_buf)
        .unwrap_or_else(|| paths.sessions_dir().to_path_buf());

    // A file an observer is still writing must never be a victim, whatever
    // its age or the file count. Trackers name those files directly.
    let protected: Vec<_> = ryuk_storage::read_trackers(&paths)
        .into_iter()
        .map(|tracker| tracker.session_file)
        .collect();

    let policy = ryuk_storage::SessionFileRetention { max_age, max_files };
    let outcome = match ryuk_storage::prune_session_files(
        &directory,
        policy,
        SystemTime::now(),
        &protected,
    ) {
        Ok(outcome) => outcome,
        Err(error) => {
            eprintln!("ryuk: cannot prune {}: {error}", directory.display());
            return ExitCode::from(EXIT_RUN_FAILED);
        }
    };

    println!(
        "{}",
        ui::paint(ui::Style::Emphasis, "RYUK SESSION FILE RETENTION")
    );
    println!("{}", ui::rule(56));
    println!(
        "  {}",
        ui::field(
            "Directory",
            10,
            &directory.display().to_string(),
            ui::Style::Muted
        )
    );
    println!(
        "  {}",
        ui::field(
            "Removed",
            10,
            &format!(
                "{} file(s), {}",
                outcome.files_removed,
                ui::fmt_bytes(outcome.bytes_reclaimed)
            ),
            ui::Style::Identity
        )
    );
    ExitCode::from(EXIT_OK)
}
