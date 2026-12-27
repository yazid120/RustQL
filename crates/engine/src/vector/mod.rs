//! Vectorized execution: column batches, compiled expressions and batch
//! operators.

pub(crate) mod batch;
pub(crate) mod expr;
pub(crate) mod kernels;
pub(crate) mod ops;
pub(crate) mod scan;
