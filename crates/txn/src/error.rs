// SPDX-FileCopyrightText: 2026 Dávid Sárosi
// SPDX-License-Identifier: AGPL-3.0-only

use std::fmt;

/// Errors of the transaction layer.
#[derive(Debug)]
pub enum Error {
    /// The storage layer failed.
    Storage(nucleus_storage::Error),
    /// Another transaction committed a conflicting change first.  Retry the
    /// transaction from the start.
    Conflict {
        /// A key the conflict is about (written by both, or — under
        /// serializable isolation — read here and written there).
        key: Vec<u8>,
    },
    /// The requested snapshot is older than the versions kept.
    SnapshotTooOld,
    /// A write in a read-only transaction.
    ReadOnly,
    /// A key too long once encoded.
    KeyTooLarge(usize),
    /// Stored data that does not decode.
    Corrupt(&'static str),
    /// A commit waiting for its replicas was let go without them: this
    /// server stopped taking writes (a primary that lost its lease), so
    /// whether the commit survives is unknown — it is not visible here.
    OutcomeUnknown,
}

impl Error {
    /// Whether retrying the whole transaction may succeed.
    pub fn is_retryable(&self) -> bool {
        matches!(self, Error::Conflict { .. })
    }

    /// Whether the disk is full: the transaction is not committed, the
    /// database goes on (gh #81).
    pub fn is_no_space(&self) -> bool {
        matches!(self, Error::Storage(e) if e.is_no_space())
    }
}

/// The result type of the transaction layer.
pub type Result<T> = std::result::Result<T, Error>;

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Error::Storage(e) => write!(f, "{e}"),
            Error::Conflict { key } => {
                write!(f, "conflict with a concurrent transaction on key {key:?}")
            }
            Error::SnapshotTooOld => f.write_str("snapshot too old"),
            Error::ReadOnly => f.write_str("write in a read-only transaction"),
            Error::KeyTooLarge(n) => write!(f, "key of {n} bytes is too large"),
            Error::Corrupt(why) => write!(f, "corrupt version data: {why}"),
            Error::OutcomeUnknown => f.write_str(
                "the commit waited for its replicas when this server stopped taking writes: whether it survives is unknown",
            ),
        }
    }
}

impl std::error::Error for Error {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Error::Storage(e) => Some(e),
            _ => None,
        }
    }
}

impl From<nucleus_storage::Error> for Error {
    fn from(e: nucleus_storage::Error) -> Self {
        match e {
            nucleus_storage::Error::KeyTooLarge(n) => Error::KeyTooLarge(n),
            e => Error::Storage(e),
        }
    }
}
