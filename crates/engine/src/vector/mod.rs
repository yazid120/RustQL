//! Vectorized execution: column batches, compiled expressions and batch
//! operators.

// Nothing outside this module uses it until the executor is wired in (Task 4).
#![allow(dead_code)]

pub(crate) mod batch;
pub(crate) mod scan;
