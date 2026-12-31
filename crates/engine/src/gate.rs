//! A temporary refusal for the milestone-10 grammar the engine does not run
//! yet, raised where a statement starts running, before anything is
//! evaluated; a later task of the milestone removes it: `EXPLAIN [ANALYZE]`
//! of a statement with a subquery or derived table is 1235 `EXPLAIN of
//! subqueries`.

use rustql_sql::Statement;

use crate::error::Result;
use crate::session::unsupported;

/// Refuses (1235) an `EXPLAIN` of a statement with a subquery or derived
/// table. Everything else passes.
pub(crate) fn refuse_unsupported(stmt: &Statement) -> Result<()> {
    match stmt {
        Statement::Explain { .. } if crate::names::scan(stmt).subqueries => {
            Err(unsupported("EXPLAIN of subqueries"))
        }
        _ => Ok(()),
    }
}
