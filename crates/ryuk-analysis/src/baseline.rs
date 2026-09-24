use serde::{Deserialize, Serialize};
use thiserror::Error;

use crate::summary::WindowSummary;
use ryuk_storage::{BaselineRecord, BaselineStore, StorageError};

pub const BASELINE_FORMAT_VERSION: u32 = 1;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Baseline {
    pub format_version: u32,
    pub name: String,
    pub summary: WindowSummary,
}

#[derive(Debug, Error)]
pub enum BaselineError {
    #[error("unsupported baseline format version {0}")]
    UnsupportedVersion(u32),
    #[error("baseline payload is invalid: {0}")]
    InvalidPayload(String),
    #[error(transparent)]
    Storage(#[from] StorageError),
}

impl Baseline {
    pub fn new(name: impl Into<String>, summary: WindowSummary) -> Self {
        Self {
            format_version: BASELINE_FORMAT_VERSION,
            name: name.into(),
            summary,
        }
    }

    pub fn encode(&self) -> Result<Vec<u8>, BaselineError> {
        if self.format_version != BASELINE_FORMAT_VERSION {
            return Err(BaselineError::UnsupportedVersion(self.format_version));
        }
        serde_json::to_vec(self).map_err(|error| BaselineError::InvalidPayload(error.to_string()))
    }

    pub fn decode(bytes: &[u8]) -> Result<Self, BaselineError> {
        let baseline: Self = serde_json::from_slice(bytes)
            .map_err(|error| BaselineError::InvalidPayload(error.to_string()))?;
        if baseline.format_version != BASELINE_FORMAT_VERSION {
            return Err(BaselineError::UnsupportedVersion(baseline.format_version));
        }
        Ok(baseline)
    }

    pub fn save<S: BaselineStore>(&self, store: &S) -> Result<(), BaselineError> {
        let payload = self.encode()?;
        store.store_baseline(&BaselineRecord {
            name: self.name.clone(),
            format_version: self.format_version,
            payload,
        })?;
        Ok(())
    }

    pub fn load<S: BaselineStore>(store: &S, name: &str) -> Result<Option<Self>, BaselineError> {
        store
            .load_baseline(name)?
            .map(|record| {
                if record.format_version != BASELINE_FORMAT_VERSION {
                    return Err(BaselineError::UnsupportedVersion(record.format_version));
                }
                Self::decode(&record.payload)
            })
            .transpose()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::summary::summarize;
    use ryuk_core::sample::RawSample;
    use ryuk_core::time::MonotonicTimestamp;
    use ryuk_storage::RedbStore;

    fn summary() -> WindowSummary {
        let samples = [
            RawSample {
                timestamp: MonotonicTimestamp::from_nanos(0),
                tick: 0,
                cpu_ticks: Some(0),
                rss_bytes: Some(10),
                pss_bytes: None,
                voluntary_ctxsw: Some(0),
                nonvoluntary_ctxsw: Some(0),
                io_read_bytes: None,
                io_write_bytes: None,
                io_rchar_bytes: None,
                io_wchar_bytes: None,
            },
            RawSample {
                timestamp: MonotonicTimestamp::from_nanos(1_000_000_000),
                tick: 1,
                cpu_ticks: Some(100),
                rss_bytes: Some(20),
                pss_bytes: None,
                voluntary_ctxsw: Some(0),
                nonvoluntary_ctxsw: Some(0),
                io_read_bytes: None,
                io_write_bytes: None,
                io_rchar_bytes: None,
                io_wchar_bytes: None,
            },
        ];
        summarize(&samples, 100)
    }

    #[test]
    fn baseline_round_trips_through_redb() {
        let path = std::env::temp_dir().join(format!("ryuk-baseline-{}.redb", std::process::id()));
        let _ = std::fs::remove_file(&path);
        let store = RedbStore::open(&path).expect("open");
        let baseline = Baseline::new("cpu-reference", summary());
        baseline.save(&store).expect("save");
        let loaded = Baseline::load(&store, "cpu-reference")
            .expect("load")
            .expect("present");
        assert_eq!(loaded, baseline);
        assert!(
            Baseline::load(&store, "missing")
                .expect("missing")
                .is_none()
        );
        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn unknown_version_is_rejected_loudly() {
        let mut baseline = Baseline::new("future", summary());
        baseline.format_version = BASELINE_FORMAT_VERSION + 1;
        let bytes = serde_json::to_vec(&baseline).expect("raw json");
        assert!(matches!(
            Baseline::decode(&bytes),
            Err(BaselineError::UnsupportedVersion(2))
        ));
    }
}
