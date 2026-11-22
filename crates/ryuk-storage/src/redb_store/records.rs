//! Session and baseline records stored beside chunk history.

use redb::{ReadableDatabase, ReadableTable};

use crate::store::{BaselineRecord, BaselineStore, SessionMeta, StorageError};

use super::prune::payload_counter_key;
use super::{BASELINES, META, META_NEXT_SESSION_ID, RedbStore, SESSIONS};

impl RedbStore {
    pub(super) fn payload_bytes_impl(&self) -> Result<u64, StorageError> {
        let txn = self
            .db
            .begin_read()
            .map_err(|e| StorageError::Read(e.to_string()))?;
        let meta = txn
            .open_table(META)
            .map_err(|e| StorageError::Read(e.to_string()))?;
        // This handle's own scope, so a shared file does not report one
        // boot's payload as another's.
        let scope = self.current_scope();
        Ok(meta
            .get(payload_counter_key(&scope).as_str())
            .map_err(|e| StorageError::Read(e.to_string()))?
            .map(|v| v.value())
            .unwrap_or(0))
    }

    pub(super) fn store_session_impl(&self, meta: &SessionMeta) -> Result<u64, StorageError> {
        let txn = self
            .db
            .begin_write()
            .map_err(|e| StorageError::Write(e.to_string()))?;
        let id = {
            let mut meta_table = txn
                .open_table(META)
                .map_err(|e| StorageError::Write(e.to_string()))?;
            let id = meta_table
                .get(META_NEXT_SESSION_ID)
                .map_err(|e| StorageError::Write(e.to_string()))?
                .map(|v| v.value())
                .unwrap_or(0);
            let mut record = meta.clone();
            record.id = id;
            let bytes = serde_json::to_vec(&record)
                .map_err(|e| StorageError::Write(format!("session record: {e}")))?;
            let mut sessions = txn
                .open_table(SESSIONS)
                .map_err(|e| StorageError::Write(e.to_string()))?;
            sessions
                .insert(&id, bytes.as_slice())
                .map_err(|e| StorageError::Write(e.to_string()))?;
            meta_table
                .insert(META_NEXT_SESSION_ID, id.saturating_add(1))
                .map_err(|e| StorageError::Write(e.to_string()))?;
            id
        };
        txn.commit()
            .map_err(|e| StorageError::Write(e.to_string()))?;
        Ok(id)
    }

    pub(super) fn update_session_impl(
        &self,
        id: u64,
        meta: &SessionMeta,
    ) -> Result<(), StorageError> {
        let txn = self
            .db
            .begin_write()
            .map_err(|e| StorageError::Write(e.to_string()))?;
        {
            let mut sessions = txn
                .open_table(SESSIONS)
                .map_err(|e| StorageError::Write(e.to_string()))?;
            let mut record = meta.clone();
            record.id = id;
            let bytes = serde_json::to_vec(&record)
                .map_err(|e| StorageError::Write(format!("session record: {e}")))?;
            sessions
                .insert(&id, bytes.as_slice())
                .map_err(|e| StorageError::Write(e.to_string()))?;
        }
        txn.commit()
            .map_err(|e| StorageError::Write(e.to_string()))?;
        Ok(())
    }

    pub(super) fn load_session_impl(&self, id: u64) -> Result<Option<SessionMeta>, StorageError> {
        let txn = self
            .db
            .begin_read()
            .map_err(|e| StorageError::Read(e.to_string()))?;
        let sessions = txn
            .open_table(SESSIONS)
            .map_err(|e| StorageError::Read(e.to_string()))?;
        let Some(entry) = sessions
            .get(&id)
            .map_err(|e| StorageError::Read(e.to_string()))?
        else {
            return Ok(None);
        };
        let meta: SessionMeta = serde_json::from_slice(entry.value())
            .map_err(|e| StorageError::Read(format!("session {id} is corrupt: {e}")))?;
        Ok(Some(meta))
    }

    pub(super) fn list_sessions_impl(&self) -> Result<Vec<SessionMeta>, StorageError> {
        let txn = self
            .db
            .begin_read()
            .map_err(|e| StorageError::Read(e.to_string()))?;
        let sessions = txn
            .open_table(SESSIONS)
            .map_err(|e| StorageError::Read(e.to_string()))?;
        let mut records = Vec::new();
        for entry in sessions
            .iter()
            .map_err(|e| StorageError::Read(e.to_string()))?
        {
            let (key, value) = entry.map_err(|e| StorageError::Read(e.to_string()))?;
            let id = key.value();
            let record: SessionMeta = serde_json::from_slice(value.value())
                .map_err(|e| StorageError::Read(format!("session {id} is corrupt: {e}")))?;
            records.push(record);
        }
        Ok(records)
    }
}

impl BaselineStore for RedbStore {
    fn store_baseline(&self, record: &BaselineRecord) -> Result<(), StorageError> {
        let txn = self
            .db
            .begin_write()
            .map_err(|e| StorageError::Write(e.to_string()))?;
        {
            let mut baselines = txn
                .open_table(BASELINES)
                .map_err(|e| StorageError::Write(e.to_string()))?;
            let bytes = serde_json::to_vec(record)
                .map_err(|e| StorageError::Write(format!("baseline record: {e}")))?;
            baselines
                .insert(record.name.as_str(), bytes.as_slice())
                .map_err(|e| StorageError::Write(e.to_string()))?;
        }
        txn.commit()
            .map_err(|e| StorageError::Write(e.to_string()))?;
        Ok(())
    }

    fn load_baseline(&self, name: &str) -> Result<Option<BaselineRecord>, StorageError> {
        let txn = self
            .db
            .begin_read()
            .map_err(|e| StorageError::Read(e.to_string()))?;
        let table = txn
            .open_table(BASELINES)
            .map_err(|e| StorageError::Read(e.to_string()))?;
        let Some(entry) = table
            .get(name)
            .map_err(|e| StorageError::Read(e.to_string()))?
        else {
            return Ok(None);
        };
        let record: BaselineRecord = serde_json::from_slice(entry.value())
            .map_err(|e| StorageError::Read(format!("baseline {name} is corrupt: {e}")))?;
        if record.name != name {
            return Err(StorageError::Read(format!(
                "baseline {name} is corrupt: record names {}",
                record.name
            )));
        }
        Ok(Some(record))
    }
}
