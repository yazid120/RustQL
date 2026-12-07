//! Query engine for RustQL: runtime values, type coercion and on-disk encodings.

pub mod encoding;
pub mod error;
pub mod types;
pub mod value;

pub use error::{Error, Result};
pub use value::Value;
