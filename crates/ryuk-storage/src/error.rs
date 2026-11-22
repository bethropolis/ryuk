//! Persistence failures, named by cause rather than by backend detail.

use thiserror::Error;

/// What persistence can report going wrong. Corrupt *chunks* are
/// deliberately absent: a bad chunk is skipped by the reader, not an
/// error (see [`RangeRead`]).
#[derive(Debug, Error)]
pub enum StorageError {
    /// The store file cannot be opened or created (bad path, permission,
    /// a directory where the file should be).
    #[error("cannot open store at {path}: {reason}")]
    Open {
        /// The path that failed.
        path: String,
        /// Backend-reported cause.
        reason: String,
    },
    /// Another process holds the database open for writing.
    ///
    /// A *normal* state, not damage: it means an observer is recording into
    /// this file right now. redb takes an exclusive whole-file lock for a
    /// writable database, so a reader genuinely cannot look inside — which
    /// is why live data travels over a socket instead of through the store.
    /// Reporting this separately keeps "an observer is running" from reading
    /// as "this history is corrupt".
    #[error("store at {path} is being written by another process: {reason}")]
    Locked {
        /// The path that is locked.
        path: String,
        /// Backend-reported cause.
        reason: String,
    },
    /// A read transaction failed (I/O error under the database, not a
    /// corrupt chunk — those skip cleanly).
    #[error("storage read failed: {0}")]
    Read(String),
    /// A write transaction failed (I/O error, torn commit).
    #[error("storage write failed: {0}")]
    Write(String),
    /// A chunk key already exists: two chunks sharing an exact start
    /// timestamp. Practically impossible with real clocks (a chunk spans
    /// dozens of samples), so it fails the write loudly — and therefore
    /// countably — instead of silently overwriting history.
    #[error("chunk starting at {0} ns already stored")]
    DuplicateChunk(u64),
    /// The filesystem has less free space than the policy floor:
    /// persistence pauses, observation continues (AGENTS.md §26).
    #[error("disk low: {available} bytes free, policy floor is {floor}")]
    LowSpace {
        /// Bytes free for unprivileged writers.
        available: u64,
        /// The retention floor that refused the write.
        floor: u64,
    },
}
