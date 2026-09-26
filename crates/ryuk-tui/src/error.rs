use std::io;

use thiserror::Error;

use ryuk_storage::StorageError;

#[derive(Debug, Error)]
pub enum TuiError {
    #[error(transparent)]
    Storage(#[from] StorageError),
    #[error("I/O error: {0}")]
    Io(#[from] io::Error),
    #[error("history unavailable: {0}")]
    Unavailable(String),
}
