use std::path::{Path, PathBuf};

use crate::redb_store::RedbStore;
use crate::store::{ChunkStore, SessionMeta, StorageError};

pub const DEFAULT_CATALOG_LIMIT: usize = 10_000;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionRef {
    pub path: PathBuf,
    pub meta: SessionMeta,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CatalogIssue {
    pub path: PathBuf,
    pub reason: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SessionCatalog {
    sessions: Vec<SessionRef>,
    issues: Vec<CatalogIssue>,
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
                    truncated: true,
                });
            }
            let store = match RedbStore::open_read_only(&path) {
                Ok(store) => store,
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
            truncated: false,
        })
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
}
