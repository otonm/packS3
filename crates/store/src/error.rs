//! Error types.

use std::io;
use std::sync::Arc;

/// Why an operation failed.
#[derive(Debug, Clone, thiserror::Error)]
pub enum StoreError {
    /// Too many writes failed, or the array was full at startup. Reading still works.
    #[error("the store is read-only")]
    ReadOnly,
    /// So little space is left that only deleting is possible.
    #[error("not enough free space for new objects")]
    NoSpace,
    /// The object is larger than a record can be.
    #[error("the object is too large")]
    TooLarge,
    /// The stored object does not match its checksum.
    #[error("the stored object is damaged")]
    Damaged,
    /// Too many operations are waiting.
    #[error("too many operations are waiting")]
    Busy,
    /// The store is closing.
    #[error("the store is shutting down")]
    ShuttingDown,
    /// The filesystem reported an error.
    #[error("I/O error: {0}")]
    Io(Arc<io::Error>),
}

impl From<io::Error> for StoreError {
    fn from(error: io::Error) -> Self {
        Self::Io(Arc::new(error))
    }
}

/// Why a store could not be opened.
#[derive(Debug, thiserror::Error)]
pub enum OpenError {
    /// The `STORE` file is missing.
    #[error(
        "it has no STORE file: this is the wrong folder, or the disk that holds the file is missing"
    )]
    NotAStore,
    /// The `STORE` file is damaged.
    #[error("the STORE file, which identifies the store, is damaged")]
    DamagedIdentity,
    /// The store has a format that this version does not know.
    #[error(
        "the store was written by a newer version of this program: use that version again, the data is fine"
    )]
    NewerVersion,
    /// Another process uses the store.
    #[error("another instance of this program is using the store: stop that one first")]
    Locked,
    /// Segments are gone although nothing removed them.
    #[error(
        "segments are missing, probably because a disk is missing: bring it back and start again. If it is lost, see --accept-missing-segments. Missing numbers: {0:?}"
    )]
    MissingSegments(Vec<u64>),
    /// No part of the delete log is readable, so nothing tells which segments should be here.
    #[error(
        "the delete log is missing or damaged, probably because a disk is missing: bring it back and start again. If it is lost, see --accept-missing-segments"
    )]
    MissingLog,
    /// The segment's header is damaged or belongs to another store.
    #[error("the header of segment {0} is damaged or belongs to another store")]
    DamagedSegment(u64),
    /// The filesystem reported an error.
    #[error("cannot read {path}: {source}")]
    Io {
        /// What was being read.
        path: String,
        /// The error.
        source: io::Error,
    },
}

impl OpenError {
    pub(crate) fn io(path: impl Into<String>) -> impl FnOnce(io::Error) -> Self {
        let path = path.into();
        move |source| Self::Io { path, source }
    }
}
