use std::fmt;

/// An engine error, worded after MySQL's `ERROR <code>: <message>`.
#[derive(Debug)]
pub enum Error {
    Storage(rustql_storage::Error),
    Parse(rustql_sql::ParseError),
    Sql { code: u16, message: String },
}

impl Error {
    pub fn sql(code: u16, message: impl Into<String>) -> Error {
        Error::Sql {
            code,
            message: message.into(),
        }
    }

    /// The MySQL error number: a syntax error is 1064, a storage error 1030.
    pub fn code(&self) -> u16 {
        match self {
            Error::Sql { code, .. } => *code,
            Error::Parse(_) => 1064,
            Error::Storage(_) => 1030,
        }
    }

    /// The SQLSTATE MySQL sends with this error (`HY000` when it has no
    /// specific one).
    pub fn sqlstate(&self) -> &'static str {
        match self.code() {
            1045 => "28000",
            1046 => "3D000",
            1047 => "08S01",
            1044 | 1049 | 1064 | 1065 | 1141 | 1142 | 1147 | 1227 | 1231 | 1235 | 1305 | 1410 => {
                "42000"
            }
            1050 => "42S01",
            1051 | 1146 => "42S02",
            1048 | 1052 | 1062 | 1452 => "23000",
            1054 => "42S22",
            1213 => "40001",
            1406 => "22001",
            1264 => "22003",
            _ => "HY000",
        }
    }
}

pub type Result<T> = std::result::Result<T, Error>;

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Error::Sql { code, message } => write!(f, "ERROR {code}: {message}"),
            Error::Parse(e) => write!(f, "ERROR 1064: {e}"),
            Error::Storage(e) => write!(f, "ERROR 1030: Got error from storage engine: {e}"),
        }
    }
}

impl std::error::Error for Error {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Error::Storage(e) => Some(e),
            Error::Parse(e) => Some(e),
            Error::Sql { .. } => None,
        }
    }
}

impl From<rustql_storage::Error> for Error {
    fn from(e: rustql_storage::Error) -> Error {
        match e {
            rustql_storage::Error::TooManyTransactions => {
                Error::sql(1637, "Too many active concurrent transactions")
            }
            rustql_storage::Error::LockWaitTimeout => crate::locks::lock_wait_timeout(),
            rustql_storage::Error::Deadlock => Error::sql(
                1213,
                "Deadlock found when trying to get lock; try restarting transaction",
            ),
            rustql_storage::Error::LockNotAvailable => Error::sql(
                3572,
                "Statement aborted because lock(s) could not be acquired immediately and NOWAIT is set.",
            ),
            e => Error::Storage(e),
        }
    }
}

impl From<rustql_sql::ParseError> for Error {
    fn from(e: rustql_sql::ParseError) -> Error {
        if let Some(code) = e.code {
            Error::sql(code, e.message)
        } else if e.unsupported.is_some() {
            Error::sql(1235, e.message)
        } else {
            Error::Parse(e)
        }
    }
}
