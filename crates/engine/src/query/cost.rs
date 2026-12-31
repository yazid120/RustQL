//! The cost model: estimated rows and cost of a plan, in MySQL 8.0's cost
//! units (one unit is about one page read from disk), from the persistent
//! statistics when the table has them, else from fixed defaults.

use std::cell::RefCell;
use std::collections::HashMap;
use std::marker::PhantomData;
use std::ops::Bound;
use std::sync::Arc;

use rustql_sql::{BinaryOp, Expr, JoinKind, UnaryOp};

use crate::catalog::TableDef;
use crate::database::Shared;
use crate::error::{Error, Result};
use crate::index::{KeyRange, exact, key_range, open_tree};
use crate::query::access::literal_value;
use crate::query::exec::materialize;
use crate::query::plan::{Bound1, IndexChoice, Plan, Planned};
use crate::query::{Databases, Sources};
use crate::stats::TableStats;
use crate::stats::histogram::Histogram;
use crate::value::Value;

/// Reading one page from disk.
pub(crate) const IO_BLOCK_READ_COST: f64 = 1.0;
/// Reading one page already in memory.
pub(crate) const MEMORY_BLOCK_READ_COST: f64 = 0.25;
/// Evaluating the conditions of one row.
pub(crate) const ROW_EVALUATE_COST: f64 = 0.1;
/// Comparing two keys (sorting).
pub(crate) const KEY_COMPARE_COST: f64 = 0.05;

/// No statistics: the rows of a table, the leaf pages and height of an index.
const DEFAULT_ROWS: f64 = 1000.0;
const DEFAULT_LEAF_PAGES: f64 = 10.0;
const DEFAULT_HEIGHT: f64 = 2.0;

/// Default selectivities, when neither a histogram nor index statistics
/// know better.
const EQ_SEL: f64 = 0.1;
const RANGE_SEL: f64 = 1.0 / 3.0;
const BETWEEN_SEL: f64 = 1.0 / 9.0;
const LIKE_SEL: f64 = 1.0 / 9.0;
const NULL_SEL: f64 = 0.1;
const IN_MAX_SEL: f64 = 0.5;
/// The selectivity of an `IN`, `EXISTS`, `ANY` or `ALL` subquery predicate
/// (negated or not): a fixed guess, as MySQL uses for subqueries it does
/// not flatten into joins. Nothing is known of a subquery's result when the
/// outer query is planned, and a correlated one is not costed further.
pub(crate) const SUBQUERY_SELECTIVITY: f64 = 0.5;
/// The distinct values of a column nothing knows about, and the groups of a
/// `GROUP BY` or `DISTINCT` that are not plain columns, as a fraction of
/// the rows.
const DISTINCT_FRACTION: f64 = 0.1;

/// The estimated output rows of a plan node and the cost of producing them.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct Estimate {
    pub rows: f64,
    pub cost: f64,
}

/// The estimates of the nodes of one plan tree (`Estimator::estimate_tree`).
pub(crate) struct PlanEstimates<'p> {
    /// By node address; the borrow of the plan keeps the addresses valid.
    nodes: HashMap<*const Plan, Estimate>,
    _plan: PhantomData<&'p Plan>,
}

impl PlanEstimates<'_> {
    /// The estimate of `node`, a node of the tree; `None` for another plan.
    pub fn get(&self, node: &Plan) -> Option<Estimate> {
        self.nodes.get(&std::ptr::from_ref(node)).copied()
    }
}

/// `(table, index, lower, upper)` of one index dive.
/// A table across databases: `(other_db, table name)`.
type TableKey = (Option<String>, String);

/// `(database, table, index, lower, upper)`; the database is the table's
/// `other_db` (`None`: the own one).
type DiveKey = (
    Option<String>,
    String,
    String,
    Bound<Vec<u8>>,
    Bound<Vec<u8>>,
);

/// Estimates plans. Holds a snapshot of each table's statistics, taken the
/// first time the table is asked about, and the results of its index
/// dives, so one planning reads each once and never holds the statistics
/// lock while diving.
///
/// Made over a statement's `Sources` (`reading`), it also materializes the
/// derived tables the outer query reads (`materialize`): their estimated
/// rows are their materialized rows, exactly. A derived table inside a
/// subquery (planned while `in_subquery`) is materialized on the
/// subquery's first run instead, so it is estimated from its plan.
pub(crate) struct Estimator<'a> {
    /// Each table's statistics and trees come from its own database.
    dbs: Databases<'a>,
    /// What derived tables are read through and kept in; `None`: the
    /// statement cannot have any.
    src: Option<&'a Sources<'a>>,
    /// How many expression subqueries enclose the level being planned.
    subquery_depth: std::cell::Cell<usize>,
    /// By `(other_db, table name)`.
    stats: RefCell<HashMap<TableKey, Option<Arc<TableStats>>>>,
    /// `None`: the dive failed.
    dives: RefCell<HashMap<DiveKey, Option<u64>>>,
}

/// What the estimates use of one index: its statistics, or the defaults
/// when the table has none, the index has none, or its statistics do not
/// fit its definition (stale).
struct IndexInfo {
    /// The table's rows.
    rows: f64,
    leaf_pages: f64,
    height: f64,
    /// `None`: no (usable) statistics.
    n_diff: Option<Vec<u64>>,
    columns: usize,
    unique: bool,
    secondary: bool,
}

impl IndexInfo {
    /// The distinct non-NULL values of the first `k` columns, at least 1 (1
    /// for none): every row's on a full unique key (whatever a sampled
    /// `n_diff` says), else the statistics' `n_diff`, else a guess.
    fn n_diff(&self, k: usize) -> f64 {
        if k > 0 && self.unique && k >= self.columns {
            return self.rows.max(1.0);
        }
        self.sampled_n_diff(k)
    }

    /// The distinct values of the first `k` columns as the statistics count
    /// them (NULLs included, uniqueness not assumed); without usable
    /// statistics the default guess.
    fn sampled_n_diff(&self, k: usize) -> f64 {
        if k == 0 {
            return 1.0;
        }
        let n = match &self.n_diff {
            Some(n) => n.get(k - 1).or(n.last()).map_or(self.rows, |&d| d as f64),
            // The default guess keeps a unique key's rows distinct, NULLs
            // too, so default estimates (and EXPLAIN text) stay as they were.
            None if self.unique && k >= self.columns => self.rows,
            None => self.rows / 10f64.powi(i32::try_from(k).unwrap_or(i32::MAX)),
        };
        n.max(1.0)
    }

    /// The rows sharing one non-NULL value of the first `k` columns.
    fn rows_per_key(&self, k: usize) -> f64 {
        self.rows / self.n_diff(k)
    }

    fn rows_per_leaf(&self) -> f64 {
        (self.rows / self.leaf_pages.max(1.0)).max(1.0)
    }
}

/// `x` as an estimate may hold it: never NaN, negative or infinite.
fn clean(x: f64) -> f64 {
    if x.is_nan() {
        0.0
    } else {
        x.clamp(0.0, f64::MAX)
    }
}

/// The tables whose rows `plan` reads, as `(label, definition)`.
pub(crate) fn scope_tables(plan: &Plan) -> Vec<(&str, &TableDef)> {
    fn collect<'p>(plan: &'p Plan, out: &mut Vec<(&'p str, &'p TableDef)>) {
        match plan {
            // A derived table has no statistics: its columns are estimated
            // by the defaults.
            Plan::SingleRow | Plan::Derived { .. } => {}
            Plan::TableScan { table, label } | Plan::IndexScan { table, label, .. } => {
                out.push((label, table));
            }
            Plan::Filter { input, .. }
            | Plan::Distinct { input }
            | Plan::Sort { input, .. }
            | Plan::Limit { input, .. }
            | Plan::Project { input, .. }
            | Plan::Aggregate { input, .. } => collect(input, out),
            Plan::NestedLoopJoin { left, right, .. } | Plan::HashJoin { left, right, .. } => {
                collect(left, out);
                collect(right, out);
            }
            Plan::IndexNestedLoopJoin {
                left, table, label, ..
            } => {
                collect(left, out);
                out.push((label, table));
            }
        }
    }
    let mut out = Vec::new();
    collect(plan, &mut out);
    out
}

/// The table and position of column `e` among `tables`: qualified by a
/// label, or unqualified and in exactly one of them.
fn column<'t>(e: &Expr, tables: &[(&str, &'t TableDef)]) -> Option<(&'t TableDef, usize)> {
    let Expr::Column { table, name, .. } = e else {
        return None;
    };
    match table {
        Some(l) => tables
            .iter()
            .find(|(label, _)| label == l)
            .and_then(|&(_, d)| d.column_index(name).map(|i| (d, i))),
        None => {
            let mut hits = tables
                .iter()
                .filter_map(|&(_, d)| d.column_index(name).map(|i| (d, i)));
            let first = hits.next()?;
            hits.next().is_none().then_some(first)
        }
    }
}

/// Literal `e` converted exactly to the type of column `col` of `def`.
fn value_for(e: &Expr, def: &TableDef, col: usize) -> Option<Value> {
    exact(&literal_value(e)?, &def.columns.get(col)?.ty)
}

/// `sel`, or `1 - sel` when negated.
fn negated(sel: f64, negated: bool) -> f64 {
    if negated { 1.0 - sel } else { sel }
}

/// The candidate indexes of `def`: the primary key, then each index.
fn indexes(def: &TableDef) -> impl Iterator<Item = IndexChoice> {
    std::iter::once(IndexChoice::Primary).chain((0..def.indexes.len()).map(IndexChoice::Secondary))
}

impl<'a> Estimator<'a> {
    /// Estimates over one database.
    pub fn new(db: &'a Shared) -> Estimator<'a> {
        Estimator::over(Databases::local(db))
    }

    /// Estimates over `dbs`: each table is estimated from its own
    /// database's statistics and trees.
    pub fn over(dbs: Databases<'a>) -> Estimator<'a> {
        Estimator {
            dbs,
            src: None,
            subquery_depth: std::cell::Cell::new(0),
            stats: RefCell::new(HashMap::new()),
            dives: RefCell::new(HashMap::new()),
        }
    }

    /// `over` the databases of `src`, materializing derived tables through
    /// it.
    pub fn reading(src: &'a Sources<'a>) -> Estimator<'a> {
        Estimator {
            src: Some(src),
            ..Estimator::over(src.dbs.clone())
        }
    }

    /// Runs `f` (the planning of an expression subquery) with the levels it
    /// plans counted as inside a subquery (`in_subquery`).
    pub fn within_subquery<R>(&self, f: impl FnOnce() -> R) -> R {
        let depth = &self.subquery_depth;
        depth.set(depth.get() + 1);
        let r = f();
        depth.set(depth.get().saturating_sub(1));
        r
    }

    /// Whether the level being planned is inside an expression subquery
    /// (at any depth): its derived tables are materialized on first use.
    pub fn in_subquery(&self) -> bool {
        self.subquery_depth.get() > 0
    }

    /// Runs derived table `id`'s query (`planned`) to the end through the
    /// statement's `Sources`, with row operators, and keeps its visible
    /// columns there for the derived table's scans; its row count. ERROR
    /// 1235 for an estimator made without `Sources` (statements that do not
    /// run derived tables yet).
    pub fn materialize(&self, id: usize, planned: &Planned) -> Result<usize> {
        let src = self
            .src
            .ok_or_else(crate::query::subquery::subqueries_unsupported)?;
        let rows = materialize(planned, src)?;
        let n = rows.len();
        src.keep_derived(id, rows);
        Ok(n)
    }

    /// The databases the estimates are of, which names resolve in.
    pub fn databases(&self) -> &Databases<'a> {
        &self.dbs
    }

    /// `table`'s statistics snapshot (read once per estimator), from its
    /// own database; none if that database is not reachable.
    fn stats(&self, table: &TableDef) -> Option<Arc<TableStats>> {
        self.stats
            .borrow_mut()
            .entry((table.other_db.clone(), table.name.clone()))
            .or_insert_with(|| {
                self.dbs
                    .of_table(table)
                    .ok()
                    .and_then(|db| db.table_stats(&table.name))
            })
            .clone()
    }

    /// Whether `table` has statistics (`ANALYZE TABLE` ran on it).
    pub fn has_stats(&self, table: &TableDef) -> bool {
        self.stats(table).is_some()
    }

    fn table_rows(&self, table: &TableDef) -> f64 {
        self.stats(table).map_or(DEFAULT_ROWS, |s| s.rows as f64)
    }

    fn index_info(&self, table: &TableDef, index: IndexChoice) -> IndexInfo {
        let stats = self.stats(table);
        let columns = index.columns(table).map_or(0, <[usize]>::len);
        // A hidden row id's clustered statistics count the row ids.
        let expected = match index {
            IndexChoice::Primary => columns.max(1),
            IndexChoice::Secondary(_) => columns,
        };
        let found = stats
            .as_deref()
            .zip(index.name(table))
            .and_then(|(s, name)| s.index(name))
            .filter(|i| i.n_diff.len() == expected);
        IndexInfo {
            rows: stats.as_ref().map_or(DEFAULT_ROWS, |s| s.rows as f64),
            leaf_pages: found.map_or(DEFAULT_LEAF_PAGES, |i| i.leaf_pages as f64),
            height: found.map_or(DEFAULT_HEIGHT, |i| i.height as f64),
            n_diff: found.map(|i| i.n_diff.clone()),
            columns,
            unique: index.unique(table),
            secondary: matches!(index, IndexChoice::Secondary(_)),
        }
    }

    /// The entries of `index` in the scan's key range, by an index dive;
    /// `None` when the dive fails.
    fn dive(
        &self,
        table: &TableDef,
        index: IndexChoice,
        eq: &[(String, Value)],
        lower: Option<&Bound1>,
        upper: Option<&Bound1>,
    ) -> Option<f64> {
        let values: Vec<Value> = eq.iter().map(|(_, v)| v.clone()).collect();
        let range = key_range(
            &values,
            lower.map(|b| (&b.value, b.inclusive)),
            upper.map(|b| (&b.value, b.inclusive)),
        );
        let key = (
            table.other_db.clone(),
            table.name.clone(),
            index.name(table)?.to_string(),
            range.lower.clone(),
            range.upper.clone(),
        );
        if let Some(&hit) = self.dives.borrow().get(&key) {
            return hit.map(|n| n as f64);
        }
        let n = self.dive_tree(table, index, &range).ok();
        self.dives.borrow_mut().insert(key, n);
        n.map(|n| n as f64)
    }

    fn dive_tree(&self, table: &TableDef, index: IndexChoice, range: &KeyRange) -> Result<u64> {
        let db = self.dbs.of_table(table)?;
        let tree = match index {
            IndexChoice::Primary => db.tree(table)?,
            IndexChoice::Secondary(i) => {
                let idx = table.indexes.get(i).ok_or_else(|| {
                    Error::sql(1105, "Unknown error: estimate on a missing index")
                })?;
                open_tree(db, idx)?
            }
        };
        Ok(tree.estimate_range(
            range.lower.as_ref().map(Vec::as_slice),
            range.upper.as_ref().map(Vec::as_slice),
        )?)
    }

    /// One lookup of an index nested-loop join: `keys` leading columns of
    /// `index` equal to values from the outer row.
    pub fn index_lookup(&self, table: &TableDef, index: IndexChoice, keys: usize) -> Estimate {
        let info = self.index_info(table, index);
        let r = info.rows_per_key(keys);
        let secondary = if info.secondary {
            IO_BLOCK_READ_COST * r
        } else {
            0.0
        };
        Estimate {
            rows: clean(r),
            cost: clean(
                (info.height + 1.0) * IO_BLOCK_READ_COST + r * ROW_EVALUATE_COST + secondary,
            ),
        }
    }

    /// The estimated rows and cost of `plan`.
    pub fn estimate(&self, plan: &Plan) -> Estimate {
        self.estimate_into(plan, &mut HashMap::new())
    }

    /// The estimates of `plan` and of every node below it, each node
    /// estimated once.
    pub fn estimate_tree<'p>(&self, plan: &'p Plan) -> PlanEstimates<'p> {
        let mut nodes = HashMap::new();
        self.estimate_into(plan, &mut nodes);
        PlanEstimates {
            nodes,
            _plan: PhantomData,
        }
    }

    /// The estimate of `plan`, recorded in `nodes` with those of the nodes
    /// below it.
    fn estimate_into(&self, plan: &Plan, nodes: &mut HashMap<*const Plan, Estimate>) -> Estimate {
        let e = self.node(plan, nodes);
        let e = Estimate {
            rows: clean(e.rows),
            cost: clean(e.cost),
        };
        nodes.insert(std::ptr::from_ref(plan), e);
        e
    }

    fn node(&self, plan: &Plan, nodes: &mut HashMap<*const Plan, Estimate>) -> Estimate {
        let e = self.node_estimate(plan, nodes);
        // Every left row survives a left join, null-extended if unmatched.
        match plan {
            Plan::NestedLoopJoin {
                left,
                kind: JoinKind::Left,
                ..
            }
            | Plan::HashJoin {
                left,
                kind: JoinKind::Left,
                ..
            }
            | Plan::IndexNestedLoopJoin {
                left,
                kind: JoinKind::Left,
                ..
            } => {
                let l = nodes
                    .get(&std::ptr::from_ref(&**left))
                    .map_or(0.0, |l| l.rows);
                Estimate {
                    rows: e.rows.max(l),
                    cost: e.cost,
                }
            }
            _ => e,
        }
    }

    fn node_estimate(&self, plan: &Plan, nodes: &mut HashMap<*const Plan, Estimate>) -> Estimate {
        match plan {
            Plan::SingleRow => Estimate {
                rows: 1.0,
                cost: 0.0,
            },
            // Materialized when planned, its rows are known exactly; not yet
            // (inside a subquery), its query's estimate. Read from memory.
            Plan::Derived { id, planned, .. } => {
                let rows = match self.src.and_then(|s| s.derived(*id)) {
                    Some(r) => r.len() as f64,
                    None => self.estimate(&planned.plan).rows,
                };
                Estimate {
                    rows,
                    cost: rows * ROW_EVALUATE_COST,
                }
            }
            Plan::TableScan { table, .. } => {
                let rows = self.table_rows(table);
                let leaf_pages = self.index_info(table, IndexChoice::Primary).leaf_pages;
                Estimate {
                    rows,
                    cost: leaf_pages * IO_BLOCK_READ_COST + rows * ROW_EVALUATE_COST,
                }
            }
            Plan::IndexScan {
                table,
                index,
                single_row,
                eq,
                lower,
                upper,
                ..
            } => self.index_scan(
                table,
                *index,
                *single_row,
                eq,
                lower.as_ref(),
                upper.as_ref(),
            ),
            Plan::Filter { input, cond } => {
                let i = self.estimate_into(input, nodes);
                Estimate {
                    rows: i.rows * self.selectivity(cond, &scope_tables(input)),
                    cost: i.cost,
                }
            }
            Plan::NestedLoopJoin {
                left, right, cond, ..
            } => {
                let (l, r) = (
                    self.estimate_into(left, nodes),
                    self.estimate_into(right, nodes),
                );
                Estimate {
                    rows: l.rows * r.rows * self.opt_selectivity(cond.as_ref(), plan),
                    cost: l.cost + l.rows * r.cost,
                }
            }
            Plan::IndexNestedLoopJoin {
                left,
                table,
                label,
                index,
                keys,
                right_filter,
                cond,
                ..
            } => {
                let l = self.estimate_into(left, nodes);
                let lookup = self.index_lookup(table, *index, keys.len());
                let filter = right_filter
                    .as_ref()
                    .map_or(1.0, |f| self.selectivity(f, &[(label, table)]));
                Estimate {
                    rows: l.rows * lookup.rows * filter * self.opt_selectivity(cond.as_ref(), plan),
                    cost: l.cost + l.rows * lookup.cost,
                }
            }
            Plan::HashJoin {
                left,
                right,
                keys,
                residual,
                ..
            } => {
                let (l, r) = (
                    self.estimate_into(left, nodes),
                    self.estimate_into(right, nodes),
                );
                let (lt, rt) = (scope_tables(left), scope_tables(right));
                let keys: f64 = keys
                    .iter()
                    .map(|(lk, rk)| 1.0 / self.ndv(lk, &lt, l.rows).max(self.ndv(rk, &rt, r.rows)))
                    .product();
                Estimate {
                    rows: l.rows * r.rows * keys * self.opt_selectivity(residual.as_ref(), plan),
                    cost: l.cost
                        + r.cost
                        + r.rows * MEMORY_BLOCK_READ_COST
                        + l.rows * ROW_EVALUATE_COST,
                }
            }
            Plan::Aggregate { input, group, .. } => {
                let i = self.estimate_into(input, nodes);
                let rows = if group.is_empty() {
                    1.0
                } else {
                    let tables = scope_tables(input);
                    let ndvs: Option<Vec<f64>> = group
                        .iter()
                        .map(|g| column(g, &tables).map(|(d, c)| self.column_ndv(d, c)))
                        .collect();
                    match ndvs {
                        Some(n) => i.rows.min(n.iter().product()),
                        None => i.rows * DISTINCT_FRACTION,
                    }
                };
                Estimate {
                    rows,
                    cost: i.cost + i.rows * ROW_EVALUATE_COST,
                }
            }
            Plan::Distinct { input } => {
                let i = self.estimate_into(input, nodes);
                Estimate {
                    rows: i.rows * DISTINCT_FRACTION,
                    cost: i.cost + i.rows * ROW_EVALUATE_COST,
                }
            }
            Plan::Sort { input, .. } => {
                let i = self.estimate_into(input, nodes);
                Estimate {
                    rows: i.rows,
                    cost: i.cost + i.rows * i.rows.max(2.0).log2() * KEY_COMPARE_COST,
                }
            }
            Plan::Limit { input, count, .. } => {
                let i = self.estimate_into(input, nodes);
                Estimate {
                    rows: (*count as f64).min(i.rows),
                    cost: i.cost,
                }
            }
            Plan::Project { input, .. } => self.estimate_into(input, nodes),
        }
    }

    fn index_scan(
        &self,
        table: &TableDef,
        index: IndexChoice,
        single_row: bool,
        eq: &[(String, Value)],
        lower: Option<&Bound1>,
        upper: Option<&Bound1>,
    ) -> Estimate {
        let info = self.index_info(table, index);
        // Equal non-NULL values on a whole unique key find at most one row.
        let unique_key = info.unique
            && info.columns > 0
            && eq.len() >= info.columns
            && lower.is_none()
            && upper.is_none()
            && eq.iter().all(|(_, v)| *v != Value::Null);
        if single_row || unique_key {
            let lookup = if info.secondary {
                IO_BLOCK_READ_COST
            } else {
                0.0
            };
            return Estimate {
                rows: 1.0,
                cost: info.height * IO_BLOCK_READ_COST + ROW_EVALUATE_COST + lookup,
            };
        }
        let no_dive = || {
            let range = if lower.is_some() || upper.is_some() {
                RANGE_SEL
            } else {
                1.0
            };
            // NULLs repeat on a unique key: `IS NULL` is no unique lookup.
            let per_key = if eq.iter().any(|(_, v)| *v == Value::Null) {
                info.rows / info.sampled_n_diff(eq.len())
            } else {
                info.rows_per_key(eq.len())
            };
            per_key * range
        };
        let r = if self.has_stats(table) {
            self.dive(table, index, eq, lower, upper)
                .unwrap_or_else(no_dive)
        } else {
            no_dive()
        };
        let mut cost = (info.height + (r / info.rows_per_leaf()).ceil()) * IO_BLOCK_READ_COST
            + r * ROW_EVALUATE_COST;
        if info.secondary {
            let table_leaves = self.index_info(table, IndexChoice::Primary).leaf_pages;
            cost += r.min(3.0 * table_leaves) * IO_BLOCK_READ_COST;
        }
        Estimate { rows: r, cost }
    }

    /// The selectivity of a join's optional condition over the join's tables.
    fn opt_selectivity(&self, cond: Option<&Expr>, join: &Plan) -> f64 {
        cond.map_or(1.0, |c| self.selectivity(c, &scope_tables(join)))
    }

    /// The distinct values of `e` among rows of `tables`: a column's, else
    /// a tenth of the `rows` of the input.
    fn ndv(&self, e: &Expr, tables: &[(&str, &TableDef)], rows: f64) -> f64 {
        match column(e, tables) {
            Some((def, col)) => self.column_ndv(def, col),
            None => (rows * DISTINCT_FRACTION).max(1.0),
        }
    }

    /// The distinct values of column `col` of `def`: the histogram's count,
    /// else `n_diff_1` of an index the column leads, else a tenth of the
    /// rows; at least 1.
    fn column_ndv(&self, def: &TableDef, col: usize) -> f64 {
        if let Some(n) = self.with_histogram(def, col, Histogram::distinct) {
            return (n as f64).max(1.0);
        }
        if let Some(info) = self.leading_index(def, col) {
            return info.n_diff(1);
        }
        (self.table_rows(def) * DISTINCT_FRACTION).max(1.0)
    }

    /// What is known of the index that column `col` of `def` leads: the
    /// first such index with usable statistics, else the first such index.
    fn leading_index(&self, def: &TableDef, col: usize) -> Option<IndexInfo> {
        let mut first = None;
        for index in indexes(def).filter(|i| i.columns(def).and_then(|c| c.first()) == Some(&col)) {
            let info = self.index_info(def, index);
            if info.n_diff.is_some() {
                return Some(info);
            }
            first.get_or_insert(info);
        }
        first
    }

    /// `f` of the histogram on column `col` of `def`, if it has one.
    fn with_histogram<R>(
        &self,
        def: &TableDef,
        col: usize,
        f: impl FnOnce(&Histogram) -> R,
    ) -> Option<R> {
        let stats = self.stats(def)?;
        let name = &def.columns.get(col)?.name;
        stats
            .histograms
            .iter()
            .find(|(c, _)| c.eq_ignore_ascii_case(name))
            .map(|(_, h)| f(h))
    }

    /// `1 / n_diff_1` of the index `column_ndv` uses for column `col`, when
    /// that index has statistics.
    fn index_eq_fraction(&self, def: &TableDef, col: usize) -> Option<f64> {
        self.leading_index(def, col)
            .filter(|info| info.n_diff.is_some())
            .map(|info| 1.0 / info.n_diff(1))
    }

    /// The fraction of rows of `tables` (as `(label, definition)` in scope)
    /// for which `cond` holds: histograms and index statistics first, else
    /// the default selectivities. Always in `[0, 1]`.
    pub fn selectivity(&self, cond: &Expr, tables: &[(&str, &TableDef)]) -> f64 {
        let s = self.sel(cond, tables);
        if s.is_nan() { 1.0 } else { s.clamp(0.0, 1.0) }
    }

    fn sel(&self, cond: &Expr, tables: &[(&str, &TableDef)]) -> f64 {
        match cond {
            Expr::Binary {
                op: BinaryOp::And,
                left,
                right,
            } => self.selectivity(left, tables) * self.selectivity(right, tables),
            Expr::Binary {
                op: BinaryOp::Or,
                left,
                right,
            } => {
                let (a, b) = (
                    self.selectivity(left, tables),
                    self.selectivity(right, tables),
                );
                a + b - a * b
            }
            Expr::Unary {
                op: UnaryOp::Not,
                expr,
            } => 1.0 - self.selectivity(expr, tables),
            Expr::Binary { op, left, right } => self.comparison(op.clone(), left, right, tables),
            Expr::IsNull { expr, negated: neg } => {
                let f = column(expr, tables)
                    .and_then(|(d, c)| self.with_histogram(d, c, Histogram::null_fraction))
                    .unwrap_or(NULL_SEL);
                negated(f, *neg)
            }
            Expr::Like { negated: neg, .. } => negated(LIKE_SEL, *neg),
            Expr::InList {
                expr,
                list,
                negated: neg,
            } => {
                let known = column(expr, tables).and_then(|(d, c)| {
                    let values: Option<Vec<Value>> =
                        list.iter().map(|e| value_for(e, d, c)).collect();
                    let values = values?;
                    self.with_histogram(d, c, |h| {
                        values.iter().map(|v| h.eq_fraction(v)).sum::<f64>()
                    })
                });
                let f = known.unwrap_or_else(|| (list.len() as f64 * EQ_SEL).min(IN_MAX_SEL));
                negated(f.min(1.0), *neg)
            }
            Expr::Between {
                expr,
                low,
                high,
                negated: neg,
            } => {
                let known = column(expr, tables).and_then(|(d, c)| {
                    let (lo, hi) = (value_for(low, d, c)?, value_for(high, d, c)?);
                    self.with_histogram(d, c, |h| {
                        h.range_fraction(Some((&lo, true)), Some((&hi, true)))
                    })
                });
                negated(known.unwrap_or(BETWEEN_SEL), *neg)
            }
            Expr::Exists { negated: neg, .. } | Expr::InSubquery { negated: neg, .. } => {
                negated(SUBQUERY_SELECTIVITY, *neg)
            }
            Expr::Quantified { .. } => SUBQUERY_SELECTIVITY,
            _ => 1.0,
        }
    }

    /// The selectivity of `left <op> right`: a column against a literal
    /// uses what is known of the column.
    fn comparison(
        &self,
        op: BinaryOp,
        left: &Expr,
        right: &Expr,
        tables: &[(&str, &TableDef)],
    ) -> f64 {
        let default = match op {
            BinaryOp::Eq | BinaryOp::NullSafeEq => EQ_SEL,
            BinaryOp::NotEq => 1.0 - EQ_SEL,
            BinaryOp::Lt | BinaryOp::LtEq | BinaryOp::Gt | BinaryOp::GtEq => RANGE_SEL,
            _ => return 1.0,
        };
        // Column on the left, flipping the comparison when it was on the right.
        let (col, lit, op) = match (column(left, tables), column(right, tables)) {
            (Some(c), None) => (c, right, op),
            (None, Some(c)) => {
                let flipped = match op {
                    BinaryOp::Lt => BinaryOp::Gt,
                    BinaryOp::LtEq => BinaryOp::GtEq,
                    BinaryOp::Gt => BinaryOp::Lt,
                    BinaryOp::GtEq => BinaryOp::LtEq,
                    other => other,
                };
                (c, left, flipped)
            }
            _ => return default,
        };
        let (def, c) = col;
        let Some(v) = value_for(lit, def, c) else {
            return default;
        };
        let known = match op {
            BinaryOp::Eq | BinaryOp::NullSafeEq => self
                .with_histogram(def, c, |h| h.eq_fraction(&v))
                .or_else(|| self.index_eq_fraction(def, c)),
            BinaryOp::NotEq => {
                self.with_histogram(def, c, |h| 1.0 - h.eq_fraction(&v) - h.null_fraction())
            }
            BinaryOp::Lt => {
                self.with_histogram(def, c, |h| h.range_fraction(None, Some((&v, false))))
            }
            BinaryOp::LtEq => {
                self.with_histogram(def, c, |h| h.range_fraction(None, Some((&v, true))))
            }
            BinaryOp::Gt => {
                self.with_histogram(def, c, |h| h.range_fraction(Some((&v, false)), None))
            }
            BinaryOp::GtEq => {
                self.with_histogram(def, c, |h| h.range_fraction(Some((&v, true)), None))
            }
            _ => None,
        };
        known.unwrap_or(default)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::database::Database;
    use crate::query::explain::explain_lines;
    use crate::query::plan::{IndexChoice, plan_select};
    use crate::stats::{IndexStats, TableStats};
    use crate::test_util::tmp;
    use crate::value::Value;
    use rustql_sql::{JoinKind, Statement, parse};
    use std::sync::Arc;

    fn plan_of(db: &Database, sql: &str) -> Plan {
        let Some(Statement::Select(sel)) = parse(sql).unwrap().pop() else {
            panic!("expected select");
        };
        plan_select(&Estimator::new(&db.shared), &sel).unwrap().plan
    }

    /// The WHERE clause of `SELECT 1 FROM t WHERE <cond>`.
    fn cond(cond: &str) -> Expr {
        let Some(Statement::Select(sel)) = parse(&format!("SELECT 1 FROM t WHERE {cond}"))
            .unwrap()
            .pop()
        else {
            panic!("expected select");
        };
        sel.selection.unwrap()
    }

    fn def(db: &Database, name: &str) -> Arc<TableDef> {
        db.shared.table_def(name).unwrap().unwrap()
    }

    /// Inserts rows `(i, i % b_mod, i % 5)` for `i` in `1..=n`.
    fn fill(db: &mut Database, n: i64, b_mod: i64) {
        let mut i = 1;
        while i <= n {
            let end = (i + 499).min(n);
            let values: Vec<String> = (i..=end)
                .map(|k| format!("({k}, {}, {})", k % b_mod, k % 5))
                .collect();
            db.execute(&format!("INSERT INTO t VALUES {}", values.join(", ")))
                .unwrap();
            i = end + 1;
        }
    }

    fn table(db: &mut Database) {
        db.execute("CREATE TABLE t (a INT PRIMARY KEY, b INT, c INT, INDEX ib (b))")
            .unwrap();
    }

    #[test]
    fn table_scan_estimate() {
        let (_g, p) = tmp();
        let mut db = Database::open(&p).unwrap();
        table(&mut db);
        fill(&mut db, 100, 10);
        db.execute("ANALYZE TABLE t").unwrap();
        let stats = db.shared.table_stats("t").unwrap();
        let leaf_pages = stats.index("PRIMARY").unwrap().leaf_pages as f64;
        let est = Estimator::new(&db.shared);
        assert!(est.has_stats(&def(&db, "t")));
        let e = est.estimate(&plan_of(&db, "SELECT * FROM t"));
        assert_eq!(e.rows, 100.0);
        assert_eq!(e.cost, leaf_pages * 1.0 + 10.0);
    }

    #[test]
    fn unique_lookup_is_one_row() {
        let (_g, p) = tmp();
        let mut db = Database::open(&p).unwrap();
        table(&mut db);
        fill(&mut db, 100, 10);
        let est = Estimator::new(&db.shared);
        assert!(!est.has_stats(&def(&db, "t")));
        let plan = plan_of(&db, "SELECT * FROM t WHERE a = 5");
        assert_eq!(est.estimate(&plan).rows, 1.0);
        db.execute("ANALYZE TABLE t").unwrap();
        let est = Estimator::new(&db.shared);
        assert_eq!(est.estimate(&plan).rows, 1.0);
    }

    #[test]
    fn dive_beats_ndiff() {
        let (_g, p) = tmp();
        let mut db = Database::open(&p).unwrap();
        table(&mut db);
        fill(&mut db, 10_000, 100);
        db.execute("ANALYZE TABLE t").unwrap();
        let est = Estimator::new(&db.shared);
        let plan = plan_of(&db, "SELECT * FROM t WHERE a BETWEEN 1 AND 100");
        assert!(matches!(plan, Plan::Project { ref input, .. }
            if matches!(**input, Plan::IndexScan { index: IndexChoice::Primary, .. })));
        let rows = est.estimate(&plan).rows;
        assert!((50.0..=200.0).contains(&rows), "{rows}");
    }

    #[test]
    fn default_selectivities() {
        let (_g, p) = tmp();
        let mut db = Database::open(&p).unwrap();
        db.execute("CREATE TABLE t (a INT PRIMARY KEY, b INT, c INT)")
            .unwrap();
        let t = def(&db, "t");
        let est = Estimator::new(&db.shared);
        let tables = [("t", &*t)];
        for (text, want) in [
            ("b = 1", 0.1),
            ("b < 1", 1.0 / 3.0),
            ("b BETWEEN 1 AND 2", 1.0 / 9.0),
            ("b IN (1, 2, 3)", 0.3),
            ("b IN (1, 2, 3, 4, 5, 6, 7, 8, 9)", 0.5),
            ("NOT (b = 1)", 0.9),
            ("b = 1 AND c = 2", 0.01),
            ("b = 1 OR c = 2", 0.19),
            ("b IS NULL", 0.1),
            ("t.b <> 1", 0.9),
            ("b IS NOT NULL", 0.9),
            ("b LIKE 'x%'", 1.0 / 9.0),
            ("1 > b", 1.0 / 3.0),
        ] {
            let got = est.selectivity(&cond(text), &tables);
            assert!((got - want).abs() < 1e-9, "{text}: {got} != {want}");
        }
    }

    #[test]
    fn histogram_selectivity() {
        let (_g, p) = tmp();
        let mut db = Database::open(&p).unwrap();
        table(&mut db);
        fill(&mut db, 100, 10);
        db.execute("ANALYZE TABLE t UPDATE HISTOGRAM ON c WITH 10 BUCKETS")
            .unwrap();
        let stats = db.shared.table_stats("t").unwrap();
        let (_, h) = stats.histograms.iter().find(|(c, _)| c == "c").unwrap();
        let want = h.eq_fraction(&Value::Int(2));
        assert!((want - 0.2).abs() < 1e-9, "{want}");
        let t = def(&db, "t");
        let est = Estimator::new(&db.shared);
        let got = est.selectivity(&cond("c = 2"), &[("t", &*t)]);
        assert_eq!(got, want);
        let got = est.selectivity(&cond("t.c < 2"), &[("t", &*t)]);
        assert!((got - 0.4).abs() < 1e-9, "{got}");
    }

    fn assert_finite(e: Estimate, what: &str) {
        assert!(
            e.rows.is_finite() && e.cost.is_finite() && e.rows >= 0.0 && e.cost >= 0.0,
            "{what}: {e:?}"
        );
    }

    #[test]
    fn zero_row_stats_estimate_finite() {
        let (_g, p) = tmp();
        let mut db = Database::open(&p).unwrap();
        table(&mut db);
        fill(&mut db, 100, 10);
        db.execute("ANALYZE TABLE t UPDATE HISTOGRAM ON c").unwrap();
        db.execute("ANALYZE TABLE t").unwrap();
        db.execute("DELETE FROM t").unwrap();
        db.execute("ANALYZE TABLE t").unwrap();
        let est = Estimator::new(&db.shared);
        for sql in [
            "SELECT * FROM t",
            "SELECT * FROM t WHERE b = 3",
            "SELECT * FROM t WHERE a > 3 AND c = 1",
            "SELECT * FROM t JOIN t u ON u.b = t.c",
            "SELECT * FROM t JOIN t u ON u.c = t.c",
            "SELECT * FROM t JOIN t u ON u.c < t.c",
            "SELECT b, COUNT(*) FROM t GROUP BY b ORDER BY b LIMIT 3",
            "SELECT DISTINCT c FROM t",
            "SELECT COUNT(*) FROM t",
        ] {
            let plan = plan_of(&db, sql);
            assert_finite(est.estimate(&plan), sql);
            for line in explain_lines(&plan, &est) {
                assert!(!line.contains("NaN") && !line.contains("inf"), "{line}");
            }
        }
    }

    #[test]
    fn stale_index_stats_use_defaults() {
        let (_g, p) = tmp();
        let mut db = Database::open(&p).unwrap();
        table(&mut db);
        let t = def(&db, "t");
        let lookup = |db: &Database| {
            let plan = Plan::IndexNestedLoopJoin {
                left: Box::new(Plan::SingleRow),
                table: Arc::clone(&t),
                label: "t".to_string(),
                index: IndexChoice::Secondary(0),
                keys: vec![Expr::Literal(rustql_sql::Literal::Int(1))],
                right_filter: None,
                kind: JoinKind::Inner,
                cond: None,
            };
            Estimator::new(&db.shared).estimate(&plan).rows
        };
        let stats = |n_diff: Vec<u64>| TableStats {
            rows: 1000,
            indexes: vec![
                IndexStats {
                    name: "PRIMARY".to_string(),
                    leaf_pages: 10,
                    height: 2,
                    n_diff: vec![1000],
                },
                IndexStats {
                    name: "ib".to_string(),
                    leaf_pages: 5,
                    height: 2,
                    n_diff,
                },
            ],
            histograms: Vec::new(),
        };
        // No statistics: 1000 rows / (1000 / 10).
        assert_eq!(lookup(&db), 10.0);
        db.shared.save_stats("t", stats(vec![500])).unwrap();
        assert_eq!(lookup(&db), 2.0);
        // Two n_diff entries for a one-column index: stale, ignored.
        db.shared.save_stats("t", stats(vec![500, 1000])).unwrap();
        assert_eq!(lookup(&db), 10.0);
        let mut s = stats(vec![500]);
        s.indexes.pop();
        db.shared.save_stats("t", s).unwrap();
        assert_eq!(lookup(&db), 10.0);
    }

    #[test]
    fn explain_has_estimates() {
        let (_g, p) = tmp();
        let mut db = Database::open(&p).unwrap();
        db.execute("CREATE TABLE u (id INT PRIMARY KEY, name VARCHAR(10))")
            .unwrap();
        db.execute("CREATE TABLE o (id INT PRIMARY KEY, uid INT, total INT)")
            .unwrap();
        let lines = |sql: &str| {
            let plan = plan_of(&db, sql);
            explain_lines(&plan, &Estimator::new(&db.shared)).join("\n")
        };
        // Defaults: 1000 rows over 10 leaf pages, height 2. Scan: 10 + 100;
        // filter 1/3; eq_ref (2 + 1) + 0.1 per outer row; sort
        // n log2 n * 0.05.
        assert_eq!(
            lines(
                "SELECT u.name, o.total FROM o JOIN u ON o.uid = u.id WHERE o.total > 100 \
                 ORDER BY u.name, o.total DESC LIMIT 10"
            ),
            "-> Limit: 10 row(s)  (cost=1283.01 rows=10)\n\
             \x20   -> Sort: u.name, o.total DESC  (cost=1283.01 rows=333)\n\
             \x20       -> Nested loop inner join  (cost=1143.33 rows=333)\n\
             \x20           -> Filter: (o.total > 100)  (cost=110.00 rows=333)\n\
             \x20               -> Table scan on o  (cost=110.00 rows=1000)\n\
             \x20           -> Single-row index lookup on u using PRIMARY (u.id = o.uid)  (cost=3.10 rows=1)"
        );
        // Hash join: 110 + 110 + 333.33 * 0.25 + 1000 * 0.1; rows
        // 1000 * 333.33 / max(ndv(u.id) = 1000 (unique key), ndv(o.uid) = 100).
        assert_eq!(
            lines(
                "SELECT u.name, o.total FROM u JOIN o ON o.uid = u.id WHERE o.total > 100 \
                 ORDER BY u.name, o.total DESC LIMIT 10"
            ),
            "-> Limit: 10 row(s)  (cost=543.01 rows=10)\n\
             \x20   -> Sort: u.name, o.total DESC  (cost=543.01 rows=333)\n\
             \x20       -> Inner hash join (u.id = o.uid)  (cost=403.33 rows=333)\n\
             \x20           -> Table scan on u  (cost=110.00 rows=1000)\n\
             \x20           -> Hash\n\
             \x20               -> Filter: (o.total > 100)  (cost=110.00 rows=333)\n\
             \x20                   -> Table scan on o  (cost=110.00 rows=1000)"
        );
        assert_eq!(lines("SELECT 1"), "-> Rows fetched before execution");
        assert_eq!(
            lines("SELECT id FROM u WHERE id < 0.5 LIMIT 1"),
            "-> Limit: 1 row(s)  (cost=110.00 rows=1)\n\
             \x20   -> Filter: (u.id < 0.5)  (cost=110.00 rows=333)\n\
             \x20       -> Table scan on u  (cost=110.00 rows=1000)"
        );
    }

    #[test]
    fn unique_key_one_row_despite_sampled_n_diff() {
        let (_g, p) = tmp();
        let mut db = Database::open(&p).unwrap();
        db.execute("CREATE TABLE t (a INT PRIMARY KEY, b INT, c INT, UNIQUE INDEX ub (b))")
            .unwrap();
        let t = def(&db, "t");
        let nulls: Vec<String> = (1..=40).map(|k| format!("({k}, NULL, 0)")).collect();
        db.execute(&format!("INSERT INTO t VALUES {}", nulls.join(", ")))
            .unwrap();
        let index = |name: &str, n_diff: u64| IndexStats {
            name: name.to_string(),
            leaf_pages: 10,
            height: 2,
            n_diff: vec![n_diff],
        };
        // Sampling undercounted both keys.
        db.shared
            .save_stats(
                "t",
                TableStats {
                    rows: 1000,
                    indexes: vec![index("PRIMARY", 400), index("ub", 250)],
                    histograms: Vec::new(),
                },
            )
            .unwrap();
        let est = Estimator::new(&db.shared);
        for index in [IndexChoice::Primary, IndexChoice::Secondary(0)] {
            assert_eq!(est.index_lookup(&t, index, 1).rows, 1.0, "{index:?}");
        }
        assert_eq!(est.column_ndv(&t, 1), 1000.0);
        assert_eq!(est.selectivity(&cond("b = 7"), &[("t", &*t)]), 0.001);
        // NULLs repeat: `b IS NULL` is no unique lookup, the dive counts them.
        let is_null = Plan::IndexScan {
            table: Arc::clone(&t),
            label: "t".to_string(),
            index: IndexChoice::Secondary(0),
            single_row: false,
            eq: vec![("b".to_string(), Value::Null)],
            lower: None,
            upper: None,
        };
        assert_eq!(est.estimate(&is_null).rows, 40.0);
    }

    #[test]
    fn column_ndv_and_eq_fraction_use_one_index() {
        let (_g, p) = tmp();
        let mut db = Database::open(&p).unwrap();
        db.execute(
            "CREATE TABLE t (a INT PRIMARY KEY, b INT, c INT, INDEX ib (b), INDEX ibc (b, c))",
        )
        .unwrap();
        let index = |name: &str, n_diff: Vec<u64>| IndexStats {
            name: name.to_string(),
            leaf_pages: 10,
            height: 2,
            n_diff,
        };
        // `ib`'s statistics do not fit it (stale); `ibc`'s do.
        db.shared
            .save_stats(
                "t",
                TableStats {
                    rows: 1000,
                    indexes: vec![
                        index("PRIMARY", vec![1000]),
                        index("ib", vec![7, 9]),
                        index("ibc", vec![50, 500]),
                    ],
                    histograms: Vec::new(),
                },
            )
            .unwrap();
        let t = def(&db, "t");
        let est = Estimator::new(&db.shared);
        assert_eq!(est.column_ndv(&t, 1), 50.0);
        assert_eq!(est.selectivity(&cond("b = 7"), &[("t", &*t)]), 1.0 / 50.0);
    }

    #[test]
    fn left_join_rows_at_least_left() {
        let (_g, p) = tmp();
        let mut db = Database::open(&p).unwrap();
        table(&mut db);
        fill(&mut db, 100, 10);
        db.execute("ANALYZE TABLE t").unwrap();
        let est = Estimator::new(&db.shared);
        // Every left row survives a left join, whatever the join's
        // selectivity (hash join, nested loop, index lookup).
        for sql in [
            "SELECT * FROM t LEFT JOIN t u ON u.c = t.c AND u.b = 1",
            "SELECT * FROM t LEFT JOIN t u ON u.c < t.c AND u.b = 1 AND u.c = 99",
            "SELECT * FROM t LEFT JOIN t u ON u.a = t.b AND u.c = 99",
        ] {
            let rows = est.estimate(&plan_of(&db, sql)).rows;
            assert!(rows >= 100.0, "{sql}: {rows}");
        }
        // An inner join may estimate fewer.
        let sql = "SELECT * FROM t JOIN t u ON u.a = t.b AND u.c = 99";
        assert!(est.estimate(&plan_of(&db, sql)).rows < 100.0, "{sql}");
    }

    #[test]
    fn estimate_tree_matches_estimate() {
        let (_g, p) = tmp();
        let mut db = Database::open(&p).unwrap();
        table(&mut db);
        fill(&mut db, 100, 10);
        db.execute("ANALYZE TABLE t").unwrap();
        let plan = plan_of(
            &db,
            "SELECT t.b, COUNT(*) FROM t JOIN t u ON u.b = t.c WHERE t.a > 3 \
             GROUP BY t.b ORDER BY t.b LIMIT 3",
        );
        let est = Estimator::new(&db.shared);
        let tree = est.estimate_tree(&plan);
        fn each<'p>(p: &'p Plan, out: &mut Vec<&'p Plan>) {
            out.push(p);
            match p {
                Plan::Filter { input, .. }
                | Plan::Distinct { input }
                | Plan::Sort { input, .. }
                | Plan::Limit { input, .. }
                | Plan::Project { input, .. }
                | Plan::Aggregate { input, .. } => each(input, out),
                Plan::NestedLoopJoin { left, right, .. } | Plan::HashJoin { left, right, .. } => {
                    each(left, out);
                    each(right, out);
                }
                Plan::IndexNestedLoopJoin { left, .. } => each(left, out),
                Plan::SingleRow
                | Plan::Derived { .. }
                | Plan::TableScan { .. }
                | Plan::IndexScan { .. } => {}
            }
        }
        let mut nodes = Vec::new();
        each(&plan, &mut nodes);
        assert!(nodes.len() >= 6, "{}", nodes.len());
        for node in nodes {
            assert_eq!(tree.get(node), Some(est.estimate(node)), "{node:?}");
        }
        let other = plan_of(&db, "SELECT 1 FROM t");
        assert_eq!(tree.get(&other), None);
    }
}
