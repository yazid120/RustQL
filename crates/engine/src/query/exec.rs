//! The executor: pull-based operators built from a plan. Each `next` returns one row;
//! only the hash-join build side, the nested-loop right side, the rows one index
//! lookup finds, `Aggregate`, `Sort` and `Distinct` hold rows in memory.
//!
//! A locking read (`SELECT ... FOR UPDATE / FOR SHARE`) is built with a
//! `RowLocking`: then every table read, joined tables included, is a
//! `LockingCursor` that locks each record it scans and reads its latest
//! version once the lock is granted (see `locking_scan`). A `Filter`
//! directly over such a scan reports each row it rejects (`reject_last`),
//! which READ COMMITTED unlocks at once.
//!
//! Any other read, with `@@rustql_vectorized` on, runs each subtree that
//! has batch operators (`batchable`) as column batches (`build_batch`),
//! turned back into rows where a row operator reads it (`BatchesToRows`).

use std::cell::RefCell;
use std::cmp::Ordering;
use std::collections::{BTreeMap, HashMap, HashSet, btree_map};
use std::ops::Bound;
use std::sync::Arc;
use std::time::{Duration, Instant};

use rustql_sql::{DataType, Expr, JoinKind};
use rustql_storage::{BTree, ReadMode};

use crate::catalog::{IndexDef, TableDef};
use crate::database::Shared;
use crate::encoding::decode_row;
use crate::error::{Error, Result};
use crate::eval::{EvalCtx, Scope, eval_ctx, is_true};
use crate::index::{KeyRange, entry_row, exact, key_range, open_tree};
use crate::locking_scan::LockingCursor;
use crate::query::Sources;
use crate::query::access::{Access, index_access};
use crate::query::aggregate::AggState;
use crate::query::keys::{hash_key, sort_cmp};
use crate::query::plan::{IndexChoice, Plan, Planned, table_scope};
use crate::query::subquery::{SubqueryRun, has_subquery};
use crate::rowlock::RowLocking;
use crate::session::unsupported;
use crate::value::Value;
use crate::vector::batch::{BOp, Batch, BatchOperator, BatchesToRows};
use crate::vector::expr::compile;
use crate::vector::ops::{BatchAggregate, BatchFilter, BatchHashJoin, BatchProject};
use crate::vector::scan::{BatchIndexScan, BatchTableScan};

pub(crate) type Row = Vec<Value>;

/// A source of rows, pulled one at a time.
pub(crate) trait Operator {
    /// The next row, or `None` once the input is exhausted.
    fn next(&mut self) -> Result<Option<Row>>;

    /// The row `next` just returned was rejected by the WHERE clause: a
    /// locking scan gives back under READ COMMITTED the locks it took for
    /// it. Nothing for other operators.
    fn reject_last(&mut self) -> Result<()> {
        Ok(())
    }
}

/// An operator whose rows may borrow the statement's `RowLocking`.
pub(crate) type Op<'a> = Box<dyn Operator + 'a>;

/// `@@rustql_batch_size`'s default and largest value.
pub(crate) const DEFAULT_BATCH_SIZE: usize = 1024;
pub(crate) const MAX_BATCH_SIZE: usize = 65536;

/// How the operators of one statement are built (the session's
/// `@@rustql_vectorized` and `@@rustql_batch_size`). A locking read is
/// always built with row operators, whatever these say.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct ExecOptions {
    pub vectorized: bool,
    pub batch_size: usize,
}

impl ExecOptions {
    /// Row-at-a-time operators only.
    pub(crate) const ROW: ExecOptions = ExecOptions {
        vectorized: false,
        batch_size: DEFAULT_BATCH_SIZE,
    };
}

/// Turns a plan into a tree of operators that read each table through its
/// database's `Shared` and `ReadMode` in `src`, or, with `lock`, as a
/// locking read: every table read locks what it scans and reads latest
/// versions (the modes are then unused); a table of another database is
/// read through its snapshot (a lock clause over one: 1235, see `build_node`).
/// Expressions run their subqueries through `ctx` (see `eval_ctx`).
pub(crate) fn build<'a>(
    plan: &Plan,
    src: &Sources<'a>,
    lock: Option<&'a RowLocking<'a>>,
    opts: ExecOptions,
    ctx: Option<&'a EvalCtx<'a>>,
) -> Result<Op<'a>> {
    build_with(plan, src, lock, None, opts, ctx)
}

/// `build` for `EXPLAIN ANALYZE`: the same operators, each node that has an
/// `EXPLAIN` line wrapped in a `Counted` that measures it into `counts`
/// (an index nested-loop join measures its lookup lines itself). Slots are
/// registered in the pre-order `explain_lines` prints lines in.
pub(crate) fn build_counted<'a>(
    plan: &Plan,
    src: &Sources<'a>,
    lock: Option<&'a RowLocking<'a>>,
    counts: &'a NodeCounts,
    opts: ExecOptions,
    ctx: Option<&'a EvalCtx<'a>>,
) -> Result<Op<'a>> {
    build_with(plan, src, lock, Some(counts), opts, ctx)
}

/// The operators of a subquery's or a derived table's query (`plan`), with
/// row operators: `build`, but measured when `src` measures (`Sources::
/// counts`), each line into its keyed slot (see `NodeCounts`), the whole
/// run into the slot of `heading` (`Line::Subquery` or `Line::Materialize`)
/// of `plan`. With `unprojected` (an `EXISTS`, whose select list is not
/// evaluated), a `Project` on top (under at most `Limit`s) is skipped.
pub(crate) fn build_inner<'a>(
    plan: &Plan,
    src: &Sources<'a>,
    lock: Option<&'a RowLocking<'a>>,
    ctx: Option<&'a EvalCtx<'a>>,
    heading: Line,
    unprojected: bool,
) -> Result<Op<'a>> {
    let Some(counts) = src.counts() else {
        return build_rows(plan, src, lock, None, ctx, unprojected);
    };
    counts.keyed(|| {
        let slot = counts.register(plan, heading);
        Ok(Box::new(Counted {
            input: build_rows(plan, src, lock, Some(counts), ctx, unprojected)?,
            counts,
            slot,
            state: CountedState::Idle,
        }) as Op<'a>)
    })
}

/// `build_inner`'s operators, without the heading's measurement.
fn build_rows<'a>(
    plan: &Plan,
    src: &Sources<'a>,
    lock: Option<&'a RowLocking<'a>>,
    counts: Option<&'a NodeCounts>,
    ctx: Option<&'a EvalCtx<'a>>,
    unprojected: bool,
) -> Result<Op<'a>> {
    match plan {
        Plan::Project { input, .. } if unprojected => {
            build_with(input, src, lock, counts, ExecOptions::ROW, ctx)
        }
        Plan::Limit {
            input,
            count,
            offset,
        } if unprojected => {
            let slot = counts.map(|c| (c, c.register(plan, Line::Node)));
            let limit: Op<'a> = Box::new(Limit {
                input: build_rows(input, src, lock, counts, ctx, true)?,
                count: *count,
                offset: *offset,
                emitted: 0,
            });
            Ok(match slot {
                Some((counts, slot)) => Box::new(Counted {
                    input: limit,
                    counts,
                    slot,
                    state: CountedState::Idle,
                }),
                None => limit,
            })
        }
        _ => build_with(plan, src, lock, counts, ExecOptions::ROW, ctx),
    }
}

#[cfg(test)]
thread_local! {
    /// How many times `build_with` has taken the batch path on this thread.
    static BATCH_PATHS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// `build`, measuring into `counts` when given (`build_counted`). Without
/// `counts` the operators are exactly the uncounted ones. A batchable plan
/// of a read that locks nothing, with `opts.vectorized`, is built as batch
/// operators behind one `BatchesToRows`; otherwise the node is a row
/// operator, whose inputs are built here in turn.
fn build_with<'a>(
    plan: &Plan,
    src: &Sources<'a>,
    lock: Option<&'a RowLocking<'a>>,
    counts: Option<&'a NodeCounts>,
    opts: ExecOptions,
    ctx: Option<&'a EvalCtx<'a>>,
) -> Result<Op<'a>> {
    if opts.vectorized && lock.is_none() && batchable(plan) {
        #[cfg(test)]
        BATCH_PATHS.with(|n| n.set(n.get() + 1));
        return Ok(Box::new(BatchesToRows::new(build_batch(
            plan, src, opts, counts,
        )?)));
    }
    let measured = !matches!(plan, Plan::Project { .. } | Plan::SingleRow);
    let Some(counts) = counts.filter(|_| measured) else {
        return build_node(plan, src, lock, counts, opts, ctx);
    };
    // Registered before the children: pre-order.
    let slot = counts.register(plan, Line::Node);
    Ok(Box::new(Counted {
        input: build_node(plan, src, lock, Some(counts), opts, ctx)?,
        counts,
        slot,
        state: CountedState::Idle,
    }))
}

/// The operator of `plan` itself; its inputs come from `build_with`.
fn build_node<'a>(
    plan: &Plan,
    src: &Sources<'a>,
    lock: Option<&'a RowLocking<'a>>,
    counts: Option<&'a NodeCounts>,
    opts: ExecOptions,
    ctx: Option<&'a EvalCtx<'a>>,
) -> Result<Op<'a>> {
    let build = |input: &Plan| build_with(input, src, lock, counts, opts, ctx);
    // A table of another database is read through its snapshot, never
    // locked: a write statement's default shared locks pass it by; a lock
    // clause over one is refused before the statement runs, and here too
    // should a caller have skipped that (ERROR 1235).
    let lock = match lock {
        Some(l) if leaf_table(plan).is_some_and(|t| t.other_db.is_some()) => {
            if !src.is_default_locking(l) {
                return Err(unsupported("locking reads of another database"));
            }
            None
        }
        l => l,
    };
    if let Some(lock) = lock {
        let scan = match plan {
            Plan::TableScan { table, .. } => Some((table, Access::Full)),
            Plan::IndexScan {
                table,
                index,
                single_row,
                eq,
                lower,
                upper,
                ..
            } => {
                let values: Vec<Value> = eq.iter().map(|(_, v)| v.clone()).collect();
                let access =
                    index_access(*index, *single_row, &values, lower.as_ref(), upper.as_ref());
                Some((table, access))
            }
            _ => None,
        };
        if let Some((table, access)) = scan {
            return Ok(Box::new(LockingScan {
                cursor: LockingCursor::open(src.own().0, table, &access)?,
                lock,
            }));
        }
    }
    Ok(match plan {
        Plan::SingleRow => Box::new(SingleRow { done: false }),
        // One inside a subquery is materialized here, on the subquery's
        // first run, and kept for the statement.
        Plan::Derived { id, planned, .. } => Box::new(DerivedScan {
            rows: match src.derived(*id) {
                Some(rows) => rows,
                None => src.keep_derived(*id, materialize(planned, src)?),
            },
            next: 0,
        }),
        Plan::TableScan { table, .. } => {
            let (iter, types) = open_table(src, table)?;
            Box::new(TableScan { iter, types })
        }
        Plan::IndexScan { .. } => {
            let (reader, iter) = open_index_scan(plan, src)?;
            Box::new(IndexScan { reader, iter })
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
            let columns = index.columns(table).unwrap_or_default();
            let key_types = columns
                .iter()
                .take(keys.len())
                .map(|&c| table.columns.get(c).map(|c| c.ty.clone()))
                .collect::<Option<Vec<_>>>()
                .filter(|t| t.len() == keys.len())
                .ok_or_else(|| Error::sql(1105, "Unknown error: lookup on a missing index"))?;
            let locked = lock.map(|lock| LockedLookup {
                db: src.own().0,
                lock,
                table: table.clone(),
                index: *index,
                // Equal values on every column of a unique index (a NULL
                // finds nothing, see `lookup`).
                eq_unique: keys.len() == columns.len() && index.unique(table),
            });
            let left_op = build(left)?;
            // The lookup lines follow the left input's in pre-order.
            let measured = counts.map(|counts| LookupCounts {
                counts,
                filter: right_filter
                    .as_ref()
                    .map(|_| counts.register(plan, Line::LookupFilter)),
                lookup: counts.register(plan, Line::Lookup),
            });
            Box::new(IndexNestedLoopJoin {
                left: left_op,
                reader: {
                    let (db, mode) = src.table(table)?;
                    IndexReader::open(db, table, *index, mode)?
                },
                keys: keys.clone(),
                key_types,
                left_scope: left.scope(),
                right_filter: right_filter.clone(),
                right_scope: table_scope(table, label),
                left_join: *kind == JoinKind::Left,
                cond: cond.clone(),
                scope: plan.scope(),
                right_width: table.columns.len(),
                found: Vec::new(),
                current: None,
                locked,
                measured,
                ctx,
            })
        }
        Plan::Filter { input, cond } => Box::new(Filter {
            input: build(input)?,
            cond: cond.clone(),
            scope: input.scope(),
            ctx,
        }),
        Plan::NestedLoopJoin {
            left,
            right,
            kind,
            cond,
        } => Box::new(NestedLoopJoin {
            left: build(left)?,
            right: Some(build(right)?),
            right_rows: Vec::new(),
            left_join: *kind == JoinKind::Left,
            cond: cond.clone(),
            scope: plan.scope(),
            right_width: right.scope().columns.len(),
            current: None,
            ctx,
        }),
        Plan::HashJoin {
            left,
            right,
            kind,
            keys,
            residual,
        } => Box::new(HashJoin {
            left: build(left)?,
            right: Some(build(right)?),
            table: HashMap::new(),
            left_join: *kind == JoinKind::Left,
            left_keys: keys.iter().map(|(l, _)| l.clone()).collect(),
            right_keys: keys.iter().map(|(_, r)| r.clone()).collect(),
            residual: residual.clone(),
            left_scope: left.scope(),
            right_scope: right.scope(),
            scope: plan.scope(),
            right_width: right.scope().columns.len(),
            current: None,
            ctx,
        }),
        Plan::Project { input, exprs } => Box::new(Project {
            input: build(input)?,
            exprs: exprs.clone(),
            scope: input.scope(),
            ctx,
        }),
        Plan::Aggregate { input, group, aggs } => Box::new(Aggregate {
            input: Some(build(input)?),
            group: group.clone(),
            aggs: aggs.clone(),
            scope: input.scope(),
            groups: BTreeMap::new().into_iter(),
            ctx,
        }),
        Plan::Distinct { input } => Box::new(Distinct {
            input: build(input)?,
            seen: HashSet::new(),
        }),
        Plan::Sort { input, keys } => Box::new(Sort {
            input: Some(build(input)?),
            keys: keys.clone(),
            scope: input.scope(),
            sorted: Vec::new().into_iter(),
            ctx,
        }),
        Plan::Limit {
            input,
            count,
            offset,
        } => Box::new(Limit {
            input: build(input)?,
            count: *count,
            offset: *offset,
            emitted: 0,
        }),
    })
}

/// The table a scan leaf reads, `None` for any other node.
fn leaf_table(plan: &Plan) -> Option<&TableDef> {
    match plan {
        Plan::TableScan { table, .. }
        | Plan::IndexScan { table, .. }
        | Plan::IndexNestedLoopJoin { table, .. } => Some(table),
        _ => None,
    }
}

/// A table's rows in key order, as its database's mode in `src` sees them,
/// and its column types: what a table scan reads.
fn open_table(
    src: &Sources<'_>,
    table: &TableDef,
) -> Result<(rustql_storage::RowIter, Vec<DataType>)> {
    let (db, mode) = src.table(table)?;
    let iter = db
        .tree(table)?
        .rows(Bound::Unbounded, Bound::Unbounded, mode.clone())?;
    Ok((iter, table.columns.iter().map(|c| c.ty.clone()).collect()))
}

/// The reader and the entries of an `IndexScan` plan's key range.
fn open_index_scan(plan: &Plan, src: &Sources<'_>) -> Result<(IndexReader, Entries)> {
    let Plan::IndexScan {
        table,
        index,
        eq,
        lower,
        upper,
        ..
    } = plan
    else {
        return Err(Error::sql(
            1105,
            "Unknown error: index scan of another plan node",
        ));
    };
    let values: Vec<Value> = eq.iter().map(|(_, v)| v.clone()).collect();
    let range = key_range(
        &values,
        lower.as_ref().map(|b| (&b.value, b.inclusive)),
        upper.as_ref().map(|b| (&b.value, b.inclusive)),
    );
    let (db, mode) = src.table(table)?;
    let reader = IndexReader::open(db, table, *index, mode)?;
    let iter = reader.range(&range)?;
    Ok((reader, iter))
}

/// Whether `plan` runs as batch operators: a chain of nodes that have one
/// over a scan, with no subquery or derived table anywhere in it (batch
/// operators run neither, and a hash join's build side is built without
/// the statement's subqueries). A node that gets one adds itself here and
/// to `build_batch_node`.
fn batchable(plan: &Plan) -> bool {
    if needs_rows(plan) {
        return false;
    }
    match plan {
        Plan::TableScan { .. } | Plan::IndexScan { .. } => true,
        Plan::Filter { input, .. }
        | Plan::Project { input, .. }
        | Plan::Aggregate { input, .. } => batchable(input),
        // The right (build) side is a row input of its own.
        Plan::HashJoin { left, .. } => batchable(left),
        _ => false,
    }
}

/// Whether `plan` or any node below it reads a derived table or evaluates a
/// subquery: such a plan is built with row operators only.
pub(crate) fn needs_rows(plan: &Plan) -> bool {
    if node_exprs(plan).into_iter().any(has_subquery) {
        return true;
    }
    match plan {
        Plan::Derived { .. } => true,
        Plan::SingleRow | Plan::TableScan { .. } | Plan::IndexScan { .. } => false,
        Plan::Filter { input, .. }
        | Plan::Project { input, .. }
        | Plan::Aggregate { input, .. }
        | Plan::Distinct { input }
        | Plan::Sort { input, .. }
        | Plan::Limit { input, .. }
        | Plan::IndexNestedLoopJoin { left: input, .. } => needs_rows(input),
        Plan::NestedLoopJoin { left, right, .. } | Plan::HashJoin { left, right, .. } => {
            needs_rows(left) || needs_rows(right)
        }
    }
}

/// The expressions `plan`'s own node evaluates (not its inputs').
pub(crate) fn node_exprs(plan: &Plan) -> Vec<&Expr> {
    match plan {
        Plan::SingleRow
        | Plan::Derived { .. }
        | Plan::TableScan { .. }
        | Plan::IndexScan { .. }
        | Plan::Distinct { .. }
        | Plan::Limit { .. } => Vec::new(),
        Plan::Filter { cond, .. } => vec![cond],
        Plan::NestedLoopJoin { cond, .. } => cond.iter().collect(),
        Plan::HashJoin { keys, residual, .. } => keys
            .iter()
            .flat_map(|(l, r)| [l, r])
            .chain(residual)
            .collect(),
        Plan::IndexNestedLoopJoin {
            keys,
            right_filter,
            cond,
            ..
        } => keys.iter().chain(right_filter).chain(cond).collect(),
        Plan::Aggregate { group, aggs, .. } => group.iter().chain(aggs).collect(),
        Plan::Project { exprs, .. } => exprs.iter().collect(),
        Plan::Sort { keys, .. } => keys.iter().map(|(e, _)| e).collect(),
    }
}

/// The batch operators of a `batchable` plan, measuring into `counts` when
/// given: each node with an `EXPLAIN` line is wrapped in a `CountedBatch`,
/// its slot registered in the same pre-order `build_with` registers in.
fn build_batch<'a>(
    plan: &Plan,
    src: &Sources<'a>,
    opts: ExecOptions,
    counts: Option<&'a NodeCounts>,
) -> Result<BOp<'a>> {
    let measured = !matches!(plan, Plan::Project { .. } | Plan::SingleRow);
    let Some(slot_counts) = counts.filter(|_| measured) else {
        return build_batch_node(plan, src, opts, counts);
    };
    // Registered before the children: pre-order.
    let slot = slot_counts.register(plan, Line::Node);
    slot_counts.count_batches(slot);
    Ok(Box::new(CountedBatch {
        input: build_batch_node(plan, src, opts, counts)?,
        counts: slot_counts,
        slot,
        state: CountedState::Idle,
    }))
}

/// The batch operator of `plan` itself; its input comes from `build_batch`.
/// Expressions are compiled against the scope of the input whose batches
/// they are evaluated over.
fn build_batch_node<'a>(
    plan: &Plan,
    src: &Sources<'a>,
    opts: ExecOptions,
    counts: Option<&'a NodeCounts>,
) -> Result<BOp<'a>> {
    let build = |input: &Plan| build_batch(input, src, opts, counts);
    Ok(match plan {
        Plan::Filter { input, cond } => Box::new(BatchFilter::new(
            build(input)?,
            compile(cond, &input.scope()),
        )),
        Plan::Project { input, exprs } => {
            let scope = input.scope();
            let exprs = exprs.iter().map(|e| compile(e, &scope)).collect();
            Box::new(BatchProject::new(build(input)?, exprs))
        }
        Plan::Aggregate { input, group, aggs } => {
            let scope = input.scope();
            let group = group.iter().map(|e| compile(e, &scope)).collect();
            let args = aggs
                .iter()
                .map(|a| match a {
                    Expr::Aggregate { arg, .. } => arg.as_deref().map(|e| compile(e, &scope)),
                    // Not an aggregate (a planner bug): `AggState::add_row`
                    // reports it at the first row, as the row path does.
                    _ => None,
                })
                .collect();
            Box::new(BatchAggregate::new(
                build(input)?,
                group,
                aggs.clone(),
                args,
                opts.batch_size,
            ))
        }
        Plan::HashJoin {
            left,
            right,
            kind,
            keys,
            residual,
        } => {
            let left_scope = left.scope();
            let left_keys = keys.iter().map(|(l, _)| compile(l, &left_scope)).collect();
            let residual = residual.as_ref().map(|r| compile(r, &plan.scope()));
            // Left before right: the pre-order the row `HashJoin` registers in.
            let left_op = build(left)?;
            let right_op = build_with(right, src, None, counts, opts, None)?;
            Box::new(BatchHashJoin::new(
                left_op,
                right_op,
                *kind == JoinKind::Left,
                left_keys,
                keys.iter().map(|(_, r)| r.clone()).collect(),
                right.scope(),
                residual,
                right.scope().columns.len(),
                opts.batch_size,
            ))
        }
        Plan::TableScan { table, .. } => {
            let (iter, types) = open_table(src, table)?;
            Box::new(BatchTableScan::new(iter, types, opts.batch_size))
        }
        Plan::IndexScan { .. } => {
            let (reader, iter) = open_index_scan(plan, src)?;
            Box::new(BatchIndexScan::new(reader, iter, opts.batch_size))
        }
        _ => {
            return Err(Error::sql(
                1105,
                "Unknown error: no batch operator for this plan node",
            ));
        }
    })
}

/// Which `EXPLAIN` line of a plan node a `NodeCounts` slot measures.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) enum Line {
    /// The node's own line.
    Node,
    /// An index nested-loop join's `Filter:` line over its lookup.
    LookupFilter,
    /// An index nested-loop join's index lookup line.
    Lookup,
    /// A subquery's `Select #N` heading, keyed by its plan's top node: one
    /// loop per run, the rows each run returned.
    Subquery,
    /// A derived table's `Materialize` line, keyed by its query's top node.
    Materialize,
}

/// What `EXPLAIN ANALYZE` measured on one line: the rows returned over all
/// loops, the loops (starts of the operator), and for the last loop the
/// time from its start to its first row and to its last row (or its end).
/// A batch operator's line also counts the batches it returned; `batches`
/// is `None` on a row operator's.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub(crate) struct Actual {
    pub rows: u64,
    pub loops: u64,
    pub first: Duration,
    pub last: Duration,
    pub batches: Option<u64>,
}

/// One measured line, keyed by the plan node (by address: the plan the
/// operators were built from outlives the counts' use) and its `Line`.
struct Slot {
    node: *const Plan,
    line: Line,
    actual: Actual,
    /// The start of the current loop.
    started: Option<Instant>,
    /// The current loop has returned a row (or ended).
    first_seen: bool,
}

impl Slot {
    /// Time since the current loop started.
    fn elapsed(&self) -> Duration {
        self.started.map(|s| s.elapsed()).unwrap_or_default()
    }
}

/// The measurements of one `EXPLAIN ANALYZE` run, one slot per measured
/// line. The statement's own plan registers its slots in the pre-order
/// `explain_lines` prints (`build_counted`), and the walk takes them in
/// that order. The plans of subqueries and derived tables are built when
/// they run (a correlated one once per run), so they register keyed by
/// node and line instead (`keyed`): every build of a node measures into
/// its one slot, and the walk finds it by its node.
#[derive(Default)]
pub(crate) struct NodeCounts {
    slots: RefCell<Vec<Slot>>,
    /// The slots of the statement's own plan, in registration order.
    seq: RefCell<Vec<usize>>,
    /// The keyed slots.
    keys: RefCell<HashMap<(*const Plan, Line), usize>>,
    /// Whether slots are registered keyed now.
    keyed: std::cell::Cell<bool>,
}

impl NodeCounts {
    pub(crate) fn new() -> NodeCounts {
        NodeCounts::default()
    }

    /// The number of slots of the statement's own plan.
    pub(crate) fn len(&self) -> usize {
        self.seq.borrow().len()
    }

    /// Adds the slot of `line` of `node`; returns its index. Keyed (see
    /// `keyed`), the node's slot if it has one already.
    fn register(&self, node: &Plan, line: Line) -> usize {
        let key = (std::ptr::from_ref(node), line);
        if self.keyed.get()
            && let Some(&i) = self.keys.borrow().get(&key)
        {
            return i;
        }
        let mut slots = self.slots.borrow_mut();
        slots.push(Slot {
            node: key.0,
            line,
            actual: Actual::default(),
            started: None,
            first_seen: false,
        });
        let i = slots.len() - 1;
        if self.keyed.get() {
            self.keys.borrow_mut().insert(key, i);
        } else {
            self.seq.borrow_mut().push(i);
        }
        i
    }

    /// Runs `f` (the build of a subquery's or derived table's plan) with
    /// slots registered keyed.
    fn keyed<R>(&self, f: impl FnOnce() -> R) -> R {
        let was = self.keyed.replace(true);
        let r = f();
        self.keyed.set(was);
        r
    }

    /// Runs `f` on slot `i`.
    fn with(&self, i: usize, f: impl FnOnce(&mut Slot)) {
        if let Some(s) = self.slots.borrow_mut().get_mut(i) {
            f(s);
        }
    }

    /// Slot `i` starts a loop.
    fn begin(&self, i: usize) {
        self.with(i, |s| {
            s.actual.loops += 1;
            s.started = Some(Instant::now());
            s.first_seen = false;
            s.actual.first = Duration::ZERO;
            s.actual.last = Duration::ZERO;
        });
    }

    /// Slot `i` measures a batch operator: it counts batches from zero.
    fn count_batches(&self, i: usize) {
        self.with(i, |s| s.actual.batches = Some(0));
    }

    /// Slot `i`'s current loop returns one batch of `rows` active rows.
    fn end_one_batch(&self, i: usize, rows: u64) {
        self.end_batch(i, rows);
        self.with(i, |s| *s.actual.batches.get_or_insert(0) += 1);
    }

    /// Slot `i`'s current loop returns `rows` rows at once (none: it ends).
    fn end_batch(&self, i: usize, rows: u64) {
        self.with(i, |s| {
            let t = s.elapsed();
            s.actual.rows += rows;
            if !s.first_seen {
                s.first_seen = true;
                s.actual.first = t;
            }
            s.actual.last = t;
        });
    }

    /// Slot `i`'s measurement, if it is `line` of `node`; `None` when the
    /// slot measures another line (the caller's walk is out of step).
    pub(crate) fn actual(&self, i: usize, node: &Plan, line: Line) -> Option<Actual> {
        let i = *self.seq.borrow().get(i)?;
        let slots = self.slots.borrow();
        let s = slots.get(i)?;
        (std::ptr::eq(s.node, node) && s.line == line).then_some(s.actual)
    }

    /// The measurement of `line` of `node` in a subquery's or derived
    /// table's plan; `None` when it was never built (never run).
    pub(crate) fn keyed_actual(&self, node: &Plan, line: Line) -> Option<Actual> {
        let i = *self.keys.borrow().get(&(std::ptr::from_ref(node), line))?;
        self.slots.borrow().get(i).map(|s| s.actual)
    }
}

/// Where a `Counted` is: not started, running its one loop, or done.
#[derive(Clone, Copy, PartialEq, Eq)]
enum CountedState {
    Idle,
    Running,
    Done,
}

/// Passes its input's rows through, measuring them into one slot. Every
/// operator is started once (inputs that are read again are read into
/// memory), so a counted node runs at most one loop.
struct Counted<'a> {
    input: Op<'a>,
    counts: &'a NodeCounts,
    slot: usize,
    state: CountedState,
}

impl Operator for Counted<'_> {
    fn next(&mut self) -> Result<Option<Row>> {
        if self.state == CountedState::Idle {
            self.state = CountedState::Running;
            self.counts.begin(self.slot);
        }
        let row = self.input.next()?;
        if self.state == CountedState::Running {
            self.counts.end_batch(self.slot, u64::from(row.is_some()));
            if row.is_none() {
                self.state = CountedState::Done;
            }
        }
        Ok(row)
    }

    fn reject_last(&mut self) -> Result<()> {
        self.input.reject_last()
    }
}

/// `Counted` for a batch operator: passes its input's batches through,
/// measuring their active rows and counting them into one slot.
struct CountedBatch<'a> {
    input: BOp<'a>,
    counts: &'a NodeCounts,
    slot: usize,
    state: CountedState,
}

impl BatchOperator for CountedBatch<'_> {
    fn next_batch(&mut self) -> Result<Option<Batch>> {
        if self.state == CountedState::Idle {
            self.state = CountedState::Running;
            self.counts.begin(self.slot);
        }
        let batch = self.input.next_batch()?;
        if self.state == CountedState::Running {
            match &batch {
                Some(b) => self.counts.end_one_batch(self.slot, b.active() as u64),
                None => {
                    self.counts.end_batch(self.slot, 0);
                    self.state = CountedState::Done;
                }
            }
        }
        Ok(batch)
    }
}

/// `left` followed by `right`.
fn joined(left: &[Value], right: &[Value]) -> Row {
    let mut row = Vec::with_capacity(left.len() + right.len());
    row.extend_from_slice(left);
    row.extend_from_slice(right);
    row
}

/// `left` followed by `width` NULLs: a left-join row without a match.
pub(crate) fn null_extended(mut left: Row, width: usize) -> Row {
    left.resize(left.len() + width, Value::Null);
    left
}

/// True when `cond` is absent or evaluates to true on `row`.
fn passes(
    cond: Option<&Expr>,
    scope: &Scope,
    row: &[Value],
    ctx: Option<&EvalCtx<'_>>,
) -> Result<bool> {
    match cond {
        Some(c) => Ok(is_true(&eval_ctx(c, scope, row, ctx)?)),
        None => Ok(true),
    }
}

/// Every remaining row of `input`.
fn drain(mut input: Op<'_>) -> Result<Vec<Row>> {
    let mut rows = Vec::new();
    while let Some(row) = input.next()? {
        rows.push(row);
    }
    Ok(rows)
}

/// One empty row, once.
struct SingleRow {
    done: bool,
}

impl Operator for SingleRow {
    fn next(&mut self) -> Result<Option<Row>> {
        if self.done {
            return Ok(None);
        }
        self.done = true;
        Ok(Some(Vec::new()))
    }
}

/// The rows of a materialized derived table, in the order its query gave
/// them.
struct DerivedScan {
    rows: Arc<Vec<Row>>,
    next: usize,
}

impl Operator for DerivedScan {
    fn next(&mut self) -> Result<Option<Row>> {
        let row = self.rows.get(self.next).cloned();
        self.next += 1;
        Ok(row)
    }
}

/// The rows of a derived table's query (`planned`), run to the end through
/// `src` with row operators, locking as its own lock clause (or the
/// statement's default) says (`Sources::locking`), its own subqueries run
/// through a context of their own; only the visible columns are kept (not
/// the hidden `ORDER BY` ones).
pub(crate) fn materialize(planned: &Planned, src: &Sources<'_>) -> Result<Vec<Row>> {
    let lock = src.locking(planned.lock.as_ref())?;
    let ctx = EvalCtx::new(SubqueryRun::new(&planned.subqueries), src);
    let ctx = (!planned.subqueries.is_empty()).then_some(&ctx);
    let mut top = build_inner(&planned.plan, src, lock, ctx, Line::Materialize, false)?;
    let mut rows = Vec::new();
    while let Some(mut row) = top.next()? {
        row.truncate(planned.visible);
        rows.push(row);
    }
    Ok(rows)
}

/// Every row of a table in key order, decoded as it is pulled.
pub(crate) struct TableScan {
    pub(crate) iter: rustql_storage::RowIter,
    pub(crate) types: Vec<DataType>,
}

impl Operator for TableScan {
    fn next(&mut self) -> Result<Option<Row>> {
        match self.iter.next() {
            None => Ok(None),
            Some(entry) => {
                let (_, bytes) = entry?;
                Ok(Some(decode_row(&bytes, &self.types)?))
            }
        }
    }
}

/// `(key, value)` entries of a tree, in key order.
pub(crate) type Entries = Box<dyn Iterator<Item = rustql_storage::Result<(Vec<u8>, Vec<u8>)>>>;

/// Reads a table's rows, as its `ReadMode` sees them, through one of its
/// indexes. Over the table tree (`secondary` is `None`) entries are rows.
/// Over a secondary index each entry's value is a clustered key; its row
/// is kept only if it exists for the mode and its values still match the
/// entry, so stale entries (left behind by updates and deletes until purge)
/// find nothing and each row comes back at most once.
pub(crate) struct IndexReader {
    pub(crate) table: BTree,
    pub(crate) secondary: Option<(IndexDef, BTree)>,
    pub(crate) mode: ReadMode,
    pub(crate) types: Vec<DataType>,
}

impl IndexReader {
    pub(crate) fn open(
        db: &Shared,
        table: &TableDef,
        index: IndexChoice,
        mode: &ReadMode,
    ) -> Result<IndexReader> {
        let secondary = match index {
            IndexChoice::Primary => None,
            IndexChoice::Secondary(i) => {
                let idx = table.indexes.get(i).ok_or_else(|| {
                    Error::sql(1105, "Unknown error: index scan on a missing index")
                })?;
                Some((idx.clone(), open_tree(db, idx)?))
            }
        };
        Ok(IndexReader {
            table: db.tree(table)?,
            secondary,
            mode: mode.clone(),
            types: table.columns.iter().map(|c| c.ty.clone()).collect(),
        })
    }

    /// The entries of a key range, in key order; `row` turns each into its row.
    pub(crate) fn range(&self, range: &KeyRange) -> Result<Entries> {
        let (lower, upper) = (
            range.lower.as_ref().map(Vec::as_slice),
            range.upper.as_ref().map(Vec::as_slice),
        );
        Ok(match &self.secondary {
            None => Box::new(self.table.rows(lower, upper, self.mode.clone())?),
            Some((_, tree)) => Box::new(tree.range(lower, upper)?),
        })
    }

    /// The row of one entry of `range`, `None` for a stale entry.
    pub(crate) fn row(
        &self,
        entry: rustql_storage::Result<(Vec<u8>, Vec<u8>)>,
    ) -> Result<Option<Row>> {
        let (key, value) = entry?;
        match &self.secondary {
            None => Ok(Some(decode_row(&value, &self.types)?)),
            Some((idx, _)) => entry_row(&self.table, &self.types, idx, &key, &value, &self.mode),
        }
    }
}

/// The rows of a key range, in key order, decoded as they are pulled.
struct IndexScan {
    reader: IndexReader,
    iter: Entries,
}

impl Operator for IndexScan {
    fn next(&mut self) -> Result<Option<Row>> {
        for entry in self.iter.by_ref() {
            if let Some(row) = self.reader.row(entry)? {
                return Ok(Some(row));
            }
        }
        Ok(None)
    }
}

/// A locking read's scan of one table (`LockingCursor`): its live rows'
/// latest versions, each locked before it is read.
struct LockingScan<'a> {
    cursor: LockingCursor,
    lock: &'a RowLocking<'a>,
}

impl Operator for LockingScan<'_> {
    fn next(&mut self) -> Result<Option<Row>> {
        Ok(self.cursor.next(self.lock)?.map(|(_, row)| row))
    }

    fn reject_last(&mut self) -> Result<()> {
        self.cursor.reject_last(self.lock)
    }
}

struct Filter<'a> {
    input: Op<'a>,
    cond: Expr,
    scope: Scope,
    ctx: Option<&'a EvalCtx<'a>>,
}

impl Operator for Filter<'_> {
    fn next(&mut self) -> Result<Option<Row>> {
        while let Some(row) = self.input.next()? {
            if is_true(&eval_ctx(&self.cond, &self.scope, &row, self.ctx)?) {
                return Ok(Some(row));
            }
            self.input.reject_last()?;
        }
        Ok(None)
    }
}

/// The left row being joined and how far its matches have got.
struct Probe {
    row: Row,
    /// Next candidate index (right rows, or the matching bucket).
    pos: usize,
    matched: bool,
    /// Hash join only: the probe key, `None` when a key value is NULL.
    key: Option<Vec<u8>>,
}

/// Continues joining the left row in `current` against `candidates` (the right rows it
/// may match). Returns the next joined row that passes `cond`. Once the candidates run
/// out, clears `current` and returns the NULL-extended left row if this is a left join
/// and nothing matched, else `None` (the caller then pulls the next left row).
fn probe_next(
    current: &mut Option<Probe>,
    candidates: &[Row],
    cond: Option<&Expr>,
    scope: &Scope,
    left_join: bool,
    right_width: usize,
    ctx: Option<&EvalCtx<'_>>,
) -> Result<Option<Row>> {
    let Some(probe) = current.as_mut() else {
        return Ok(None);
    };
    while let Some(r) = candidates.get(probe.pos) {
        probe.pos += 1;
        let row = joined(&probe.row, r);
        if passes(cond, scope, &row, ctx)? {
            probe.matched = true;
            return Ok(Some(row));
        }
    }
    match current.take() {
        Some(done) if left_join && !done.matched => Ok(Some(null_extended(done.row, right_width))),
        _ => Ok(None),
    }
}

struct NestedLoopJoin<'a> {
    left: Op<'a>,
    /// The right input until it has been read into `right_rows`.
    right: Option<Op<'a>>,
    right_rows: Vec<Row>,
    left_join: bool,
    cond: Option<Expr>,
    /// Scope of the concatenated row.
    scope: Scope,
    right_width: usize,
    current: Option<Probe>,
    ctx: Option<&'a EvalCtx<'a>>,
}

impl Operator for NestedLoopJoin<'_> {
    fn next(&mut self) -> Result<Option<Row>> {
        if let Some(right) = self.right.take() {
            self.right_rows = drain(right)?;
        }
        loop {
            if self.current.is_none() {
                match self.left.next()? {
                    None => return Ok(None),
                    Some(row) => {
                        self.current = Some(Probe {
                            row,
                            pos: 0,
                            matched: false,
                            key: None,
                        })
                    }
                }
            }
            let out = probe_next(
                &mut self.current,
                &self.right_rows,
                self.cond.as_ref(),
                &self.scope,
                self.left_join,
                self.right_width,
                self.ctx,
            )?;
            if out.is_some() {
                return Ok(out);
            }
        }
    }
}

struct HashJoin<'a> {
    left: Op<'a>,
    /// The right input until it has been read into `table`.
    right: Option<Op<'a>>,
    /// Right rows by key, in right-input order within a bucket.
    table: HashMap<Vec<u8>, Vec<Row>>,
    left_join: bool,
    left_keys: Vec<Expr>,
    right_keys: Vec<Expr>,
    residual: Option<Expr>,
    left_scope: Scope,
    right_scope: Scope,
    /// Scope of the concatenated row.
    scope: Scope,
    right_width: usize,
    current: Option<Probe>,
    ctx: Option<&'a EvalCtx<'a>>,
}

/// The key of `row`, or `None` if any key value is NULL (a NULL key never matches).
fn key_of(
    exprs: &[Expr],
    scope: &Scope,
    row: &[Value],
    ctx: Option<&EvalCtx<'_>>,
) -> Result<Option<Vec<u8>>> {
    let mut values = Vec::with_capacity(exprs.len());
    for e in exprs {
        let v = eval_ctx(e, scope, row, ctx)?;
        if v == Value::Null {
            return Ok(None);
        }
        values.push(v);
    }
    Ok(Some(hash_key(&values)))
}

/// Every row of `right` by its key over `keys`, in input order within a
/// bucket; rows with a NULL key are left out. The build side of a hash join,
/// row or batch.
pub(crate) fn hash_table(
    mut right: Op<'_>,
    keys: &[Expr],
    scope: &Scope,
    ctx: Option<&EvalCtx<'_>>,
) -> Result<HashMap<Vec<u8>, Vec<Row>>> {
    let mut table: HashMap<Vec<u8>, Vec<Row>> = HashMap::new();
    while let Some(row) = right.next()? {
        if let Some(key) = key_of(keys, scope, &row, ctx)? {
            table.entry(key).or_default().push(row);
        }
    }
    Ok(table)
}

impl Operator for HashJoin<'_> {
    fn next(&mut self) -> Result<Option<Row>> {
        if let Some(right) = self.right.take() {
            self.table = hash_table(right, &self.right_keys, &self.right_scope, self.ctx)?;
        }
        loop {
            if self.current.is_none() {
                match self.left.next()? {
                    None => return Ok(None),
                    Some(row) => {
                        let key = key_of(&self.left_keys, &self.left_scope, &row, self.ctx)?;
                        self.current = Some(Probe {
                            row,
                            pos: 0,
                            matched: false,
                            key,
                        })
                    }
                }
            }
            let bucket = self
                .current
                .as_ref()
                .and_then(|p| p.key.as_ref())
                .and_then(|k| self.table.get(k))
                .map_or(&[][..], Vec::as_slice);
            let out = probe_next(
                &mut self.current,
                bucket,
                self.residual.as_ref(),
                &self.scope,
                self.left_join,
                self.right_width,
                self.ctx,
            )?;
            if out.is_some() {
                return Ok(out);
            }
        }
    }
}

/// For each left row, looks the right table up through an index on the left row's
/// `keys` (converted exactly to the index column types), keeps the found rows that
/// pass `right_filter`, then joins them like a nested loop over those rows.
struct IndexNestedLoopJoin<'a> {
    left: Op<'a>,
    reader: IndexReader,
    /// Left-input exprs, one per leading index column.
    keys: Vec<Expr>,
    /// The types of the leading index columns `keys` probe.
    key_types: Vec<DataType>,
    left_scope: Scope,
    right_filter: Option<Expr>,
    right_scope: Scope,
    left_join: bool,
    cond: Option<Expr>,
    /// Scope of the concatenated row.
    scope: Scope,
    right_width: usize,
    /// The right rows found for the current left row.
    found: Vec<Row>,
    current: Option<Probe>,
    /// A locking read's: the lookups lock what they scan.
    locked: Option<LockedLookup<'a>>,
    /// `EXPLAIN ANALYZE`'s: where the lookups are measured.
    measured: Option<LookupCounts<'a>>,
    ctx: Option<&'a EvalCtx<'a>>,
}

/// The `NodeCounts` slots of an index nested-loop join's lookup lines: one
/// loop per lookup. `lookup` counts the rows the index finds, `filter` (the
/// line of `right_filter`, if any) those that pass it. A lookup hands its
/// rows over at once, so their first and last row times are the same.
struct LookupCounts<'a> {
    counts: &'a NodeCounts,
    filter: Option<usize>,
    lookup: usize,
}

impl LookupCounts<'_> {
    fn begin(&self) {
        self.counts.begin(self.lookup);
        if let Some(f) = self.filter {
            self.counts.begin(f);
        }
    }

    /// The lookup found `found` rows, `kept` of which pass the filter.
    fn end(&self, found: u64, kept: u64) {
        self.counts.end_batch(self.lookup, found);
        if let Some(f) = self.filter {
            self.counts.end_batch(f, kept);
        }
    }
}

/// How an index nested-loop join of a locking read looks rows up: a
/// `LockingCursor` per left row over the index range of its key values.
struct LockedLookup<'a> {
    db: &'a Shared,
    lock: &'a RowLocking<'a>,
    table: Arc<TableDef>,
    index: IndexChoice,
    eq_unique: bool,
}

impl IndexNestedLoopJoin<'_> {
    /// The right rows for `left` that pass `right_filter`, and how many rows the
    /// index found before the filter. A key that is NULL or does not convert
    /// exactly to its column type finds nothing.
    fn lookup(&self, left: &[Value]) -> Result<(Vec<Row>, u64)> {
        let mut values = Vec::with_capacity(self.keys.len());
        for (e, ty) in self.keys.iter().zip(&self.key_types) {
            match exact(&eval_ctx(e, &self.left_scope, left, self.ctx)?, ty) {
                Some(Value::Null) | None => return Ok((Vec::new(), 0)),
                Some(v) => values.push(v),
            }
        }
        let mut rows = Vec::new();
        let mut found = 0;
        if let Some(l) = &self.locked {
            let access = index_access(l.index, l.eq_unique, &values, None, None);
            let mut cursor = LockingCursor::open(l.db, &l.table, &access)?;
            while let Some((_, row)) = cursor.next(l.lock)? {
                found += 1;
                if passes(
                    self.right_filter.as_ref(),
                    &self.right_scope,
                    &row,
                    self.ctx,
                )? {
                    rows.push(row);
                } else {
                    cursor.reject_last(l.lock)?;
                }
            }
            return Ok((rows, found));
        }
        for entry in self.reader.range(&key_range(&values, None, None))? {
            let Some(row) = self.reader.row(entry)? else {
                continue;
            };
            found += 1;
            if passes(
                self.right_filter.as_ref(),
                &self.right_scope,
                &row,
                self.ctx,
            )? {
                rows.push(row);
            }
        }
        Ok((rows, found))
    }
}

impl Operator for IndexNestedLoopJoin<'_> {
    fn next(&mut self) -> Result<Option<Row>> {
        loop {
            if self.current.is_none() {
                match self.left.next()? {
                    None => return Ok(None),
                    Some(row) => {
                        if let Some(m) = &self.measured {
                            m.begin();
                        }
                        let (rows, found) = self.lookup(&row)?;
                        if let Some(m) = &self.measured {
                            m.end(found, rows.len() as u64);
                        }
                        self.found = rows;
                        self.current = Some(Probe {
                            row,
                            pos: 0,
                            matched: false,
                            key: None,
                        });
                    }
                }
            }
            let out = probe_next(
                &mut self.current,
                &self.found,
                self.cond.as_ref(),
                &self.scope,
                self.left_join,
                self.right_width,
                self.ctx,
            )?;
            if out.is_some() {
                return Ok(out);
            }
        }
    }
}

struct Project<'a> {
    input: Op<'a>,
    exprs: Vec<Expr>,
    scope: Scope,
    ctx: Option<&'a EvalCtx<'a>>,
}

impl Operator for Project<'_> {
    fn next(&mut self) -> Result<Option<Row>> {
        let Some(row) = self.input.next()? else {
            return Ok(None);
        };
        let mut out = Vec::with_capacity(self.exprs.len());
        for e in &self.exprs {
            out.push(eval_ctx(e, &self.scope, &row, self.ctx)?);
        }
        Ok(Some(out))
    }
}

/// Reads its whole input into groups keyed by `hash_key` of the group values (so NULLs
/// group together and `1` meets `1.0`), then returns one row per group in key order:
/// the group values (of the group's first row) followed by the finished aggregates.
/// Without group expressions there is exactly one group, even for no input.
struct Aggregate<'a> {
    /// The input until it has been read into `groups`.
    input: Option<Op<'a>>,
    group: Vec<Expr>,
    aggs: Vec<Expr>,
    /// Scope of the input rows.
    scope: Scope,
    groups: btree_map::IntoIter<Vec<u8>, (Row, AggState)>,
    ctx: Option<&'a EvalCtx<'a>>,
}

impl Aggregate<'_> {
    fn fill(&mut self, mut input: Op<'_>) -> Result<()> {
        let mut groups: BTreeMap<Vec<u8>, (Row, AggState)> = BTreeMap::new();
        if self.group.is_empty() {
            groups.insert(Vec::new(), (Vec::new(), AggState::new(&self.aggs)));
        }
        while let Some(row) = input.next()? {
            let mut values = Vec::with_capacity(self.group.len());
            for e in &self.group {
                values.push(eval_ctx(e, &self.scope, &row, self.ctx)?);
            }
            let key = if self.group.is_empty() {
                Vec::new()
            } else {
                hash_key(&values)
            };
            let (_, state) = groups
                .entry(key)
                .or_insert_with(|| (values, AggState::new(&self.aggs)));
            state.update(&self.aggs, &self.scope, &row, self.ctx)?;
        }
        self.groups = groups.into_iter();
        Ok(())
    }
}

impl Operator for Aggregate<'_> {
    fn next(&mut self) -> Result<Option<Row>> {
        if let Some(input) = self.input.take() {
            self.fill(input)?;
        }
        let Some((_, (mut row, state))) = self.groups.next() else {
            return Ok(None);
        };
        row.extend(state.finish(&self.aggs)?);
        Ok(Some(row))
    }
}

/// Drops rows equal (by normalized key, so `1` meets `1.0` and NULL meets NULL) to an
/// earlier row; the first occurrence wins.
struct Distinct<'a> {
    input: Op<'a>,
    seen: HashSet<Vec<u8>>,
}

impl Operator for Distinct<'_> {
    fn next(&mut self) -> Result<Option<Row>> {
        while let Some(row) = self.input.next()? {
            if self.seen.insert(hash_key(&row)) {
                return Ok(Some(row));
            }
        }
        Ok(None)
    }
}

/// Reads its whole input, then returns it stably sorted by `keys` (`true` = descending).
struct Sort<'a> {
    /// The input until it has been read and sorted.
    input: Option<Op<'a>>,
    keys: Vec<(Expr, bool)>,
    scope: Scope,
    sorted: std::vec::IntoIter<Row>,
    ctx: Option<&'a EvalCtx<'a>>,
}

/// Compares two rows' key values with `sort_cmp`, reversing descending keys (so NULL
/// comes first ascending and last descending).
fn compare_keys(a: &[Value], b: &[Value], desc: &[bool]) -> Ordering {
    a.iter()
        .zip(b)
        .zip(desc)
        .map(|((x, y), &d)| {
            let o = sort_cmp(x, y);
            if d { o.reverse() } else { o }
        })
        .find(|o| o.is_ne())
        .unwrap_or(Ordering::Equal)
}

impl Sort<'_> {
    fn sort(&mut self, mut input: Op<'_>) -> Result<()> {
        let mut keyed: Vec<(Vec<Value>, Row)> = Vec::new();
        while let Some(row) = input.next()? {
            let mut key = Vec::with_capacity(self.keys.len());
            for (e, _) in &self.keys {
                key.push(eval_ctx(e, &self.scope, &row, self.ctx)?);
            }
            keyed.push((key, row));
        }
        let desc: Vec<bool> = self.keys.iter().map(|(_, d)| *d).collect();
        // `sort_by` is stable: rows with equal keys keep their input order.
        keyed.sort_by(|(a, _), (b, _)| compare_keys(a, b, &desc));
        let rows: Vec<Row> = keyed.into_iter().map(|(_, row)| row).collect();
        self.sorted = rows.into_iter();
        Ok(())
    }
}

impl Operator for Sort<'_> {
    fn next(&mut self) -> Result<Option<Row>> {
        if let Some(input) = self.input.take() {
            self.sort(input)?;
        }
        Ok(self.sorted.next())
    }
}

/// Skips `offset` rows, then returns at most `count`, never pulling past the last one.
struct Limit<'a> {
    input: Op<'a>,
    count: u64,
    /// Rows still to skip.
    offset: u64,
    emitted: u64,
}

impl Operator for Limit<'_> {
    fn next(&mut self) -> Result<Option<Row>> {
        if self.emitted >= self.count {
            return Ok(None);
        }
        while self.offset > 0 {
            if self.input.next()?.is_none() {
                // Exhausted while skipping: stop for good.
                self.count = 0;
                return Ok(None);
            }
            self.offset -= 1;
        }
        let row = self.input.next()?;
        match row {
            Some(_) => self.emitted += 1,
            None => self.count = 0,
        }
        Ok(row)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rustql_sql::{BinaryOp, Literal};

    /// A fixed list of rows; counts how many times it was pulled.
    struct Rows {
        rows: std::vec::IntoIter<Row>,
        pulls: std::rc::Rc<std::cell::Cell<usize>>,
    }

    impl Operator for Rows {
        fn next(&mut self) -> Result<Option<Row>> {
            self.pulls.set(self.pulls.get() + 1);
            Ok(self.rows.next())
        }
    }

    fn rows(data: Vec<Row>) -> Box<dyn Operator> {
        counted(data).0
    }

    fn counted(data: Vec<Row>) -> (Box<dyn Operator>, std::rc::Rc<std::cell::Cell<usize>>) {
        let pulls = std::rc::Rc::new(std::cell::Cell::new(0));
        let op = Rows {
            rows: data.into_iter(),
            pulls: std::rc::Rc::clone(&pulls),
        };
        (Box::new(op), pulls)
    }

    fn i(n: i64) -> Value {
        Value::Int(n)
    }

    fn col(t: &str, n: &str) -> Expr {
        Expr::Column {
            db: None,
            table: Some(t.to_string()),
            name: n.to_string(),
        }
    }

    fn bin(op: BinaryOp, l: Expr, r: Expr) -> Expr {
        Expr::Binary {
            op,
            left: Box::new(l),
            right: Box::new(r),
        }
    }

    fn scope(t: &str, names: &[&str]) -> Scope {
        let names: Vec<String> = names.iter().map(|s| s.to_string()).collect();
        Scope::single(Some(t), &names)
    }

    fn collect(mut op: Box<dyn Operator>) -> Vec<Row> {
        let mut out = Vec::new();
        while let Some(r) = op.next().unwrap() {
            out.push(r);
        }
        // Exhausted operators stay exhausted.
        assert_eq!(op.next().unwrap(), None);
        out
    }

    #[test]
    fn single_row_once() {
        assert_eq!(
            collect(Box::new(SingleRow { done: false })),
            vec![Vec::<Value>::new()]
        );
    }

    #[test]
    fn filter_and_project() {
        let s = scope("t", &["a"]);
        let input = rows(vec![vec![i(1)], vec![Value::Null], vec![i(3)]]);
        let filter = Filter {
            input,
            cond: bin(BinaryOp::Gt, col("t", "a"), Expr::Literal(Literal::Int(1))),
            scope: s.clone(),
            ctx: None,
        };
        let project = Project {
            input: Box::new(filter),
            exprs: vec![
                bin(BinaryOp::Mul, col("t", "a"), Expr::Literal(Literal::Int(2))),
                Expr::Literal(Literal::Int(0)),
            ],
            scope: s,
            ctx: None,
        };
        assert_eq!(collect(Box::new(project)), vec![vec![i(6), i(0)]]);
    }

    fn nested(left: Vec<Row>, right: Vec<Row>, left_join: bool) -> NestedLoopJoin<'static> {
        NestedLoopJoin {
            left: rows(left),
            right: Some(rows(right)),
            right_rows: Vec::new(),
            left_join,
            cond: Some(bin(BinaryOp::Lt, col("l", "a"), col("r", "b"))),
            scope: scope("l", &["a"]).concat(&scope("r", &["b"])),
            right_width: 1,
            current: None,
            ctx: None,
        }
    }

    #[test]
    fn nested_loop_inner_and_left() {
        let left = vec![vec![i(1)], vec![i(5)], vec![i(2)]];
        let right = vec![vec![i(3)], vec![i(2)], vec![Value::Null]];
        assert_eq!(
            collect(Box::new(nested(left.clone(), right.clone(), false))),
            vec![vec![i(1), i(3)], vec![i(1), i(2)], vec![i(2), i(3)]]
        );
        assert_eq!(
            collect(Box::new(nested(left, right, true))),
            vec![
                vec![i(1), i(3)],
                vec![i(1), i(2)],
                vec![i(5), Value::Null],
                vec![i(2), i(3)]
            ]
        );
    }

    #[test]
    fn nested_loop_reads_right_once() {
        let (right, pulls) = counted(vec![vec![i(9)], vec![i(8)]]);
        let join = NestedLoopJoin {
            left: rows(vec![vec![i(1)], vec![i(2)], vec![i(3)]]),
            right: Some(right),
            right_rows: Vec::new(),
            left_join: false,
            cond: None,
            scope: scope("l", &["a"]).concat(&scope("r", &["b"])),
            right_width: 1,
            current: None,
            ctx: None,
        };
        assert_eq!(collect(Box::new(join)).len(), 6);
        // Two rows plus the final `None`.
        assert_eq!(pulls.get(), 3);
    }

    fn hash(
        left: Vec<Row>,
        right: Vec<Row>,
        left_join: bool,
        residual: Option<Expr>,
    ) -> HashJoin<'static> {
        let (ls, rs) = (scope("l", &["a", "x"]), scope("r", &["b", "y"]));
        HashJoin {
            left: rows(left),
            right: Some(rows(right)),
            table: HashMap::new(),
            left_join,
            left_keys: vec![col("l", "a")],
            right_keys: vec![col("r", "b")],
            residual,
            scope: ls.concat(&rs),
            left_scope: ls,
            right_scope: rs,
            right_width: 2,
            current: None,
            ctx: None,
        }
    }

    #[test]
    fn hash_join_order_duplicates_and_nulls() {
        let left = vec![
            vec![i(2), i(0)],
            vec![Value::Null, i(1)],
            vec![i(1), i(2)],
            vec![i(7), i(3)],
        ];
        let right = vec![
            vec![i(1), i(10)],
            vec![Value::Double(2.0), i(20)],
            vec![Value::Null, i(30)],
            vec![i(1), i(40)],
        ];
        let n = Value::Null;
        assert_eq!(
            collect(Box::new(hash(left.clone(), right.clone(), false, None))),
            vec![
                vec![i(2), i(0), Value::Double(2.0), i(20)],
                vec![i(1), i(2), i(1), i(10)],
                vec![i(1), i(2), i(1), i(40)],
            ]
        );
        assert_eq!(
            collect(Box::new(hash(left, right, true, None))),
            vec![
                vec![i(2), i(0), Value::Double(2.0), i(20)],
                vec![n.clone(), i(1), n.clone(), n.clone()],
                vec![i(1), i(2), i(1), i(10)],
                vec![i(1), i(2), i(1), i(40)],
                vec![i(7), i(3), n.clone(), n],
            ]
        );
    }

    #[test]
    fn hash_join_residual() {
        // Keep only matches with y > 15; a left row whose matches all fail is NULL-filled.
        let residual = bin(BinaryOp::Gt, col("r", "y"), Expr::Literal(Literal::Int(15)));
        let left = vec![vec![i(1), i(0)], vec![i(2), i(0)]];
        let right = vec![vec![i(1), i(10)], vec![i(1), i(20)], vec![i(2), i(5)]];
        let n = Value::Null;
        assert_eq!(
            collect(Box::new(hash(left, right, true, Some(residual)))),
            vec![
                vec![i(1), i(0), i(1), i(20)],
                vec![i(2), i(0), n.clone(), n],
            ]
        );
    }

    fn limit(input: Box<dyn Operator>, count: u64, offset: u64) -> Box<dyn Operator> {
        Box::new(Limit {
            input,
            count,
            offset,
            emitted: 0,
        })
    }

    #[test]
    fn limit_stops_early() {
        let (input, pulls) = counted((1..=5).map(|n| vec![i(n)]).collect());
        assert_eq!(collect(limit(input, 2, 1)), vec![vec![i(2)], vec![i(3)]]);
        // One skipped row and two returned; the fourth is never pulled.
        assert_eq!(pulls.get(), 3);
    }

    #[test]
    fn limit_zero_never_pulls() {
        let (input, pulls) = counted(vec![vec![i(1)]]);
        assert!(collect(limit(input, 0, 3)).is_empty());
        assert_eq!(pulls.get(), 0);
    }

    #[test]
    fn limit_past_the_end() {
        let (input, pulls) = counted(vec![vec![i(1)], vec![i(2)]]);
        assert_eq!(collect(limit(input, 10, 1)), vec![vec![i(2)]]);
        // Two rows and one `None`; later calls do not pull again.
        assert_eq!(pulls.get(), 3);
        let (input, pulls) = counted(vec![vec![i(1)]]);
        assert!(collect(limit(input, 10, 5)).is_empty());
        assert_eq!(pulls.get(), 2);
    }

    #[test]
    fn sort_stable_nulls_and_desc() {
        let n = Value::Null;
        let data = vec![
            vec![i(2), i(1)],
            vec![n, i(2)],
            vec![i(1), i(3)],
            vec![i(2), i(4)],
            vec![Value::Double(1.0), i(5)],
        ];
        // The second column of each sorted row.
        let order = |keys: Vec<(Expr, bool)>| -> Vec<Value> {
            let sort = Sort {
                input: Some(rows(data.clone())),
                keys,
                scope: scope("t", &["a", "b"]),
                sorted: Vec::new().into_iter(),
                ctx: None,
            };
            collect(Box::new(sort))
                .into_iter()
                .filter_map(|r| r.get(1).cloned())
                .collect()
        };
        // Ascending: NULL first; ties (2, 2) and (1, 1.0) keep input order.
        assert_eq!(
            order(vec![(col("t", "a"), false)]),
            vec![i(2), i(3), i(5), i(1), i(4)]
        );
        // Descending: NULL last; ties still in input order.
        assert_eq!(
            order(vec![(col("t", "a"), true)]),
            vec![i(1), i(4), i(3), i(5), i(2)]
        );
        // a ascending, then b descending.
        assert_eq!(
            order(vec![(col("t", "a"), false), (col("t", "b"), true)]),
            vec![i(2), i(5), i(3), i(4), i(1)]
        );
    }

    #[test]
    fn distinct_first_wins() {
        let n = Value::Null;
        let data = vec![
            vec![i(1), n.clone()],
            vec![Value::Double(1.0), n.clone()],
            vec![i(1), i(0)],
            vec![n.clone(), n.clone()],
            vec![n.clone(), n.clone()],
        ];
        let distinct = Distinct {
            input: rows(data),
            seen: HashSet::new(),
        };
        assert_eq!(
            collect(Box::new(distinct)),
            vec![vec![i(1), n.clone()], vec![i(1), i(0)], vec![n.clone(), n]]
        );
    }

    fn aggregate(data: Vec<Row>, group: Vec<Expr>) -> Box<dyn Operator> {
        let count = Expr::Aggregate {
            func: rustql_sql::AggFunc::Count,
            distinct: false,
            arg: None,
        };
        let sum = Expr::Aggregate {
            func: rustql_sql::AggFunc::Sum,
            distinct: false,
            arg: Some(Box::new(col("t", "b"))),
        };
        Box::new(Aggregate {
            input: Some(rows(data)),
            group,
            aggs: vec![count, sum],
            scope: scope("t", &["a", "b"]),
            groups: BTreeMap::new().into_iter(),
            ctx: None,
        })
    }

    #[test]
    fn aggregate_groups_in_key_order() {
        let n = Value::Null;
        let data = vec![
            vec![i(2), i(1)],
            vec![n.clone(), i(2)],
            vec![Value::Double(1.0), i(3)],
            vec![i(1), n.clone()],
            vec![n.clone(), i(4)],
            vec![i(2), i(5)],
        ];
        // NULLs group together and come first; 1.0 and 1 share a group (first row's
        // value is kept).
        assert_eq!(
            collect(aggregate(data.clone(), vec![col("t", "a")])),
            vec![
                vec![n.clone(), i(2), i(6)],
                vec![Value::Double(1.0), i(2), i(3)],
                vec![i(2), i(2), i(6)],
            ]
        );
        // No group expressions: one row over everything.
        assert_eq!(collect(aggregate(data, vec![])), vec![vec![i(6), i(15)]]);
    }

    #[test]
    fn aggregate_without_groups_on_empty_input() {
        assert_eq!(
            collect(aggregate(vec![], vec![])),
            vec![vec![i(0), Value::Null]]
        );
        assert!(collect(aggregate(vec![], vec![col("t", "a")])).is_empty());
    }

    /// The rows of the last statement of `sql`.
    fn query(db: &mut crate::database::Database, sql: &str) -> Vec<Row> {
        match db.execute(sql).unwrap().pop() {
            Some(crate::database::QueryResult::Rows { rows, .. }) => rows,
            other => panic!("expected rows, got {other:?}"),
        }
    }

    #[test]
    fn left_inlj_null_fills() {
        let (_g, p) = crate::test_util::tmp();
        let mut db = crate::database::Database::open(&p).unwrap();
        db.execute(
            "CREATE TABLE u (id INT PRIMARY KEY, k BIGINT); \
             CREATE TABLE o (id INT PRIMARY KEY, uid INT, total INT, INDEX iu (uid)); \
             INSERT INTO u VALUES (1, 1), (2, 5000000000), (3, NULL), (4, 4), (5, 5); \
             INSERT INTO o VALUES (10, 1, 7), (11, 1, 2), (12, 4, 1), (13, NULL, 9), (14, 5, 8)",
        )
        .unwrap();
        let sql = "SELECT u.id, o.id FROM u LEFT JOIN o ON o.uid = u.k AND o.total > 3 \
                   AND o.id <> u.id * 3 - 1";
        let plan: Vec<String> = query(&mut db, &format!("EXPLAIN {sql}"))
            .into_iter()
            .flatten()
            .map(|v| v.to_string())
            .collect();
        assert_eq!(
            plan,
            [
                "-> Nested loop left join (o.id <> ((u.id * 3) - 1))  (cost=14110.00 rows=3000)",
                "    -> Table scan on u  (cost=110.00 rows=1000)",
                "    -> Filter: (o.total > 3)  (cost=14.00 rows=3)",
                "        -> Index lookup on o using iu (o.uid = u.k)  (cost=14.00 rows=10)",
            ]
        );
        let n = Value::Null;
        // 1 finds 10 (11 fails the right filter); 5000000000 is out of the INT range
        // and 3 is NULL: no match; 4 finds 12, which fails the right filter; 5 finds 14, which fails
        // the join condition (14 = 5 * 3 - 1).
        assert_eq!(
            query(&mut db, sql),
            vec![
                vec![i(1), i(10)],
                vec![i(2), n.clone()],
                vec![i(3), n.clone()],
                vec![i(4), n.clone()],
                vec![i(5), n],
            ]
        );
    }

    /// How many times `build_with` took the batch path while `f` ran (on
    /// this thread: `build` is called here directly, not through a session,
    /// whose statements run on a worker thread).
    fn batch_paths(f: impl FnOnce()) -> usize {
        let before = BATCH_PATHS.with(std::cell::Cell::get);
        f();
        BATCH_PATHS.with(std::cell::Cell::get) - before
    }

    #[test]
    fn locking_read_stays_row() {
        use crate::query::cost::Estimator;
        use crate::query::plan::plan_select;
        use rustql_sql::{LockWaitPolicy, Statement, parse};
        use rustql_storage::LockMode;

        let (_g, p) = crate::test_util::tmp();
        let mut db = crate::database::Database::open(&p).unwrap();
        db.execute(
            "CREATE TABLE t (id INT PRIMARY KEY, k INT, INDEX ik (k)); \
             INSERT INTO t VALUES (1, 10), (2, 20), (3, 30)",
        )
        .unwrap();
        let txn = db.shared.pool.begin();
        let lock = RowLocking {
            txn: &txn,
            mode: LockMode::Exclusive,
            wait: LockWaitPolicy::NoWait,
            timeout: Duration::from_secs(5),
            read_committed: false,
        };
        let opts = ExecOptions {
            vectorized: true,
            batch_size: 2,
        };
        for sql in [
            "SELECT * FROM t",
            "SELECT * FROM t WHERE k = 20",
            "SELECT * FROM t WHERE id BETWEEN 1 AND 2",
        ] {
            let Some(Statement::Select(sel)) = parse(sql).unwrap().pop() else {
                panic!("{sql}");
            };
            let plan = plan_select(&Estimator::new(&db.shared), &sel).unwrap().plan;
            let run = |lock: Option<&RowLocking<'_>>| {
                let mut rows = 0;
                let paths = batch_paths(|| {
                    let src = Sources::local(&db.shared, ReadMode::Latest);
                    let mut op = build(&plan, &src, lock, opts, None).unwrap();
                    while op.next().unwrap().is_some() {
                        rows += 1;
                    }
                });
                (paths, rows)
            };
            // The same plan, unlocked, takes the batch path once (its scan).
            let (paths, rows) = run(None);
            assert_eq!(paths, 1, "{sql}");
            let (locked_paths, locked_rows) = run(Some(&lock));
            assert_eq!(locked_paths, 0, "{sql}");
            assert_eq!(locked_rows, rows, "{sql}");
        }
        txn.rollback().unwrap();
    }

    /// A plan reading a derived table anywhere, a hash join's build side
    /// included, is never built with batch operators.
    #[test]
    fn derived_tables_stay_row() {
        use crate::coltype::ColumnType;
        use crate::query::plan::Planned;

        let (_g, p) = crate::test_util::tmp();
        let mut db = crate::database::Database::open(&p).unwrap();
        db.execute("CREATE TABLE t (id INT PRIMARY KEY); INSERT INTO t VALUES (1), (2)")
            .unwrap();
        let table = db.shared.lookup("t").unwrap();
        let scan = || Plan::TableScan {
            table: table.clone(),
            label: "t".to_string(),
        };
        let derived = || Plan::Derived {
            id: 2,
            label: "d".to_string(),
            planned: Arc::new(Planned {
                plan: Plan::SingleRow,
                headers: vec!["x".to_string()],
                visible: 1,
                types: vec![ColumnType::of(None)],
                subqueries: Vec::new(),
                lock: None,
            }),
        };
        let key = |t: &str, c: &str| Expr::Column {
            db: None,
            table: Some(t.to_string()),
            name: c.to_string(),
        };
        let join = |right: Plan| Plan::HashJoin {
            left: Box::new(scan()),
            right: Box::new(right),
            kind: JoinKind::Inner,
            keys: vec![(key("t", "id"), key("d", "x"))],
            residual: None,
        };
        assert!(batchable(&join(scan())));
        assert!(!batchable(&join(derived())));
        assert!(!batchable(&derived()));
        let filtered = Plan::Filter {
            input: Box::new(join(Plan::Limit {
                input: Box::new(derived()),
                count: 1,
                offset: 0,
            })),
            cond: Expr::Literal(rustql_sql::Literal::Int(1)),
        };
        assert!(!batchable(&filtered));
        // So a statement reading one runs on row operators only (`run_with`).
        assert!(needs_rows(&filtered));
        assert!(!needs_rows(&join(scan())));

        // Built with row operators, the join reads the materialized rows.
        let src = Sources::local(&db.shared, ReadMode::Latest);
        src.keep_derived(2, vec![vec![i(2)], vec![i(3)]]);
        let plan = join(derived());
        let mut rows = Vec::new();
        let paths = batch_paths(|| {
            let mut op = build(&plan, &src, None, ExecOptions::ROW, None).unwrap();
            while let Some(r) = op.next().unwrap() {
                rows.push(r);
            }
        });
        assert_eq!(paths, 0);
        assert_eq!(rows, vec![vec![i(2), i(2)]]);
    }

    #[test]
    fn empty_right_side() {
        let left = vec![vec![i(1), i(0)]];
        assert!(collect(Box::new(hash(left.clone(), vec![], false, None))).is_empty());
        assert_eq!(
            collect(Box::new(hash(left, vec![], true, None))),
            vec![vec![i(1), i(0), Value::Null, Value::Null]]
        );
    }
}
