//! Temporary refusal for the milestone-10 grammar the engine does not run
//! yet: a subquery, derived table or `INSERT ... SELECT` (1235
//! `subqueries`). It is raised where a statement starts running, before
//! anything is evaluated; later tasks of the milestone remove it.

use rustql_sql::Statement;

use crate::error::{Error, Result};

const SUBQUERIES: &str = "subqueries";

fn refusal(feature: &str) -> Error {
    Error::sql(
        1235,
        format!("This version of RustQL doesn't yet support '{feature}'"),
    )
}

/// The error for a subquery form that reaches an evaluator despite the gate.
pub(crate) fn subqueries_unsupported() -> Error {
    refusal(SUBQUERIES)
}

/// Refuses (1235) a statement that uses a subquery form. Everything else
/// passes.
pub(crate) fn refuse_unsupported(stmt: &Statement) -> Result<()> {
    if crate::names::scan(stmt).subqueries {
        Err(refusal(SUBQUERIES))
    } else {
        Ok(())
    }
}
