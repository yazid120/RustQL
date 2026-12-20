use std::fmt;

use crate::page::PageId;

/// Errors produced by the storage layer.
#[derive(Debug)]
pub enum Error {
    Io(std::io::Error),
    Corrupt(String),
    PageOutOfBounds(PageId),
    PoolExhausted,
    PagePinned(PageId),
    EntryTooLarge {
        size: usize,
        max: usize,
    },
    /// The data file has an older, unsupported format version.
    OldFormat(u32),
    /// A transaction call made in the wrong state (e.g. `begin` while one
    /// is active).
    Transaction(String),
    /// An earlier I/O failure left the write-ahead log in an unknown state
    /// and every later log operation fails; reopening the database recovers.
    WalPoisoned,
    /// Every transaction-table slot is taken.
    TooManyTransactions,
    /// A row-lock wait passed its timeout (MySQL 1205).
    LockWaitTimeout,
    /// The lock request was chosen as a deadlock victim (MySQL 1213).
    Deadlock,
    /// A `NOWAIT` lock request could not be granted at once (MySQL 3572).
    LockNotAvailable,
}

pub type Result<T> = std::result::Result<T, Error>;

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Error::Io(e) => write!(f, "io error: {e}"),
            Error::Corrupt(msg) => write!(f, "corrupt database file: {msg}"),
            Error::PageOutOfBounds(id) => write!(f, "page {id:?} is out of bounds"),
            Error::PoolExhausted => write!(f, "buffer pool exhausted: all frames are pinned"),
            Error::PagePinned(id) => write!(f, "page {id:?} is pinned"),
            Error::EntryTooLarge { size, max } => {
                write!(f, "entry of {size} bytes exceeds maximum of {max} bytes")
            }
            Error::OldFormat(v) => write!(
                f,
                "database file format {v} is from an older RustQL; recreate it"
            ),
            Error::Transaction(msg) => write!(f, "{msg}"),
            Error::WalPoisoned => write!(
                f,
                "the write-ahead log failed after an I/O error; reopen the database to recover"
            ),
            Error::TooManyTransactions => write!(f, "Too many active concurrent transactions"),
            Error::LockWaitTimeout => {
                write!(f, "Lock wait timeout exceeded; try restarting transaction")
            }
            Error::Deadlock => write!(
                f,
                "Deadlock found when trying to get lock; try restarting transaction"
            ),
            Error::LockNotAvailable => write!(
                f,
                "Statement aborted because lock(s) could not be acquired immediately and NOWAIT is set."
            ),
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

impl From<std::io::Error> for Error {
    fn from(e: std::io::Error) -> Self {
        Error::Io(e)
    }
}
