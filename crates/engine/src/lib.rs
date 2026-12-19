//! Query engine for RustQL: runtime values, type coercion, on-disk encodings,
//! the catalog and the `Database` entry point.

pub mod catalog;
#[cfg(test)]
mod crash_tests;
mod database;
mod ddl;
mod dml;
pub mod encoding;
pub mod error;
pub mod eval;
mod index;
#[cfg(test)]
mod index_tests;
mod locks;
#[cfg(test)]
mod mvcc_tests;
mod query;
mod session;
mod sysvars;
#[cfg(test)]
mod test_util;
pub mod types;
pub mod value;

pub use database::{Database, QueryResult};
pub use error::{Error, Result};
pub use session::Session;
pub use value::Value;

/// Storage types needed to open a database (`Database::open_with` / `open_on`).
pub use rustql_storage::{FileIo, FlushPolicy, SimDisk, SimFile, StorageOptions};
