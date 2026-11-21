use std::path::Path;
use std::sync::Arc;

use ryuk_storage::{ChunkStore, RedbStore, SessionCatalog, SessionMeta, StoragePaths};

pub struct SelectedStore {
    pub path: String,
    pub store: RedbStore,
    pub session: SessionMeta,
}

pub struct SelectedPair {
    pub path: String,
    pub from_store: Arc<RedbStore>,
    pub to_store: Arc<RedbStore>,
    pub from: SessionMeta,
    pub to: SessionMeta,
}

/// Select one session by run reference.
///
/// `None` means `latest`, exactly as before. A bare number first tries a
/// session id and then falls back to the newest run for that PID, so the
/// old `ryuk report 1337` (PID selection) keeps working while `session:1337`
/// and every richer reference resolve through the same path. An ambiguous
/// reference explains itself with the candidate list rather than guessing.
pub fn select_single_ref(
    explicit_path: Option<&str>,
    run: Option<&str>,
) -> Result<SelectedStore, String> {
    use ryuk_core::runref::{ResolveError, RunRef};

    // Legacy positional: a bare word that is not a reference at all is
    // still tried as a PID, preserving `ryuk report <PID>`.
    let reference = match run {
        None => RunRef::Latest,
        Some(word) => RunRef::parse(word).map_err(|error| error.to_string())?,
    };
    if let Some(path) = explicit_path {
        let store = RedbStore::open_read_only(Path::new(path))
            .map_err(|error| format!("cannot open store: {error}"))?;
        let sessions = store
            .list_sessions()
            .map_err(|error| format!("cannot list sessions: {error}"))?;
        let index = resolve_in_store(&reference, &sessions)?;
        let session = sessions[index].clone();
        store.scope_to_boot(session.boot_id.as_ref());
        return Ok(SelectedStore {
            path: path.to_string(),
            store,
            session,
        });
    }
    let paths = StoragePaths::from_environment();
    let catalog = SessionCatalog::discover(paths.sessions_dir())
        .map_err(|error| format!("cannot discover session history: {error}"))?;
    if catalog.sessions().is_empty() {
        return Err("no persisted sessions found".to_string());
    }
    match catalog.resolve_one(&reference) {
        Ok(selected) => {
            let store = RedbStore::open_read_only(&selected.path)
                .map_err(|error| format!("cannot open session store: {error}"))?;
            store.scope_to_boot(selected.meta.boot_id.as_ref());
            Ok(SelectedStore {
                path: selected.path.display().to_string(),
                store,
                session: selected.meta.clone(),
            })
        }
        // A bare number that matched no session id is still tried as a PID:
        // the old positional selected the newest run for a process.
        Err(ResolveError::NoMatch { .. }) if matches!(reference, RunRef::Session(id) if u32::try_from(id).ok().is_some_and(|pid| i32::try_from(pid).is_ok())) =>
        {
            let pid = run
                .and_then(|word| word.trim().parse::<i32>().ok())
                .filter(|pid| *pid > 0)
                .ok_or_else(|| "no persisted sessions found".to_string())?;
            let selected = catalog
                .latest_for_pid(pid)
                .ok_or_else(|| format!("no persisted sessions found for pid {pid}"))?;
            let store = RedbStore::open_read_only(&selected.path)
                .map_err(|error| format!("cannot open session store: {error}"))?;
            store.scope_to_boot(selected.meta.boot_id.as_ref());
            Ok(SelectedStore {
                path: selected.path.display().to_string(),
                store,
                session: selected.meta.clone(),
            })
        }
        Err(error) => Err(error.report()),
    }
}

/// Resolve a reference against one store file's sessions, with the same
/// bare-number PID fallback as the catalog path.
fn resolve_in_store(
    reference: &ryuk_core::runref::RunRef,
    sessions: &[SessionMeta],
) -> Result<usize, String> {
    use ryuk_core::runref::{ResolveError, RunRef, resolve_one};

    match resolve_one(reference, sessions) {
        Ok(index) => Ok(index),
        Err(ResolveError::NoMatch { .. }) if matches!(reference, RunRef::Session(id) if *id <= i32::MAX as u64) =>
        {
            let pid = reference
                .to_string()
                .trim_start_matches("session:")
                .parse::<i32>()
                .ok();
            match pid.filter(|pid| *pid > 0) {
                Some(pid) if sessions.iter().any(|session| session.pid == pid) => sessions
                    .iter()
                    .enumerate()
                    .filter(|(_, session)| session.pid == pid)
                    .max_by_key(|(_, session)| (session.wall_start_secs, session.id))
                    .map(|(index, _)| index)
                    .ok_or_else(|| format!("no sessions found for pid {pid}")),
                _ => Err(format!(
                    "{}",
                    ResolveError::NoMatch {
                        reference: reference.clone(),
                    }
                )),
            }
        }
        Err(error) => Err(error.report()),
    }
}

/// Select two sessions by run reference for comparison.
///
/// Positional references resolve newest-first; `from` must not be newer
/// than `to` — a comparison that runs backwards in time would read as a
/// regression that never happened.
pub fn select_pair_ref(
    explicit_path: Option<&str>,
    from_run: Option<&str>,
    to_run: Option<&str>,
) -> Result<SelectedPair, String> {
    use ryuk_core::runref::RunRef;

    // No references at all: the old default, two newest sessions.
    if from_run.is_none() && to_run.is_none() && explicit_path.is_none() {
        return select_pair(None, None, None);
    }
    let from_ref = match from_run {
        Some(word) => RunRef::parse(word).map_err(|error| error.to_string())?,
        None => RunRef::Latest,
    };
    let to_ref = match to_run {
        Some(word) => RunRef::parse(word).map_err(|error| error.to_string())?,
        None => RunRef::Latest,
    };
    if let Some(path) = explicit_path {
        // With no refs at all, the documented default is the two newest
        // sessions in the file. Resolving both to `latest` here diffed the
        // newest session against itself (REVIEW §2.5).
        if from_run.is_none() && to_run.is_none() {
            return select_pair(Some(path), None, None);
        }
        let (from, to) = {
            let probe = RedbStore::open_read_only(Path::new(path))
                .map_err(|error| format!("cannot open store: {error}"))?;
            let sessions = probe
                .list_sessions()
                .map_err(|error| format!("cannot list sessions: {error}"))?;
            let from_index = resolve_in_store(&from_ref, &sessions)?;
            let to_index = resolve_in_store(&to_ref, &sessions)?;
            if from_index == to_index {
                return Err("diff needs two different runs".to_string());
            }
            (sessions[from_index].clone(), sessions[to_index].clone())
        };
        let store = Arc::new(
            RedbStore::open_read_only(Path::new(path))
                .map_err(|error| format!("cannot open store: {error}"))?,
        );
        return Ok(SelectedPair {
            path: path.to_string(),
            from_store: Arc::clone(&store),
            to_store: store,
            from,
            to,
        });
    }
    let paths = StoragePaths::from_environment();
    let catalog = SessionCatalog::discover(paths.sessions_dir())
        .map_err(|error| format!("cannot discover session history: {error}"))?;
    if catalog.sessions().is_empty() {
        return Err("no persisted sessions found".to_string());
    }
    let from = catalog
        .resolve_one(&from_ref)
        .map_err(|error| error.report())?;
    let to = catalog
        .resolve_one(&to_ref)
        .map_err(|error| error.report())?;
    if from.meta.id == to.meta.id && from.path == to.path {
        return Err("diff needs two different runs".to_string());
    }
    let from_store = Arc::new(
        RedbStore::open_read_only_for_boot(&from.path, from.meta.boot_id.as_ref())
            .map_err(|error| format!("cannot open baseline session: {error}"))?,
    );
    let to_store = Arc::new(
        RedbStore::open_read_only_for_boot(&to.path, to.meta.boot_id.as_ref())
            .map_err(|error| format!("cannot open comparison session: {error}"))?,
    );
    Ok(SelectedPair {
        path: format!("{} -> {}", from.path.display(), to.path.display()),
        from_store,
        to_store,
        from: from.meta.clone(),
        to: to.meta.clone(),
    })
}

pub fn select_pair(
    explicit_path: Option<&str>,
    from_id: Option<u64>,
    to_id: Option<u64>,
) -> Result<SelectedPair, String> {
    if let Some(path) = explicit_path {
        // Session records are boot-agnostic, so they can be read before a
        // scope is chosen. The probe is dropped before the real handle is
        // opened: redb allows one open handle per file per process, and a
        // second live handle is refused outright.
        let (from, to) = {
            let probe = RedbStore::open_read_only(Path::new(path))
                .map_err(|error| format!("cannot open store: {error}"))?;
            match (from_id, to_id) {
                (Some(from), Some(to)) => (
                    select_from_store(&probe, Some(from))?,
                    select_from_store(&probe, Some(to))?,
                ),
                (None, None) => {
                    let mut sessions = probe
                        .list_sessions()
                        .map_err(|error| format!("cannot list sessions: {error}"))?;
                    let to = sessions
                        .pop()
                        .ok_or_else(|| "store contains fewer than two sessions".to_string())?;
                    let from = sessions
                        .pop()
                        .ok_or_else(|| "store contains fewer than two sessions".to_string())?;
                    (from, to)
                }
                _ => {
                    return Err("diff requires both --from and --to or neither".to_string());
                }
            }
        };
        // One handle for both sides. The scope moves between the two reads
        // rather than the file being opened twice — see `diff`, which
        // re-scopes before summarizing each side so neither session is read
        // on the other's monotonic axis.
        let store = Arc::new(
            RedbStore::open_read_only(Path::new(path))
                .map_err(|error| format!("cannot open store: {error}"))?,
        );
        return Ok(SelectedPair {
            path: path.to_string(),
            from_store: Arc::clone(&store),
            to_store: store,
            from,
            to,
        });
    }
    if from_id.is_some() || to_id.is_some() {
        return Err("diff session IDs require an explicit --store".to_string());
    }
    let paths = StoragePaths::from_environment();
    let catalog = SessionCatalog::discover(paths.sessions_dir())
        .map_err(|error| format!("cannot discover session history: {error}"))?;
    let sessions = catalog.sessions();
    let to = sessions
        .first()
        .ok_or_else(|| "no persisted sessions found".to_string())?;
    let from = sessions
        .get(1)
        .ok_or_else(|| "at least two persisted sessions are required".to_string())?;
    let from_store = Arc::new(
        RedbStore::open_read_only_for_boot(&from.path, from.meta.boot_id.as_ref())
            .map_err(|error| format!("cannot open baseline session: {error}"))?,
    );
    let to_store = Arc::new(
        RedbStore::open_read_only_for_boot(&to.path, to.meta.boot_id.as_ref())
            .map_err(|error| format!("cannot open comparison session: {error}"))?,
    );
    Ok(SelectedPair {
        path: format!("{} -> {}", from.path.display(), to.path.display()),
        from_store,
        to_store,
        from: from.meta.clone(),
        to: to.meta.clone(),
    })
}

fn select_from_store(store: &RedbStore, requested: Option<u64>) -> Result<SessionMeta, String> {
    if let Some(id) = requested {
        return store
            .load_session(id)
            .map_err(|error| format!("cannot read session {id}: {error}"))?
            .ok_or_else(|| format!("session {id} is not present"));
    }
    store
        .list_sessions()
        .map_err(|error| format!("cannot list sessions: {error}"))?
        .pop()
        .ok_or_else(|| "store contains no sessions".to_string())
}
