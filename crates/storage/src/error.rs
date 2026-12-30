// SPDX-FileCopyrightText: 2026 Dávid Sárosi
// SPDX-License-Identifier: AGPL-3.0-only

use std::fmt;
use std::io;

use crate::page::PageId;

/// Errors of the storage layer.
#[derive(Debug)]
pub enum Error {
    /// The platform reported an I/O error.
    Io(io::Error),
    /// The file is not a nucleus database this version can open (wrong
    /// magic, format version or page size).
    NotADatabase(String),
    /// Stored data failed validation: a checksum mismatch, a page that is
    /// not where it claims to be, a broken free list.
    Corrupt {
        /// The page that failed.
        page: PageId,
        /// What was wrong with it.
        reason: &'static str,
    },
    /// The caller named a page that does not exist or is reserved, or freed
    /// a page twice.
    InvalidPage(PageId),
    /// The caller tried to write a page of the durable state (one not
    /// allocated since the last sync).  Copy it instead.
    Immutable(PageId),
    /// A key longer than the tree accepts (`node::MAX_KEY`).
    KeyTooLarge(usize),
    /// Every buffer pool frame is pinned; no page can be brought in.
    PoolExhausted,
    /// The page is pinned and cannot be freed.
    Pinned(PageId),
    /// An earlier `sync` failed, so it is unknown what reached the disk;
    /// this handle refuses to write — where memory may hold what the disk
    /// does not, to read too.  Reopen the database.
    Poisoned,
    /// Another process (or another `Store` in this one) has the database
    /// open.
    Locked(String),
    /// A branch (PLAN.md §M14.13) that does not exist, already exists, was
    /// dropped, or cannot be dropped (it has branches of its own).
    Branch(String),
    /// An engine behind the store (PLAN.md §M14.28 L1) refused: a route
    /// that meets another, a range not empty, an encrypted database.
    Engine(String),
    /// An encrypted file opened without its key or with another, or a
    /// key given for a file in the clear (PLAN.md §M14.30 K2b): which of
    /// them, and what to say.
    Key(KeyProblem, String),
    /// The database is at a level this build does not know: a newer
    /// release raised it (PLAN.md §M29, [`crate::compat`]).
    Newer(String),
}

/// What is wrong with the key a database is opened with ([`Error::Key`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum KeyProblem {
    /// The database is encrypted, and no key was given.
    Needed,
    /// It is sealed under another key.
    Wrong,
    /// A key was given, and the database is in the clear.
    NotEncrypted,
    /// Anything else: a change of the key not ended, an unknown cipher.
    Other,
}

impl Error {
    /// Whether the disk (or a quota on it) is full: what was to be written
    /// was not, and the store goes on (gh #81).
    pub fn is_no_space(&self) -> bool {
        matches!(self, Error::Io(e) if matches!(
            e.kind(),
            io::ErrorKind::StorageFull | io::ErrorKind::QuotaExceeded
        ))
    }
}

/// The result type of the storage layer.
pub type Result<T> = std::result::Result<T, Error>;

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Error::Io(e) => write!(f, "I/O error: {e}"),
            Error::NotADatabase(why) => write!(f, "not a nucleus database: {why}"),
            Error::Corrupt { page, reason } => write!(f, "page {} is corrupt: {reason}", page.0),
            Error::InvalidPage(page) => write!(f, "page {} does not exist or is reserved", page.0),
            Error::Immutable(page) => write!(f, "page {} belongs to the durable state", page.0),
            Error::KeyTooLarge(n) => write!(f, "key of {n} bytes is too large"),
            Error::PoolExhausted => f.write_str("every buffer pool frame is pinned"),
            Error::Pinned(page) => write!(f, "page {} is pinned", page.0),
            Error::Poisoned => f.write_str("an earlier sync failed; reopen the database"),
            Error::Locked(dir) => write!(
                f,
                "the database {dir} is in use by another process (only one may open it)"
            ),
            Error::Branch(why) => f.write_str(why),
            Error::Engine(why) => f.write_str(why),
            Error::Key(_, why) => f.write_str(why),
            Error::Newer(why) => f.write_str(why),
        }
    }
}

impl std::error::Error for Error {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Error::Io(e) => Some(e),
            _ => None,
        }
    }
}

impl From<io::Error> for Error {
    fn from(e: io::Error) -> Self {
        Error::Io(e)
    }
}
