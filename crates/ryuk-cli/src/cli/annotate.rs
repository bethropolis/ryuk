use std::process::ExitCode;

use ryuk_storage::{ChunkStore, RedbStore};
use usage::{Args, RunWith};

use super::store::select_single_ref;
use super::{EXIT_OK, EXIT_USAGE};
use crate::settings::Settings;
use crate::ui;

/// Edit a run's human metadata: names, tags, experiment membership.
///
/// Annotations layer meaning over evidence without touching it: only the
/// session record is rewritten, never a sample chunk. This is what makes
/// role conventions real — `--tag known-good` marks a reference run,
/// `--tag regression` flags one for later comparison, `--experiment`
/// groups related runs — all resolvable afterwards through the same run
/// references (`tag:known-good`, `experiment:parser-refactor`).
///
/// ```bash
/// ryuk annotate latest --tag known-good
/// ryuk annotate program:my-server@v2.3.0 --experiment parser-refactor
/// ryuk annotate session:4 --name "the good one" --untag regression
/// ```
#[derive(Args, Debug)]
pub struct Annotate {
    #[usage(long, setting = "store")]
    pub store: Option<String>,

    /// Run reference; see `report --help`. Defaults to `latest`.
    #[usage(value_name = "RUN")]
    pub run: Option<String>,

    /// Set the program name, attributed to the user.
    #[usage(long)]
    pub program: Option<String>,

    /// Set the version label. Opaque and unparsed — any string.
    #[usage(long = "program-version")]
    pub version: Option<String>,

    /// Set the user-chosen display name. Never overwritten by anything else.
    #[usage(long)]
    pub name: Option<String>,

    /// Set experiment/group membership, by name. A reference, not a copy.
    #[usage(long)]
    pub experiment: Option<String>,

    /// Remove experiment/group membership.
    #[usage(long)]
    pub clear_experiment: bool,

    /// Add free-form tags. Normalized to lowercase; duplicates collapse.
    /// Role conventions: `known-good`, `known-bad`, `baseline`,
    /// `regression`, `interesting`.
    #[usage(long)]
    pub tag: Vec<String>,

    /// Remove previously added tags.
    #[usage(long)]
    pub untag: Vec<String>,
}

impl<'a> RunWith<&'a Settings> for Annotate {
    type Output = ExitCode;

    fn run_with(self, settings: &'a Settings) -> Self::Output {
        run(self, settings)
    }
}

fn run(args: Annotate, settings: &Settings) -> ExitCode {
    if args.experiment.is_some() && args.clear_experiment {
        eprintln!("ryuk: --experiment and --clear-experiment name different outcomes; pass one");
        return ExitCode::from(EXIT_USAGE);
    }
    // Every value is refused empty rather than stored: an empty program
    // name is not a name, and an annotate that silently stores one would
    // make the run anonymous-by-accident.
    for (flag, value) in [
        ("--program", args.program.as_deref()),
        ("--program-version", args.version.as_deref()),
        ("--name", args.name.as_deref()),
        ("--experiment", args.experiment.as_deref()),
    ] {
        if value.is_some_and(|value| value.trim().is_empty()) {
            eprintln!("ryuk: {flag} must not be empty");
            return ExitCode::from(EXIT_USAGE);
        }
    }
    if args.program.is_none()
        && args.version.is_none()
        && args.name.is_none()
        && args.experiment.is_none()
        && !args.clear_experiment
        && args.tag.is_empty()
        && args.untag.is_empty()
    {
        eprintln!(
            "ryuk: nothing to annotate — pass --tag, --untag, --name, --program, --program-version, --experiment, or --clear-experiment"
        );
        return ExitCode::from(EXIT_USAGE);
    }

    let selected = match select_single_ref(
        args.store.as_deref().or(settings.store.as_deref()),
        args.run.as_deref(),
    ) {
        Ok(selected) => selected,
        Err(error) => {
            eprintln!("ryuk: {error}");
            return ExitCode::from(EXIT_USAGE);
        }
    };
    // The read-only handle selected through is dropped before opening for
    // write: one backend per file per process, and the resolver's job is
    // done once the session is identified.
    let path = selected.path;
    let mut session = selected.session;
    drop(selected.store);

    let before = session.identity.clone();
    if let Some(program) = args.program.as_deref().map(str::trim) {
        session.set_program(program);
    }
    if let Some(version) = args.version.as_deref().map(str::trim) {
        session.set_version(version);
    }
    if let Some(name) = args.name.as_deref().map(str::trim) {
        session.set_display_name(name);
    }
    if let Some(experiment) = args.experiment.as_deref().map(str::trim) {
        session.set_experiment(experiment);
    }
    if args.clear_experiment {
        session.clear_experiment();
    }
    for tag in &args.tag {
        session.add_tag(tag);
    }
    for tag in &args.untag {
        session.remove_tag(tag);
    }
    if session.identity == before {
        println!(
            "{}",
            ui::field(
                "Annotate",
                8,
                &format!(
                    "session #{} already carries exactly this metadata; nothing written",
                    session.id
                ),
                ui::Style::Muted,
            )
        );
        return ExitCode::from(EXIT_OK);
    }

    // Metadata-only write: the session record is rewritten, the sample
    // chunks are never touched. A file locked by a recording observer
    // refuses the write rather than corrupting it — annotate a run that
    // has finalized, not one still being observed.
    let backend = match RedbStore::open(&path) {
        Ok(backend) => backend,
        Err(ryuk_storage::StorageError::Locked { .. }) => {
            eprintln!("ryuk: session is still being recorded; annotate it after it finalizes");
            return ExitCode::from(EXIT_USAGE);
        }
        Err(error) => {
            eprintln!("ryuk: cannot open store: {error}");
            return ExitCode::from(EXIT_USAGE);
        }
    };
    if let Err(error) = backend.update_session(session.id, &session) {
        eprintln!("ryuk: cannot write annotation: {error}");
        return ExitCode::from(EXIT_USAGE);
    }

    println!(
        "{}",
        ui::field(
            "Annotate",
            8,
            &format!(
                "session #{} in {}",
                session.id,
                ui::home_relative(std::path::Path::new(&path))
            ),
            ui::Style::Good,
        )
    );
    println!(
        "{}",
        ui::field("Run", 8, &session.label(), ui::Style::Identity)
    );
    if !session.identity.tags.is_empty() {
        println!(
            "{}",
            ui::field(
                "Tags",
                8,
                &session.identity.tags.display(),
                ui::Style::Emphasis
            )
        );
    }
    if let Some(experiment) = session
        .identity
        .experiment
        .as_ref()
        .map(|experiment| experiment.value.trim())
        .filter(|experiment| !experiment.is_empty())
    {
        println!(
            "{}",
            ui::field("Experiment", 8, experiment, ui::Style::Emphasis)
        );
    }
    ExitCode::from(EXIT_OK)
}
