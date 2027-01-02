//! Name resolution: binds the FROM clause to table definitions and qualifies column
//! references with the label of the table they come from.
//!
//! A table of another database read without an alias is written `t` (and
//! `db.t`) but labelled `db.t` in bound expressions and plans, so it never
//! shares a label with a table `t` of the current database: two such tables
//! may both appear unaliased, `t.c` is then ambiguous (1052) and `db.t.c` is
//! not.
//!
//! A derived table is bound under its alias, with no database. Its columns are
//! its query's visible output names; the planner plans and materializes the
//! query (`PlanDerived`), and the table's definition is made from that plan
//! (`derived_def`): it has no key, no index and no statistics.

use std::sync::Arc;

use rustql_sql::{
    DataType, Expr, JoinKind, Literal, Select, SelectItem, TableRef, TableSource, TableWithJoins,
};
use rustql_storage::PageId;

use crate::catalog::{Column, TableDef};
use crate::error::{Error, Result};
use crate::eval::{Lookup, Scope, ScopeChain, check_columns};
use crate::functions::{canonical_name, check_interval_use, resolve, typed, typed_parts};
use crate::names::{self, Target};
use crate::query::Databases;
use crate::query::aggregate::map_expr;
use crate::query::plan::Planned;
use crate::query::subquery::has_subquery;

const FIELD_LIST: &str = "field list";
const ON_CLAUSE: &str = "on clause";

/// A derived table's query, planned and materialized.
pub(crate) struct DerivedTable {
    /// Its number, in the numbering of the statement's subqueries.
    pub id: usize,
    /// Shared with its scans (`Plan::Derived`), so its plan nodes keep
    /// their addresses, which `EXPLAIN ANALYZE` measures by.
    pub planned: Arc<Planned>,
}

/// What binds a derived table: from the placeholder `SELECT` that stands for
/// its query (see `number_subqueries`), the query planned and materialized.
pub(crate) type PlanDerived<'p> = dyn FnMut(&Select) -> Result<DerivedTable> + 'p;

/// A table in the FROM clause under the label its columns are qualified with.
#[derive(Clone)]
pub(crate) struct BoundTable {
    /// Its definition; `other_db` set for a table of another database. A derived
    /// table's is made up (`derived_def`).
    pub def: Arc<TableDef>,
    /// Lowercased name of the table's database; `None` under an alias, which
    /// hides it.
    pub db: Option<String>,
    /// The label bound expressions and plans use: unique in the FROM. The
    /// lowercased alias, else the table name, but `db.table` for a table of
    /// another database without an alias.
    pub label: String,
    /// The label as SQL names it: the lowercased alias, else the table name.
    pub written: String,
    /// For a derived table, its query.
    pub derived: Option<Arc<DerivedTable>>,
}

/// How a table is attached to the tables before it.
pub(crate) struct BoundJoin {
    pub kind: JoinKind,
    /// Qualified against the scope of its own chain up to this table.
    pub on: Option<Expr>,
    /// That scope, when `on` has subqueries: the columns they may use.
    pub on_scope: Option<Scope>,
}

pub(crate) struct BoundFrom {
    /// FROM order, all join chains flattened.
    pub tables: Vec<BoundTable>,
    /// `joins[i]` attaches `tables[i + 1]`.
    pub joins: Vec<BoundJoin>,
    /// The columns of every table, labelled.
    pub scope: Scope,
}

fn table_scope(t: &BoundTable) -> Scope {
    let names: Vec<String> = t.def.columns.iter().map(|c| c.name.clone()).collect();
    let mut scope = Scope::single_in(t.db.as_deref(), Some(&t.written), &names);
    if t.label != t.written {
        for c in &mut scope.columns {
            c.bound = Some(t.label.clone());
        }
    }
    scope
}

fn not_unique(label: &str) -> Error {
    Error::sql(1066, format!("Not unique table/alias: '{label}'"))
}

#[cfg(test)]
impl crate::database::Shared {
    /// `Databases::bind_from` over this database alone.
    pub(crate) fn bind_from(&self, from: &[TableWithJoins]) -> Result<BoundFrom> {
        Databases::local(self).bind_from(from)
    }
}

impl Databases<'_> {
    /// Looks up every table, checks labels are unique and qualifies each `ON`.
    #[cfg(test)]
    pub(crate) fn bind_from(&self, from: &[TableWithJoins]) -> Result<BoundFrom> {
        let mut no_derived = |_: &Select| Err(crate::query::subquery::subqueries_unsupported());
        self.bind_from_in(from, ScopeChain::default(), &mut no_derived)
    }

    /// Looks up every table (a derived table through `derived`), checks labels
    /// are unique and qualifies each `ON` (inside `names`, see `qualify_in`).
    pub(crate) fn bind_from_in(
        &self,
        from: &[TableWithJoins],
        names: ScopeChain<'_>,
        derived: &mut PlanDerived<'_>,
    ) -> Result<BoundFrom> {
        let mut tables: Vec<BoundTable> = Vec::new();
        let mut joins: Vec<BoundJoin> = Vec::new();
        let mut scope = Scope::default();
        for chain in from {
            let mut chain_scope = Scope::default();
            let members = std::iter::once((JoinKind::Cross, &chain.base, None)).chain(
                chain
                    .joins
                    .iter()
                    .map(|j| (j.kind, &j.table, j.on.as_ref())),
            );
            for (kind, tref, on) in members {
                let table = self.bind_table(tref, &tables, derived)?;
                let ts = table_scope(&table);
                chain_scope = chain_scope.concat(&ts);
                scope = scope.concat(&ts);
                tables.push(table);
                // The first table of the whole FROM has nothing to attach to.
                if tables.len() > 1 {
                    let on = on
                        .map(|e| qualify_in(e, &chain_scope, names, ON_CLAUSE))
                        .transpose()?;
                    let on_scope = on
                        .as_ref()
                        .is_some_and(has_subquery)
                        .then(|| chain_scope.clone());
                    joins.push(BoundJoin { kind, on, on_scope });
                }
            }
        }
        Ok(BoundFrom {
            tables,
            joins,
            scope,
        })
    }

    fn bind_table(
        &self,
        tref: &TableRef,
        bound: &[BoundTable],
        derived: &mut PlanDerived<'_>,
    ) -> Result<BoundTable> {
        let name = match &tref.source {
            TableSource::Named(name) => name,
            TableSource::Derived(placeholder) => {
                return bind_derived(placeholder, tref.alias.as_deref(), bound, derived);
            }
        };
        let (def, home) = match names::target(name, self.current.as_deref())? {
            Target::Local(table) => (self.local.lookup(table)?, self.local.name.as_str()),
            Target::Other { db, table } => {
                let shared = self.of(Some(db))?;
                let mut def = TableDef::clone(&*shared.lookup(table)?);
                def.other_db = Some(shared.name.to_ascii_lowercase());
                (Arc::new(def), shared.name.as_str())
            }
        };
        let (written, db) = match &tref.alias {
            Some(a) => (a.to_ascii_lowercase(), None),
            None => (
                def.name.to_ascii_lowercase(),
                Some(home.to_ascii_lowercase()),
            ),
        };
        // Labels are unique per database: tables of different databases may
        // share one, but an alias hides its table's database.
        if bound
            .iter()
            .any(|t| t.written == written && (t.db == db || t.db.is_none() || db.is_none()))
        {
            return Err(not_unique(&written));
        }
        let label = match (&def.other_db, &db) {
            (Some(other), Some(_)) => format!("{other}.{written}"),
            _ => written.clone(),
        };
        Ok(BoundTable {
            def,
            db,
            label,
            written,
            derived: None,
        })
    }
}

/// Binds a derived table under `alias` (1248 without one; the parser already
/// refuses that): unique among the labels before it (1066), whatever their
/// database, as it has none; its query planned and materialized by `derived`.
fn bind_derived(
    placeholder: &Select,
    alias: Option<&str>,
    bound: &[BoundTable],
    derived: &mut PlanDerived<'_>,
) -> Result<BoundTable> {
    let written = alias
        .ok_or_else(|| Error::sql(1248, "Every derived table must have its own alias"))?
        .to_ascii_lowercase();
    if bound.iter().any(|t| t.written == written) {
        return Err(not_unique(&written));
    }
    let query = derived(placeholder)?;
    Ok(BoundTable {
        def: Arc::new(derived_def(&query)),
        db: None,
        label: written.clone(),
        written,
        derived: Some(Arc::new(query)),
    })
}

/// The made-up definition of a derived table: one column per visible output of
/// its query, by its header, no key and no index. Its name starts with NUL, so it
/// is never a stored table's (and has no statistics). The column types are the
/// query's result types where known; where not, the type is a stand-in nothing
/// reads (a derived table's column types are taken from its query, see
/// `plan::column_type` and `coltype::expr_type`).
fn derived_def(query: &DerivedTable) -> TableDef {
    let p = &query.planned;
    let columns = p
        .headers
        .iter()
        .take(p.visible)
        .enumerate()
        .map(|(i, name)| {
            let ty = p.types.get(i);
            Column {
                name: name.clone(),
                ty: ty.and_then(|t| t.ty.clone()).unwrap_or(DataType::Text),
                nullable: !ty.is_some_and(|t| t.not_null),
                default: None,
                auto_increment: false,
                instant: None,
            }
        })
        .collect();
    TableDef {
        name: format!("\u{0}derived{}", query.id),
        columns,
        primary_key: Vec::new(),
        tree_meta: PageId(0),
        next_auto_inc: 0,
        next_row_id: 0,
        indexes: Vec::new(),
        foreign_keys: Vec::new(),
        other_db: None,
    }
}

/// Checks the columns of `expr` (1052/1054) and its function calls (1305 for
/// an unknown function, 1582 for a wrong argument count; see
/// `functions::resolve`), and returns a copy in which every column carries
/// the label of the table it resolves to and the column's defined spelling.
pub(crate) fn qualify(expr: &Expr, scope: &Scope, clause: &str) -> Result<Expr> {
    check_columns(expr, scope, clause)?;
    Ok(label_columns(expr, scope))
}

/// `qualify` for a query level inside `names`: a column `scope` lacks is
/// looked up in the enclosing levels, innermost first, and becomes a
/// parameter of the subquery (see `ScopeChain::outer_column`). Without
/// enclosing levels, exactly `qualify`.
pub(crate) fn qualify_in(
    expr: &Expr,
    scope: &Scope,
    names: ScopeChain<'_>,
    clause: &str,
) -> Result<Expr> {
    if !names.has_outer() {
        return qualify(expr, scope, clause);
    }
    check_interval_use(expr)?;
    map_expr(expr, &mut |x| match x {
        Expr::Column { db, table, name } => {
            let (db, table) = (db.as_deref(), table.as_deref());
            match scope.lookup_in(db, table, name) {
                Lookup::Missing => names.outer_column(db, table, name, clause).map(Some),
                Lookup::Found(_) | Lookup::Ambiguous => qualify(x, scope, clause).map(Some),
            }
        }
        // Resolved here (1305, 1582); its arguments are qualified in turn.
        // A typed node (already resolved) keeps its type.
        Expr::Function { name, args } => match typed_parts(x) {
            Some((inner, ty)) => {
                qualify_in(inner, scope, names, clause).map(|q| Some(typed(q, &ty)))
            }
            // The name in its canonical spelling, so equal calls compare equal.
            None => {
                let def = resolve(name, args.len())?;
                let args = args
                    .iter()
                    .map(|a| qualify_in(a, scope, names, clause))
                    .collect::<Result<Vec<_>>>()?;
                Ok(Some(Expr::Function {
                    name: def.name.to_string(),
                    args,
                }))
            }
        },
        _ => Ok(None),
    })
}

fn label_columns(expr: &Expr, scope: &Scope) -> Expr {
    let b = |e: &Expr| Box::new(label_columns(e, scope));
    match expr {
        Expr::Literal(_) | Expr::SysVar { .. } => expr.clone(),
        Expr::Column { db, table, name } => {
            // The column's own spelling, so equal references compare equal whatever
            // case they were written in. The database is dropped: the label says
            // which table it is (`db.t` for another database's, see the module
            // docs).
            let found = match scope.lookup_in(db.as_deref(), table.as_deref(), name) {
                Lookup::Found(i) => scope.columns.get(i),
                _ => None,
            };
            Expr::Column {
                db: None,
                table: found
                    .and_then(|c| c.bound.clone().or_else(|| c.table.clone()))
                    .or_else(|| table.clone()),
                name: found.map_or_else(|| name.clone(), |c| c.name.clone()),
            }
        }
        Expr::Unary { op, expr } => Expr::Unary {
            op: op.clone(),
            expr: b(expr),
        },
        Expr::Binary { op, left, right } => Expr::Binary {
            op: op.clone(),
            left: b(left),
            right: b(right),
        },
        Expr::IsNull { expr, negated } => Expr::IsNull {
            expr: b(expr),
            negated: *negated,
        },
        Expr::IsBool {
            expr,
            value,
            negated,
        } => Expr::IsBool {
            expr: b(expr),
            value: *value,
            negated: *negated,
        },
        Expr::Like {
            expr,
            pattern,
            negated,
        } => Expr::Like {
            expr: b(expr),
            pattern: b(pattern),
            negated: *negated,
        },
        Expr::InList {
            expr,
            list,
            negated,
        } => Expr::InList {
            expr: b(expr),
            list: list.iter().map(|e| label_columns(e, scope)).collect(),
            negated: *negated,
        },
        Expr::Between {
            expr,
            low,
            high,
            negated,
        } => Expr::Between {
            expr: b(expr),
            low: b(low),
            high: b(high),
            negated: *negated,
        },
        Expr::Aggregate {
            func,
            distinct,
            arg,
        } => Expr::Aggregate {
            func: *func,
            distinct: *distinct,
            arg: arg.as_deref().map(b),
        },
        // A subquery is bound as a query of its own (see `query::subquery`);
        // only the left operand of `IN`/`ANY`/`ALL` is this scope's.
        Expr::Subquery(_) | Expr::Exists { .. } => expr.clone(),
        Expr::InSubquery {
            expr,
            select,
            negated,
        } => Expr::InSubquery {
            expr: b(expr),
            select: select.clone(),
            negated: *negated,
        },
        Expr::Quantified {
            op,
            quantifier,
            expr,
            select,
        } => Expr::Quantified {
            op: op.clone(),
            quantifier: *quantifier,
            expr: b(expr),
            select: select.clone(),
        },
        Expr::Function { name, args } => Expr::Function {
            name: canonical_name(name),
            args: args.iter().map(|e| label_columns(e, scope)).collect(),
        },
        Expr::Case {
            operand,
            whens,
            else_,
        } => Expr::Case {
            operand: operand.as_deref().map(b),
            whens: whens
                .iter()
                .map(|(w, t)| (label_columns(w, scope), label_columns(t, scope)))
                .collect(),
            else_: else_.as_deref().map(b),
        },
        Expr::Cast { expr, target } => Expr::Cast {
            expr: b(expr),
            target: *target,
        },
        Expr::Interval { value, unit } => Expr::Interval {
            value: b(value),
            unit: *unit,
        },
        Expr::Extract { unit, expr } => Expr::Extract {
            unit: *unit,
            expr: b(expr),
        },
        Expr::Trim { mode, remove, expr } => Expr::Trim {
            mode: *mode,
            remove: remove.as_deref().map(b),
            expr: b(expr),
        },
    }
}

/// The column header of a select item, as in MySQL: its alias, else the value of
/// a bare string literal, else the column name as written for a plain (possibly
/// qualified) column (`u.NaMe` -> `NaMe`), else the item's source text.
pub(crate) fn header(expr: &Expr, alias: Option<&str>, text: &str) -> String {
    match (alias, expr) {
        (Some(a), _) => a.to_string(),
        (None, Expr::Literal(Literal::Str(s))) => s.clone(),
        (None, Expr::Column { name, .. }) => name.clone(),
        (None, _) => text.to_string(),
    }
}

/// Expands the select list into qualified expressions and their headers. `*` and `t.*`
/// become one column per table column, headed by the bare column name.
#[cfg(test)]
pub(crate) fn expand_items(items: &[SelectItem], from: &BoundFrom) -> Result<Vec<(Expr, String)>> {
    expand_items_in(items, from, ScopeChain::default())
}

/// `expand_items` for a query level inside `names` (see `qualify_in`).
pub(crate) fn expand_items_in(
    items: &[SelectItem],
    from: &BoundFrom,
    names: ScopeChain<'_>,
) -> Result<Vec<(Expr, String)>> {
    let mut out = Vec::new();
    for item in items {
        match item {
            SelectItem::Wildcard { db, table } => {
                if from.tables.is_empty() {
                    return Err(Error::sql(1096, "No tables used"));
                }
                let mut matched = false;
                for t in &from.tables {
                    if let Some(q) = table
                        && !t.written.eq_ignore_ascii_case(q)
                    {
                        continue;
                    }
                    if let Some(d) = db
                        && !t
                            .db
                            .as_deref()
                            .is_some_and(|own| own.eq_ignore_ascii_case(d))
                    {
                        continue;
                    }
                    matched = true;
                    for c in &t.def.columns {
                        let col = Expr::Column {
                            db: None,
                            table: Some(t.label.clone()),
                            name: c.name.clone(),
                        };
                        out.push((col, c.name.clone()));
                    }
                }
                if !matched && let Some(q) = table {
                    let full = db
                        .as_ref()
                        .map_or_else(|| q.clone(), |d| format!("{d}.{q}"));
                    return Err(Error::sql(1051, format!("Unknown table '{full}'")));
                }
            }
            SelectItem::Expr { expr, alias, text } => {
                let q = qualify_in(expr, &from.scope, names, FIELD_LIST)?;
                out.push((q, header(expr, alias.as_deref(), text)));
            }
        }
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::database::Database;
    use crate::test_util::tmp;
    use rustql_sql::{Select, Statement, parse};

    fn select(sql: &str) -> Select {
        match parse(sql).unwrap().pop() {
            Some(Statement::Select(s)) => s,
            other => panic!("expected select, got {other:?}"),
        }
    }

    fn setup() -> (crate::test_util::TempPath, Database) {
        let (g, p) = tmp();
        let mut db = Database::open(&p).unwrap();
        db.execute("CREATE TABLE a (id INT PRIMARY KEY, x INT)")
            .unwrap();
        db.execute("CREATE TABLE b (id INT PRIMARY KEY)").unwrap();
        db.execute("CREATE TABLE c (x INT)").unwrap();
        db.execute("CREATE TABLE users (id INT PRIMARY KEY)")
            .unwrap();
        (g, db)
    }

    fn bind(db: &Database, sql: &str) -> Result<BoundFrom> {
        db.shared.bind_from(&select(sql).from)
    }

    fn bind_err(db: &Database, sql: &str) -> String {
        match bind(db, sql) {
            Err(e) => e.to_string(),
            Ok(_) => panic!("expected error"),
        }
    }

    #[test]
    fn bind_self_join_needs_alias() {
        let (_g, db) = setup();
        assert_eq!(
            bind_err(&db, "SELECT 1 FROM a, a"),
            "ERROR 1066: Not unique table/alias: 'a'"
        );
        let ok = bind(&db, "SELECT 1 FROM a p, a q").unwrap();
        let labels: Vec<&str> = ok.tables.iter().map(|t| t.label.as_str()).collect();
        assert_eq!(labels, ["p", "q"]);
        assert_eq!(ok.joins.len(), 1);
        assert_eq!(ok.joins[0].kind, JoinKind::Cross);
        assert_eq!(ok.scope.columns.len(), 4);
    }

    #[test]
    fn alias_hides_table_name() {
        let (_g, db) = setup();
        let from = bind(&db, "SELECT users.id FROM users u").unwrap();
        let sel = select("SELECT users.id FROM users u");
        assert_eq!(
            expand_items(&sel.items, &from).unwrap_err().to_string(),
            "ERROR 1054: Unknown column 'users.id' in 'field list'"
        );
        let sel = select("SELECT u.id FROM users u");
        assert!(expand_items(&sel.items, &from).is_ok());
    }

    #[test]
    fn on_sees_only_left_tables() {
        let (_g, db) = setup();
        assert_eq!(
            bind_err(&db, "SELECT 1 FROM a JOIN b ON c.x = 1 JOIN c ON 1"),
            "ERROR 1054: Unknown column 'c.x' in 'on clause'"
        );
        let ok = bind(
            &db,
            "SELECT 1 FROM a JOIN b ON a.id = b.id JOIN c ON c.x = a.x",
        )
        .unwrap();
        assert_eq!(ok.tables.len(), 3);
        assert_eq!(ok.joins.len(), 2);
        assert!(ok.joins.iter().all(|j| j.kind == JoinKind::Inner));
        assert_eq!(
            bind_err(&db, "SELECT 1 FROM a JOIN b ON id = 1"),
            "ERROR 1052: Column 'id' in on clause is ambiguous"
        );
        assert_eq!(
            bind_err(&db, "SELECT 1 FROM nope"),
            format!("ERROR 1146: Table '{}.nope' doesn't exist", db.shared.name)
        );
    }

    #[test]
    fn star_expands_all_in_order() {
        let (_g, db) = setup();
        let sel = select("SELECT * FROM a, b");
        let from = db.shared.bind_from(&sel.from).unwrap();
        let items = expand_items(&sel.items, &from).unwrap();
        let headers: Vec<&str> = items.iter().map(|(_, h)| h.as_str()).collect();
        assert_eq!(headers, ["id", "x", "id"]);
        let printed: Vec<String> = items.iter().map(|(e, _)| e.to_string()).collect();
        assert_eq!(printed, ["a.id", "a.x", "b.id"]);

        let sel = select("SELECT b.* FROM a, b");
        let items = expand_items(&sel.items, &from).unwrap();
        assert_eq!(items.len(), 1);
        let sel = select("SELECT z.* FROM a, b");
        assert_eq!(
            expand_items(&sel.items, &from).unwrap_err().to_string(),
            "ERROR 1051: Unknown table 'z'"
        );
        let sel = select("SELECT id FROM a, b");
        assert_eq!(
            expand_items(&sel.items, &from).unwrap_err().to_string(),
            "ERROR 1052: Column 'id' in field list is ambiguous"
        );
        let none = db.shared.bind_from(&[]).unwrap();
        let sel = select("SELECT *");
        assert_eq!(
            expand_items(&sel.items, &none).unwrap_err().to_string(),
            "ERROR 1096: No tables used"
        );
    }

    #[test]
    fn qualify_keeps_typed_nodes() {
        use crate::eval::Frame;
        use crate::functions::{typed, typed_parts};
        let scope = Scope::single(Some("t"), &["a".to_string()]);
        let call = select("SELECT IFNULL(a, 0)").items.remove(0);
        let SelectItem::Expr { expr, .. } = call else {
            panic!("not an expression");
        };
        let e = typed(expr, &DataType::BigInt);
        let inner = Frame::new(Some(2));
        let outer = Frame::new(None);
        outer
            .scope
            .replace(Some(Scope::single(Some("o"), &["b".to_string()])));
        let levels = [&inner, &outer];
        for q in [
            qualify(&e, &scope, FIELD_LIST).unwrap(),
            qualify_in(&e, &scope, ScopeChain::new(&levels), FIELD_LIST).unwrap(),
        ] {
            let (call, ty) = typed_parts(&q).expect("still typed");
            assert_eq!(ty, DataType::BigInt);
            assert_eq!(call.to_string(), "IFNULL(t.a,0)");
        }
    }

    #[test]
    fn qualify_adds_labels() {
        let (_g, db) = setup();
        let sel = select("SELECT 1 FROM a WHERE x > 1");
        let from = db.shared.bind_from(&sel.from).unwrap();
        let cond = sel.selection.unwrap();
        let q = qualify(&cond, &from.scope, "where clause").unwrap();
        assert_eq!(q.to_string(), "(a.x > 1)");
    }
}
