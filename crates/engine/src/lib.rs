//! Query engine for RustQL: runtime values, type coercion, on-disk encodings,
//! the catalog and the `Database` entry point.

mod accounts;
// Only the tests call the planner until ALTER TABLE runs (next task).
#[cfg_attr(not(test), allow(dead_code))]
mod alter;
#[cfg(test)]
mod alter_tests;
#[cfg(test)]
mod batch_tests;
pub mod catalog;
mod coltype;
#[cfg(test)]
mod concurrency_tests;
mod connection;
#[cfg(test)]
mod crash_tests;
mod database;
mod ddl;
mod dml;
pub mod encoding;
pub mod error;
pub mod eval;
mod functions;
pub mod grants;
mod index;
#[cfg(test)]
mod index_tests;
mod instance;
mod locking_scan;
mod locks;
#[cfg(test)]
mod mvcc_tests;
mod names;
pub mod password;
mod privcheck;
mod query;
mod rowlock;
mod session;
pub mod sha1;
mod stats;
mod sysvars;
#[cfg(test)]
mod test_util;
pub mod types;
pub mod value;
mod vector;
#[cfg(test)]
mod vector_tests;

pub use coltype::ColumnType;
pub use connection::Connection;
pub use database::{Database, Globals, QueryResult};
pub use error::{Error, Result};
pub use instance::{DatabaseStatus, Instance, Lease, valid_database_name};
pub use rustql_sql::DataType;
pub use rustql_sql::IsolationLevel;
pub use session::{
    BatchOutcome, STATEMENT_STACK, Session, SessionSettings, StatementResult, is_single_statement,
};
pub use value::Value;

/// Storage types needed to open a database (`Database::open_with` / `open_on`).
pub use rustql_storage::{FileIo, FlushPolicy, SimDisk, SimFile, StorageOptions};
