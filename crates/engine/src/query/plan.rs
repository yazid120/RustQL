//! The planner: turns a bound `SELECT` into a tree of plan nodes, pushing filters down
//! to the tables they use, choosing a join method per join, and placing aggregation.

use std::sync::Arc;

use rustql_sql::{BinaryOp, DataType, Expr, JoinKind, Literal, Select, SelectItem};

use crate::catalog::TableDef;
use crate::coltype::{ColumnType, Outside, expr_type_in};
use crate::database::Shared;
use crate::error::{Error, Result};
use crate::eval::{Frame, Lookup, Scope, ScopeChain, ScopeColumn, WHERE_CLAUSE};
use crate::functions::{annotate, resolve, typed, typed_parts};
use crate::query::access::{JoinLookup, choose_access, join_lookup};
use crate::query::aggregate::{contains_aggregate, map_expr};
use crate::query::bind::{BoundFrom, BoundTable, DerivedTable, expand_items_in, qualify_in};
use crate::query::cost::{Estimator, scope_tables};
use crate::query::join_order::order_tables;
use crate::query::subquery::{
    FIRST_ID, OuterRef, SubqueryPlan, attach, check_outer_aggregates, number_subqueries,
    placeholder_id, plan_subqueries, sources, subquery_ids,
};
use crate::value::Value;

/// The index an `IndexScan` reads.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) enum IndexChoice {
    /// The table tree itself, keyed by the primary key.
    Primary,
    /// `TableDef::indexes[i]`.
    Secondary(usize),
}

impl IndexChoice {
    /// The column positions of the chosen index, in key order.
    pub(crate) fn columns(self, table: &TableDef) -> Option<&[usize]> {
        match self {
            IndexChoice::Primary => Some(&table.primary_key),
            IndexChoice::Secondary(i) => table.indexes.get(i).map(|x| x.columns.as_slice()),
        }
    }

    /// `PRIMARY` or the index name.
    pub(crate) fn name(self, table: &TableDef) -> Option<&str> {
        match self {
            IndexChoice::Primary => Some("PRIMARY"),
            IndexChoice::Secondary(i) => table.indexes.get(i).map(|x| x.name.as_str()),
        }
    }

    /// Whether equal values on all of the index's columns find at most one row.
    pub(crate) fn unique(self, table: &TableDef) -> bool {
        match self {
            IndexChoice::Primary => true,
            IndexChoice::Secondary(i) => table.indexes.get(i).is_some_and(|x| x.unique),
        }
    }
}

/// One end of an index range on the column after the equality prefix.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Bound1 {
    pub value: Value,
    pub inclusive: bool,
}

/// A node of a query plan. Plain data, so `EXPLAIN` can print it without running it.
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum Plan {
    /// One empty row, for `SELECT` without `FROM`.
    SingleRow,
    /// The rows of derived table `id` (its number, as a subquery's), read
    /// under `label` (its alias). Its query (`planned`) is materialized
    /// once per statement, as it is planned (`Estimator::materialize`); the
    /// scan reads those rows, the visible columns only.
    Derived {
        id: usize,
        label: String,
        planned: Arc<Planned>,
    },
    TableScan {
        table: Arc<TableDef>,
        label: String,
    },
    /// Rows of one table found through an index: the leading index columns equal
    /// `eq` (values already converted to the column types), the next column within
    /// the optional bounds. `single_row` marks a lookup that finds at most one row.
    IndexScan {
        table: Arc<TableDef>,
        label: String,
        index: IndexChoice,
        single_row: bool,
        /// `(column name as defined, value)` per leading index column.
        eq: Vec<(String, Value)>,
        lower: Option<Bound1>,
        upper: Option<Bound1>,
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
    /// For each left row, the rows of `table` whose leading `index` columns equal
    /// `keys` (left-input exprs, one per leading index column) evaluated on it, kept
    /// when they pass `right_filter` (over the table's row) and `cond` (over the
    /// joined row).
    IndexNestedLoopJoin {
        left: Box<Plan>,
        table: Arc<TableDef>,
        label: String,
        index: IndexChoice,
        keys: Vec<Expr>,
        right_filter: Option<Expr>,
        kind: JoinKind,
        cond: Option<Expr>,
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
        db: None,
        table: None,
        name: format!("\u{0}{prefix}{n}"),
        bound: None,
    }
}

/// The columns of a row of `table` read under `label`.
pub(crate) fn table_scope(table: &TableDef, label: &str) -> Scope {
    let names: Vec<String> = table.columns.iter().map(|c| c.name.clone()).collect();
    Scope::single(Some(label), &names)
}

impl Plan {
    /// The columns of this node's output rows, in order.
    pub(crate) fn scope(&self) -> Scope {
        match self {
            Plan::SingleRow => Scope::default(),
            Plan::Derived { label, planned, .. } => Scope::single(
                Some(label),
                planned.headers.get(..planned.visible).unwrap_or_default(),
            ),
            Plan::TableScan { table, label } | Plan::IndexScan { table, label, .. } => {
                table_scope(table, label)
            }
            Plan::Filter { input, .. }
            | Plan::Distinct { input }
            | Plan::Sort { input, .. }
            | Plan::Limit { input, .. } => input.scope(),
            Plan::NestedLoopJoin { left, right, .. } | Plan::HashJoin { left, right, .. } => {
                left.scope().concat(&right.scope())
            }
            Plan::IndexNestedLoopJoin {
                left, table, label, ..
            } => left.scope().concat(&table_scope(table, label)),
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
        Expr::Literal(_) | Expr::SysVar { .. } => {}
        Expr::Column { table, name, .. } => out.push((table, name)),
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
        // A subquery's own columns are its scope's; the sources of its
        // parameters are this query's.
        Expr::Subquery(s) | Expr::Exists { select: s, .. } => {
            for x in sources(s) {
                collect_columns(x, out);
            }
        }
        Expr::InSubquery { expr, select, .. } | Expr::Quantified { expr, select, .. } => {
            collect_columns(expr, out);
            for x in sources(select) {
                collect_columns(x, out);
            }
        }
        Expr::Function { args, .. } => {
            for x in args {
                collect_columns(x, out);
            }
        }
        Expr::Case {
            operand,
            whens,
            else_,
        } => {
            if let Some(o) = operand {
                collect_columns(o, out);
            }
            for (w, t) in whens {
                collect_columns(w, out);
                collect_columns(t, out);
            }
            if let Some(e) = else_ {
                collect_columns(e, out);
            }
        }
        Expr::Cast { expr, .. }
        | Expr::Interval { value: expr, .. }
        | Expr::Extract { expr, .. } => collect_columns(expr, out),
        Expr::Trim { remove, expr, .. } => {
            if let Some(r) = remove {
                collect_columns(r, out);
            }
            collect_columns(expr, out);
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

/// Type families within which a value converts exactly to any column type of the
/// family (up to range), so an index lookup finds exactly what `=` matches.
#[derive(PartialEq)]
enum Family {
    Integer,
    Double,
    Text,
    Temporal,
}

fn family_of(ty: &DataType) -> Family {
    match ty {
        DataType::TinyInt | DataType::Boolean | DataType::Int | DataType::BigInt => Family::Integer,
        DataType::Double => Family::Double,
        DataType::Varchar(_) | DataType::Text => Family::Text,
        DataType::Date | DataType::DateTime => Family::Temporal,
    }
}

/// The type of a qualified column reference, if it names a column of a bound table
/// (a derived table's: the type its query's output certainly has, if known).
fn column_type<'a>(e: &Expr, tables: &'a [BoundTable]) -> Option<&'a DataType> {
    let Expr::Column {
        table: Some(label),
        name,
        ..
    } = e
    else {
        return None;
    };
    let t = tables.iter().find(|t| &t.label == label)?;
    let i = t.def.column_index(name)?;
    match &t.derived {
        Some(d) => d.planned.types.get(i)?.ty.as_ref(),
        None => Some(&t.def.columns.get(i)?.ty),
    }
}

/// The class of a qualified column reference, if it names a column of a bound table.
fn column_class(e: &Expr, tables: &[BoundTable]) -> Option<Class> {
    column_type(e, tables).map(class_of)
}

/// Whether hash key `(l, r)` may drive an index lookup on `r`: both column types
/// are known and of the same family, so the lookup never changes results (a mixed
/// integer/DOUBLE key would miss integral values beyond 2^53 that `=` matches).
fn lookup_key(l: &Expr, r: &Expr, tables: &[BoundTable]) -> bool {
    match (column_type(l, tables), column_type(r, tables)) {
        (Some(a), Some(b)) => family_of(a) == family_of(b),
        _ => false,
    }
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

/// If `e` is `l = r` with plain same-class columns, one from the left input (the
/// tables `in_left` marks, by `FROM` position) and one from the right input (table
/// `right`), the `(left, right)` key.
fn hash_key(
    e: &Expr,
    in_left: &[bool],
    right: usize,
    tables: &[BoundTable],
) -> Option<(Expr, Expr)> {
    let Expr::Binary {
        op: BinaryOp::Eq,
        left: a,
        right: b,
    } = e
    else {
        return None;
    };
    let index = |c: &Expr| {
        let label = column_label(c)?;
        tables.iter().position(|t| t.label == label)
    };
    let is_left = |i: usize| in_left.get(i).copied().unwrap_or(false);
    let (ai, bi) = (index(a)?, index(b)?);
    let (l, r) = if is_left(ai) && bi == right {
        (a, b)
    } else if is_left(bi) && ai == right {
        (b, a)
    } else {
        return None;
    };
    let same = match (column_class(l, tables), column_class(r, tables)) {
        (Some(x), Some(y)) => x == y,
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
pub(crate) fn filtered(input: Plan, conds: Vec<Expr>) -> Plan {
    match and_all(conds) {
        Some(cond) => Plan::Filter {
            input: Box::new(input),
            cond,
        },
        None => input,
    }
}

/// The scan of table `t` with its pushed conjuncts: the chosen access path under a
/// `Filter` of the conjuncts it does not enforce. A derived table has no index: its
/// scan, under all of them.
fn access(est: &Estimator, t: &BoundTable, conds: Vec<Expr>) -> Plan {
    if let Some(scan) = derived_scan(t) {
        return filtered(scan, conds);
    }
    let (scan, rest) = choose_access(est, t, conds);
    filtered(scan, rest)
}

/// The scan of `t` when it is a derived table.
fn derived_scan(t: &BoundTable) -> Option<Plan> {
    let d = t.derived.as_ref()?;
    Some(Plan::Derived {
        id: d.id,
        label: t.label.clone(),
        planned: Arc::clone(&d.planned),
    })
}

/// Whether `cost` is cheaper than `best` by more than a relative 1e-9 (so equal
/// costs computed in a different order count as ties).
pub(crate) fn cheaper(cost: f64, best: f64) -> bool {
    cost < best - best.abs() * 1e-9
}

/// The join of `left` with table `t` (`pushed` being `t`'s own conjuncts), given the
/// join's conjuncts each with its hash key, if any.
///
/// The candidates: an index nested-loop join when hash keys cover a leading prefix of
/// an index of `t` (only keys whose two columns share a type family, `lookup_key`,
/// can drive the lookup), and 3a's choice over `t`'s access path: a hash join when
/// there are hash keys, else a nested-loop join. Without statistics on any table of
/// the join, the rule: the index nested-loop join unless `t`'s own conjuncts already
/// give it a single-row lookup. With statistics, the cheaper estimate; ties keep the
/// rule's choice. A derived table has no index: a hash join or a nested-loop join over
/// its scan.
fn join_plan(
    est: &Estimator,
    left: Plan,
    t: &BoundTable,
    tables: &[BoundTable],
    pushed: Vec<Expr>,
    kind: JoinKind,
    classified: Vec<(Expr, Option<(Expr, Expr)>)>,
) -> Plan {
    if let Some(scan) = derived_scan(t) {
        return scan_join(left, filtered(scan, pushed), kind, classified);
    }
    let costed = est.has_stats(&t.def) || scope_tables(&left).iter().any(|(_, d)| est.has_stats(d));
    let (scan, rest) = choose_access(est, t, pushed.clone());
    let single = matches!(
        scan,
        Plan::IndexScan {
            single_row: true,
            ..
        }
    );
    let rights: Vec<Option<&Expr>> = classified
        .iter()
        .map(|(_, k)| match k {
            Some((l, r)) if lookup_key(l, r, tables) => Some(r),
            _ => None,
        })
        .collect();
    let Some(lookup) = join_lookup(t, &rights) else {
        return scan_join(left, filtered(scan, rest), kind, classified);
    };
    if !costed {
        return if single {
            scan_join(left, filtered(scan, rest), kind, classified)
        } else {
            index_join(left, t, &lookup, pushed, kind, classified)
        };
    }
    let by_index = index_join(left.clone(), t, &lookup, pushed, kind, classified.clone());
    let by_scan = scan_join(left, filtered(scan, rest), kind, classified);
    let (index_cost, scan_cost) = (est.estimate(&by_index).cost, est.estimate(&by_scan).cost);
    let index_wins = if single {
        cheaper(index_cost, scan_cost)
    } else {
        !cheaper(scan_cost, index_cost)
    };
    if index_wins { by_index } else { by_scan }
}

/// The index nested-loop join of `left` with `t` through `lookup`: the conjuncts
/// `lookup` uses are its keys, the others its condition.
fn index_join(
    left: Plan,
    t: &BoundTable,
    lookup: &JoinLookup,
    pushed: Vec<Expr>,
    kind: JoinKind,
    classified: Vec<(Expr, Option<(Expr, Expr)>)>,
) -> Plan {
    // `lookup.keys` index `classified`, one per leading index column.
    let keys = lookup
        .keys
        .iter()
        .filter_map(|&i| match classified.get(i) {
            Some((_, Some((l, _)))) => Some(l.clone()),
            _ => None,
        })
        .collect();
    let cond = classified
        .into_iter()
        .enumerate()
        .filter_map(|(i, (c, _))| (!lookup.keys.contains(&i)).then_some(c))
        .collect();
    Plan::IndexNestedLoopJoin {
        left: Box::new(left),
        table: t.def.clone(),
        label: t.label.clone(),
        index: lookup.index,
        keys,
        right_filter: and_all(pushed),
        kind,
        cond: and_all(cond),
    }
}

/// The join of `left` with `right` (the right table's access path): a hash join on
/// the hash keys, the other conjuncts its residual; a nested-loop join without keys.
fn scan_join(
    left: Plan,
    right: Plan,
    kind: JoinKind,
    classified: Vec<(Expr, Option<(Expr, Expr)>)>,
) -> Plan {
    let (left, right) = (Box::new(left), Box::new(right));
    let mut keys = Vec::new();
    let mut residual = Vec::new();
    for (c, k) in classified {
        match k {
            Some(k) => keys.push(k),
            None => residual.push(c),
        }
    }
    if keys.is_empty() {
        Plan::NestedLoopJoin {
            left,
            right,
            kind,
            cond: and_all(residual),
        }
    } else {
        Plan::HashJoin {
            left,
            right,
            kind,
            keys,
            residual: and_all(residual),
        }
    }
}

/// The tables of a `FROM` and its conjuncts, apart from any join order: what a
/// left-deep plan is built from, in `FROM` order or another (`order_tables`).
///
/// `WHERE` conjuncts and inner/cross `ON` conjuncts are pooled; a left join keeps its
/// own `ON` conjuncts. Placement, for an order: a pooled conjunct goes where the last
/// of its tables joins: onto that table's scan when it uses that table alone (unless
/// it is the right side of a left join, or the first table), else onto that join
/// (above it, as a `Filter`, when that join is a left join); constant ones on top. A
/// left join's right-table-only `ON` conjuncts go onto the right input, the rest stay
/// its condition. Every conjunct is placed exactly once, whatever the order.
pub(crate) struct JoinGraph {
    /// `FROM` order.
    tables: Vec<BoundTable>,
    /// `left[i]`: `tables[i]` is the right table of a left join.
    left: Vec<bool>,
    /// Pooled conjuncts, each with the `FROM` positions of the tables it uses
    /// (none: a constant one).
    pool: Vec<(Expr, Vec<usize>)>,
    /// `left_on[i]`: the `ON` conjuncts of `tables[i]`'s left join, each marked
    /// when it uses that table alone.
    left_on: Vec<Vec<(Expr, bool)>>,
}

impl JoinGraph {
    /// Splits `from` and an already-qualified `WHERE` into tables and conjuncts.
    pub(crate) fn new(from: BoundFrom, selection: Option<Expr>) -> Result<JoinGraph> {
        let BoundFrom { tables, joins, .. } = from;
        if tables.len() != joins.len() + 1 && !(tables.is_empty() && joins.is_empty()) {
            return Err(invariant("join count does not match table count"));
        }
        let n = tables.len();
        let index_of = |label: &str| tables.iter().position(|t| t.label == label);
        let mut left = vec![false; n];
        let mut left_on: Vec<Vec<(Expr, bool)>> = vec![Vec::new(); n];
        let mut pooled: Vec<Expr> = selection.map(split_and).unwrap_or_default();
        for (j, join) in joins.into_iter().enumerate() {
            let on = join.on.map(split_and).unwrap_or_default();
            if join.kind != JoinKind::Left {
                pooled.extend(on);
                continue;
            }
            let t = j + 1;
            *left
                .get_mut(t)
                .ok_or_else(|| invariant("left join slot missing"))? = true;
            for c in on {
                let indexes = tables_of(&c)
                    .iter()
                    .map(|l| index_of(l).filter(|&i| i <= t))
                    .collect::<Option<Vec<usize>>>()
                    .ok_or_else(|| invariant("ON uses a table it cannot see"))?;
                let right_only = indexes == [t];
                left_on
                    .get_mut(t)
                    .ok_or_else(|| invariant("left join slot missing"))?
                    .push((c, right_only));
            }
        }
        let pool = pooled
            .into_iter()
            .map(|c| {
                let indexes = tables_of(&c)
                    .iter()
                    .map(|l| index_of(l))
                    .collect::<Option<Vec<usize>>>()
                    .ok_or_else(|| invariant("condition uses a table outside FROM"))?;
                Ok((c, indexes))
            })
            .collect::<Result<Vec<_>>>()?;
        Ok(JoinGraph {
            tables,
            left,
            pool,
            left_on,
        })
    }

    /// The number of tables.
    pub(crate) fn len(&self) -> usize {
        self.tables.len()
    }

    /// Whether `tables[i]` is the right table of a left join.
    pub(crate) fn is_left(&self, i: usize) -> bool {
        self.left.get(i).copied().unwrap_or(false)
    }

    /// Whether any table has statistics.
    pub(crate) fn has_stats(&self, est: &Estimator) -> bool {
        self.tables.iter().any(|t| est.has_stats(&t.def))
    }

    /// Joins table `t` onto `left`, the plan of the tables `in_prefix` marks (by
    /// `FROM` position), placing the conjuncts whose last table is `t`; with no
    /// `left`, the access path of `t` alone. Constant conjuncts are left out.
    pub(crate) fn extend(
        &self,
        est: &Estimator,
        left: Option<Plan>,
        in_prefix: &[bool],
        t: usize,
    ) -> Result<Plan> {
        let table = self
            .tables
            .get(t)
            .ok_or_else(|| invariant("join of a table outside FROM"))?;
        let is_left = self.is_left(t);
        if is_left && left.is_none() {
            return Err(invariant("left join without a left input"));
        }
        let seen = |i: usize| i == t || in_prefix.get(i).copied().unwrap_or(false);
        // Conjuncts onto `t`'s scan, of the join, and in a `Filter` above it.
        let (mut scan, mut join, mut above) = (Vec::new(), Vec::new(), Vec::new());
        for (c, right_only) in self.left_on.get(t).into_iter().flatten() {
            if *right_only {
                scan.push(c.clone());
            } else {
                join.push(c.clone());
            }
        }
        for (c, uses) in &self.pool {
            if !uses.contains(&t) || !uses.iter().all(|&i| seen(i)) {
                continue;
            }
            let slot = if left.is_none() || (uses.len() == 1 && !is_left) {
                &mut scan
            } else if is_left {
                &mut above
            } else {
                &mut join
            };
            slot.push(c.clone());
        }
        let Some(left) = left else {
            return Ok(access(est, table, scan));
        };
        // Each conjunct with its hash key, if it is one.
        let classified = join
            .into_iter()
            .map(|c| {
                let k = hash_key(&c, in_prefix, t, &self.tables);
                (c, k)
            })
            .collect();
        let kind = if is_left {
            JoinKind::Left
        } else {
            JoinKind::Inner
        };
        let plan = join_plan(est, left, table, &self.tables, scan, kind, classified);
        Ok(filtered(plan, above))
    }

    /// The left-deep plan joining the tables in `order` (a permutation of the
    /// `FROM` positions), every conjunct placed, the constant ones on top.
    pub(crate) fn plan(&self, est: &Estimator, order: &[usize]) -> Result<Plan> {
        let mut in_prefix = vec![false; self.len()];
        if order.len() != self.len() {
            return Err(invariant("join order is no permutation"));
        }
        let mut plan = None;
        for &t in order {
            if in_prefix.get(t) != Some(&false) {
                return Err(invariant("join order is no permutation"));
            }
            plan = Some(self.extend(est, plan, &in_prefix, t)?);
            if let Some(seen) = in_prefix.get_mut(t) {
                *seen = true;
            }
        }
        let top = self
            .pool
            .iter()
            .filter(|(_, uses)| uses.is_empty())
            .map(|(c, _)| c.clone())
            .collect();
        Ok(filtered(plan.unwrap_or(Plan::SingleRow), top))
    }
}

/// Builds the join and filter tree for `FROM` and an already-qualified `WHERE`.
///
/// Left-deep, in the order `order_tables` picks: `FROM` order when no table has
/// statistics. Conjuncts are placed as `JoinGraph` describes; each table's access
/// path is chosen by `choose_access` and each join's method by `join_plan`, through
/// `est`. The output columns of a reordered plan come in another order, but every
/// expression above it names its columns by table label, so results and headers do
/// not change.
pub(crate) fn plan_from(est: &Estimator, from: BoundFrom, selection: Option<Expr>) -> Result<Plan> {
    let graph = JoinGraph::new(from, selection)?;
    let order = order_tables(est, &graph)?;
    graph.plan(est, &order)
}

/// A planned `SELECT`: the plan, the column headers, how many leading columns of each
/// output row are the select list (the rest are hidden helper columns), the types of
/// those visible columns as far as the plan knows them (see `coltype::expr_type_in`), and
/// the plans of the subqueries its expressions use directly, in text order (each with
/// its own nested ones; see `query::subquery`).
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Planned {
    pub plan: Plan,
    pub headers: Vec<String>,
    pub visible: usize,
    pub types: Vec<ColumnType>,
    pub subqueries: Vec<SubqueryPlan>,
    /// The level's own lock clause (`FOR UPDATE`, `FOR SHARE`): it locks the
    /// tables of this level's `FROM` only (see `query::Locks`).
    pub lock: Option<rustql_sql::LockClause>,
}

const ORDER_CLAUSE: &str = "order clause";
const GROUP_CLAUSE: &str = "group statement";
const HAVING_CLAUSE: &str = "having clause";

fn group_misuse() -> Error {
    Error::sql(1111, "Invalid use of group function")
}

/// One output column of the select list.
struct Output {
    expr: Expr,
    header: String,
    /// The item's alias, if it has one.
    alias: Option<String>,
    /// The unqualified name an `ORDER BY` item may use for it: its alias, else the
    /// column name of a plain column.
    order_name: Option<String>,
}

impl Output {
    fn has_alias(&self, name: &str) -> bool {
        self.alias
            .as_deref()
            .is_some_and(|a| a.eq_ignore_ascii_case(name))
    }
}

/// Expands the select list item by item, remembering which name each output answers to.
fn select_outputs(
    items: &[SelectItem],
    from: &BoundFrom,
    names: ScopeChain<'_>,
) -> Result<Vec<Output>> {
    let mut out = Vec::new();
    for item in items {
        let alias = match item {
            SelectItem::Expr { alias, .. } => alias.clone(),
            SelectItem::Wildcard { .. } => None,
        };
        for (expr, header) in expand_items_in(std::slice::from_ref(item), from, names)? {
            let order_name = alias.clone().or_else(|| match &expr {
                Expr::Column { name, .. } => Some(name.clone()),
                _ => None,
            });
            out.push(Output {
                expr,
                header,
                alias: alias.clone(),
                order_name,
            });
        }
    }
    Ok(out)
}

/// A reference to synthetic column `<prefix><i>` (see `synthetic`).
fn synthetic_ref(prefix: char, i: usize) -> Expr {
    Expr::Column {
        db: None,
        table: None,
        name: synthetic(prefix, i).name,
    }
}

/// A reference to project output `i`.
fn output_ref(i: usize) -> Expr {
    synthetic_ref('c', i)
}

/// The 0-based index of select-list position `n` (1-based), else 1054 in `clause`.
fn position(n: i64, len: usize, clause: &str) -> Result<usize> {
    usize::try_from(n)
        .ok()
        .and_then(|p| p.checked_sub(1))
        .filter(|&i| i < len)
        .ok_or_else(|| Error::sql(1054, format!("Unknown column '{n}' in '{clause}'")))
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
    names: ScopeChain<'_>,
) -> Result<(usize, bool)> {
    if let Expr::Literal(Literal::Int(n)) = item {
        return Ok((position(*n, outputs.len(), ORDER_CLAUSE)?, false));
    }
    if let Expr::Column {
        table: None, name, ..
    } = item
    {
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
    let q = qualify_in(item, scope, names, ORDER_CLAUSE)?;
    if let Some(i) = exprs.iter().position(|e| *e == q) {
        return Ok((i, i >= outputs.len()));
    }
    exprs.push(q);
    Ok((exprs.len() - 1, true))
}

/// Resolves one `GROUP BY` item: a 1-based select-list position; a bare name that is a
/// `FROM` column, else a select alias; else an expression over the `FROM` scope. An
/// aggregate in the result is 1056.
fn group_key(
    item: &Expr,
    outputs: &[Output],
    scope: &Scope,
    names: ScopeChain<'_>,
) -> Result<Expr> {
    let alias = match item {
        Expr::Column {
            table: None, name, ..
        } if scope.lookup(None, name) == Lookup::Missing => {
            outputs.iter().find(|o| o.has_alias(name))
        }
        _ => None,
    };
    let e = if let Expr::Literal(Literal::Int(n)) = item {
        let i = position(*n, outputs.len(), GROUP_CLAUSE)?;
        outputs
            .get(i)
            .map(|o| o.expr.clone())
            .ok_or_else(|| invariant("group position out of range"))?
    } else if let Some(o) = alias {
        o.expr.clone()
    } else {
        qualify_in(item, scope, names, GROUP_CLAUSE)?
    };
    if contains_aggregate(&e) {
        return Err(Error::sql(1056, format!("Can't group on '{e}'")));
    }
    Ok(e)
}

/// Qualifies `HAVING` over the `FROM` scope, replacing each bare name that is a select
/// alias by that item's (qualified) expression. As in MySQL, a name that is both an
/// alias and a `FROM` column used as a `GROUP BY` key (`group`, qualified) means the
/// column. Aggregate arguments see only `FROM`.
fn resolve_having(
    e: &Expr,
    outputs: &[Output],
    group: &[Expr],
    scope: &Scope,
    names: ScopeChain<'_>,
) -> Result<Expr> {
    map_expr(e, &mut |x| match x {
        Expr::Column {
            table: None, name, ..
        } => match outputs.iter().find(|o| o.has_alias(name)) {
            Some(o) => {
                if matches!(scope.lookup(None, name), Lookup::Found(_)) {
                    let column = qualify_in(x, scope, names, HAVING_CLAUSE)?;
                    if group.contains(&column) {
                        return Ok(Some(column));
                    }
                }
                Ok(Some(o.expr.clone()))
            }
            None => qualify_in(x, scope, names, HAVING_CLAUSE).map(Some),
        },
        Expr::Column { .. } | Expr::Aggregate { .. } => {
            qualify_in(x, scope, names, HAVING_CLAUSE).map(Some)
        }
        // A function's arguments are resolved as `HAVING` itself is; a
        // typed node (already resolved) keeps its type.
        Expr::Function { name, args } => match typed_parts(x) {
            Some((inner, ty)) => {
                resolve_having(inner, outputs, group, scope, names).map(|q| Some(typed(q, &ty)))
            }
            // The name in its canonical spelling, so equal calls compare equal.
            None => {
                let def = resolve(name, args.len())?;
                let args = args
                    .iter()
                    .map(|a| resolve_having(a, outputs, group, scope, names))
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

/// 1111 if an aggregate call in `e` has an aggregate inside its argument.
fn check_nesting(e: &Expr) -> Result<()> {
    map_expr(e, &mut |x| match x {
        Expr::Aggregate { arg: Some(a), .. } if contains_aggregate(a) => Err(group_misuse()),
        Expr::Aggregate { .. } => Ok(Some(x.clone())),
        _ => Ok(None),
    })
    .map(drop)
}

/// Rewrites `e` over an `Aggregate` node's output: a subexpression equal to group key
/// `i` becomes `\0g<i>`, an aggregate call `\0a<i>` (added to `aggs` when new).
fn rewrite(e: &Expr, group: &[Expr], aggs: &mut Vec<Expr>) -> Result<Expr> {
    map_expr(e, &mut |x| {
        if let Some(i) = group.iter().position(|g| g == x) {
            return Ok(Some(synthetic_ref('g', i)));
        }
        if matches!(x, Expr::Aggregate { .. }) {
            let i = match aggs.iter().position(|a| a == x) {
                Some(i) => i,
                None => {
                    aggs.push(x.clone());
                    aggs.len() - 1
                }
            };
            return Ok(Some(synthetic_ref('a', i)));
        }
        Ok(None)
    })
}

/// `<db>.<table>.<col>` for a qualified column, `<table>` being the real table name
/// and `<db>` its database (`db`, the own one, unless it is another's); `<alias>.<col>`
/// for a derived table's, which has no database.
fn column_text(db: &Shared, label: &Option<String>, name: &str, tables: &[BoundTable]) -> String {
    let t = tables.iter().find(|t| Some(&t.label) == label.as_ref());
    if let Some(t) = t.filter(|t| t.derived.is_some()) {
        return format!("{}.{name}", t.label);
    }
    let table = match t {
        Some(t) => t.def.name.as_str(),
        None => label.as_deref().unwrap_or_default(),
    };
    let home = t
        .and_then(|t| t.def.other_db.as_deref())
        .unwrap_or(&db.name);
    format!("{home}.{table}.{name}")
}

/// MySQL's error for hidden `ORDER BY` item `n` (1-based) of a `DISTINCT` query: 3066 if
/// `e` contains an aggregate, else 3065 naming the first column of `e` that is not itself
/// a selected expression (`selected`); `None` when there is none.
fn not_in_distinct(
    db: &Shared,
    n: usize,
    e: &Expr,
    selected: &[Expr],
    tables: &[BoundTable],
) -> Option<Error> {
    if contains_aggregate(e) {
        return Some(Error::sql(
            3066,
            format!(
                "Expression #{n} of ORDER BY clause is not in SELECT list, contains aggregate \
                 function; this is incompatible with DISTINCT"
            ),
        ));
    }
    let (label, name) = columns_of(e).into_iter().find(|(label, name)| {
        !selected.iter().any(
            |s| matches!(s, Expr::Column { table, name: sn, .. } if table == *label && sn == name),
        )
    })?;
    Some(Error::sql(
        3065,
        format!(
            "Expression #{n} of ORDER BY clause is not in SELECT list, references column \
             '{}' which is not in SELECT list; this is incompatible with DISTINCT",
            column_text(db, label, name, tables)
        ),
    ))
}

/// The `ONLY_FULL_GROUP_BY` check of an aggregate query's rewritten expressions.
struct GroupCheck<'a> {
    db: &'a Shared,
    tables: &'a [BoundTable],
    grouped: bool,
}

impl GroupCheck<'_> {
    /// Any column left in `e` (outside aggregates and group keys) is 1055 with `GROUP BY`,
    /// else 1140, naming the first such column. `place` is `SELECT list`, `HAVING clause`
    /// or `ORDER BY clause`; `n` is 1-based.
    fn check(&self, e: &Expr, place: &str, n: usize) -> Result<()> {
        let Some((label, name)) = columns_of(e)
            .into_iter()
            .find(|(_, name)| !name.starts_with('\u{0}'))
        else {
            return Ok(());
        };
        let col = column_text(self.db, label, name, self.tables);
        Err(if self.grouped {
            Error::sql(
                1055,
                format!(
                    "Expression #{n} of {place} is not in GROUP BY clause and contains \
                     nonaggregated column '{col}' which is not functionally dependent on \
                     columns in GROUP BY clause; this is incompatible with \
                     sql_mode=only_full_group_by"
                ),
            )
        } else {
            Error::sql(
                1140,
                format!(
                    "In aggregated query without GROUP BY, expression #{n} of {place} \
                     contains nonaggregated column '{col}'; this is incompatible with \
                     sql_mode=only_full_group_by"
                ),
            )
        })
    }
}

/// The parts of a `SELECT` above the `FROM` tree, rewritten over an `Aggregate` node.
struct Grouped {
    aggs: Vec<Expr>,
    having: Option<Expr>,
    exprs: Vec<Expr>,
}

/// Rewrites the project expressions (`visible` select-list outputs, then hidden `ORDER
/// BY` outputs, `hidden_from[k]` being the 1-based `ORDER BY` item of hidden output `k`)
/// and `HAVING` over the aggregate's output, collecting the aggregate calls in select
/// list, `HAVING`, `ORDER BY` order, and checking each for `ONLY_FULL_GROUP_BY`.
fn group_outputs(
    check: &GroupCheck<'_>,
    group: &[Expr],
    exprs: &[Expr],
    visible: usize,
    hidden_from: &[usize],
    having: Option<&Expr>,
) -> Result<Grouped> {
    for e in exprs.iter().chain(having) {
        check_nesting(e)?;
    }
    let (shown, hidden) = exprs.split_at(visible.min(exprs.len()));
    let mut aggs = Vec::new();
    let mut out = Vec::with_capacity(exprs.len());
    for (i, e) in shown.iter().enumerate() {
        let r = rewrite(e, group, &mut aggs)?;
        check.check(&r, "SELECT list", i + 1)?;
        out.push(r);
    }
    let having = match having {
        Some(h) => {
            let r = rewrite(h, group, &mut aggs)?;
            check.check(&r, "HAVING clause", 1)?;
            Some(r)
        }
        None => None,
    };
    for (k, e) in hidden.iter().enumerate() {
        let r = rewrite(e, group, &mut aggs)?;
        let n = hidden_from.get(k).copied().unwrap_or_default();
        check.check(&r, "ORDER BY clause", n)?;
        out.push(r);
    }
    Ok(Grouped {
        aggs,
        having,
        exprs: out,
    })
}

/// Plans a `SELECT`: binds `FROM`, qualifies the select list, `WHERE`, `GROUP BY`,
/// `HAVING` and `ORDER BY` (in that order, so errors come in Milestone 2's order), builds
/// the join tree, then `Aggregate`? → `Filter` (HAVING)? → `Project` → `Distinct`? →
/// `Sort`? → `Limit`?. Sort keys refer to project outputs; `ORDER BY` expressions not in
/// the select list are hidden outputs after it. Without grouping or aggregates, `HAVING`
/// is a `Filter` directly below `Project`. Statistics are read through `est`
/// (one per statement), so the plan agrees with `EXPLAIN`'s estimates.
///
/// Each subquery is planned the same way, as a query of its own over its own scope
/// (`query::subquery`), and numbered `#2`, `#3`, ... in text order. So is each derived
/// table, numbered with them; it sees no enclosing query, and one the outer query reads
/// is materialized as it is planned (`plan_derived`), so it is a leaf with exactly
/// known rows (`Plan::Derived`).
pub(crate) fn plan_select(est: &Estimator, sel: &Select) -> Result<Planned> {
    if !crate::names::scan_select(sel).subqueries {
        return Ok(plan_level(est, sel, None, &[], &[])?.0);
    }
    let (sel, numbered) = number_subqueries(sel)?;
    Ok(plan_level(est, &sel, None, &[], &numbered)?.0)
}

/// `plan_select` of one query level whose subqueries are placeholders (see
/// `number_subqueries`): `numbered` holds the statement's subqueries by number,
/// `id` is the level's own (`None` for the statement), `outer` the enclosing
/// levels, innermost first. A column the level's FROM lacks resolves in them
/// (`ScopeChain`); the level's parameters so made come back with its plan.
pub(crate) fn plan_level(
    est: &Estimator,
    sel: &Select,
    id: Option<usize>,
    outer: &[&Frame],
    numbered: &[Select],
) -> Result<(Planned, Vec<OuterRef>)> {
    let frame = Frame::new(id);
    let levels: Vec<&Frame> = std::iter::once(&frame)
        .chain(outer.iter().copied())
        .collect();
    let planned = plan_in(est, sel, &levels, numbered)?;
    drop(levels);
    Ok((planned, frame.params.into_inner()))
}

/// Plans the derived table the placeholder `placeholder` stands for (see
/// `number_subqueries`) as a query of its own that sees no enclosing query (an outer
/// column in it is 1054), checks its output names are unique (1060, in any case) and,
/// when the outer query reads it, materializes it (`Estimator::materialize`). One
/// inside an expression subquery is materialized on the subquery's first run instead
/// (`exec::build`), so a subquery that never runs never reads it.
fn plan_derived(
    est: &Estimator,
    placeholder: &Select,
    numbered: &[Select],
) -> Result<DerivedTable> {
    let id = placeholder_id(placeholder)
        .ok_or_else(|| invariant("a derived table is no placeholder"))?;
    let inner = id
        .checked_sub(FIRST_ID)
        .and_then(|i| numbered.get(i))
        .ok_or_else(|| invariant("a derived table has no query"))?;
    let (planned, params) = plan_level(est, inner, Some(id), &[], numbered)?;
    if !params.is_empty() {
        return Err(invariant("a derived table reads an enclosing query"));
    }
    let names = planned.headers.get(..planned.visible).unwrap_or_default();
    for (i, name) in names.iter().enumerate() {
        let earlier = names.get(..i).unwrap_or_default();
        if earlier.iter().any(|n| n.eq_ignore_ascii_case(name)) {
            return Err(Error::sql(1060, format!("Duplicate column name '{name}'")));
        }
    }
    let planned = Arc::new(planned);
    if !est.in_subquery() {
        est.materialize(id, &planned)?;
    }
    Ok(DerivedTable { id, planned })
}

/// What typing a level's outputs needs from outside it (`coltype::Outside`):
/// the level's planned subqueries, and the frames of it and its enclosing
/// levels, innermost first, for the columns its parameters read.
struct LevelTypes<'a> {
    levels: &'a [&'a Frame],
    subqueries: &'a [SubqueryPlan],
}

impl Outside for LevelTypes<'_> {
    fn subquery_type(&self, id: usize) -> Option<DataType> {
        let p = self.subqueries.iter().find(|p| p.id == id)?;
        p.planned.types.first()?.ty.clone()
    }

    /// The parameter's source is the column of the level just outside, or
    /// that level's own parameter for it.
    fn param_type(&self, id: usize, j: usize) -> Option<DataType> {
        let k = self.levels.iter().position(|f| f.id == Some(id))?;
        let source = self.levels.get(k)?.params.borrow().get(j)?.source.clone();
        let tables = self.levels.get(k + 1)?.tables.borrow();
        expr_type_in(&source, &tables, self).ty
    }
}

/// `plan_level` of the first level of `levels`.
fn plan_in(
    est: &Estimator,
    sel: &Select,
    levels: &[&Frame],
    numbered: &[Select],
) -> Result<Planned> {
    let names = ScopeChain::new(levels);
    let dbs = est.databases();
    let db = dbs.local;
    let mut derived = |placeholder: &Select| plan_derived(est, placeholder, numbered);
    let mut from = dbs.bind_from_in(&sel.from, names, &mut derived)?;
    // Kept for this level's subqueries, if the statement has any.
    if !numbered.is_empty()
        && let Some(own) = levels.first()
    {
        own.scope.replace(Some(from.scope.clone()));
        own.tables.replace(from.tables.clone());
    }
    let outputs = select_outputs(&sel.items, &from, names)?;
    let selection = sel
        .selection
        .as_ref()
        .map(|c| qualify_in(c, &from.scope, names, WHERE_CLAUSE))
        .transpose()?;
    let ons = from.joins.iter().filter_map(|j| j.on.as_ref());
    if names.has_outer() {
        check_outer_aggregates(selection.iter().chain(ons.clone()))?;
    }
    if selection.iter().chain(ons).any(contains_aggregate) {
        return Err(group_misuse());
    }
    let group = sel
        .group_by
        .iter()
        .map(|g| group_key(g, &outputs, &from.scope, names))
        .collect::<Result<Vec<_>>>()?;
    let having = sel
        .having
        .as_ref()
        .map(|h| resolve_having(h, &outputs, &group, &from.scope, names))
        .transpose()?;
    let visible = outputs.len();
    let mut exprs: Vec<Expr> = outputs.iter().map(|o| o.expr.clone()).collect();
    let mut keys = Vec::with_capacity(sel.order_by.len());
    // The 1-based ORDER BY item that added each hidden output.
    let mut hidden_from: Vec<usize> = Vec::new();
    for (n, item) in sel.order_by.iter().enumerate() {
        let (i, hidden) = order_target(&item.expr, &outputs, &mut exprs, &from.scope, names)?;
        if hidden && i.checked_sub(visible) == Some(hidden_from.len()) {
            hidden_from.push(n + 1);
        }
        if hidden && sel.distinct {
            let e = exprs
                .get(i)
                .ok_or_else(|| invariant("hidden key missing"))?;
            let selected = exprs.get(..visible).unwrap_or_default();
            if let Some(err) = not_in_distinct(db, n + 1, e, selected, &from.tables) {
                return Err(err);
            }
        }
        keys.push((output_ref(i), item.desc));
    }
    let headers = outputs.into_iter().map(|o| o.header).collect();
    if names.has_outer() {
        check_outer_aggregates(exprs.iter().chain(having.as_ref()))?;
    }
    // This level's subqueries, planned inside this level; the placeholders
    // of the correlated ones then carry their parameters' sources, so
    // grouping below rewrites (and checks) them as this level's columns.
    let subqueries = if numbered.is_empty() {
        Vec::new()
    } else {
        // A subquery in an `ON` sees only the tables that `ON` sees.
        let narrowed: Vec<(usize, &Scope)> = from
            .joins
            .iter()
            .filter_map(|j| Some((j.on.as_ref()?, j.on_scope.as_ref()?)))
            .flat_map(|(on, scope)| subquery_ids(on).into_iter().map(move |id| (id, scope)))
            .collect();
        plan_subqueries(est, sel, levels, numbered, &narrowed)?
    };
    let (selection, group, having, exprs) = if subqueries.iter().any(|p| p.correlated) {
        for j in &mut from.joins {
            if let Some(on) = &j.on {
                j.on = Some(attach(on, &subqueries)?);
            }
        }
        let all = |v: Vec<Expr>| -> Result<Vec<Expr>> {
            v.iter().map(|e| attach(e, &subqueries)).collect()
        };
        let one = |e: Option<Expr>| e.map(|e| attach(&e, &subqueries)).transpose();
        (one(selection)?, all(group)?, one(having)?, all(exprs)?)
    } else {
        (selection, group, having, exprs)
    };
    let outside = LevelTypes {
        levels,
        subqueries: &subqueries,
    };
    // Each function call and CASE wrapped in its result type, which its
    // values are converted to (see `functions`).
    let typed = |e: &Expr| annotate(e, &from.tables, &outside);
    let selection = selection.as_ref().map(typed);
    for j in &mut from.joins {
        j.on = j.on.as_ref().map(typed);
    }
    let group: Vec<Expr> = group.iter().map(typed).collect();
    let having = having.as_ref().map(typed);
    let exprs: Vec<Expr> = exprs.iter().map(typed).collect();
    let types = exprs
        .iter()
        .take(visible)
        .map(|e| expr_type_in(e, &from.tables, &outside))
        .collect();

    let aggregate =
        !group.is_empty() || exprs.iter().chain(having.as_ref()).any(contains_aggregate);
    let (input, having, exprs) = if aggregate {
        let check = GroupCheck {
            db,
            tables: &from.tables,
            grouped: !group.is_empty(),
        };
        let g = group_outputs(
            &check,
            &group,
            &exprs,
            visible,
            &hidden_from,
            having.as_ref(),
        )?;
        let input = Plan::Aggregate {
            input: Box::new(plan_from(est, from, selection)?),
            group,
            aggs: g.aggs,
        };
        (input, g.having, g.exprs)
    } else {
        (plan_from(est, from, selection)?, having, exprs)
    };
    let input = match having {
        Some(cond) => Plan::Filter {
            input: Box::new(input),
            cond,
        },
        None => input,
    };

    let mut plan = Plan::Project {
        input: Box::new(input),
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
        types,
        subqueries,
        lock: sel.lock,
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

    fn plan(db: &Shared, sql: &str) -> Plan {
        let sel = select(sql);
        let from = db.bind_from(&sel.from).unwrap();
        let cond = sel
            .selection
            .map(|e| qualify(&e, &from.scope, "where clause").unwrap());
        plan_from(&Estimator::new(db), from, cond).unwrap()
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
            Plan::IndexScan {
                table,
                label,
                index,
                single_row,
                eq,
                lower,
                upper,
            } => format!(
                "I[{}]",
                crate::query::explain::index_scan_text(
                    table,
                    label,
                    *index,
                    *single_row,
                    eq,
                    lower.as_ref(),
                    upper.as_ref()
                )
            ),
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
            Plan::IndexNestedLoopJoin {
                left,
                table,
                label,
                index,
                keys,
                right_filter,
                kind,
                cond,
            } => {
                let lookup = crate::query::explain::index_join_text(table, label, *index, keys);
                let filter = right_filter
                    .as_ref()
                    .map(|f| format!(",F[{f}]"))
                    .unwrap_or_default();
                format!(
                    "INL{}[{lookup}|{}]({}{filter})",
                    kind_text(*kind),
                    opt(cond),
                    render(left)
                )
            }
            Plan::Derived { id, label, .. } => format!("D{id}[{label}]"),
            other => format!("{other:?}"),
        }
    }

    /// The `render` of the join/filter part of `sql`'s plan, planned over
    /// `Sources` (so derived tables are materialized) after `extra`.
    fn derived_shape(extra: &[&str], sql: &str) -> String {
        let (_g, mut db) = setup();
        for e in extra {
            db.execute(e).unwrap();
        }
        let src = crate::query::Sources::local(&db.shared, rustql_storage::ReadMode::Latest);
        let planned = plan_select(&Estimator::reading(&src), &select(sql)).unwrap();
        fn below_project(p: &Plan) -> &Plan {
            match p {
                Plan::Project { input, .. }
                | Plan::Sort { input, .. }
                | Plan::Limit { input, .. }
                | Plan::Distinct { input } => below_project(input),
                other => other,
            }
        }
        render(below_project(&planned.plan))
    }

    #[test]
    fn derived_table_joins() {
        // A hash join with the derived table as the build side.
        assert_eq!(
            derived_shape(
                &[],
                "SELECT 1 FROM o JOIN (SELECT id FROM u) x ON x.id = o.uid"
            ),
            "HJ[o.uid=x.id](S[o],D2[x])"
        );
        // Its rows drive an index lookup on a base table.
        assert_eq!(
            derived_shape(
                &[],
                "SELECT 1 FROM (SELECT uid FROM o) x JOIN u ON u.id = x.uid"
            ),
            "INL[Single-row index lookup on u using PRIMARY (u.id = x.uid)|](D2[x])"
        );
        // Its own conjuncts filter its scan; an expression's key has its
        // plan-time type (BIGINT here), so it hash-joins too.
        assert_eq!(
            derived_shape(
                &[],
                "SELECT 1 FROM u, (SELECT id + 1 AS k FROM o) x WHERE x.k = u.id AND x.k > 2"
            ),
            "HJ[u.id=x.k](S[u],F[(x.k > 2)](D2[x]))"
        );
        // A key of no certain type (text arithmetic) gives a nested-loop join.
        assert_eq!(
            derived_shape(
                &[],
                "SELECT 1 FROM u, (SELECT name + 1 AS k FROM u) x WHERE x.k = u.id"
            ),
            "NL[(x.k = u.id)](S[u],D2[x])"
        );
        // Numbered in text order with the subqueries: the scalar one is #2,
        // the `IN` one #5.
        assert_eq!(
            derived_shape(
                &[],
                "SELECT (SELECT 1) FROM (SELECT 1 AS a) x JOIN (SELECT 1 AS b) y ON y.b = x.a \
                 WHERE x.a IN (SELECT 1)"
            ),
            "HJ[x.a=y.b](F[(x.a in (SELECT 5 AS `\0subquery`))](D3[x]),D4[y])"
        );
    }

    #[test]
    fn derived_table_rows_are_exact() {
        let (_g, mut db) = setup();
        db.execute("INSERT INTO u VALUES (1, 'a'), (2, 'b'), (3, 'c')")
            .unwrap();
        let src = crate::query::Sources::local(&db.shared, rustql_storage::ReadMode::Latest);
        let est = Estimator::reading(&src);
        let sel = select("SELECT * FROM (SELECT id FROM u WHERE id > 1) x");
        let planned = plan_select(&est, &sel).unwrap();
        let Plan::Project { input, .. } = &planned.plan else {
            panic!("{:?}", planned.plan);
        };
        assert!(matches!(**input, Plan::Derived { id: 2, .. }), "{input:?}");
        assert_eq!(est.estimate(input).rows, 2.0);
        assert_eq!(src.derived(2).unwrap().len(), 2);
        // Without `Sources` to materialize through, a derived table is not
        // planned.
        assert_eq!(
            plan_select(&Estimator::new(&db.shared), &sel)
                .unwrap_err()
                .to_string(),
            "ERROR 1235: This version of RustQL doesn't yet support 'subqueries'"
        );
    }

    /// A derived table inside a subquery is not materialized when planned
    /// (its rows are estimated from its plan), but on the subquery's first
    /// run, once: a correlated subquery's later runs reuse its rows.
    #[test]
    fn derived_table_in_subquery_on_first_use() {
        use crate::eval::EvalCtx;
        use crate::query::exec::{ExecOptions, build};
        use crate::query::subquery::SubqueryRun;
        use crate::value::Value;

        let (_g, mut db) = setup();
        db.execute("INSERT INTO u VALUES (1, 'a'), (2, 'b'), (3, 'c')")
            .unwrap();
        db.execute("INSERT INTO o VALUES (10, 1, 5), (11, 1, 6), (12, 3, 7)")
            .unwrap();
        let src = crate::query::Sources::local(&db.shared, rustql_storage::ReadMode::Latest);
        let est = Estimator::reading(&src);
        let sel = select(
            "SELECT u.id, (SELECT SUM(x.total) FROM (SELECT uid, total FROM o) x \
             WHERE x.uid = u.id) FROM u",
        );
        let planned = plan_select(&est, &sel).unwrap();
        // #2 is the scalar subquery, #3 its derived table.
        assert!(src.derived(3).is_none());
        assert_eq!(src.materialized(), 0);
        let ctx = EvalCtx::new(SubqueryRun::new(&planned.subqueries), &src);
        let mut top = build(&planned.plan, &src, None, ExecOptions::ROW, Some(&ctx)).unwrap();
        let mut rows = Vec::new();
        while let Some(r) = top.next().unwrap() {
            rows.push(r);
        }
        let int = Value::Int;
        assert_eq!(
            rows,
            vec![
                vec![int(1), int(11)],
                vec![int(2), Value::Null],
                vec![int(3), int(7)],
            ]
        );
        assert_eq!(src.derived(3).unwrap().len(), 3);
        assert_eq!(src.materialized(), 1);
    }

    fn shape(sql: &str) -> String {
        let (_g, db) = setup();
        render(&plan(&db.shared, sql))
    }

    /// `shape` over the standard tables after the statements `extra`.
    fn shape_with(extra: &[&str], sql: &str) -> String {
        let (_g, mut db) = setup();
        for e in extra {
            db.execute(e).unwrap();
        }
        render(&plan(&db.shared, sql))
    }

    #[test]
    fn hash_join_from_on() {
        // `o.uid` has no index, so the join on it stays a hash join.
        assert_eq!(
            shape("SELECT 1 FROM u JOIN o ON o.uid = u.id WHERE o.total > 100"),
            "HJ[u.id=o.uid](S[u],F[(o.total > 100)](S[o]))"
        );
    }

    #[test]
    fn hash_join_from_where_commas() {
        assert_eq!(
            shape("SELECT 1 FROM u, o WHERE o.uid = u.id"),
            "HJ[u.id=o.uid](S[u],S[o])"
        );
    }

    #[test]
    fn inlj_on_primary_key() {
        assert_eq!(
            shape("SELECT 1 FROM o JOIN u ON o.uid = u.id WHERE o.total > 100"),
            "INL[Single-row index lookup on u using PRIMARY (u.id = o.uid)|](F[(o.total > 100)](S[o]))"
        );
        // From WHERE with commas too, either operand order.
        assert_eq!(
            shape("SELECT 1 FROM o, u WHERE u.id = o.uid"),
            "INL[Single-row index lookup on u using PRIMARY (u.id = o.uid)|](S[o])"
        );
    }

    #[test]
    fn inlj_on_secondary() {
        let idx = ["CREATE INDEX iu ON o (uid)"];
        assert_eq!(
            shape_with(&idx, "SELECT 1 FROM u JOIN o ON o.uid = u.id"),
            "INL[Index lookup on o using iu (o.uid = u.id)|](S[u])"
        );
        // Right-only conjuncts filter the found rows (none drives the access);
        // other join conjuncts are the join condition.
        assert_eq!(
            shape_with(
                &idx,
                "SELECT 1 FROM u JOIN o ON o.uid = u.id AND o.total > u.id WHERE o.total > 5 AND o.id > 2"
            ),
            "INL[Index lookup on o using iu (o.uid = u.id)|(o.total > u.id)](S[u],F[((o.total > 5) and (o.id > 2))])"
        );
        // Left join: right-only ON conjuncts filter the found rows.
        assert_eq!(
            shape_with(
                &idx,
                "SELECT 1 FROM u LEFT JOIN o ON o.uid = u.id AND o.total > 5 AND u.id > 1"
            ),
            "INLleft[Index lookup on o using iu (o.uid = u.id)|(u.id > 1)](S[u],F[(o.total > 5)])"
        );
    }

    #[test]
    fn inlj_index_preference() {
        // Several keys on consecutive leading columns are all used; a key on a
        // later column alone does not drive the index.
        let idx = ["CREATE INDEX iut ON o (uid, total)"];
        assert_eq!(
            shape_with(
                &idx,
                "SELECT 1 FROM u JOIN o ON o.total = u.id AND o.uid = u.id"
            ),
            "INL[Index lookup on o using iut (o.uid = u.id, o.total = u.id)|](S[u])"
        );
        assert_eq!(
            shape_with(&idx, "SELECT 1 FROM u JOIN o ON o.total = u.id"),
            "HJ[u.id=o.total](S[u],S[o])"
        );
        // Unique before non-unique even with a shorter prefix; a whole unique
        // index is a single-row lookup.
        let idx = [
            "CREATE INDEX iut ON o (uid, total)",
            "CREATE UNIQUE INDEX uu ON o (uid)",
        ];
        assert_eq!(
            shape_with(
                &idx,
                "SELECT 1 FROM u JOIN o ON o.uid = u.id AND o.total = u.id"
            ),
            "INL[Single-row index lookup on o using uu (o.uid = u.id)|(o.total = u.id)](S[u])"
        );
        // The primary key first.
        assert_eq!(
            shape_with(
                &["CREATE INDEX iu ON o (uid)"],
                "SELECT 1 FROM u JOIN o ON o.uid = u.id AND o.id = u.id"
            ),
            "INL[Single-row index lookup on o using PRIMARY (o.id = u.id)|(o.uid = u.id)](S[u])"
        );
        // Between non-unique indexes, the longer prefix, then creation order.
        let idx = [
            "CREATE INDEX iu ON o (uid)",
            "CREATE INDEX iut ON o (uid, total)",
            "CREATE INDEX iu2 ON o (uid)",
        ];
        assert_eq!(
            shape_with(
                &idx,
                "SELECT 1 FROM u JOIN o ON o.uid = u.id AND o.total = u.id"
            ),
            "INL[Index lookup on o using iut (o.uid = u.id, o.total = u.id)|](S[u])"
        );
        assert_eq!(
            shape_with(&idx, "SELECT 1 FROM u JOIN o ON o.uid = u.id"),
            "INL[Index lookup on o using iu (o.uid = u.id)|](S[u])"
        );
    }

    #[test]
    fn inlj_only_on_same_type_family() {
        let f = ["CREATE TABLE f (id INT PRIMARY KEY, x DOUBLE, INDEX ix (x))"];
        // INT = DOUBLE: a lookup could miss integral values beyond 2^53 that `=`
        // matches, so the join stays a hash join.
        assert_eq!(
            shape_with(&f, "SELECT 1 FROM f JOIN u ON u.id = f.x"),
            "HJ[f.x=u.id](S[f],S[u])"
        );
        // DOUBLE = DOUBLE onto an indexed DOUBLE column.
        assert_eq!(
            shape_with(&f, "SELECT 1 FROM f JOIN f g ON g.x = f.x"),
            "INL[Index lookup on g using ix (g.x = f.x)|](S[f])"
        );
        // A mixed key does not drive the lookup; with another key driving it, it
        // becomes part of the join condition.
        assert_eq!(
            shape_with(&f, "SELECT 1 FROM f JOIN f g ON g.id = f.x AND g.x = f.x"),
            "INL[Index lookup on g using ix (g.x = f.x)|(g.id = f.x)](S[f])"
        );
    }

    #[test]
    fn hash_join_without_index() {
        assert_eq!(
            shape("SELECT 1 FROM u JOIN o ON o.uid = u.id"),
            "HJ[u.id=o.uid](S[u],S[o])"
        );
        // Mixed classes are no join key at all.
        assert_eq!(
            shape("SELECT 1 FROM o JOIN s ON s.code = o.uid"),
            "NL[(s.code = o.uid)](S[o],S[s])"
        );
    }

    #[test]
    fn single_row_right_keeps_hash() {
        assert_eq!(
            shape("SELECT 1 FROM o JOIN u ON o.uid = u.id WHERE u.id = 5"),
            "HJ[o.uid=u.id](S[o],I[Single-row index lookup on u using PRIMARY (u.id = 5)])"
        );
        // A right access path that is not single-row does not stop the lookup join;
        // its conjuncts filter the found rows instead.
        assert_eq!(
            shape("SELECT 1 FROM o JOIN u ON o.uid = u.id WHERE u.id > 5"),
            "INL[Single-row index lookup on u using PRIMARY (u.id = o.uid)|](S[o],F[(u.id > 5)])"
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
            "INL[Single-row index lookup on s using PRIMARY (s.code = u.name)|](F[(o.total > u.id)](HJleft[u.id=o.uid](S[u],S[o])))"
        );
    }

    #[test]
    fn inner_on_using_left_join_right_table_stays_above() {
        assert_eq!(
            shape("SELECT 1 FROM u LEFT JOIN o ON o.uid = u.id JOIN d ON d.g = o.total"),
            "INL[Single-row index lookup on d using PRIMARY (d.g = o.total)|](HJleft[u.id=o.uid](S[u],S[o]))"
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
        let mut from = db
            .shared
            .bind_from(&select("SELECT 1 FROM u, o").from)
            .unwrap();
        from.joins.clear();
        let err = plan_from(&Estimator::new(&db.shared), from, None)
            .unwrap_err()
            .to_string();
        assert!(
            err.starts_with("ERROR 1105: Unknown error: planner invariant"),
            "{err}"
        );
        let from = db
            .shared
            .bind_from(&select("SELECT 1 FROM u").from)
            .unwrap();
        let stray = Expr::Column {
            db: None,
            table: Some("zz".to_string()),
            name: "x".to_string(),
        };
        assert!(plan_from(&Estimator::new(&db.shared), from, Some(stray)).is_err());
    }

    #[test]
    fn constant_conjunct_on_top() {
        assert_eq!(
            shape("SELECT 1 FROM u WHERE 1 = 1 AND u.name > 'b'"),
            "F[(1 = 1)](F[(u.name > 'b')](S[u]))"
        );
        // A primary-key range becomes the scan itself.
        assert_eq!(
            shape("SELECT 1 FROM u WHERE 1 = 1 AND u.id > 2"),
            "F[(1 = 1)](I[Index range scan on u using PRIMARY over (2 < u.id)])"
        );
    }

    #[test]
    fn pushed_filters_combine_in_order() {
        assert_eq!(
            shape("SELECT 1 FROM o, u WHERE o.total > 1 AND u.id = o.uid AND o.uid < 9"),
            "INL[Single-row index lookup on u using PRIMARY (u.id = o.uid)|](F[((o.total > 1) and (o.uid < 9))](S[o]))"
        );
        // Conjuncts the access path consumes leave the filter; the rest keep their order.
        assert_eq!(
            shape(
                "SELECT 1 FROM o, u WHERE o.total > 1 AND u.id = o.uid AND o.id < 9 AND o.uid > 0"
            ),
            "INL[Single-row index lookup on u using PRIMARY (u.id = o.uid)|](F[((o.total > 1) and (o.uid > 0))](I[Index range scan on o using PRIMARY over (o.id < 9)]))"
        );
    }

    #[test]
    fn join_inputs_use_access_paths() {
        // Joins keep their method; each side's own conjuncts pick its scan.
        assert_eq!(
            shape("SELECT 1 FROM o JOIN u ON o.uid = u.id WHERE u.id = 3 AND o.id >= 2"),
            "HJ[o.uid=u.id](I[Index range scan on o using PRIMARY over (2 <= o.id)],I[Single-row index lookup on u using PRIMARY (u.id = 3)])"
        );
        assert_eq!(
            shape("SELECT 1 FROM u LEFT JOIN o ON o.uid = u.id AND o.id = 7"),
            "HJleft[u.id=o.uid](S[u],I[Single-row index lookup on o using PRIMARY (o.id = 7)])"
        );
    }

    #[test]
    fn no_from_is_single_row() {
        let (_g, db) = setup();
        let none = db.shared.bind_from(&[]).unwrap();
        let est = Estimator::new(&db.shared);
        assert_eq!(plan_from(&est, none, None).unwrap(), Plan::SingleRow);
        let none = db.shared.bind_from(&[]).unwrap();
        let cond = select("SELECT 1 FROM u WHERE 1 = 1").selection;
        assert_eq!(
            render(&plan_from(&est, none, cond).unwrap()),
            "F[(1 = 1)](R)"
        );
    }

    fn planned(db: &Shared, sql: &str) -> Result<Planned> {
        plan_select(&Estimator::new(db), &select(sql))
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
    fn subquery_and_outer_reference_types() {
        let (_g, db) = setup();
        let p = planned(
            &db.shared,
            "SELECT (SELECT u.name FROM o LIMIT 1), \
             (SELECT (SELECT u.id + o.total FROM d LIMIT 1) FROM o LIMIT 1) FROM u",
        )
        .unwrap();
        let ty = |p: &Planned, i: usize| p.types.get(i).and_then(|t| t.ty.clone());
        // A scalar subquery is typed as its values are; inside it, an outer
        // reference has its column's type, two levels out too.
        assert_eq!(ty(&p, 0), Some(DataType::Text));
        assert_eq!(ty(&p, 1), Some(DataType::BigInt));
        let inner = |id: usize| {
            p.subqueries
                .iter()
                .find(|s| s.id == id)
                .map(|s| &s.planned)
                .unwrap()
        };
        assert_eq!(ty(inner(2), 0), Some(DataType::Varchar(10)));
        let two = inner(3);
        let deepest = &two.subqueries.first().unwrap().planned;
        assert_eq!(ty(deepest, 0), Some(DataType::BigInt));
    }

    #[test]
    fn order_by_name_prefers_select_list() {
        let (_g, db) = setup();
        // `id` is ambiguous in FROM (u.id, o.id) but names the selected u.id.
        let p = planned(
            &db.shared,
            "SELECT u.id FROM u JOIN o ON o.uid = u.id ORDER BY id",
        )
        .unwrap();
        assert_eq!(p.visible, 1);
        let (keys, exprs) = sort_and_project(&p.plan);
        assert_eq!(keys, ["c0"]);
        assert_eq!(exprs, ["u.id"]);
    }

    #[test]
    fn order_by_resolution() {
        let (_g, db) = setup();
        let shape = |sql: &str| {
            let p = planned(&db.shared, sql).unwrap();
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
        let err = |sql: &str| planned(&db.shared, sql).err().map(|e| e.to_string());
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
        let stem = db.shared.name.clone();
        assert_eq!(
            err("SELECT DISTINCT x.name FROM u x ORDER BY x.ID").unwrap_or_default(),
            format!(
                "ERROR 3065: Expression #1 of ORDER BY clause is not in SELECT list, references \
                 column '{stem}.u.id' which is not in SELECT list; this is incompatible with DISTINCT"
            )
        );
        // A selected expression is fine with DISTINCT, in any spelling.
        assert!(
            planned(
                &db.shared,
                "SELECT DISTINCT name FROM u ORDER BY u.name DESC"
            )
            .is_ok()
        );
        assert!(planned(&db.shared, "SELECT DISTINCT NAME FROM u ORDER BY U.Name").is_ok());
    }

    #[test]
    fn plan_shape_above_project() {
        let (_g, db) = setup();
        let p = planned(
            &db.shared,
            "SELECT DISTINCT id FROM u ORDER BY 1 LIMIT 3, 2",
        )
        .unwrap();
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
        let p = planned(&db.shared, "SELECT id FROM u").unwrap();
        assert!(matches!(p.plan, Plan::Project { .. }));
    }

    fn text(e: &Expr) -> String {
        e.to_string().replace('\u{0}', "")
    }

    #[test]
    fn aggregate_plan_shape() {
        let (_g, db) = setup();
        let p = planned(
            &db.shared,
            "SELECT uid, COUNT(*) AS c FROM o GROUP BY uid \
             HAVING SUM(total) > 1 AND c > 0 ORDER BY MAX(id)",
        )
        .unwrap();
        assert_eq!(p.visible, 2);
        let Plan::Sort { input, keys } = p.plan else {
            panic!("expected Sort on top");
        };
        assert_eq!(keys.len(), 1);
        let Plan::Project { input, exprs } = *input else {
            panic!("expected Project under Sort");
        };
        let printed: Vec<String> = exprs.iter().map(text).collect();
        assert_eq!(printed, ["g0", "a0", "a2"]);
        let Plan::Filter { input, cond } = *input else {
            panic!("expected HAVING filter under Project");
        };
        // The alias `c` became count(*), already collected as a0.
        assert_eq!(text(&cond), "((a1 > 1) and (a0 > 0))");
        let Plan::Aggregate { group, aggs, .. } = *input else {
            panic!("expected Aggregate under the filter");
        };
        assert_eq!(group.iter().map(text).collect::<Vec<_>>(), ["o.uid"]);
        assert_eq!(
            aggs.iter().map(text).collect::<Vec<_>>(),
            ["count(*)", "sum(o.total)", "max(o.id)"]
        );
    }

    #[test]
    fn group_by_resolution() {
        let (_g, db) = setup();
        let group = |sql: &str| -> Vec<String> {
            let mut node = planned(&db.shared, sql).unwrap().plan;
            loop {
                node = match node {
                    Plan::Aggregate { group, .. } => return group.iter().map(text).collect(),
                    Plan::Project { input, .. }
                    | Plan::Filter { input, .. }
                    | Plan::Sort { input, .. } => *input,
                    other => panic!("unexpected node {other:?}"),
                }
            }
        };
        // Position, alias, and a name that is both an alias and a column (the column).
        assert_eq!(
            group("SELECT total + 1 FROM o GROUP BY 1"),
            ["(o.total + 1)"]
        );
        assert_eq!(group("SELECT uid AS k FROM o GROUP BY k"), ["o.uid"]);
        assert_eq!(
            group("SELECT total AS uid FROM o GROUP BY uid, total ORDER BY uid"),
            ["o.uid", "o.total"]
        );
        // An expression equal to a group key may be selected.
        assert!(
            planned(
                &db.shared,
                "SELECT (total + 1) * 2 FROM o GROUP BY total + 1"
            )
            .is_ok()
        );
        let err = |sql: &str| planned(&db.shared, sql).err().map(|e| e.to_string());
        assert_eq!(
            err("SELECT uid AS total, COUNT(*) FROM o GROUP BY total").as_deref(),
            Some(
                format!(
                    "ERROR 1055: Expression #1 of SELECT list is not in GROUP BY clause and \
                     contains nonaggregated column '{}.o.uid' which is not functionally \
                     dependent on columns in GROUP BY clause; this is incompatible with \
                     sql_mode=only_full_group_by",
                    db.shared.name
                )
                .as_str()
            )
        );
        assert_eq!(
            err("SELECT 1 FROM o GROUP BY 2").as_deref(),
            Some("ERROR 1054: Unknown column '2' in 'group statement'")
        );
        assert_eq!(
            err("SELECT COUNT(*) FROM o GROUP BY 1").as_deref(),
            Some("ERROR 1056: Can't group on 'count(*)'")
        );
        assert_eq!(
            err("SELECT 1 FROM o GROUP BY nope").as_deref(),
            Some("ERROR 1054: Unknown column 'nope' in 'group statement'")
        );
        assert_eq!(
            err("SELECT SUM(COUNT(*)) FROM o").as_deref(),
            Some("ERROR 1111: Invalid use of group function")
        );
        assert_eq!(
            err("SELECT 1 FROM o JOIN u ON COUNT(*) > 0").as_deref(),
            Some("ERROR 1111: Invalid use of group function")
        );
    }

    #[test]
    fn having_without_grouping_filters_below_project() {
        let (_g, db) = setup();
        let p = planned(
            &db.shared,
            "SELECT id AS x FROM u HAVING x > 1 AND name = 'a'",
        )
        .unwrap();
        let Plan::Project { input, .. } = p.plan else {
            panic!("expected Project on top");
        };
        assert_eq!(render(&input), "F[((u.id > 1) and (u.name = 'a'))](S[u])");
        assert_eq!(
            planned(&db.shared, "SELECT id FROM u HAVING nope > 1")
                .err()
                .map(|e| e.to_string())
                .as_deref(),
            Some("ERROR 1054: Unknown column 'nope' in 'having clause'")
        );
    }

    #[test]
    fn distinct_order_names_first_unselected_column() {
        let (_g, db) = setup();
        let err = planned(&db.shared, "SELECT DISTINCT name FROM u ORDER BY name + id")
            .err()
            .map(|e| e.to_string())
            .unwrap_or_default();
        assert!(err.contains(&format!("'{}.u.id'", db.shared.name)), "{err}");
        // Every column selected: allowed, as in MySQL.
        assert!(
            planned(
                &db.shared,
                "SELECT DISTINCT name, id FROM u ORDER BY name + id"
            )
            .is_ok()
        );
    }

    #[test]
    fn scopes() {
        let (_g, db) = setup();
        let p = plan(&db.shared, "SELECT 1 FROM u JOIN o ON o.uid = u.id");
        let cols: Vec<String> = p
            .scope()
            .columns
            .iter()
            .map(|c| format!("{}.{}", c.table.as_deref().unwrap_or(""), c.name))
            .collect();
        assert_eq!(cols, ["u.id", "u.name", "o.id", "o.uid", "o.total"]);
        // An index nested-loop join: the left scope, then the looked-up table's.
        let inl = plan(&db.shared, "SELECT 1 FROM o x JOIN u ON x.uid = u.id");
        assert!(matches!(inl, Plan::IndexNestedLoopJoin { .. }), "{inl:?}");
        let cols: Vec<String> = inl
            .scope()
            .columns
            .iter()
            .map(|c| format!("{}.{}", c.table.as_deref().unwrap_or(""), c.name))
            .collect();
        assert_eq!(cols, ["x.id", "x.uid", "x.total", "u.id", "u.name"]);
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
