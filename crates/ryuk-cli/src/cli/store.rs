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
        let from_store = Arc::new(
            RedbStore::open_read_only(Path::new(path))
                .map_err(|error| format!("cannot open store: {error}"))?,
        );
        let (from, to) = match (from_id, to_id) {
            (Some(from), Some(to)) => (
                select_from_store(&from_store, Some(from))?,
                select_from_store(&from_store, Some(to))?,
            ),
            (None, None) => {
                let mut sessions = from_store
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
            _ => return Err("diff requires both --from and --to or neither".to_string()),
        };
        let to_store = Arc::clone(&from_store);
        return Ok(SelectedPair {
            path: path.to_string(),
            from_store,
            to_store,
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
        RedbStore::open_read_only(&from.path)
            .map_err(|error| format!("cannot open baseline session: {error}"))?,
    );
    let to_store = Arc::new(
        RedbStore::open_read_only(&to.path)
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
