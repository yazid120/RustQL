//! What a statement needs, and the check against an account's grants.

use rustql_sql::{AlterItem, Expr, Statement, TableName, VarScope};

use crate::error::{Error, Result};
use crate::grants::{AccountKey, Grants, Priv};
use crate::names;

/// One thing a statement needs the account to hold.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Need {
    Table {
        privilege: Priv,
        db: String,
        table: String,
    },
    AnyOnTable {
        db: String,
        table: String,
    },
    /// Any one of `privileges` (never empty), at table, database or global
    /// level. The error names the first.
    TableAny {
        privileges: Vec<Priv>,
        db: String,
        table: String,
    },
    Database {
        privilege: Priv,
        db: String,
    },
    AnyOnDb(String),
    Global(Priv),
}

fn names_column(e: &Expr) -> bool {
    match e {
        Expr::Column { .. } => true,
        Expr::Literal(_) | Expr::SysVar { .. } => false,
        Expr::Unary { expr, .. } | Expr::IsNull { expr, .. } | Expr::IsBool { expr, .. } => {
            names_column(expr)
        }
        Expr::Binary { left, right, .. } => names_column(left) || names_column(right),
        Expr::Like { expr, pattern, .. } => names_column(expr) || names_column(pattern),
        Expr::InList { expr, list, .. } => names_column(expr) || list.iter().any(names_column),
        Expr::Between {
            expr, low, high, ..
        } => names_column(expr) || names_column(low) || names_column(high),
        Expr::Aggregate { arg, .. } => arg.as_deref().is_some_and(names_column),
        Expr::Function { args, .. } => args.iter().any(names_column),
        Expr::Case {
            operand,
            whens,
            else_,
        } => {
            operand.as_deref().is_some_and(names_column)
                || whens
                    .iter()
                    .any(|(w, t)| names_column(w) || names_column(t))
                || else_.as_deref().is_some_and(names_column)
        }
        Expr::Cast { expr, .. }
        | Expr::Interval { value: expr, .. }
        | Expr::Extract { expr, .. } => names_column(expr),
        Expr::Trim { remove, expr, .. } => {
            remove.as_deref().is_some_and(names_column) || names_column(expr)
        }
        // A subquery may read the target's columns.
        Expr::Subquery(_)
        | Expr::Exists { .. }
        | Expr::InSubquery { .. }
        | Expr::Quantified { .. } => true,
    }
}

/// What `stmt` needs, with names lowercased. Statements on tables need a
/// current database; without one they need nothing here (the session
/// refuses them with ERROR 1046).
pub(crate) fn needs(stmt: &Statement, current_db: Option<&str>) -> Vec<Need> {
    let db = current_db.map(str::to_ascii_lowercase);
    // A name's database: the one it names, else the current one.
    let db_of = |t: &TableName| -> Option<String> {
        t.db.as_deref()
            .map(str::to_ascii_lowercase)
            .or_else(|| db.clone())
    };
    let table = |p: Priv, t: &TableName| -> Vec<Need> {
        db_of(t)
            .map(|d| Need::Table {
                privilege: p,
                db: d,
                table: t.name.to_ascii_lowercase(),
            })
            .into_iter()
            .collect()
    };
    let database = |p: Priv, name: &str| Need::Database {
        privilege: p,
        db: name.to_ascii_lowercase(),
    };
    // SELECT on every table read: in FROM, and in subqueries at any depth
    // (the walk covers expressions), in text order.
    let reads = |found: &[&TableName]| -> Vec<Need> {
        found.iter().flat_map(|n| table(Priv::Select, n)).collect()
    };
    // REFERENCES on each distinct parent, in order of first appearance.
    let references = |parents: &[&TableName]| -> Vec<Need> {
        let mut seen: Vec<(String, String)> = Vec::new();
        let mut out = Vec::new();
        for p in parents.iter().copied() {
            let Some(d) = db_of(p) else { continue };
            let key = (d.clone(), p.name.to_ascii_lowercase());
            if !seen.contains(&key) {
                seen.push(key.clone());
                out.push(Need::Table {
                    privilege: Priv::References,
                    db: key.0,
                    table: key.1,
                });
            }
        }
        out
    };
    // The tables a write statement reads besides its target (named first).
    let read_by_write = || reads(names::scan(stmt).tables.get(1..).unwrap_or_default());
    match stmt {
        Statement::Select(s) | Statement::Explain { select: s, .. } => {
            reads(&names::scan_select(s).tables)
        }
        Statement::Insert(i) => {
            let mut out = table(Priv::Insert, &i.table);
            out.extend(read_by_write());
            out
        }
        Statement::Update(u) => {
            let mut out = table(Priv::Update, &u.table);
            if u.selection.is_some() || u.assignments.iter().any(|(_, e)| names_column(e)) {
                out.extend(table(Priv::Select, &u.table));
            }
            out.extend(read_by_write());
            out
        }
        Statement::Delete(d) => {
            let mut out = table(Priv::Delete, &d.table);
            if d.selection.is_some() {
                out.extend(table(Priv::Select, &d.table));
            }
            out.extend(read_by_write());
            out
        }
        Statement::CreateTable(c) => {
            let mut out = table(Priv::Create, &c.name);
            out.extend(references(
                &c.foreign_keys.iter().map(|f| &f.parent).collect::<Vec<_>>(),
            ));
            out
        }
        Statement::DropTable { names, .. } => {
            names.iter().flat_map(|n| table(Priv::Drop, n)).collect()
        }
        Statement::AlterTable { table: t, items } => {
            let index_only = items.iter().all(|i| {
                matches!(
                    i,
                    AlterItem::AddIndex { .. }
                        | AlterItem::DropIndex(_)
                        | AlterItem::Algorithm(_)
                        | AlterItem::Lock(_)
                )
            }) && items
                .iter()
                .any(|i| matches!(i, AlterItem::AddIndex { .. } | AlterItem::DropIndex(_)));
            let mut out = if index_only {
                db_of(t)
                    .map(|d| Need::TableAny {
                        privileges: vec![Priv::Alter, Priv::Index],
                        db: d,
                        table: t.name.to_ascii_lowercase(),
                    })
                    .into_iter()
                    .collect()
            } else {
                table(Priv::Alter, t)
            };
            for item in items {
                match item {
                    AlterItem::RenameTable(new) => {
                        out.extend(table(Priv::Drop, t));
                        out.extend(table(Priv::Create, new));
                        out.extend(table(Priv::Insert, new));
                    }
                    AlterItem::AddForeignKey(f) => out.extend(references(&[&f.parent])),
                    _ => {}
                }
            }
            out
        }
        Statement::RenameTable(pairs) => pairs
            .iter()
            .flat_map(|(from, to)| {
                let mut v = table(Priv::Alter, from);
                v.extend(table(Priv::Drop, from));
                v.extend(table(Priv::Create, to));
                v.extend(table(Priv::Insert, to));
                v
            })
            .collect(),
        Statement::CreateIndex(c) => table(Priv::Index, &c.table),
        Statement::DropIndex { table: t, .. } => table(Priv::Index, t),
        Statement::Analyze(a) => a
            .tables
            .iter()
            .flat_map(|t| {
                let mut v = table(Priv::Select, t);
                v.extend(table(Priv::Insert, t));
                v
            })
            .collect(),
        Statement::Describe(t) | Statement::ShowIndex(t) | Statement::ShowCreateTable(t) => {
            db_of(t)
                .map(|d| Need::AnyOnTable {
                    db: d,
                    table: t.name.to_ascii_lowercase(),
                })
                .into_iter()
                .collect()
        }
        Statement::CreateDatabase { name, .. } => vec![database(Priv::Create, name)],
        Statement::DropDatabase { name, .. } => vec![database(Priv::Drop, name)],
        Statement::RenameDatabase { from, to } => vec![
            database(Priv::Alter, from),
            database(Priv::Drop, from),
            database(Priv::Create, to),
        ],
        Statement::Use(name) | Statement::ShowCreateDatabase { name, .. } => {
            vec![Need::AnyOnDb(name.to_ascii_lowercase())]
        }
        Statement::SetVariables(a) if a.iter().any(|x| x.scope == VarScope::Global) => {
            vec![Need::Global(Priv::Super)]
        }
        _ => Vec::new(),
    }
}

/// The first need `me` does not meet, as the error MySQL gives.
pub(crate) fn check(
    g: &Grants,
    me: &AccountKey,
    login_user: &str,
    client_host: &str,
    needs: &[Need],
) -> Result<()> {
    let who = format!("'{login_user}'@'{client_host}'");
    for n in needs {
        match n {
            Need::Table {
                privilege,
                db,
                table,
            } => {
                if !g.allows(me, *privilege, Some(db), Some(table)) {
                    return Err(denied_table(privilege.name(), &who, table));
                }
            }
            Need::TableAny {
                privileges,
                db,
                table,
            } => {
                if !privileges
                    .iter()
                    .any(|p| g.allows(me, *p, Some(db), Some(table)))
                {
                    return Err(denied_table(privileges[0].name(), &who, table));
                }
            }
            Need::AnyOnTable { db, table } => {
                if !g.any_on_table(me, db, table) {
                    return Err(denied_table("SELECT", &who, table));
                }
            }
            Need::Database { privilege, db } => {
                if !g.allows(me, *privilege, Some(db), None) {
                    return Err(denied_db(&who, db));
                }
            }
            Need::AnyOnDb(db) => {
                if !g.any_on_db(me, db) {
                    return Err(denied_db(&who, db));
                }
            }
            Need::Global(p) => {
                if !g.allows(me, *p, None, None) {
                    return Err(Error::sql(
                        1227,
                        format!(
                            "Access denied; you need (at least one of) the {} privilege(s) for this operation",
                            p.name()
                        ),
                    ));
                }
            }
        }
    }
    Ok(())
}

fn denied_table(privilege: &str, who: &str, table: &str) -> Error {
    Error::sql(
        1142,
        format!("{privilege} command denied to user {who} for table '{table}'"),
    )
}

fn denied_db(who: &str, db: &str) -> Error {
    Error::sql(
        1044,
        format!("Access denied for user {who} to database '{db}'"),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn n(sql: &str) -> Vec<Need> {
        let (stmt, _) = rustql_sql::parse_first(sql, 0).unwrap().unwrap();
        needs(&stmt, Some("Shop"))
    }
    fn t(p: Priv, table: &str) -> Need {
        Need::Table {
            privilege: p,
            db: "shop".into(),
            table: table.into(),
        }
    }
    fn d(p: Priv, db: &str) -> Need {
        Need::Database {
            privilege: p,
            db: db.into(),
        }
    }

    #[test]
    fn select_and_explain_need_each_table() {
        assert_eq!(n("SELECT 1"), vec![]);
        assert_eq!(n("SELECT * FROM T"), vec![t(Priv::Select, "t")]);
        assert_eq!(
            n("SELECT * FROM a JOIN b ON a.x = b.x, c"),
            vec![
                t(Priv::Select, "a"),
                t(Priv::Select, "b"),
                t(Priv::Select, "c")
            ]
        );
        assert_eq!(n("EXPLAIN SELECT * FROM t"), vec![t(Priv::Select, "t")]);
    }

    #[test]
    fn dml_needs() {
        assert_eq!(n("INSERT INTO t VALUES (1)"), vec![t(Priv::Insert, "t")]);
        assert_eq!(n("UPDATE t SET a = 1"), vec![t(Priv::Update, "t")]);
        let both = vec![t(Priv::Update, "t"), t(Priv::Select, "t")];
        assert_eq!(n("UPDATE t SET a = a + 1"), both);
        assert_eq!(n("UPDATE t SET a = 1 WHERE b = 2"), both);
        assert_eq!(n("DELETE FROM t"), vec![t(Priv::Delete, "t")]);
        assert_eq!(
            n("DELETE FROM t WHERE a = 1"),
            vec![t(Priv::Delete, "t"), t(Priv::Select, "t")]
        );
    }

    #[test]
    fn ddl_and_analyze_needs() {
        assert_eq!(n("CREATE TABLE x (a INT)"), vec![t(Priv::Create, "x")]);
        assert_eq!(
            n("DROP TABLE x, y"),
            vec![t(Priv::Drop, "x"), t(Priv::Drop, "y")]
        );
        assert_eq!(n("CREATE INDEX i ON t (a)"), vec![t(Priv::Index, "t")]);
        assert_eq!(n("DROP INDEX i ON t"), vec![t(Priv::Index, "t")]);
        let any_ai = Need::TableAny {
            privileges: vec![Priv::Alter, Priv::Index],
            db: "shop".into(),
            table: "t".into(),
        };
        assert_eq!(n("ALTER TABLE t ADD INDEX (a)"), vec![any_ai.clone()]);
        assert_eq!(
            n("ALTER TABLE t DROP INDEX i, ALGORITHM=INPLACE"),
            vec![any_ai]
        );
        assert_eq!(n("ALTER TABLE t ADD c INT"), vec![t(Priv::Alter, "t")]);
        assert_eq!(
            n("ALTER TABLE t ADD INDEX (a), ADD c INT"),
            vec![t(Priv::Alter, "t")]
        );
        assert_eq!(n("ALTER TABLE t ALGORITHM=COPY"), vec![t(Priv::Alter, "t")]);
        let four = vec![
            t(Priv::Alter, "t"),
            t(Priv::Drop, "t"),
            t(Priv::Create, "u"),
            t(Priv::Insert, "u"),
        ];
        assert_eq!(n("RENAME TABLE t TO u"), four);
        assert_eq!(
            n("ALTER TABLE t RENAME TO u"),
            vec![
                t(Priv::Alter, "t"),
                t(Priv::Drop, "t"),
                t(Priv::Create, "u"),
                t(Priv::Insert, "u")
            ]
        );
        assert_eq!(
            n("ANALYZE TABLE t"),
            vec![t(Priv::Select, "t"), t(Priv::Insert, "t")]
        );
        let any = Need::AnyOnTable {
            db: "shop".into(),
            table: "t".into(),
        };
        assert_eq!(n("DESCRIBE t"), vec![any.clone()]);
        assert_eq!(n("SHOW INDEX FROM t"), vec![any]);
    }

    #[test]
    fn database_and_set_needs() {
        assert_eq!(n("CREATE DATABASE D"), vec![d(Priv::Create, "d")]);
        assert_eq!(n("DROP DATABASE d"), vec![d(Priv::Drop, "d")]);
        assert_eq!(
            n("RENAME DATABASE d TO e"),
            vec![
                d(Priv::Alter, "d"),
                d(Priv::Drop, "d"),
                d(Priv::Create, "e")
            ]
        );
        assert_eq!(n("USE d"), vec![Need::AnyOnDb("d".into())]);
        assert_eq!(n("SHOW CREATE DATABASE d"), vec![Need::AnyOnDb("d".into())]);
        assert_eq!(
            n("SET GLOBAL innodb_lock_wait_timeout = 5"),
            vec![Need::Global(Priv::Super)]
        );
        assert_eq!(n("SET SESSION innodb_lock_wait_timeout = 5"), vec![]);
        assert_eq!(n("BEGIN"), vec![]);
        assert_eq!(n("SHOW TABLES"), vec![]);
        assert_eq!(n("CREATE USER u"), vec![]);
    }
}
