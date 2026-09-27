use std::path::Path;
use std::sync::Arc;

use ryuk_storage::{ChunkStore, RedbStore, SessionCatalog, SessionMeta, StoragePaths};

use super::watch::TargetSpec;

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

pub fn select_single(
    explicit_path: Option<&str>,
    target: Option<TargetSpec>,
    session_id: Option<u64>,
) -> Result<SelectedStore, String> {
    if let Some(path) = explicit_path {
        let store = RedbStore::open_read_only(Path::new(path))
            .map_err(|error| format!("cannot open store: {error}"))?;
        let session = select_from_store(&store, session_id)?;
        // Scope to the session's own boot *before* any chunk is read. The
        // file may hold sessions from several reboots, and a range on one
        // boot's monotonic axis must not return another's samples.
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
    let selected = target
        .and_then(|target| catalog.latest_for_pid(target.pid))
        .or_else(|| catalog.latest())
        .ok_or_else(|| "no persisted sessions found".to_string())?;
    let store = RedbStore::open_read_only(&selected.path)
        .map_err(|error| format!("cannot open session store: {error}"))?;
    store.scope_to_boot(selected.meta.boot_id.as_ref());
    Ok(SelectedStore {
        path: selected.path.display().to_string(),
        store,
        session: selected.meta.clone(),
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
