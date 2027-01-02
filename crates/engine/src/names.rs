//! Table names: which database a `[db.]table` name points at, the error for
//! a missing table, and the walk that finds every table name a statement
//! uses.

use rustql_sql::{
    AlterItem, Expr, InsertSource, Select, SelectItem, Statement, TableName, TableRef, TableSource,
};

use crate::error::{Error, Result};

/// Where a table name points, relative to the current database.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Target<'n> {
    /// A table of the current database.
    Local(&'n str),
    /// A table of another database.
    Other { db: &'n str, table: &'n str },
}

/// `Local` when `name` has no database or names the current one (compared
/// case-insensitively), `Other` otherwise; ERROR 1046 for a bare name when
/// there is no current database.
pub(crate) fn target<'n>(name: &'n TableName, current: Option<&str>) -> Result<Target<'n>> {
    match (&name.db, current) {
        (None, None) => Err(Error::sql(1046, "No database selected")),
        (None, Some(_)) => Ok(Target::Local(&name.name)),
        (Some(db), Some(cur)) if db.eq_ignore_ascii_case(cur) => Ok(Target::Local(&name.name)),
        (Some(db), _) => Ok(Target::Other {
            db,
            table: &name.name,
        }),
    }
}

/// The table name inside database `own`, which a name resolves to only if it is
/// bare or names `own`; ERROR 1049 for another database (a single database
/// has no other to reach).
pub(crate) fn local<'n>(name: &'n TableName, own: &str) -> Result<&'n str> {
    match target(name, Some(own))? {
        Target::Local(t) => Ok(t),
        Target::Other { db, .. } => Err(unknown_database(db)),
    }
}

/// ERROR 1146 for a table that does not exist in database `db`.
pub(crate) fn no_such_table(db: &str, table: &str) -> Error {
    Error::sql(1146, format!("Table '{db}.{table}' doesn't exist"))
}

/// ERROR 1049 for a database that does not exist.
pub(crate) fn unknown_database(db: &str) -> Error {
    Error::sql(1049, format!("Unknown database '{db}'"))
}

/// What a walk over a statement found.
#[derive(Default)]
pub(crate) struct Found<'a> {
    /// Every table name the statement uses, in order of appearance.
    pub tables: Vec<&'a TableName>,
    /// Whether it uses a subquery, derived table or `INSERT ... SELECT`.
    pub subqueries: bool,
    /// Whether it uses a derived table.
    pub derived: bool,
}

/// The tables a statement writes: the target of an INSERT, UPDATE, DELETE,
/// CREATE/DROP TABLE, CREATE/DROP INDEX, ALTER TABLE (and its rename target),
/// RENAME TABLE (every source and target) or ANALYZE TABLE. Empty for any
/// other statement.
pub(crate) fn write_targets(stmt: &Statement) -> Vec<&TableName> {
    match stmt {
        Statement::Insert(i) => vec![&i.table],
        Statement::Update(u) => vec![&u.table],
        Statement::Delete(d) => vec![&d.table],
        Statement::CreateTable(c) => vec![&c.name],
        Statement::CreateIndex(c) => vec![&c.table],
        Statement::DropIndex { table, .. } => vec![table],
        Statement::DropTable { names, .. } => names.iter().collect(),
        Statement::AlterTable { table, items } => {
            let mut out = vec![table];
            out.extend(items.iter().filter_map(rename_target));
            out
        }
        Statement::RenameTable(pairs) => pairs.iter().flat_map(|(a, b)| [a, b]).collect(),
        Statement::Analyze(a) => a.tables.iter().collect(),
        _ => Vec::new(),
    }
}

/// The new table name of a `RENAME TO` item.
fn rename_target(item: &AlterItem) -> Option<&TableName> {
    match item {
        AlterItem::RenameTable(t) => Some(t),
        _ => None,
    }
}

/// ERROR 1049 for the first table name of `stmt` that names a database
/// other than `own`: a single database has no other to read or write.
pub(crate) fn require_local(stmt: &Statement, own: &str) -> Result<()> {
    for t in scan(stmt).tables {
        if let Target::Other { db, .. } = target(t, Some(own))? {
            return Err(unknown_database(db));
        }
    }
    Ok(())
}

/// Walks `stmt` for its table names and subquery forms.
pub(crate) fn scan(stmt: &Statement) -> Found<'_> {
    let mut found = Found::default();
    found.statement(stmt);
    found
}

/// `scan` of one `SELECT` (with its subqueries and derived tables).
pub(crate) fn scan_select(sel: &Select) -> Found<'_> {
    let mut found = Found::default();
    found.select(sel);
    found
}

impl<'a> Found<'a> {
    fn table_ref(&mut self, t: &'a TableRef) {
        match &t.source {
            TableSource::Named(n) => self.tables.push(n),
            TableSource::Derived(s) => {
                self.subqueries = true;
                self.derived = true;
                self.select(s);
            }
        }
    }

    fn select(&mut self, s: &'a Select) {
        for item in &s.items {
            if let SelectItem::Expr { expr, .. } = item {
                self.expr(expr);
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

    fn expr(&mut self, e: &'a Expr) {
        match e {
            Expr::Literal(_) | Expr::SysVar { .. } | Expr::Column { .. } => {}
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
            Expr::Case {
                operand,
                whens,
                else_,
            } => {
                operand.iter().chain(else_).for_each(|x| self.expr(x));
                for (w, t) in whens {
                    self.expr(w);
                    self.expr(t);
                }
            }
            Expr::Cast { expr, .. }
            | Expr::Interval { value: expr, .. }
            | Expr::Extract { expr, .. } => self.expr(expr),
            Expr::Trim { remove, expr, .. } => {
                remove.iter().for_each(|x| self.expr(x));
                self.expr(expr);
            }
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

    fn statement(&mut self, stmt: &'a Statement) {
        match stmt {
            Statement::Select(s) | Statement::Explain { select: s, .. } => self.select(s),
            Statement::Insert(i) => {
                self.tables.push(&i.table);
                match &i.source {
                    InsertSource::Values(rows) => rows.iter().flatten().for_each(|e| self.expr(e)),
                    InsertSource::Select(s) => {
                        self.subqueries = true;
                        self.select(s);
                    }
                }
            }
            Statement::Update(u) => {
                self.tables.push(&u.table);
                u.assignments.iter().for_each(|(_, e)| self.expr(e));
                u.selection.iter().for_each(|e| self.expr(e));
            }
            Statement::Delete(d) => {
                self.tables.push(&d.table);
                d.selection.iter().for_each(|e| self.expr(e));
            }
            Statement::CreateTable(c) => {
                self.tables.push(&c.name);
                c.columns
                    .iter()
                    .filter_map(|col| col.default.as_ref())
                    .for_each(|e| self.expr(e));
            }
            Statement::CreateIndex(c) => self.tables.push(&c.table),
            Statement::DropIndex { table, .. } => self.tables.push(table),
            Statement::DropTable { names, .. } => self.tables.extend(names),
            Statement::AlterTable { table, items } => {
                self.tables.push(table);
                self.tables.extend(items.iter().filter_map(rename_target));
            }
            Statement::RenameTable(pairs) => {
                self.tables.extend(pairs.iter().flat_map(|(a, b)| [a, b]));
            }
            Statement::Describe(t) | Statement::ShowIndex(t) | Statement::ShowCreateTable(t) => {
                self.tables.push(t)
            }
            Statement::Analyze(a) => self.tables.extend(&a.tables),
            Statement::SetVariables(list) => list.iter().for_each(|a| self.expr(&a.value)),
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn stmt(sql: &str) -> Statement {
        rustql_sql::parse(sql).unwrap().remove(0)
    }

    #[test]
    fn alter_and_rename_table_names() {
        let names = |sql: &str| {
            let s = stmt(sql);
            write_targets(&s)
                .iter()
                .map(|t| t.to_string())
                .collect::<Vec<_>>()
        };
        assert_eq!(
            names("ALTER TABLE t ADD c INT, RENAME TO u"),
            ["`t`", "`u`"]
        );
        assert_eq!(
            names("RENAME TABLE a TO b, c TO d"),
            ["`a`", "`b`", "`c`", "`d`"]
        );
        assert!(require_local(&stmt("ALTER TABLE o.t ADD c INT"), "shop").is_err());
        assert!(require_local(&stmt("ALTER TABLE t RENAME o.u"), "shop").is_err());
        assert!(require_local(&stmt("RENAME TABLE t TO u"), "shop").is_ok());
    }

    #[test]
    fn bare_name_is_local() {
        let t = TableName::bare("t");
        assert_eq!(target(&t, Some("shop")).unwrap(), Target::Local("t"));
    }

    #[test]
    fn own_db_any_case_is_local() {
        let t = TableName {
            db: Some("SHOP".to_string()),
            name: "t".to_string(),
        };
        assert_eq!(target(&t, Some("shop")).unwrap(), Target::Local("t"));
    }

    #[test]
    fn other_db_is_other() {
        let t = TableName {
            db: Some("other".to_string()),
            name: "t".to_string(),
        };
        assert_eq!(
            target(&t, Some("shop")).unwrap(),
            Target::Other {
                db: "other",
                table: "t"
            }
        );
    }

    #[test]
    fn bare_name_without_db_is_1046() {
        let t = TableName::bare("t");
        assert_eq!(
            target(&t, None).unwrap_err().to_string(),
            "ERROR 1046: No database selected"
        );
    }

    #[test]
    fn missing_table_names_its_database() {
        assert_eq!(
            no_such_table("shop", "nope").to_string(),
            "ERROR 1146: Table 'shop.nope' doesn't exist"
        );
    }
}
