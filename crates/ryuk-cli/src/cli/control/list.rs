//! `ryuk list` — live and stored sessions at a glance.

use super::*;

#[derive(Args, Debug)]
pub struct List {
    /// Only runs whose program name contains this text (case-insensitive).
    #[usage(long)]
    pub program: Option<String>,

    /// Only runs carrying this tag (normalized like tags are).
    #[usage(long)]
    pub tag: Option<String>,

    /// Only runs in this experiment (case-insensitive substring).
    #[usage(long)]
    pub experiment: Option<String>,

    /// How many runs to show, newest first. 0 means all.
    #[usage(long)]
    pub limit: Option<u64>,
}

impl<'a> RunWith<&'a crate::settings::Settings> for List {
    type Output = std::process::ExitCode;

    fn run_with(self, _settings: &'a crate::settings::Settings) -> Self::Output {
        run_list(self)
    }
}

/// Runs shown when no `--limit` is given. The catalog behind the list is
/// bounded; the display is bounded too — `list` is a human glance, and
/// precise selection is what run references are for.
const DEFAULT_LIST_LIMIT: u64 = 30;

/// One ledger line, stored or live. Owned strings throughout: the rows
/// outlive both the catalog borrow and the tracker vec they are built from.
struct LedgerRow {
    run: String,
    version: String,
    tags: String,
    /// Lowercased experiment name, empty when the run belongs to none.
    /// Carried (not rendered) so the experiment filter reads the value,
    /// not the display.
    experiment: String,
    status: &'static str,
    started_at: u64,
    duration_secs: u64,
    reference: String,
}

fn run_list(args: List) -> std::process::ExitCode {
    let paths = StoragePaths::from_environment();
    let now = ui::unix_secs_now();
    let limit = args.limit.unwrap_or(DEFAULT_LIST_LIMIT);

    // Observers first: a dead observer's tracker is removed, exactly as
    // before — a stale file must not render as a live session.
    let mut observers = Vec::new();
    match std::fs::read_dir(paths.run_dir()) {
        Ok(entries) => {
            for entry in entries {
                let entry = match entry {
                    Ok(entry) => entry,
                    Err(error) => {
                        eprintln!("ryuk: skipping tracker entry: {error}");
                        continue;
                    }
                };
                let path = entry.path();
                if path.extension().and_then(|extension| extension.to_str()) != Some("pid") {
                    continue;
                }
                let tracker = match read_tracker(&path) {
                    Ok(tracker) => tracker,
                    Err(error) => {
                        eprintln!(
                            "ryuk: removing malformed tracker {}: {error}",
                            path.display()
                        );
                        let _ = std::fs::remove_file(&path);
                        continue;
                    }
                };
                if !tracker.observer_alive() {
                    let _ = std::fs::remove_file(&path);
                    continue;
                }
                observers.push(tracker);
            }
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => {
            eprintln!("ryuk: cannot read observer directory: {error}");
            return std::process::ExitCode::from(EXIT_RUN_FAILED);
        }
    }

    // Stored history beside it. An unreadable catalog hides the ledger,
    // never the observers — one bad file must not blind the control plane.
    let catalog = match SessionCatalog::discover(paths.sessions_dir()) {
        Ok(catalog) => catalog,
        Err(error) => {
            eprintln!("ryuk: cannot discover session history: {error}");
            SessionCatalog::default()
        }
    };

    // One ledger, two sources, newest first: a recording session and its
    // future stored self sort by the same clock, so finishing a run moves
    // it within the list rather than to a different one.
    let mut rows: Vec<LedgerRow> = Vec::new();
    for session in catalog.sessions() {
        let meta = &session.meta;
        rows.push(LedgerRow {
            run: meta.label(),
            version: meta
                .identity
                .program_version
                .as_ref()
                .map(|version| version.value.trim().to_string())
                .filter(|version| !version.is_empty())
                .unwrap_or_else(|| "—".to_string()),
            tags: if meta.identity.tags.is_empty() {
                "—".to_string()
            } else {
                meta.identity.tags.display()
            },
            experiment: meta
                .identity
                .experiment
                .as_ref()
                .map(|experiment| experiment.value.to_lowercase())
                .unwrap_or_default(),
            status: "done",
            started_at: meta.wall_start_secs,
            duration_secs: meta.wall_end_secs.saturating_sub(meta.wall_start_secs),
            reference: format!("session:{}", meta.id),
        });
    }
    for tracker in &observers {
        // The tracker's identity preview names the run the way the stored
        // record will; a pre-identity tracker falls back to the process,
        // never to an invented name.
        let run = if tracker.identity.is_anonymous() {
            if tracker.comm.trim().is_empty() {
                format!("pid {}", tracker.target_pid)
            } else {
                tracker.comm.clone()
            }
        } else {
            tracker.identity.label()
        };
        rows.push(LedgerRow {
            run,
            version: tracker
                .identity
                .program_version
                .as_ref()
                .map(|version| version.value.trim().to_string())
                .filter(|version| !version.is_empty())
                .unwrap_or_else(|| "—".to_string()),
            tags: if tracker.identity.tags.is_empty() {
                "—".to_string()
            } else {
                tracker.identity.tags.display()
            },
            experiment: tracker
                .identity
                .experiment
                .as_ref()
                .map(|experiment| experiment.value.to_lowercase())
                .unwrap_or_default(),
            status: "live",
            started_at: tracker.started_at,
            duration_secs: now.saturating_sub(tracker.started_at),
            reference: format!("pid:{}", tracker.target_pid),
        });
    }
    rows.sort_by_key(|row| std::cmp::Reverse(row.started_at));

    // Filters select runs, never observers: the control plane below always
    // lists everything stoppable. Program and experiment match
    // case-insensitive substrings; tags match one normalized tag exactly.
    let program_filter = args.program.as_deref().map(|filter| filter.to_lowercase());
    let experiment_filter = args
        .experiment
        .as_deref()
        .map(|filter| filter.to_lowercase());
    let rows: Vec<LedgerRow> = rows
        .into_iter()
        .filter(|row| {
            program_filter
                .as_ref()
                .is_none_or(|filter| filter.is_empty() || row.run.to_lowercase().contains(filter))
        })
        .filter(|row| {
            args.tag.as_deref().is_none_or(|filter| {
                row.tags
                    .split(", ")
                    .any(|tag| tag.eq_ignore_ascii_case(filter.trim()))
            })
        })
        .filter(|row| {
            experiment_filter
                .as_ref()
                .is_none_or(|filter| filter.is_empty() || row.experiment.contains(filter))
        })
        .collect();

    let total = rows.len();
    let rows: Vec<LedgerRow> = if limit == 0 {
        rows
    } else {
        rows.into_iter().take(limit as usize).collect()
    };

    if rows.is_empty() && observers.is_empty() {
        println!("{}", ui::paint(ui::Style::Muted, "No recorded runs."));
        return std::process::ExitCode::from(EXIT_OK);
    }

    println!(
        "{}",
        ui::paint(
            ui::Style::Muted,
            &format!(
                "  RUNS ({total}{})",
                if limit != 0 && total > rows.len() {
                    format!(", showing {}", rows.len())
                } else {
                    String::new()
                }
            )
        )
    );
    println!(
        "{}",
        ui::paint(
            ui::Style::Muted,
            "  RUN                            VERSION      TAGS                 STATUS  STARTED    DURATION  REF"
        )
    );
    println!("  {}", ui::rule(100));
    for row in &rows {
        let status = if row.status == "live" {
            ui::paint(ui::Style::Good, "live  ").to_string()
        } else {
            ui::paint(ui::Style::Muted, "done  ").to_string()
        };
        println!(
            "  {:<30.30} {:<12.12} {:<20.20} {} {:<10} {:<9} {}",
            row.run,
            row.version,
            row.tags,
            status,
            ui::fmt_relative_from(row.started_at, now),
            ui::fmt_duration(std::time::Duration::from_secs(row.duration_secs)),
            ui::paint(ui::Style::Identity, &row.reference),
        );
    }
    if !catalog.issues().is_empty() {
        println!(
            "  {}",
            ui::paint(
                ui::Style::Caveat,
                &format!(
                    "{} catalog file(s) unreadable; the ledger above is incomplete",
                    catalog.issues().len()
                )
            )
        );
    }

    println!(
        "{}",
        ui::paint(
            ui::Style::Muted,
            &format!("  OBSERVERS ({})", observers.len())
        )
    );
    if observers.is_empty() {
        println!("  {}", ui::paint(ui::Style::Muted, "none"));
        return std::process::ExitCode::from(EXIT_OK);
    }
    println!(
        "{}",
        ui::paint(
            ui::Style::Muted,
            "  TARGET   COMM            OBSERVER   ATTACHED   DURATION   LIVE   LEDGER STORE"
        )
    );
    println!("  {}", ui::rule(92));
    for tracker in &observers {
        // "live" only when the socket is actually there: a tracker written
        // before the child bound it would otherwise claim a stream nobody
        // can connect to. The indicator is painted here rather than inside
        // `ui::live` so the plain labels share one code path.
        let live = match &tracker.live_socket {
            Some(socket) if socket.exists() => format!("{} live", ui::live()),
            Some(_) => ui::paint(ui::Style::Caveat, "◌ starting"),
            None => ui::paint(ui::Style::Muted, "off"),
        };
        println!(
            "{} {}  {:<15} {:<10} {:<10} {:<9} {:<10} {}",
            ui::paint(ui::Style::Muted, " "),
            ui::paint(ui::Style::Identity, &tracker.target_pid.to_string()),
            tracker.comm,
            tracker.observer_pid,
            ui::fmt_relative_from(tracker.started_at, ui::unix_secs_now()),
            tracker.duration_secs.map_or_else(
                || "indef".to_string(),
                |seconds| ui::fmt_duration(std::time::Duration::from_secs(seconds)),
            ),
            live,
            ui::paint(
                ui::Style::Muted,
                tracker
                    .session_file
                    .file_name()
                    .and_then(|name| name.to_str())
                    .unwrap_or("unknown")
            )
        );
    }
    std::process::ExitCode::from(EXIT_OK)
}
