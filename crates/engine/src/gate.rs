//! Temporary refusals for the milestone-10 grammar the engine does not run
//! yet: a database-qualified name (1235 `qualified table names`) and a
//! subquery, derived table or `INSERT ... SELECT` (1235 `subqueries`). They
//! are raised where a statement starts running, before anything is evaluated;
//! later tasks of the milestone remove them one by one.

use rustql_sql::{
    Expr, InsertSource, Select, SelectItem, Statement, TableName, TableRef, TableSource,
};

use crate::error::{Error, Result};

const QUALIFIED: &str = "qualified table names";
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

/// What a statement uses that the engine cannot run yet.
#[derive(Default)]
struct Scan {
    qualified: bool,
    subqueries: bool,
}

impl Scan {
    fn table(&mut self, t: &TableName) {
        self.qualified |= t.db.is_some();
    }

    fn table_ref(&mut self, t: &TableRef) {
        match &t.source {
            TableSource::Named(n) => self.table(n),
            TableSource::Derived(s) => {
                self.subqueries = true;
                self.select(s);
            }
        }
    }

    fn select(&mut self, s: &Select) {
        for item in &s.items {
            match item {
                SelectItem::Wildcard { db, .. } => self.qualified |= db.is_some(),
                SelectItem::Expr { expr, .. } => self.expr(expr),
            }
        }
        for chain in &s.from {
            self.table_ref(&chain.base);
            for j in &chain.joins {
                self.table_ref(&j.table);
                if let Some(on) = &j.on {
                    self.expr(on);
                }
            }
        }
        let exprs = s
            .selection
            .iter()
            .chain(&s.group_by)
            .chain(&s.having)
            .chain(s.order_by.iter().map(|o| &o.expr));
        for e in exprs {
            self.expr(e);
        }
    }

    fn expr(&mut self, e: &Expr) {
        match e {
            Expr::Literal(_) | Expr::SysVar { .. } => {}
            Expr::Column { db, .. } => self.qualified |= db.is_some(),
            Expr::Unary { expr, .. } | Expr::IsNull { expr, .. } | Expr::IsBool { expr, .. } => {
                self.expr(expr);
            }
            Expr::Binary { left, right, .. } => {
                self.expr(left);
                self.expr(right);
            }
            Expr::Like { expr, pattern, .. } => {
                self.expr(expr);
                self.expr(pattern);
            }
            Expr::InList { expr, list, .. } => {
                self.expr(expr);
                list.iter().for_each(|x| self.expr(x));
            }
            Expr::Between {
                expr, low, high, ..
            } => {
                self.expr(expr);
                self.expr(low);
                self.expr(high);
            }
            Expr::Aggregate { arg, .. } => {
                if let Some(a) = arg {
                    self.expr(a);
                }
            }
            Expr::Function { args, .. } => args.iter().for_each(|x| self.expr(x)),
            Expr::Subquery(s) | Expr::Exists { select: s, .. } => {
                self.subqueries = true;
                self.select(s);
            }
            Expr::InSubquery { expr, select, .. } | Expr::Quantified { expr, select, .. } => {
                self.subqueries = true;
                self.expr(expr);
                self.select(select);
            }
        }
    }

    fn statement(&mut self, stmt: &Statement) {
        match stmt {
            Statement::Select(s) | Statement::Explain { select: s, .. } => self.select(s),
            Statement::Insert(i) => {
                self.table(&i.table);
                match &i.source {
                    InsertSource::Values(rows) => rows.iter().flatten().for_each(|e| self.expr(e)),
                    InsertSource::Select(s) => {
                        self.subqueries = true;
                        self.select(s);
                    }
                }
            }
            Statement::Update(u) => {
                self.table(&u.table);
                u.assignments.iter().for_each(|(_, e)| self.expr(e));
                u.selection.iter().for_each(|e| self.expr(e));
            }
            Statement::Delete(d) => {
                self.table(&d.table);
                d.selection.iter().for_each(|e| self.expr(e));
            }
            Statement::CreateTable(c) => {
                self.table(&c.name);
                c.columns
                    .iter()
                    .filter_map(|col| col.default.as_ref())
                    .for_each(|e| self.expr(e));
            }
            Statement::CreateIndex(c) => self.table(&c.table),
            Statement::DropIndex { table, .. } => self.table(table),
            Statement::DropTable { names, .. } => names.iter().for_each(|n| self.table(n)),
            Statement::Describe(t) | Statement::ShowIndex(t) => self.table(t),
            Statement::Analyze(a) => a.tables.iter().for_each(|t| self.table(t)),
            Statement::SetVariables(list) => list.iter().for_each(|a| self.expr(&a.value)),
            _ => {}
        }
    }
}

/// Refuses (1235) a statement that names a table or column through its
/// database, or uses a subquery form: `qualified table names` first, then
/// `subqueries`. Everything else passes.
pub(crate) fn refuse_unsupported(stmt: &Statement) -> Result<()> {
    let mut scan = Scan::default();
    scan.statement(stmt);
    if scan.qualified {
        Err(refusal(QUALIFIED))
    } else if scan.subqueries {
        Err(refusal(SUBQUERIES))
    } else {
        Ok(())
    }
}
