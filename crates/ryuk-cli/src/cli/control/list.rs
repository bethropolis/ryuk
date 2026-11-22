//! `ryuk list` — stored runs and live observers at a glance.

use std::collections::HashMap;

use serde::Serialize;

use super::*;

#[derive(Args, Debug)]
pub struct List {
    /// Scan the directory holding this store file instead of the default
    /// sessions directory. A single-file store lists every session in it.
    #[usage(long, setting = "store")]
    pub store: Option<String>,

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

    /// Machine-readable JSON instead of the table.
    #[usage(long)]
    pub json: bool,
}

impl<'a> RunWith<&'a crate::settings::Settings> for List {
    type Output = std::process::ExitCode;

    fn run_with(self, settings: &'a crate::settings::Settings) -> Self::Output {
        run_list(self, settings)
    }
}

/// Runs shown when no `--limit` is given. The catalog behind the list is
/// bounded; the display is bounded too — `list` is a human glance, and
/// precise selection is what run references are for.
const DEFAULT_LIST_LIMIT: u64 = 30;

/// One ledger line, stored or live. Owned strings throughout: the rows
/// outlive both the catalog borrow and the tracker vec they are built from.
struct LedgerRow {
    /// What a human reads in the RUN column.
    run: String,
    /// Lowercased logical program, empty when the run predates identity.
    /// Carried so `--program` filters the identity, not a display name.
    program: String,
    version: String,
    tags: String,
    tag_values: Vec<String>,
    /// Lowercased experiment name, empty when the run belongs to none.
    experiment: String,
    status: &'static str,
    started_at: u64,
    duration_secs: u64,
    reference: String,
    session_id: Option<u64>,
    store: Option<String>,
    pid: i32,
}

struct ObserverRow {
    tracker: SessionTracker,
    live: bool,
}

#[derive(Serialize)]
struct JsonRun {
    reference: String,
    status: &'static str,
    run: String,
    program: String,
    version: Option<String>,
    tags: Vec<String>,
    experiment: Option<String>,
    session_id: Option<u64>,
    store: Option<String>,
    pid: i32,
    started_at: u64,
    duration_secs: u64,
}

#[derive(Serialize)]
struct JsonObserver {
    reference: &'static str,
    target_pid: i32,
    comm: String,
    observer_pid: i32,
    started_at: u64,
    duration_secs: Option<u64>,
    live: bool,
    socket: Option<String>,
    store: String,
}

#[derive(Serialize)]
struct JsonIssue {
    path: String,
    reason: String,
}

#[derive(Serialize)]
struct JsonOutput {
    format_version: u32,
    runs: Vec<JsonRun>,
    observers: Vec<JsonObserver>,
    issues: Vec<JsonIssue>,
}

fn run_list(args: List, settings: &crate::settings::Settings) -> std::process::ExitCode {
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
                let live = tracker
                    .live_socket
                    .as_ref()
                    .is_some_and(|socket| socket.exists());
                observers.push(ObserverRow { tracker, live });
            }
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => {
            eprintln!("ryuk: cannot read observer directory: {error}");
            return std::process::ExitCode::from(EXIT_RUN_FAILED);
        }
    }
    observers.sort_by_key(|row| std::cmp::Reverse(row.tracker.started_at));

    // `--store` names a file; the catalog scans the directory that holds
    // it, so a hand-written history file is listable alongside per-run
    // session files. Passing the file itself to the catalog would find
    // nothing.
    let store = args.store.as_deref().or(settings.store.as_deref());
    let catalog_dir = store
        .and_then(|path| std::path::Path::new(path).parent())
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or_else(|| paths.sessions_dir());
    let catalog = match SessionCatalog::discover(catalog_dir) {
        Ok(catalog) => catalog,
        Err(error) => {
            eprintln!("ryuk: cannot discover session history: {error}");
            SessionCatalog::default()
        }
    };

    // How many sessions each file holds decides which reference is stable:
    // a per-run file gets `run:<hash>`, a shared file keeps `session:<id>`.
    let mut sessions_per_file: HashMap<&std::path::Path, usize> = HashMap::new();
    for session in catalog.sessions() {
        *sessions_per_file.entry(session.path.as_path()).or_default() += 1;
    }

    // One ledger, two sources, newest first: a recording session and its
    // future stored self sort by the same clock, so finishing a run moves
    // it within the list rather than to a different one.
    let mut rows: Vec<LedgerRow> = Vec::new();
    for session in catalog.sessions() {
        let meta = &session.meta;
        let file_sessions = sessions_per_file
            .get(session.path.as_path())
            .copied()
            .unwrap_or(1);
        let reference = if file_sessions == 1 {
            store_reference(&session.path)
        } else {
            format!("session:{}", meta.id)
        };
        rows.push(LedgerRow {
            run: meta.label(),
            program: meta.identity.program.value.to_lowercase(),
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
            tag_values: meta.identity.tags.iter().map(str::to_string).collect(),
            experiment: meta
                .identity
                .experiment
                .as_ref()
                .map(|experiment| experiment.value.to_lowercase())
                .unwrap_or_default(),
            status: "done",
            started_at: meta.wall_start_secs,
            duration_secs: meta.wall_end_secs.saturating_sub(meta.wall_start_secs),
            reference,
            session_id: Some(meta.id),
            store: session
                .path
                .file_name()
                .and_then(|name| name.to_str())
                .map(str::to_string),
            pid: meta.pid,
        });
    }
    for row in &observers {
        let tracker = &row.tracker;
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
            program: tracker.identity.program.value.to_lowercase(),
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
            tag_values: tracker.identity.tags.iter().map(str::to_string).collect(),
            experiment: tracker
                .identity
                .experiment
                .as_ref()
                .map(|experiment| experiment.value.to_lowercase())
                .unwrap_or_default(),
            status: "live",
            started_at: tracker.started_at,
            duration_secs: now.saturating_sub(tracker.started_at),
            reference: "live".to_string(),
            session_id: None,
            store: tracker
                .session_file
                .file_name()
                .and_then(|name| name.to_str())
                .map(str::to_string),
            pid: tracker.target_pid,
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
    let filtered = args.program.is_some() || args.tag.is_some() || args.experiment.is_some();
    let rows: Vec<LedgerRow> = rows
        .into_iter()
        .filter(|row| {
            program_filter
                .as_ref()
                .is_none_or(|filter| filter.is_empty() || row.program.contains(filter))
        })
        .filter(|row| {
            args.tag.as_deref().is_none_or(|filter| {
                row.tag_values
                    .iter()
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

    if args.json {
        let output = JsonOutput {
            format_version: 1,
            runs: rows
                .iter()
                .map(|row| JsonRun {
                    reference: row.reference.clone(),
                    status: row.status,
                    run: row.run.clone(),
                    program: row.program.clone(),
                    version: (row.version != "—").then(|| row.version.clone()),
                    tags: row.tag_values.clone(),
                    experiment: (!row.experiment.is_empty()).then(|| row.experiment.clone()),
                    session_id: row.session_id,
                    store: row.store.clone(),
                    pid: row.pid,
                    started_at: row.started_at,
                    duration_secs: row.duration_secs,
                })
                .collect(),
            observers: observers
                .iter()
                .map(|row| JsonObserver {
                    reference: "live",
                    target_pid: row.tracker.target_pid,
                    comm: row.tracker.comm.clone(),
                    observer_pid: row.tracker.observer_pid,
                    started_at: row.tracker.started_at,
                    duration_secs: row.tracker.duration_secs,
                    live: row.live,
                    socket: row
                        .tracker
                        .live_socket
                        .as_ref()
                        .map(|socket| socket.display().to_string()),
                    store: row
                        .tracker
                        .session_file
                        .file_name()
                        .and_then(|name| name.to_str())
                        .unwrap_or("unknown")
                        .to_string(),
                })
                .collect(),
            issues: catalog
                .issues()
                .iter()
                .map(|issue| JsonIssue {
                    path: issue.path.display().to_string(),
                    reason: issue.reason.clone(),
                })
                .collect(),
        };
        match serde_json::to_string(&output) {
            Ok(json) => println!("{json}"),
            Err(error) => {
                eprintln!("ryuk: cannot serialize list: {error}");
                return std::process::ExitCode::from(EXIT_RUN_FAILED);
            }
        }
        return std::process::ExitCode::from(EXIT_OK);
    }

    if rows.is_empty() && observers.is_empty() {
        println!(
            "{}",
            ui::paint(
                ui::Style::Muted,
                if filtered {
                    "No runs match these filters."
                } else {
                    "No recorded runs."
                }
            )
        );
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
    // Keep the table inside the terminal when the shell reports a width.
    // Long labels get an explicit ellipsis rather than being chopped.
    let width = ui::terminal_width(100);
    let run_width = if width < 100 { 22 } else { 30 };
    let tags_width = if width < 100 { 14 } else { 20 };
    println!(
        "{}",
        ui::paint(
            ui::Style::Muted,
            &format!(
                "  {:<rw$} {:<12} {:<tw$} STATUS  STARTED    SPAN      REF",
                "RUN",
                "VERSION",
                "TAGS",
                rw = run_width,
                tw = tags_width
            )
        )
    );
    println!("  {}", ui::rule(width.min(100)));
    for row in &rows {
        let status = if row.status == "live" {
            ui::paint(ui::Style::Good, "live  ").to_string()
        } else {
            ui::paint(ui::Style::Muted, "done  ").to_string()
        };
        println!(
            "  {:<rw$} {:<12} {:<tw$} {} {:<10} {:<9} {}",
            ui::truncate(&row.run, run_width),
            ui::truncate(&row.version, 12),
            ui::truncate(&row.tags, tags_width),
            status,
            ui::fmt_relative_from(row.started_at, now),
            ui::fmt_duration(std::time::Duration::from_secs(row.duration_secs)),
            ui::paint(ui::Style::Identity, &row.reference),
            rw = run_width,
            tw = tags_width,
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
            "  TARGET   COMM            OBSERVER   ATTACHED   REQUESTED  LIVE       REF   LEDGER STORE"
        )
    );
    println!("  {}", ui::rule(100));
    for row in &observers {
        let tracker = &row.tracker;
        // "live" only when the socket is actually there: a tracker written
        // before the child bound it would otherwise claim a stream nobody
        // can connect to.
        let live = match &tracker.live_socket {
            Some(_) if row.live => format!("{} live", ui::live()),
            Some(_) => ui::paint(ui::Style::Caveat, "◌ starting"),
            None => ui::paint(ui::Style::Muted, "off"),
        };
        println!(
            "  {}  {:<15.15} {:<10} {:<10} {:<10} {:<10} {} {}",
            ui::paint(ui::Style::Identity, &tracker.target_pid.to_string()),
            tracker.comm,
            tracker.observer_pid,
            ui::fmt_relative_from(tracker.started_at, ui::unix_secs_now()),
            tracker.duration_secs.map_or_else(
                || "indef".to_string(),
                |seconds| ui::fmt_duration(std::time::Duration::from_secs(seconds)),
            ),
            live,
            ui::paint(ui::Style::Identity, "live"),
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

/// A stable reference for a per-run store: its trailing identity hash when
/// the filename carries one, the whole stem otherwise.
///
/// `session:<id>` restarts at 0 in every per-run file, so it cannot name
/// one of them across a catalog. The filename hash can.
fn store_reference(path: &std::path::Path) -> String {
    let Some(stem) = path.file_stem().and_then(|stem| stem.to_str()) else {
        return "session:0".to_string();
    };
    let suffix = stem.rsplit('_').next().unwrap_or(stem);
    if suffix.len() == 8 && suffix.chars().all(|c| c.is_ascii_hexdigit()) {
        format!("run:{suffix}")
    } else {
        format!("run:{stem}")
    }
}
