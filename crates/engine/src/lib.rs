//! Query engine for RustQL: runtime values, type coercion, on-disk encodings,
//! the catalog and the `Database` entry point.

pub mod catalog;
mod database;
mod ddl;
mod dml;
pub mod encoding;
pub mod error;
pub mod eval;
#[allow(dead_code)] // consumed by later 3b tasks
mod index;
mod query;
#[cfg(test)]
mod test_util;
pub mod types;
pub mod value;

pub use database::{Database, QueryResult};
pub use error::{Error, Result};
pub use value::Value;
