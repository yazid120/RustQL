//! The planner: turns a bound `FROM` and `WHERE` into a tree of plan nodes, pushing
//! filters down to the tables they use and choosing a join method per join.

use rustql_sql::{BinaryOp, DataType, Expr, JoinKind, Literal, Select, SelectItem};

use crate::catalog::TableDef;
use crate::database::{Database, unsupported};
use crate::error::{Error, Result};
use crate::eval::{Scope, ScopeColumn, WHERE_CLAUSE};
use crate::query::bind::{BoundFrom, BoundTable, expand_items, qualify};

/// A node of a query plan. Plain data, so `EXPLAIN` can print it without running it.
#[cfg_attr(not(test), allow(dead_code))] // Aggregate: built from Task 6 on
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum Plan {
    /// One empty row, for `SELECT` without `FROM`.
    SingleRow,
    TableScan {
        table: TableDef,
        label: String,
    },
    Filter {
        input: Box<Plan>,
        cond: Expr,
    },
    NestedLoopJoin {
        left: Box<Plan>,
        right: Box<Plan>,
        kind: JoinKind,
        cond: Option<Expr>,
    },
    HashJoin {
        left: Box<Plan>,
        right: Box<Plan>,
        kind: JoinKind,
        /// `(left-input expr, right-input expr)` pairs.
        keys: Vec<(Expr, Expr)>,
        residual: Option<Expr>,
    },
    /// `aggs` are `Expr::Aggregate`.
    Aggregate {
        input: Box<Plan>,
        group: Vec<Expr>,
        aggs: Vec<Expr>,
    },
    Project {
        input: Box<Plan>,
        exprs: Vec<Expr>,
    },
    Distinct {
        input: Box<Plan>,
    },
    /// `bool` is true for descending.
    Sort {
        input: Box<Plan>,
        keys: Vec<(Expr, bool)>,
    },
    Limit {
        input: Box<Plan>,
        count: u64,
        offset: u64,
    },
}

/// Synthetic column names start with NUL so they never collide with user identifiers.
fn synthetic(prefix: char, n: usize) -> ScopeColumn {
    ScopeColumn {
        table: None,
        name: format!("\u{0}{prefix}{n}"),
    }
}

impl Plan {
    /// The columns of this node's output rows, in order.
    pub(crate) fn scope(&self) -> Scope {
        match self {
            Plan::SingleRow => Scope::default(),
            Plan::TableScan { table, label } => {
                let names: Vec<String> = table.columns.iter().map(|c| c.name.clone()).collect();
                Scope::single(Some(label), &names)
            }
            Plan::Filter { input, .. }
            | Plan::Distinct { input }
            | Plan::Sort { input, .. }
            | Plan::Limit { input, .. } => input.scope(),
            Plan::NestedLoopJoin { left, right, .. } | Plan::HashJoin { left, right, .. } => {
                left.scope().concat(&right.scope())
            }
            Plan::Aggregate { group, aggs, .. } => Scope {
                columns: (0..group.len())
                    .map(|i| synthetic('g', i))
                    .chain((0..aggs.len()).map(|i| synthetic('a', i)))
                    .collect(),
            },
            Plan::Project { exprs, .. } => Scope {
                columns: (0..exprs.len()).map(|i| synthetic('c', i)).collect(),
            },
        }
    }
}

/// Splits an expression on top-level `AND`, keeping the order of the conjuncts.
pub(crate) fn split_and(e: Expr) -> Vec<Expr> {
    let mut out = Vec::new();
    let mut stack = vec![e];
    while let Some(e) = stack.pop() {
        match e {
            Expr::Binary {
                op: BinaryOp::And,
                left,
                right,
            } => {
                // Right is pushed first so left comes off the stack first.
                stack.push(*right);
                stack.push(*left);
            }
            other => out.push(other),
        }
    }
    out
}

/// The distinct table labels an expression's columns refer to, in first-use order.
pub(crate) fn tables_of(e: &Expr) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for (table, _) in columns_of(e) {
        if let Some(t) = table
            && !out.contains(t)
        {
            out.push(t.clone());
        }
    }
    out
}

/// Every column reference of an expression as `(qualifier, name)`, in textual order.
fn columns_of(e: &Expr) -> Vec<(&Option<String>, &str)> {
    let mut out = Vec::new();
    collect_columns(e, &mut out);
    out
}

fn collect_columns<'a>(e: &'a Expr, out: &mut Vec<(&'a Option<String>, &'a str)>) {
    match e {
        Expr::Literal(_) => {}
        Expr::Column { table, name } => out.push((table, name)),
        Expr::Unary { expr, .. } | Expr::IsNull { expr, .. } | Expr::IsBool { expr, .. } => {
            collect_columns(expr, out)
        }
        Expr::Binary { left, right, .. } => {
            collect_columns(left, out);
            collect_columns(right, out);
        }
        Expr::Like { expr, pattern, .. } => {
            collect_columns(expr, out);
            collect_columns(pattern, out);
        }
        Expr::InList { expr, list, .. } => {
            collect_columns(expr, out);
            for x in list {
                collect_columns(x, out);
            }
        }
        Expr::Between {
            expr, low, high, ..
        } => {
            collect_columns(expr, out);
            collect_columns(low, out);
            collect_columns(high, out);
        }
        Expr::Aggregate { arg, .. } => {
            if let Some(a) = arg {
                collect_columns(a, out);
            }
        }
        Expr::Function { args, .. } => {
            for x in args {
                collect_columns(x, out);
            }
        }
    }
}

/// Type classes within which hashing a value agrees with `compare`.
#[derive(PartialEq)]
enum Class {
    Numeric,
    Text,
    Temporal,
}

fn class_of(ty: &DataType) -> Class {
    match ty {
        DataType::TinyInt
        | DataType::Boolean
        | DataType::Int
        | DataType::BigInt
        | DataType::Double => Class::Numeric,
        DataType::Varchar(_) | DataType::Text => Class::Text,
        DataType::Date | DataType::DateTime => Class::Temporal,
    }
}

/// The class of a qualified column reference, if it names a column of a bound table.
fn column_class(e: &Expr, tables: &[BoundTable]) -> Option<Class> {
    let Expr::Column {
        table: Some(label),
        name,
    } = e
    else {
        return None;
    };
    let t = tables.iter().find(|t| &t.label == label)?;
    let c = t
        .def
        .columns
        .iter()
        .find(|c| c.name.eq_ignore_ascii_case(name))?;
    Some(class_of(&c.ty))
}

/// The label of a qualified column reference.
fn column_label(e: &Expr) -> Option<&str> {
    match e {
        Expr::Column {
            table: Some(label), ..
        } => Some(label),
        _ => None,
    }
}

/// If `e` is `l = r` with plain same-class columns, one from the left input (tables
/// `0..=j`) and one from the right input (table `j + 1`), the `(left, right)` key.
fn hash_key(e: &Expr, j: usize, tables: &[BoundTable]) -> Option<(Expr, Expr)> {
    let Expr::Binary {
        op: BinaryOp::Eq,
        left,
        right,
    } = e
    else {
        return None;
    };
    let index = |c: &Expr| {
        let label = column_label(c)?;
        tables.iter().position(|t| t.label == label)
    };
    let (li, ri) = (index(left)?, index(right)?);
    let (l, r) = if li <= j && ri == j + 1 {
        (left, right)
    } else if ri <= j && li == j + 1 {
        (right, left)
    } else {
        return None;
    };
    let same = match (column_class(l, tables), column_class(r, tables)) {
        (Some(a), Some(b)) => a == b,
        _ => false,
    };
    same.then(|| ((**l).clone(), (**r).clone()))
}

/// An internal error for a broken binder invariant, so it can never go unnoticed.
fn invariant(what: &str) -> Error {
    Error::sql(
        1105,
        format!("Unknown error: planner invariant broken: {what}"),
    )
}

/// AND-s conjuncts back together in order; `None` for an empty list.
fn and_all(conjuncts: Vec<Expr>) -> Option<Expr> {
    conjuncts.into_iter().reduce(|acc, e| Expr::Binary {
        op: BinaryOp::And,
        left: Box::new(acc),
        right: Box::new(e),
    })
}

/// Wraps `input` in one `Filter` holding all `conds`, or returns it unchanged.
fn filtered(input: Plan, conds: Vec<Expr>) -> Plan {
    match and_all(conds) {
        Some(cond) => Plan::Filter {
            input: Box::new(input),
            cond,
        },
        None => input,
    }
}

/// Builds the join and filter tree for `FROM` and an already-qualified `WHERE`.
///
/// Left-deep in `FROM` order. `WHERE` conjuncts and inner/cross `ON` conjuncts are
/// pooled: one-table conjuncts go onto that table's scan (unless it is the right side of
/// a left join), constant ones on top, the rest to the lowest join that sees all their
/// tables (above it, as a `Filter`, when that join is a left join). A left join keeps
/// its own `ON` conjuncts, except right-table-only ones, which go onto the right input.
pub(crate) fn plan_from(from: BoundFrom, selection: Option<Expr>) -> Result<Plan> {
    let BoundFrom { tables, joins, .. } = from;
    if tables.len() != joins.len() + 1 && !(tables.is_empty() && joins.is_empty()) {
        return Err(invariant("join count does not match table count"));
    }
    let n = tables.len();
    // Conjuncts pushed onto each table's scan.
    let mut on_scan: Vec<Vec<Expr>> = vec![Vec::new(); n];
    // Conjuncts attached to each join (its condition or hash keys + residual).
    let mut on_join: Vec<Vec<Expr>> = vec![Vec::new(); joins.len()];
    // Conjuncts in a `Filter` directly above each join.
    let mut above_join: Vec<Vec<Expr>> = vec![Vec::new(); joins.len()];
    let mut top: Vec<Expr> = Vec::new();

    let index_of = |label: &str| tables.iter().position(|t| t.label == label);

    let mut pool: Vec<Expr> = selection.map(split_and).unwrap_or_default();
    let mut join_kinds: Vec<JoinKind> = Vec::with_capacity(joins.len());
    for (j, join) in joins.into_iter().enumerate() {
        let on = join.on.map(split_and).unwrap_or_default();
        if join.kind == JoinKind::Left {
            for c in on {
                let labels = tables_of(&c);
                let indexes = labels
                    .iter()
                    .map(|l| index_of(l).filter(|&i| i <= j + 1))
                    .collect::<Option<Vec<usize>>>()
                    .ok_or_else(|| invariant("ON uses a table it cannot see"))?;
                let right_only = indexes == [j + 1];
                let slot = if right_only {
                    on_scan.get_mut(j + 1)
                } else {
                    on_join.get_mut(j)
                };
                slot.ok_or_else(|| invariant("left join slot missing"))?
                    .push(c);
            }
        } else {
            pool.extend(on);
        }
        join_kinds.push(if join.kind == JoinKind::Left {
            JoinKind::Left
        } else {
            JoinKind::Inner
        });
    }

    let is_left = |j: usize| join_kinds.get(j) == Some(&JoinKind::Left);
    for c in pool {
        let labels = tables_of(&c);
        let indexes = labels
            .iter()
            .map(|l| index_of(l))
            .collect::<Option<Vec<usize>>>()
            .ok_or_else(|| invariant("condition uses a table outside FROM"))?;
        let Some(k) = indexes.into_iter().max() else {
            top.push(c);
            continue;
        };
        let single = labels.len() == 1;
        if k == 0 || (single && !is_left(k - 1)) {
            on_scan
                .get_mut(k)
                .ok_or_else(|| invariant("scan slot missing"))?
                .push(c);
            continue;
        }
        // Lowest join that sees every table of the conjunct attaches table `k`.
        let j = k - 1;
        let slot = if is_left(j) {
            above_join.get_mut(j)
        } else {
            on_join.get_mut(j)
        };
        slot.ok_or_else(|| invariant("join slot missing"))?.push(c);
    }

    let mut scans = tables
        .iter()
        .zip(on_scan)
        .map(|(t, conds)| {
            let scan = Plan::TableScan {
                table: t.def.clone(),
                label: t.label.clone(),
            };
            filtered(scan, conds)
        })
        .collect::<Vec<_>>()
        .into_iter();

    let mut plan = scans.next().unwrap_or(Plan::SingleRow);
    for (j, ((kind, conds), above)) in join_kinds
        .into_iter()
        .zip(on_join)
        .zip(above_join)
        .enumerate()
    {
        let right = scans
            .next()
            .ok_or_else(|| invariant("join without a right table"))?;
        let mut keys = Vec::new();
        let mut rest = Vec::new();
        for c in conds {
            match hash_key(&c, j, &tables) {
                Some(k) => keys.push(k),
                None => rest.push(c),
            }
        }
        let (left, right) = (Box::new(plan), Box::new(right));
        let join = if keys.is_empty() {
            Plan::NestedLoopJoin {
                left,
                right,
                kind,
                cond: and_all(rest),
            }
        } else {
            Plan::HashJoin {
                left,
                right,
                kind,
                keys,
                residual: and_all(rest),
            }
        };
        plan = filtered(join, above);
    }
    Ok(filtered(plan, top))
}

/// A planned `SELECT`: the plan, the column headers, and how many leading columns of
/// each output row are the select list (the rest are hidden helper columns).
pub(crate) struct Planned {
    pub plan: Plan,
    pub headers: Vec<String>,
    pub visible: usize,
}

/// True if `e` contains an aggregate anywhere.
fn has_aggregate(e: &Expr) -> bool {
    match e {
        Expr::Aggregate { .. } => true,
        Expr::Literal(_) | Expr::Column { .. } => false,
        Expr::Unary { expr, .. } | Expr::IsNull { expr, .. } | Expr::IsBool { expr, .. } => {
            has_aggregate(expr)
        }
        Expr::Binary { left, right, .. } => has_aggregate(left) || has_aggregate(right),
        Expr::Like { expr, pattern, .. } => has_aggregate(expr) || has_aggregate(pattern),
        Expr::InList { expr, list, .. } => has_aggregate(expr) || list.iter().any(has_aggregate),
        Expr::Between {
            expr, low, high, ..
        } => has_aggregate(expr) || has_aggregate(low) || has_aggregate(high),
        Expr::Function { args, .. } => args.iter().any(has_aggregate),
    }
}

/// Temporary shim: the clause of `sel` the planner cannot handle yet.
fn unsupported_feature(sel: &Select) -> Option<&'static str> {
    let aggregate_item = sel.items.iter().any(|item| match item {
        SelectItem::Expr { expr, .. } => has_aggregate(expr),
        SelectItem::Wildcard { .. } => false,
    });
    let aggregate_order = sel.order_by.iter().any(|o| has_aggregate(&o.expr));
    if !sel.group_by.is_empty() {
        Some("GROUP BY")
    } else if sel.having.is_some() {
        Some("HAVING")
    } else if aggregate_item || aggregate_order {
        Some("aggregate functions")
    } else {
        None
    }
}

const ORDER_CLAUSE: &str = "order clause";

/// One output column of the select list.
struct Output {
    expr: Expr,
    header: String,
    /// The unqualified name an `ORDER BY` item may use for it: its alias, else the
    /// column name of a plain column.
    order_name: Option<String>,
}

/// Expands the select list item by item, remembering which name each output answers to.
fn select_outputs(items: &[SelectItem], from: &BoundFrom) -> Result<Vec<Output>> {
    let mut out = Vec::new();
    for item in items {
        let alias = match item {
            SelectItem::Expr { alias, .. } => alias.clone(),
            SelectItem::Wildcard { .. } => None,
        };
        for (expr, header) in expand_items(std::slice::from_ref(item), from)? {
            let order_name = alias.clone().or_else(|| match &expr {
                Expr::Column { name, .. } => Some(name.clone()),
                _ => None,
            });
            out.push(Output {
                expr,
                header,
                order_name,
            });
        }
    }
    Ok(out)
}

/// A reference to project output `i`.
fn output_ref(i: usize) -> Expr {
    Expr::Column {
        table: None,
        name: synthetic('c', i).name,
    }
}

fn unknown_position(n: i64) -> Error {
    Error::sql(1054, format!("Unknown column '{n}' in '{ORDER_CLAUSE}'"))
}

/// Resolves one `ORDER BY` item to the project output it sorts on, in this order: a
/// 1-based select-list position; an unqualified name equal to a select alias or to a
/// selected plain column's name; else an expression over the `FROM` scope, matched
/// structurally against the project expressions and appended as a hidden output when
/// absent. `exprs` is the select list followed by the hidden outputs so far. Returns the
/// output index and whether it is hidden.
fn order_target(
    item: &Expr,
    outputs: &[Output],
    exprs: &mut Vec<Expr>,
    scope: &Scope,
) -> Result<(usize, bool)> {
    if let Expr::Literal(Literal::Int(n)) = item {
        let i = usize::try_from(*n)
            .ok()
            .and_then(|p| p.checked_sub(1))
            .filter(|&i| i < outputs.len())
            .ok_or_else(|| unknown_position(*n))?;
        return Ok((i, false));
    }
    if let Expr::Column { table: None, name } = item {
        let mut named = outputs.iter().enumerate().filter(|(_, o)| {
            o.order_name
                .as_deref()
                .is_some_and(|n| n.eq_ignore_ascii_case(name))
        });
        if let Some((first, chosen)) = named.next() {
            // Two different selected expressions answering to the same name.
            if named.any(|(_, o)| o.expr != chosen.expr) {
                return Err(Error::sql(
                    1052,
                    format!("Column '{name}' in {ORDER_CLAUSE} is ambiguous"),
                ));
            }
            return Ok((first, false));
        }
    }
    let q = qualify(item, scope, ORDER_CLAUSE)?;
    if let Some(i) = exprs.iter().position(|e| *e == q) {
        return Ok((i, i >= outputs.len()));
    }
    exprs.push(q);
    Ok((exprs.len() - 1, true))
}

/// MySQL's 3065 for `ORDER BY` item `n` (1-based) of a `DISTINCT` query, naming the first
/// column `e` (qualified, so spelled as defined) uses; `None` when `e` uses no column.
fn not_in_distinct(db: &Database, n: usize, e: &Expr, tables: &[BoundTable]) -> Option<Error> {
    let (label, name) = columns_of(e).into_iter().next()?;
    let t = tables.iter().find(|t| Some(&t.label) == label.as_ref());
    let table = match t {
        Some(t) => t.def.name.as_str(),
        None => label.as_deref().unwrap_or_default(),
    };
    Some(Error::sql(
        3065,
        format!(
            "Expression #{n} of ORDER BY clause is not in SELECT list, references column \
             '{}.{table}.{name}' which is not in SELECT list; this is incompatible with DISTINCT",
            db.name
        ),
    ))
}

/// Plans a `SELECT`: binds `FROM`, qualifies the select list, `WHERE` and `ORDER BY` (in
/// that order, so errors come in Milestone 2's order), builds the join tree, then
/// `Project` → `Distinct`? → `Sort`? → `Limit`?. Sort keys refer to project outputs;
/// `ORDER BY` expressions not in the select list are hidden outputs after it.
pub(crate) fn plan_select(db: &Database, sel: &Select) -> Result<Planned> {
    if let Some(feature) = unsupported_feature(sel) {
        return Err(Error::sql(1235, unsupported(feature)));
    }
    let from = db.bind_from(&sel.from)?;
    let outputs = select_outputs(&sel.items, &from)?;
    let selection = sel
        .selection
        .as_ref()
        .map(|c| qualify(c, &from.scope, WHERE_CLAUSE))
        .transpose()?;
    let visible = outputs.len();
    let mut exprs: Vec<Expr> = outputs.iter().map(|o| o.expr.clone()).collect();
    let mut keys = Vec::with_capacity(sel.order_by.len());
    for (n, item) in sel.order_by.iter().enumerate() {
        let (i, hidden) = order_target(&item.expr, &outputs, &mut exprs, &from.scope)?;
        if hidden && sel.distinct {
            let e = exprs
                .get(i)
                .ok_or_else(|| invariant("hidden key missing"))?;
            if let Some(err) = not_in_distinct(db, n + 1, e, &from.tables) {
                return Err(err);
            }
        }
        keys.push((output_ref(i), item.desc));
    }
    let headers = outputs.into_iter().map(|o| o.header).collect();

    let mut plan = Plan::Project {
        input: Box::new(plan_from(from, selection)?),
        exprs,
    };
    if sel.distinct {
        plan = Plan::Distinct {
            input: Box::new(plan),
        };
    }
    if !keys.is_empty() {
        plan = Plan::Sort {
            input: Box::new(plan),
            keys,
        };
    }
    if sel.limit.is_some() || sel.offset.is_some() {
        plan = Plan::Limit {
            input: Box::new(plan),
            count: sel.limit.unwrap_or(u64::MAX),
            offset: sel.offset.unwrap_or(0),
        };
    }
    Ok(Planned {
        plan,
        headers,
        visible,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::database::Database;
    use crate::query::bind::qualify;
    use crate::test_util::{TempPath, tmp};
    use rustql_sql::{Select, Statement, parse};

    fn select(sql: &str) -> Select {
        match parse(sql).unwrap().pop() {
            Some(Statement::Select(s)) => s,
            other => panic!("expected select, got {other:?}"),
        }
    }

    fn setup() -> (TempPath, Database) {
        let (g, p) = tmp();
        let mut db = Database::open(&p).unwrap();
        db.execute("CREATE TABLE u (id INT PRIMARY KEY, name VARCHAR(10))")
            .unwrap();
        db.execute("CREATE TABLE o (id INT PRIMARY KEY, uid INT, total INT)")
            .unwrap();
        db.execute("CREATE TABLE s (code VARCHAR(5) PRIMARY KEY)")
            .unwrap();
        db.execute("CREATE TABLE d (g INT PRIMARY KEY)").unwrap();
        (g, db)
    }

    fn plan(db: &Database, sql: &str) -> Plan {
        let sel = select(sql);
        let from = db.bind_from(&sel.from).unwrap();
        let cond = sel
            .selection
            .map(|e| qualify(&e, &from.scope, "where clause").unwrap());
        plan_from(from, cond).unwrap()
    }

    fn opt(e: &Option<Expr>) -> String {
        e.as_ref().map(|e| e.to_string()).unwrap_or_default()
    }

    fn kind_text(kind: JoinKind) -> &'static str {
        match kind {
            JoinKind::Inner => "",
            JoinKind::Left => "left",
            JoinKind::Cross => "cross",
        }
    }

    /// Compact text of the join/filter part of a plan.
    fn render(p: &Plan) -> String {
        match p {
            Plan::SingleRow => "R".to_string(),
            Plan::TableScan { label, .. } => format!("S[{label}]"),
            Plan::Filter { input, cond } => format!("F[{cond}]({})", render(input)),
            Plan::NestedLoopJoin {
                left,
                right,
                kind,
                cond,
            } => format!(
                "NL{}[{}]({},{})",
                kind_text(*kind),
                opt(cond),
                render(left),
                render(right)
            ),
            Plan::HashJoin {
                left,
                right,
                kind,
                keys,
                residual,
            } => {
                let keys: Vec<String> = keys.iter().map(|(l, r)| format!("{l}={r}")).collect();
                let residual = residual
                    .as_ref()
                    .map(|e| format!("|{e}"))
                    .unwrap_or_default();
                format!(
                    "HJ{}[{}{residual}]({},{})",
                    kind_text(*kind),
                    keys.join(","),
                    render(left),
                    render(right)
                )
            }
            other => format!("{other:?}"),
        }
    }

    fn shape(sql: &str) -> String {
        let (_g, db) = setup();
        render(&plan(&db, sql))
    }

    #[test]
    fn hash_join_from_on() {
        assert_eq!(
            shape("SELECT 1 FROM o JOIN u ON o.uid = u.id WHERE o.total > 100"),
            "HJ[o.uid=u.id](F[(o.total > 100)](S[o]),S[u])"
        );
    }

    #[test]
    fn hash_join_from_where_commas() {
        assert_eq!(
            shape("SELECT 1 FROM o, u WHERE u.id = o.uid"),
            "HJ[o.uid=u.id](S[o],S[u])"
        );
    }

    #[test]
    fn nested_loop_for_non_equality() {
        assert_eq!(
            shape("SELECT 1 FROM o JOIN u ON o.uid < u.id"),
            "NL[(o.uid < u.id)](S[o],S[u])"
        );
        assert_eq!(shape("SELECT 1 FROM o CROSS JOIN u"), "NL[](S[o],S[u])");
    }

    #[test]
    fn nested_loop_for_mixed_class() {
        assert_eq!(
            shape("SELECT 1 FROM u JOIN s ON u.id = s.code"),
            "NL[(u.id = s.code)](S[u],S[s])"
        );
    }

    #[test]
    fn left_join_keeps_where_on_right_above() {
        assert_eq!(
            shape("SELECT 1 FROM u LEFT JOIN o ON o.uid = u.id WHERE o.id IS NULL"),
            "F[(o.id is null)](HJleft[u.id=o.uid](S[u],S[o]))"
        );
    }

    #[test]
    fn left_join_on_right_only_pushed_to_right() {
        assert_eq!(
            shape("SELECT 1 FROM u LEFT JOIN o ON o.uid = u.id AND o.total > 5"),
            "HJleft[u.id=o.uid](S[u],F[(o.total > 5)](S[o]))"
        );
    }

    #[test]
    fn left_join_on_left_only_stays() {
        assert_eq!(
            shape("SELECT 1 FROM u LEFT JOIN o ON o.uid = u.id AND u.id > 5"),
            "HJleft[u.id=o.uid|(u.id > 5)](S[u],S[o])"
        );
    }

    #[test]
    fn where_over_left_join_stays_directly_above_it() {
        assert_eq!(
            shape(
                "SELECT 1 FROM u LEFT JOIN o ON o.uid = u.id JOIN s ON s.code = u.name WHERE o.total > u.id"
            ),
            "HJ[u.name=s.code](F[(o.total > u.id)](HJleft[u.id=o.uid](S[u],S[o])),S[s])"
        );
    }

    #[test]
    fn inner_on_using_left_join_right_table_stays_above() {
        assert_eq!(
            shape("SELECT 1 FROM u LEFT JOIN o ON o.uid = u.id JOIN d ON d.g = o.total"),
            "HJ[o.total=d.g](HJleft[u.id=o.uid](S[u],S[o]),S[d])"
        );
    }

    #[test]
    fn left_join_constant_on_stays_in_condition() {
        assert_eq!(
            shape("SELECT 1 FROM u LEFT JOIN o ON 1 = 0"),
            "NLleft[(1 = 0)](S[u],S[o])"
        );
    }

    #[test]
    fn broken_invariant_is_an_error() {
        let (_g, db) = setup();
        let mut from = db.bind_from(&select("SELECT 1 FROM u, o").from).unwrap();
        from.joins.clear();
        let err = plan_from(from, None).unwrap_err().to_string();
        assert!(
            err.starts_with("ERROR 1105: Unknown error: planner invariant"),
            "{err}"
        );
        let from = db.bind_from(&select("SELECT 1 FROM u").from).unwrap();
        let stray = Expr::Column {
            table: Some("zz".to_string()),
            name: "x".to_string(),
        };
        assert!(plan_from(from, Some(stray)).is_err());
    }

    #[test]
    fn constant_conjunct_on_top() {
        assert_eq!(
            shape("SELECT 1 FROM u WHERE 1 = 1 AND u.id > 2"),
            "F[(1 = 1)](F[(u.id > 2)](S[u]))"
        );
    }

    #[test]
    fn pushed_filters_combine_in_order() {
        assert_eq!(
            shape("SELECT 1 FROM o, u WHERE o.total > 1 AND u.id = o.uid AND o.id < 9"),
            "HJ[o.uid=u.id](F[((o.total > 1) and (o.id < 9))](S[o]),S[u])"
        );
    }

    #[test]
    fn no_from_is_single_row() {
        let (_g, db) = setup();
        let none = db.bind_from(&[]).unwrap();
        assert_eq!(plan_from(none, None).unwrap(), Plan::SingleRow);
        let none = db.bind_from(&[]).unwrap();
        let cond = select("SELECT 1 FROM u WHERE 1 = 1").selection;
        assert_eq!(render(&plan_from(none, cond).unwrap()), "F[(1 = 1)](R)");
    }

    fn planned(db: &Database, sql: &str) -> Result<Planned> {
        plan_select(db, &select(sql))
    }

    /// The sort keys of a planned select (as `output DESC?` text) and its project exprs.
    fn sort_and_project(p: &Plan) -> (Vec<String>, Vec<String>) {
        let mut node = p;
        let mut keys = Vec::new();
        loop {
            match node {
                Plan::Limit { input, .. } | Plan::Distinct { input } => node = input,
                Plan::Sort { input, keys: k } => {
                    keys = k
                        .iter()
                        .map(|(e, d)| {
                            let name = e.to_string().replace('\u{0}', "");
                            if *d { format!("{name} DESC") } else { name }
                        })
                        .collect();
                    node = input;
                }
                Plan::Project { exprs, .. } => {
                    return (keys, exprs.iter().map(|e| e.to_string()).collect());
                }
                other => panic!("unexpected node {other:?}"),
            }
        }
    }

    #[test]
    fn order_by_name_prefers_select_list() {
        let (_g, db) = setup();
        // `id` is ambiguous in FROM (u.id, o.id) but names the selected u.id.
        let p = planned(&db, "SELECT u.id FROM u JOIN o ON o.uid = u.id ORDER BY id").unwrap();
        assert_eq!(p.visible, 1);
        let (keys, exprs) = sort_and_project(&p.plan);
        assert_eq!(keys, ["c0"]);
        assert_eq!(exprs, ["u.id"]);
    }

    #[test]
    fn order_by_resolution() {
        let (_g, db) = setup();
        let shape = |sql: &str| {
            let p = planned(&db, sql).unwrap();
            let (keys, exprs) = sort_and_project(&p.plan);
            (keys, exprs, p.visible)
        };
        // Alias, position, a selected expression, and a hidden one (reused when repeated).
        assert_eq!(
            shape("SELECT name AS n, id FROM u ORDER BY n, 2 DESC, u.id + 1, id + 1, name"),
            (
                vec![
                    "c0".into(),
                    "c1 DESC".into(),
                    "c2".into(),
                    "c2".into(),
                    "c0".into()
                ],
                vec!["u.name".into(), "u.id".into(), "(u.id + 1)".into()],
                2
            )
        );
        // Position after `*` expansion.
        assert_eq!(
            shape("SELECT * FROM o ORDER BY 2").0,
            vec!["c1".to_string()]
        );
        let err = |sql: &str| planned(&db, sql).err().map(|e| e.to_string());
        assert_eq!(
            err("SELECT id FROM u ORDER BY 0").as_deref(),
            Some("ERROR 1054: Unknown column '0' in 'order clause'")
        );
        assert_eq!(
            err("SELECT id FROM u ORDER BY 2").as_deref(),
            Some("ERROR 1054: Unknown column '2' in 'order clause'")
        );
        assert_eq!(
            err("SELECT u.id FROM u JOIN o ON o.uid = u.id ORDER BY total + id").as_deref(),
            Some("ERROR 1052: Column 'id' in order clause is ambiguous")
        );
        assert_eq!(
            err("SELECT * FROM u, o ORDER BY id").as_deref(),
            Some("ERROR 1052: Column 'id' in order clause is ambiguous")
        );
        assert_eq!(
            err("SELECT id FROM u ORDER BY nope").as_deref(),
            Some("ERROR 1054: Unknown column 'nope' in 'order clause'")
        );
        let stem = db.name.clone();
        assert_eq!(
            err("SELECT DISTINCT x.name FROM u x ORDER BY x.ID").unwrap_or_default(),
            format!(
                "ERROR 3065: Expression #1 of ORDER BY clause is not in SELECT list, references \
                 column '{stem}.u.id' which is not in SELECT list; this is incompatible with DISTINCT"
            )
        );
        // A selected expression is fine with DISTINCT, in any spelling.
        assert!(planned(&db, "SELECT DISTINCT name FROM u ORDER BY u.name DESC").is_ok());
        assert!(planned(&db, "SELECT DISTINCT NAME FROM u ORDER BY U.Name").is_ok());
    }

    #[test]
    fn plan_shape_above_project() {
        let (_g, db) = setup();
        let p = planned(&db, "SELECT DISTINCT id FROM u ORDER BY 1 LIMIT 3, 2").unwrap();
        let Plan::Limit {
            input,
            count,
            offset,
        } = p.plan
        else {
            panic!("expected Limit on top");
        };
        assert_eq!((count, offset), (2, 3));
        let Plan::Sort { input, .. } = *input else {
            panic!("expected Sort under Limit");
        };
        assert!(matches!(*input, Plan::Distinct { .. }));
        let p = planned(&db, "SELECT id FROM u").unwrap();
        assert!(matches!(p.plan, Plan::Project { .. }));
    }

    #[test]
    fn scopes() {
        let (_g, db) = setup();
        let p = plan(&db, "SELECT 1 FROM u JOIN o ON o.uid = u.id");
        let cols: Vec<String> = p
            .scope()
            .columns
            .iter()
            .map(|c| format!("{}.{}", c.table.as_deref().unwrap_or(""), c.name))
            .collect();
        assert_eq!(cols, ["u.id", "u.name", "o.id", "o.uid", "o.total"]);
        let agg = Plan::Aggregate {
            input: Box::new(p),
            group: vec![Expr::Literal(rustql_sql::Literal::Int(1))],
            aggs: vec![],
        };
        let proj = Plan::Project {
            input: Box::new(agg.clone()),
            exprs: vec![Expr::Literal(rustql_sql::Literal::Int(1)); 2],
        };
        let names =
            |p: &Plan| -> Vec<String> { p.scope().columns.into_iter().map(|c| c.name).collect() };
        assert_eq!(names(&agg), ["\u{0}g0"]);
        assert_eq!(names(&proj), ["\u{0}c0", "\u{0}c1"]);
        // Distinct, Sort and Limit pass their input's columns through.
        let top = Plan::Limit {
            input: Box::new(Plan::Sort {
                input: Box::new(Plan::Distinct {
                    input: Box::new(proj.clone()),
                }),
                keys: vec![],
            }),
            count: 1,
            offset: 0,
        };
        assert_eq!(top.scope(), proj.scope());
    }
}
