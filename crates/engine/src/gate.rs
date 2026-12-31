//! Temporary refusals for the milestone-10 grammar the engine does not run
//! yet, raised where a statement starts running, before anything is
//! evaluated; later tasks of the milestone remove them:
//! - `EXPLAIN [ANALYZE]` of a statement with a subquery or derived table:
//!   1235 `EXPLAIN of subqueries`;
//! - a derived table anywhere, or a subquery in a statement other than
//!   `SELECT` (including `INSERT ... SELECT`): 1235 `subqueries`.
//!
//! Subqueries inside `SELECT` statements run.

use rustql_sql::Statement;

use crate::error::{Error, Result};
use crate::session::unsupported;

const SUBQUERIES: &str = "subqueries";

/// The error for a subquery form that reaches an evaluator despite the gate.
pub(crate) fn subqueries_unsupported() -> Error {
    unsupported(SUBQUERIES)
}

/// Refuses (1235) a statement that uses a subquery form not run yet.
/// Everything else passes.
pub(crate) fn refuse_unsupported(stmt: &Statement) -> Result<()> {
    let found = crate::names::scan(stmt);
    if !found.subqueries {
        return Ok(());
    }
    match stmt {
        Statement::Explain { .. } => Err(unsupported("EXPLAIN of subqueries")),
        _ if found.derived => Err(unsupported(SUBQUERIES)),
        Statement::Select(_) => Ok(()),
        _ => Err(unsupported(SUBQUERIES)),
    }
}
