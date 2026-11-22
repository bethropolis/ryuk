use std::cmp::Reverse;
use std::collections::BinaryHeap;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use ryuk_core::runref::Candidate;

use crate::redb_store::RedbStore;
use crate::store::{ChunkStore, RangeRead, SessionMeta, StorageError, WindowRead};

pub const DEFAULT_CATALOG_LIMIT: usize = 10_000;

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct SessionFileRetention {
    pub max_age: Option<Duration>,
    pub max_files: Option<usize>,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct SessionPruneOutcome {
    pub files_removed: u64,
    pub bytes_reclaimed: u64,
}

#[derive(Debug, Clone, PartialEq)]
pub struct SessionRef {
    pub path: PathBuf,
    pub meta: SessionMeta,
}

impl SessionRef {
    /// Open this run's store already scoped to the boot that wrote it.
    ///
    /// Every reader needs this pair of steps; repeating them is how the
    /// cross-boot diff bug survived in the first place.
    pub fn open_scoped(&self) -> Result<RedbStore, StorageError> {
        RedbStore::open_read_only_for_boot(&self.path, self.meta.boot_id.as_ref())
    }

    /// Read the run's whole recorded range on its own boot's axis.
    ///
    /// `None` means the record has no monotonic anchors; it is not an
    /// empty range and must not be rendered as one.
    pub fn read_recording(&self) -> Result<Option<RangeRead>, StorageError> {
        let Some((start, end)) = self.meta.recorded_range() else {
            return Ok(None);
        };
        self.open_scoped()?.read_range(start, end).map(Some)
    }

    /// Read at most `limit` observations from the run's recorded range.
    pub fn read_recording_window(&self, limit: usize) -> Result<Option<WindowRead>, StorageError> {
        let Some((start, end)) = self.meta.recorded_range() else {
            return Ok(None);
        };
        self.open_scoped()?.read_window(start, end, limit).map(Some)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CatalogIssue {
    pub path: PathBuf,
    pub reason: String,
}

/// A store file an observer is recording into right now.
///
/// Kept apart from [`CatalogIssue`] on purpose. A running session's file
/// cannot be opened — redb holds an exclusive lock — and that is the
/// expected state of a live session, not a defect. Reporting it as an issue
/// would make every refresh look like a failure, and would bury the issues
/// that actually mean something.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ActiveWriter {
    pub path: PathBuf,
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct SessionCatalog {
    sessions: Vec<SessionRef>,
    issues: Vec<CatalogIssue>,
    /// Stores currently being written by an observer.
    active_writers: Vec<ActiveWriter>,
    truncated: bool,
}

impl SessionCatalog {
    pub fn discover(directory: &Path) -> Result<Self, StorageError> {
        Self::discover_limited(directory, DEFAULT_CATALOG_LIMIT)
    }

    pub fn discover_limited(directory: &Path, max_sessions: usize) -> Result<Self, StorageError> {
        if !directory.exists() {
            return Ok(Self::default());
        }
        let mut active_writers = Vec::new();
        let mut paths = std::fs::read_dir(directory)
            .map_err(|error| StorageError::Open {
                path: directory.display().to_string(),
                reason: error.to_string(),
            })?
            .filter_map(Result::ok)
            .map(|entry| entry.path())
            .filter(|path| {
                path.extension()
                    .is_some_and(|extension| extension == "redb")
            })
            .collect::<Vec<_>>();
        paths.sort_by(|left, right| right.cmp(left));

        let mut sessions = Vec::new();
        let mut issues = Vec::new();
        let mut visited = 0usize;
        for path in paths {
            if visited >= max_sessions {
                return Ok(Self {
                    sessions,
                    issues,
                    active_writers,
                    truncated: true,
                });
            }
            let store = match RedbStore::open_read_only(&path) {
                Ok(store) => store,
                // A file an observer holds is a live session, not damage.
                Err(StorageError::Locked { .. }) => {
                    active_writers.push(ActiveWriter { path });
                    continue;
                }
                Err(error) => {
                    issues.push(CatalogIssue {
                        path,
                        reason: error.to_string(),
                    });
                    continue;
                }
            };
            match store.list_sessions() {
                Ok(records) if records.is_empty() => {}
                Ok(records) => {
                    visited += records.len();
                    sessions.extend(records.into_iter().map(|meta| SessionRef {
                        path: path.clone(),
                        meta,
                    }));
                }
                Err(error) => issues.push(CatalogIssue {
                    path,
                    reason: error.to_string(),
                }),
            }
        }
        sessions.sort_by(|left, right| {
            right
                .meta
                .wall_start_secs
                .cmp(&left.meta.wall_start_secs)
                .then_with(|| right.path.cmp(&left.path))
        });
        Ok(Self {
            sessions,
            issues,
            active_writers,
            truncated: false,
        })
    }

    /// Stores an observer is recording into right now.
    pub fn active_writers(&self) -> &[ActiveWriter] {
        &self.active_writers
    }

    pub fn sessions(&self) -> &[SessionRef] {
        &self.sessions
    }

    pub fn issues(&self) -> &[CatalogIssue] {
        &self.issues
    }

    pub fn is_truncated(&self) -> bool {
        self.truncated
    }

    pub fn latest(&self) -> Option<&SessionRef> {
        self.sessions.first()
    }

    pub fn latest_for_pid(&self, pid: i32) -> Option<&SessionRef> {
        self.sessions.iter().find(|session| session.meta.pid == pid)
    }

    /// Every session a reference matches, newest first. Pure over the
    /// catalog's own order — the resolver decides the order, not the
    /// filesystem walk.
    pub fn resolve(
        &self,
        reference: &ryuk_core::runref::RunRef,
    ) -> Result<Vec<&SessionRef>, ryuk_core::runref::ResolveError> {
        let matched = ryuk_core::runref::resolve_all(reference, &self.sessions)?;
        Ok(matched
            .into_iter()
            .map(|index| &self.sessions[index])
            .collect())
    }

    /// Exactly one session, or a reason there isn't one. The single-run
    /// path every command uses.
    pub fn resolve_one(
        &self,
        reference: &ryuk_core::runref::RunRef,
    ) -> Result<&SessionRef, ryuk_core::runref::ResolveError> {
        let index = ryuk_core::runref::resolve_one(reference, &self.sessions)?;
        Ok(&self.sessions[index])
    }
}

impl Candidate for SessionRef {
    fn session_id(&self) -> u64 {
        self.meta.id
    }
    fn store(&self) -> Option<&str> {
        self.path.file_stem().and_then(|stem| stem.to_str())
    }
    fn pid(&self) -> i32 {
        self.meta.pid
    }
    fn program(&self) -> &str {
        self.meta.identity.program.value.as_str()
    }
    fn program_version(&self) -> Option<&str> {
        self.meta
            .identity
            .program_version
            .as_ref()
            .map(|version| version.value.as_str())
    }
    fn display_name(&self) -> Option<&str> {
        self.meta
            .identity
            .display_name
            .as_ref()
            .map(|name| name.value.as_str())
    }
    fn tags(&self) -> &ryuk_core::identity::Tags {
        &self.meta.identity.tags
    }
    fn experiment(&self) -> Option<&str> {
        self.meta
            .identity
            .experiment
            .as_ref()
            .map(|experiment| experiment.value.as_str())
    }
    fn wall_start_secs(&self) -> u64 {
        self.meta.wall_start_secs
    }
    fn is_live(&self) -> bool {
        self.meta.outcome == "running"
    }
    fn describe(&self) -> String {
        // Enough to pick between runs: the stable id, the logical name,
        // and the process it was recorded under. No date math here — a
        // hand-rolled calendar is exactly the kind of thing that drifts
        // from the real one, and the id already disambiguates.
        format!(
            "{}  {}  (pid {})",
            self.meta.id,
            self.meta.label(),
            self.meta.pid
        )
    }
}

pub fn prune_session_files(
    directory: &Path,
    policy: SessionFileRetention,
    now: SystemTime,
    protected_paths: &[PathBuf],
) -> Result<SessionPruneOutcome, StorageError> {
    if !directory.exists() {
        return Ok(SessionPruneOutcome::default());
    }
    let entries = std::fs::read_dir(directory).map_err(|error| StorageError::Open {
        path: directory.display().to_string(),
        reason: error.to_string(),
    })?;
    let mut kept = BinaryHeap::new();
    let mut outcome = SessionPruneOutcome::default();
    for entry in entries {
        let entry = match entry {
            Ok(entry) => entry,
            Err(_) => continue,
        };
        let path = entry.path();
        if !path
            .extension()
            .is_some_and(|extension| extension == "redb")
            || protected_paths.contains(&path)
        {
            continue;
        }
        let store = match RedbStore::open_read_only(&path) {
            Ok(store) => store,
            Err(_) => continue,
        };
        let Ok(records) = store.list_sessions() else {
            continue;
        };
        let Some(meta) = records.into_iter().max_by_key(|meta| meta.wall_start_secs) else {
            continue;
        };
        if policy.max_age.is_some_and(|max_age| {
            now.duration_since(UNIX_EPOCH).ok().is_some_and(|now| {
                now.checked_sub(Duration::from_secs(meta.wall_start_secs))
                    .is_some_and(|age| age > max_age)
            })
        }) {
            remove_session_file(&path, &mut outcome)?;
            continue;
        }
        if let Some(max_files) = policy.max_files {
            kept.push(Reverse((meta.wall_start_secs, path)));
            if kept.len() > max_files
                && let Some(Reverse((_, victim))) = kept.pop()
            {
                remove_session_file(&victim, &mut outcome)?;
            }
        }
    }
    Ok(outcome)
}

fn remove_session_file(path: &Path, outcome: &mut SessionPruneOutcome) -> Result<(), StorageError> {
    let bytes = std::fs::metadata(path)
        .map_err(|error| StorageError::Write(error.to_string()))?
        .len();
    std::fs::remove_file(path).map_err(|error| StorageError::Write(error.to_string()))?;
    outcome.files_removed += 1;
    outcome.bytes_reclaimed += bytes;
    Ok(())
}
