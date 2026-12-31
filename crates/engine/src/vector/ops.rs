//! Batch operators over a batch input: Filter, Project, Aggregate and the
//! probe side of a hash join.
//!
//! Errors are deferred the way row-at-a-time execution raises them: when an
//! expression fails at a row, the rows before it are returned first, and the
//! error on the next call. A consumer that stops early (a LIMIT) never sees
//! an error that lies past the rows it took. (Aggregate reads all its input
//! before returning a row, so an input error comes at once.)

use std::collections::{BTreeMap, HashMap};
use std::rc::Rc;

use rustql_sql::Expr;

use crate::error::{Error, Result};
use crate::eval::{Scope, is_true};
use crate::query::aggregate::AggState;
use crate::query::exec::{Op, Row, hash_table};
use crate::query::keys::hash_key;
use crate::vector::batch::{BOp, Batch, BatchOperator, Column, ColumnBuilder, ColumnData};
use crate::vector::expr::CExpr;

/// The active positions of `batch`, ascending.
fn active_rows(batch: &Batch) -> Vec<u32> {
    match &batch.sel {
        Some(sel) => sel.clone(),
        None => (0..batch.len as u32).collect(),
    }
}

/// Keeps the active rows where the condition is TRUE, by narrowing the
/// selection vector. Batches left with no active row are skipped.
pub(crate) struct BatchFilter<'a> {
    input: BOp<'a>,
    cond: CExpr,
    /// An error whose preceding rows were returned in the last batch.
    pending: Option<Error>,
}

impl<'a> BatchFilter<'a> {
    pub fn new(input: BOp<'a>, cond: CExpr) -> BatchFilter<'a> {
        BatchFilter {
            input,
            cond,
            pending: None,
        }
    }
}

impl BatchOperator for BatchFilter<'_> {
    fn next_batch(&mut self) -> Result<Option<Batch>> {
        if let Some(e) = self.pending.take() {
            return Err(e);
        }
        while let Some(mut batch) = self.input.next_batch()? {
            let rows = active_rows(&batch);
            let (column, failed) = self.cond.eval_cow(&batch, &rows);
            let end = failed
                .as_ref()
                .map_or(rows.len(), |(f, _)| rows.partition_point(|r| r < f));
            let keep: Vec<u32> = rows[..end]
                .iter()
                .copied()
                .filter(|&r| is_true(&column.get(r as usize)))
                .collect();
            drop(column);
            if let Some((_, e)) = failed {
                if keep.is_empty() {
                    return Err(e);
                }
                self.pending = Some(e);
            }
            if keep.is_empty() {
                continue;
            }
            batch.sel = (keep.len() != batch.len).then_some(keep);
            return Ok(Some(batch));
        }
        Ok(None)
    }
}

/// One output column per expression, over the active rows, densely (no
/// selection vector).
pub(crate) struct BatchProject<'a> {
    input: BOp<'a>,
    exprs: Vec<CExpr>,
    /// An error whose preceding rows were returned in the last batch.
    pending: Option<Error>,
}

impl<'a> BatchProject<'a> {
    pub fn new(input: BOp<'a>, exprs: Vec<CExpr>) -> BatchProject<'a> {
        BatchProject {
            input,
            exprs,
            pending: None,
        }
    }
}

impl BatchOperator for BatchProject<'_> {
    fn next_batch(&mut self) -> Result<Option<Batch>> {
        if let Some(e) = self.pending.take() {
            return Err(e);
        }
        while let Some(mut batch) = self.input.next_batch()? {
            // Each expression runs only on the rows before the earliest
            // failure so far, so the error kept is the one at the lowest
            // row, and on a tie the leftmost expression's. A bare input
            // column cannot fail; it is taken from the input at the end.
            let mut rows = active_rows(&batch);
            let mut failed = None;
            let mut outs = Vec::with_capacity(self.exprs.len());
            for e in &self.exprs {
                if let CExpr::Column(i) = e
                    && *i < batch.columns.len()
                {
                    outs.push(Err(*i));
                    continue;
                }
                let ev = e.eval(&batch, &rows);
                if let Some((f, err)) = ev.failed {
                    rows.retain(|&r| r < f);
                    failed = Some(err);
                }
                outs.push(Ok(ev.column));
            }
            if let Some(e) = failed {
                if rows.is_empty() {
                    return Err(e);
                }
                self.pending = Some(e);
            }
            if rows.is_empty() {
                continue;
            }
            return Ok(Some(project_columns(&mut batch, outs, rows)));
        }
        Ok(None)
    }
}

/// The output of `BatchProject` over `rows` (ascending, not empty) of
/// `batch`: per expression its computed column (`Ok`) or the input column it
/// names (`Err`), dense. Input columns used once, when every row is kept,
/// are moved out of `batch` rather than copied.
fn project_columns(
    batch: &mut Batch,
    outs: Vec<std::result::Result<Column, usize>>,
    rows: Vec<u32>,
) -> Batch {
    let len = rows.len();
    let columns = if len == batch.len {
        let mut uses = vec![0usize; batch.columns.len()];
        for i in outs.iter().filter_map(|o| o.as_ref().err()) {
            uses[*i] += 1;
        }
        outs.into_iter()
            .map(|o| match o {
                Ok(c) => c,
                Err(i) => {
                    uses[i] -= 1;
                    if uses[i] == 0 {
                        std::mem::replace(&mut batch.columns[i], Column::from_values(Vec::new()))
                    } else {
                        batch.columns[i].clone()
                    }
                }
            })
            .collect()
    } else {
        let idx: Vec<usize> = rows.iter().map(|&r| r as usize).collect();
        outs.into_iter()
            .map(|o| match o {
                Ok(c) => c.gather(&idx),
                Err(i) => batch.columns[i].gather(&idx),
            })
            .collect()
    };
    Batch {
        columns,
        len,
        sel: None,
    }
}

/// One aggregate's evaluated argument over a batch, typed for the fast
/// paths of `AggState`.
enum Arg<'c> {
    /// `COUNT(*)`: no argument.
    Star,
    Int(&'c [i64], Option<&'c [bool]>),
    Double(&'c [f64], Option<&'c [bool]>),
    Other(&'c Column),
}

impl<'c> Arg<'c> {
    fn of(column: Option<&'c Column>) -> Arg<'c> {
        let Some(c) = column else {
            return Arg::Star;
        };
        match &c.data {
            ColumnData::Int(v) => Arg::Int(v, c.nulls.as_deref()),
            ColumnData::Double(v) => Arg::Double(v, c.nulls.as_deref()),
            _ => Arg::Other(c),
        }
    }

    /// Adds row `r` to slot `k` of `state`.
    fn add(&self, state: &mut AggState, k: usize, agg: &Expr, r: usize) -> Result<()> {
        let null = |n: &Option<&[bool]>| n.is_some_and(|n| n[r]);
        match self {
            Arg::Star => state.add_row(k, agg),
            Arg::Int(v, n) if !null(n) => state.add_int(k, agg, v[r]),
            Arg::Double(v, n) if !null(n) => state.add_double(k, agg, v[r]),
            Arg::Int(..) | Arg::Double(..) => Ok(()),
            Arg::Other(c) => state.add_value(k, agg, c.get(r)),
        }
    }
}

/// Reads its whole input into groups keyed by `hash_key` of the group
/// values, then returns one row per group in key order: the group values (of
/// the group's first row) followed by the finished aggregates, in batches of
/// at most `batch_size` rows. Without group expressions there is exactly one
/// group, even for no input. Results and errors are those of the row
/// `Aggregate`: rows are taken in input order, and within a row the group
/// expressions, then each aggregate's argument and accumulator in turn.
pub(crate) struct BatchAggregate<'a> {
    /// The input until it has been read into the groups.
    input: Option<BOp<'a>>,
    group: Vec<CExpr>,
    aggs: Vec<Expr>,
    /// `arg_exprs[k]` is aggregate `k`'s argument; `None` for `COUNT(*)`.
    arg_exprs: Vec<Option<CExpr>>,
    batch_size: usize,
    /// The groups in key order, once read.
    groups: std::vec::IntoIter<(Row, AggState)>,
    /// A `finish` error whose preceding groups were returned in the last
    /// batch.
    pending: Option<Error>,
}

impl<'a> BatchAggregate<'a> {
    pub fn new(
        input: BOp<'a>,
        group: Vec<CExpr>,
        aggs: Vec<Expr>,
        arg_exprs: Vec<Option<CExpr>>,
        batch_size: usize,
    ) -> BatchAggregate<'a> {
        BatchAggregate {
            input: Some(input),
            group,
            aggs,
            arg_exprs,
            batch_size: batch_size.max(1),
            groups: Vec::new().into_iter(),
            pending: None,
        }
    }

    fn fill(&mut self, mut input: BOp<'_>) -> Result<()> {
        // Key -> index into `states`.
        let mut index: BTreeMap<Vec<u8>, usize> = BTreeMap::new();
        let mut states: Vec<(Row, AggState)> = Vec::new();
        if self.group.is_empty() {
            index.insert(Vec::new(), 0);
            states.push((Vec::new(), AggState::new(&self.aggs)));
        }
        while let Some(batch) = input.next_batch()? {
            // Every expression runs only on the rows before the earliest
            // failure so far, as in `BatchProject`: the failure kept is the
            // one at the lowest row, on a tie the first in evaluation
            // order. `failed` holds the row, the failing aggregate (`None` for a
            // group expression) and the error.
            let mut rows = active_rows(&batch);
            let mut failed: Option<(u32, Option<usize>, Error)> = None;
            let mut group_cols = Vec::with_capacity(self.group.len());
            for e in &self.group {
                let (column, err) = e.eval_cow(&batch, &rows);
                if let Some((f, err)) = err {
                    rows.retain(|&r| r < f);
                    failed = Some((f, None, err));
                }
                group_cols.push(column);
            }
            let mut arg_cols = Vec::with_capacity(self.arg_exprs.len());
            for (k, e) in self.arg_exprs.iter().enumerate() {
                let column = e.as_ref().map(|e| {
                    let (column, err) = e.eval_cow(&batch, &rows);
                    if let Some((f, err)) = err {
                        rows.retain(|&r| r < f);
                        failed = Some((f, Some(k), err));
                    }
                    column
                });
                arg_cols.push(column);
            }
            let args: Vec<Arg<'_>> = arg_cols.iter().map(|c| Arg::of(c.as_deref())).collect();
            let mut group_of = |r: usize| -> usize {
                if group_cols.is_empty() {
                    return 0;
                }
                let values: Row = group_cols.iter().map(|c| c.get(r)).collect();
                *index.entry(hash_key(&values)).or_insert_with(|| {
                    states.push((values, AggState::new(&self.aggs)));
                    states.len() - 1
                })
            };
            let gids: Vec<usize> = rows.iter().map(|&r| group_of(r as usize)).collect();
            // At a failing argument the row's group and the aggregates
            // before the failing one still take the row first.
            let failing = match &failed {
                Some((f, Some(k), _)) => Some((*f as usize, group_of(*f as usize), *k)),
                _ => None,
            };
            for (&r, &g) in rows.iter().zip(&gids) {
                let state = &mut states[g].1;
                for (k, (arg, agg)) in args.iter().zip(&self.aggs).enumerate() {
                    arg.add(state, k, agg, r as usize)?;
                }
            }
            if let Some((f, g, k)) = failing {
                let state = &mut states[g].1;
                for (j, (arg, agg)) in args.iter().zip(&self.aggs).enumerate().take(k) {
                    arg.add(state, j, agg, f)?;
                }
            }
            if let Some((_, _, err)) = failed {
                return Err(err);
            }
        }
        let mut states: Vec<Option<(Row, AggState)>> = states.into_iter().map(Some).collect();
        let sorted: Vec<(Row, AggState)> = index
            .into_values()
            .map(|i| states[i].take().expect("each group is indexed once"))
            .collect();
        self.groups = sorted.into_iter();
        Ok(())
    }
}

impl BatchOperator for BatchAggregate<'_> {
    fn next_batch(&mut self) -> Result<Option<Batch>> {
        if let Some(e) = self.pending.take() {
            return Err(e);
        }
        if let Some(input) = self.input.take() {
            self.fill(input)?;
        }
        let mut out = Vec::new();
        for (mut row, state) in self.groups.by_ref().take(self.batch_size) {
            match state.finish(&self.aggs) {
                Ok(values) => {
                    row.extend(values);
                    out.push(row);
                }
                Err(e) if out.is_empty() => return Err(e),
                Err(e) => {
                    self.pending = Some(e);
                    break;
                }
            }
        }
        if out.is_empty() {
            return Ok(None);
        }
        let width = self.group.len() + self.aggs.len();
        Ok(Some(Batch::from_rows(out, width)))
    }
}

/// The build side of a `BatchHashJoin`: the right input until it has been
/// read into the table.
struct Build<'a> {
    right: Option<Op<'a>>,
    keys: Vec<Expr>,
    scope: Scope,
}

/// The left batch being probed: its active rows before any key failure,
/// their probe keys, and how far the probe has got.
struct LeftBatch {
    /// Shared with the slots that refer to its rows.
    batch: Rc<Batch>,
    rows: Vec<u32>,
    /// `keys[i]` is the key of `rows[i]`, `None` when a key value is NULL.
    keys: Vec<Option<Vec<u8>>>,
    /// The next index into `rows`.
    pos: usize,
    /// The next candidate in the bucket of `rows[pos]`.
    bucket_pos: usize,
}

/// The output slots of a probe step, in output order. Each gives at most
/// one output row: a left row followed by a bucket row, or by NULLs.
#[derive(Default)]
struct Slots {
    /// The left batches the slots refer to, in the order first referred to.
    lefts: Vec<Rc<Batch>>,
    /// Per slot: an index into `lefts` and a position in that batch. The
    /// slots of one left batch are consecutive.
    left: Vec<(usize, usize)>,
    /// Per slot: the bucket row, `None` for a NULL-extended left row.
    right: Vec<Option<Row>>,
    /// Per slot: `Some(last)` for a left row joined with a bucket row, `last`
    /// when the bucket ends with it; `None` for a NULL-extended left row with
    /// no candidates (a left join).
    candidate: Vec<Option<bool>>,
}

impl Slots {
    fn len(&self) -> usize {
        self.left.len()
    }

    fn push(&mut self, batch: &Rc<Batch>, pos: usize, right: Option<Row>, candidate: Option<bool>) {
        if self.lefts.last().is_none_or(|b| !Rc::ptr_eq(b, batch)) {
            self.lefts.push(Rc::clone(batch));
        }
        self.left.push((self.lefts.len() - 1, pos));
        self.right.push(right);
        self.candidate.push(candidate);
    }

    /// The joined rows as a batch, in slot order, and the candidate marks.
    /// The left columns are gathered from the left batches, the right ones
    /// built from the bucket rows; a NULL-extended slot is NULL on the right.
    fn into_batch(self, right_width: usize) -> (Batch, Vec<Option<bool>>) {
        let len = self.len();
        let left_width = self.lefts.first().map_or(0, |b| b.columns.len());
        let mut columns = Vec::with_capacity(left_width + right_width);
        for c in 0..left_width {
            let mut parts = Vec::with_capacity(self.lefts.len());
            let mut start = 0;
            while start < len {
                let seg = self.left[start].0;
                let end = start + self.left[start..].partition_point(|&(s, _)| s == seg);
                let idx: Vec<usize> = self.left[start..end].iter().map(|&(_, p)| p).collect();
                parts.push(self.lefts[seg].columns[c].gather(&idx));
                start = end;
            }
            columns.push(Column::concat(parts));
        }
        let mut builders: Vec<ColumnBuilder> = (0..right_width)
            .map(|_| ColumnBuilder::untyped(len))
            .collect();
        for right in self.right {
            match right {
                Some(row) => {
                    for (b, v) in builders.iter_mut().zip(row) {
                        b.push_owned(v);
                    }
                }
                None => builders.iter_mut().for_each(ColumnBuilder::push_null),
            }
        }
        columns.extend(builders.into_iter().map(ColumnBuilder::finish));
        let batch = Batch {
            columns,
            len,
            sel: None,
        };
        (batch, self.candidate)
    }
}

/// The probe side of a hash join. The right input is read into the table
/// the row `HashJoin` builds (`hash_table`) on the first call; the left
/// input is probed a batch at a time. Results and errors are those of the
/// row `HashJoin`: for each left row in order, its bucket's rows in input
/// order that pass the residual, or in a left join one NULL-extended row
/// when none does. The left keys are evaluated per left batch, the residual
/// over a batch of candidate joined rows.
pub(crate) struct BatchHashJoin<'a> {
    left: BOp<'a>,
    build: Build<'a>,
    table: HashMap<Vec<u8>, Vec<Row>>,
    left_join: bool,
    left_keys: Vec<CExpr>,
    /// Over the joined row.
    residual: Option<CExpr>,
    right_width: usize,
    batch_size: usize,
    current: Option<LeftBatch>,
    /// A left key error, raised once the rows before it are probed.
    key_error: Option<Error>,
    /// The left input has ended.
    left_done: bool,
    /// An error whose preceding rows were returned in the last batch.
    pending: Option<Error>,
    /// Whether a candidate of the left row at the probe position passed the
    /// residual (its bucket may span probe steps).
    matched: bool,
}

impl<'a> BatchHashJoin<'a> {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        left: BOp<'a>,
        right: Op<'a>,
        left_join: bool,
        left_keys: Vec<CExpr>,
        right_keys: Vec<Expr>,
        right_scope: Scope,
        residual: Option<CExpr>,
        right_width: usize,
        batch_size: usize,
    ) -> BatchHashJoin<'a> {
        BatchHashJoin {
            left,
            build: Build {
                right: Some(right),
                keys: right_keys,
                scope: right_scope,
            },
            table: HashMap::new(),
            left_join,
            left_keys,
            residual,
            right_width,
            batch_size: batch_size.max(1),
            current: None,
            key_error: None,
            left_done: false,
            pending: None,
            matched: false,
        }
    }

    /// The probe keys of `batch`'s active rows, and those rows cut before
    /// the first key failure, whose error goes to `key_error`. As in
    /// `key_of`, a row's keys are evaluated in order up to its first NULL.
    fn probe_keys(&mut self, batch: Batch) -> LeftBatch {
        let mut rows = active_rows(&batch);
        let keys = {
            // The rows whose keys so far are all non-NULL.
            let mut live = rows.clone();
            let mut columns = Vec::with_capacity(self.left_keys.len());
            for e in &self.left_keys {
                let (column, failed) = e.eval_cow(&batch, &live);
                if let Some((f, err)) = failed {
                    rows.retain(|&r| r < f);
                    live.retain(|&r| r < f);
                    self.key_error = Some(err);
                }
                live.retain(|&r| !column.is_null(r as usize));
                columns.push(column);
            }
            let mut is_live = vec![false; batch.len];
            for &r in &live {
                is_live[r as usize] = true;
            }
            rows.iter()
                .map(|&r| {
                    let r = r as usize;
                    is_live[r].then(|| {
                        let values: Row = columns.iter().map(|c| c.get(r)).collect();
                        hash_key(&values)
                    })
                })
                .collect()
        };
        LeftBatch {
            batch: Rc::new(batch),
            rows,
            keys,
            pos: 0,
            bucket_pos: 0,
        }
    }

    /// Up to `batch_size` slots in output order, each giving at most one
    /// output row, and the error that follows the last of them, if any.
    fn gather(&mut self) -> (Slots, Option<Error>) {
        let mut slots = Slots::default();
        while slots.len() < self.batch_size {
            let exhausted = self
                .current
                .as_ref()
                .is_none_or(|lb| lb.pos >= lb.rows.len());
            if exhausted {
                self.current = None;
                if let Some(e) = self.key_error.take() {
                    return (slots, Some(e));
                }
                if self.left_done {
                    break;
                }
                match self.left.next_batch() {
                    Ok(Some(batch)) => self.current = Some(self.probe_keys(batch)),
                    Ok(None) => self.left_done = true,
                    Err(e) => return (slots, Some(e)),
                }
                continue;
            }
            let lb = self.current.as_mut().expect("not exhausted");
            let pos = lb.rows[lb.pos] as usize;
            let bucket = lb.keys[lb.pos]
                .as_ref()
                .and_then(|k| self.table.get(k))
                .map_or(&[][..], Vec::as_slice);
            if bucket.is_empty() {
                if self.left_join {
                    slots.push(&lb.batch, pos, None, None);
                }
            } else {
                while lb.bucket_pos < bucket.len() && slots.len() < self.batch_size {
                    let right = bucket[lb.bucket_pos].clone();
                    lb.bucket_pos += 1;
                    let last = lb.bucket_pos == bucket.len();
                    slots.push(&lb.batch, pos, Some(right), Some(last));
                }
                if lb.bucket_pos < bucket.len() {
                    continue;
                }
            }
            lb.pos += 1;
            lb.bucket_pos = 0;
        }
        (slots, None)
    }

    /// The output rows of `slots` as the active rows of a batch (`None`
    /// when there are none), and the residual error that cuts them short,
    /// if any.
    fn resolve(&mut self, slots: Slots) -> (Option<Batch>, Option<Error>) {
        if slots.len() == 0 {
            return (None, None);
        }
        let (mut batch, candidate) = slots.into_batch(self.right_width);
        let mut end = batch.len;
        let mut failed = None;
        let mut column = None;
        if let Some(residual) = &self.residual {
            let candidates: Vec<u32> = (0..end as u32)
                .filter(|&i| candidate[i as usize].is_some())
                .collect();
            if !candidates.is_empty() {
                // The NULL-extended rows are inactive: the residual never
                // sees them.
                batch.sel = Some(candidates.clone());
                let ev = residual.eval(&batch, &candidates);
                if let Some((f, err)) = ev.failed {
                    end = f as usize;
                    failed = Some(err);
                }
                column = Some(ev.column);
            }
        }
        let right_start = batch.columns.len() - self.right_width;
        let mut keep = Vec::with_capacity(end);
        for (i, candidate) in candidate.into_iter().take(end).enumerate() {
            let Some(last) = candidate else {
                keep.push(i as u32);
                continue;
            };
            if column.as_ref().is_none_or(|c| is_true(&c.get(i))) {
                self.matched = true;
                keep.push(i as u32);
            } else if last && self.left_join && !self.matched {
                // The slot's bucket row is not output: NULL-extend it.
                for c in &mut batch.columns[right_start..] {
                    c.set_null(i);
                }
                keep.push(i as u32);
            }
            if last {
                self.matched = false;
            }
        }
        if keep.is_empty() {
            return (None, failed);
        }
        batch.sel = (keep.len() != batch.len).then_some(keep);
        (Some(batch), failed)
    }
}

impl BatchOperator for BatchHashJoin<'_> {
    fn next_batch(&mut self) -> Result<Option<Batch>> {
        if let Some(e) = self.pending.take() {
            return Err(e);
        }
        if let Some(right) = self.build.right.take() {
            self.table = hash_table(right, &self.build.keys, &self.build.scope, None)?;
        }
        loop {
            let (slots, gather_error) = self.gather();
            let at_end = slots.len() == 0 && gather_error.is_none();
            let (out, residual_error) = self.resolve(slots);
            // A residual error comes before every later slot, and so before
            // the error that ended the gathering.
            let error = residual_error.or(gather_error);
            let Some(out) = out else {
                if let Some(e) = error {
                    return Err(e);
                }
                if at_end {
                    return Ok(None);
                }
                continue;
            };
            self.pending = error;
            return Ok(Some(out));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::query::exec::Row;
    use crate::value::Value;
    use crate::vector::batch::Column;

    struct Stub(Vec<Batch>);

    impl BatchOperator for Stub {
        fn next_batch(&mut self) -> Result<Option<Batch>> {
            Ok((!self.0.is_empty()).then(|| self.0.remove(0)))
        }
    }

    fn batch(vals: &[i64], sel: Option<Vec<u32>>) -> Batch {
        let rows: Vec<Row> = vals.iter().map(|&v| vec![Value::Int(v)]).collect();
        let mut b = Batch::from_rows(rows, 1);
        b.sel = sel;
        b
    }

    fn lit(v: i64) -> Box<CExpr> {
        Box::new(CExpr::Literal(rustql_sql::ast::Literal::Int(v)))
    }

    fn bin(op: rustql_sql::ast::BinaryOp, l: Box<CExpr>, r: Box<CExpr>) -> CExpr {
        CExpr::Binary {
            op,
            left: l,
            right: r,
        }
    }

    /// `col0 + k`.
    fn plus(k: i64) -> CExpr {
        bin(
            rustql_sql::ast::BinaryOp::Add,
            Box::new(CExpr::Column(0)),
            lit(k),
        )
    }

    /// `col0 > k`.
    fn gt(k: i64) -> CExpr {
        bin(
            rustql_sql::ast::BinaryOp::Gt,
            Box::new(CExpr::Column(0)),
            lit(k),
        )
    }

    fn values(c: &Column, len: usize) -> Vec<Value> {
        (0..len).map(|i| c.get(i)).collect()
    }

    #[test]
    fn filter_narrows_sel_and_skips_empty_batches() {
        let input = Stub(vec![
            batch(&[1, 5, 2, 7], None),
            batch(&[1, 2], None),
            batch(&[9, 8, 3], Some(vec![1, 2])),
        ]);
        let mut f = BatchFilter::new(Box::new(input), gt(4));
        let a = f.next_batch().unwrap().unwrap();
        assert_eq!(a.sel, Some(vec![1, 3]));
        let b = f.next_batch().unwrap().unwrap();
        assert_eq!(b.sel, Some(vec![1]));
        assert!(f.next_batch().unwrap().is_none());
        // Everything passes: no selection vector.
        let mut f = BatchFilter::new(Box::new(Stub(vec![batch(&[5, 6], None)])), gt(4));
        assert_eq!(f.next_batch().unwrap().unwrap().sel, None);
    }

    #[test]
    fn filter_defers_the_error() {
        // `col0 + MAX > 0` passes at 0 and fails at the first positive value.
        let cond = || {
            bin(
                rustql_sql::ast::BinaryOp::Gt,
                Box::new(plus(i64::MAX)),
                lit(-1),
            )
        };
        let mut f = BatchFilter::new(Box::new(Stub(vec![batch(&[0, -1, 1, 0], None)])), cond());
        let a = f.next_batch().unwrap().unwrap();
        assert_eq!(a.sel, Some(vec![0, 1]));
        assert!(f.next_batch().is_err());
        // Fails at the first active row: the error comes at once.
        let mut f = BatchFilter::new(
            Box::new(Stub(vec![batch(&[0, 1, 0], Some(vec![1, 2]))])),
            cond(),
        );
        assert!(f.next_batch().is_err());
    }

    #[test]
    fn project_is_dense_and_defers_the_error() {
        let input = Stub(vec![batch(&[1, 2, 3, 4], Some(vec![0, 2, 3]))]);
        let mut p = BatchProject::new(Box::new(input), vec![plus(10), CExpr::Column(0)]);
        let out = p.next_batch().unwrap().unwrap();
        assert_eq!((out.len, out.sel.clone()), (3, None));
        assert_eq!(
            values(&out.columns[0], 3),
            vec![Value::Int(11), Value::Int(13), Value::Int(14)]
        );
        assert_eq!(
            values(&out.columns[1], 3),
            vec![Value::Int(1), Value::Int(3), Value::Int(4)]
        );
        assert!(p.next_batch().unwrap().is_none());

        // The second expression fails at row 2, the first at row 3: the rows
        // before 2 come out, then the second expression's error.
        let input = Stub(vec![batch(&[0, 0, 1, 2], None)]);
        let mut p = BatchProject::new(Box::new(input), vec![plus(i64::MAX - 1), plus(i64::MAX)]);
        let out = p.next_batch().unwrap().unwrap();
        assert_eq!(out.len, 2);
        let e = p.next_batch().unwrap_err();
        let row_err = crate::eval::binary_values(
            &rustql_sql::ast::BinaryOp::Add,
            &Value::Int(1),
            &Value::Int(i64::MAX),
        )
        .unwrap_err();
        assert_eq!(e.to_string(), row_err.to_string());
    }

    #[test]
    fn project_ties_go_to_the_leftmost_expression() {
        let input = Stub(vec![batch(&[1], None)]);
        let mut p = BatchProject::new(Box::new(input), vec![CExpr::Column(5), plus(i64::MAX)]);
        let e = p.next_batch().unwrap_err();
        assert!(e.to_string().contains("planner invariant broken"), "{e}");
    }

    /// `SUM(t.x)`.
    fn sum_x() -> Expr {
        Expr::Aggregate {
            func: rustql_sql::AggFunc::Sum,
            distinct: false,
            arg: Some(Box::new(Expr::Column {
                db: None,
                table: Some("t".into()),
                name: "x".into(),
            })),
        }
    }

    #[test]
    fn aggregate_batches_output_and_defers_finish_errors() {
        // (g, x): group 1 sums to a finite double, group 2 to infinity,
        // group 3 to an int. Keys come out in ascending order.
        let rows: Vec<Row> = [(3, 0.0), (1, 1.5), (2, 1e308), (1, 2.0), (2, 1e308)]
            .iter()
            .map(|&(g, x)| vec![Value::Int(g), Value::Double(x)])
            .collect();
        let input = Batch::from_rows(rows.clone(), 2);
        let mut a = BatchAggregate::new(
            Box::new(Stub(vec![input])),
            vec![CExpr::Column(0)],
            vec![sum_x()],
            vec![Some(CExpr::Column(1))],
            1,
        );
        let first = a.next_batch().unwrap().unwrap();
        assert_eq!(first.row(0), vec![Value::Int(1), Value::Double(3.5)]);
        assert_eq!(first.len, 1);
        let e = a.next_batch().unwrap_err();
        assert!(e.to_string().starts_with("ERROR 1690: DOUBLE"), "{e}");

        // With room for every group, the rows before the failing group come
        // out first, then the error.
        let input = Batch::from_rows(rows.clone(), 2);
        let mut a = BatchAggregate::new(
            Box::new(Stub(vec![input])),
            vec![CExpr::Column(0)],
            vec![sum_x()],
            vec![Some(CExpr::Column(1))],
            8,
        );
        assert_eq!(a.next_batch().unwrap().unwrap().len, 1);
        assert!(a.next_batch().is_err());
    }

    /// A row input.
    struct Rows(Vec<Row>);

    impl crate::query::exec::Operator for Rows {
        fn next(&mut self) -> Result<Option<Row>> {
            Ok((!self.0.is_empty()).then(|| self.0.remove(0)))
        }
    }

    fn rcol(name: &str) -> Expr {
        Expr::Column {
            db: None,
            table: Some("r".into()),
            name: name.into(),
        }
    }

    /// A join of `left` (one batch) with `right` (`r(b, y)` rows) on
    /// `left_keys` = `r.b`, then `r.y` when there are two keys.
    fn join(
        left: Vec<Row>,
        right: Vec<Row>,
        left_join: bool,
        left_keys: Vec<CExpr>,
        residual: Option<CExpr>,
        batch_size: usize,
    ) -> BatchHashJoin<'static> {
        let width = left[0].len();
        let right_keys = [rcol("b"), rcol("y")][..left_keys.len()].to_vec();
        BatchHashJoin::new(
            Box::new(Stub(vec![Batch::from_rows(left, width)])),
            Box::new(Rows(right)),
            left_join,
            left_keys,
            right_keys,
            Scope::single(Some("r"), &["b".to_string(), "y".to_string()]),
            residual,
            2,
            batch_size,
        )
    }

    /// Every batch's rows until the end or an error, and the batch sizes.
    fn drain(j: &mut BatchHashJoin<'_>) -> (Vec<Row>, Vec<usize>, Option<Error>) {
        let (mut rows, mut sizes) = (Vec::new(), Vec::new());
        loop {
            match j.next_batch() {
                Ok(Some(b)) => {
                    sizes.push(b.active());
                    rows.extend(b.rows_iter().map(|r| b.row(r)));
                }
                Ok(None) => return (rows, sizes, None),
                Err(e) => return (rows, sizes, Some(e)),
            }
        }
    }

    fn int(v: i64) -> Value {
        Value::Int(v)
    }

    #[test]
    fn hash_join_buckets_span_output_batches() {
        let n = Value::Null;
        let left = vec![vec![int(1)], vec![n.clone()], vec![int(2)], vec![int(7)]];
        let right = vec![
            vec![int(1), int(10)],
            vec![int(2), int(20)],
            vec![int(1), int(11)],
            vec![n.clone(), int(30)],
            vec![int(1), int(12)],
            vec![int(2), int(21)],
        ];
        let mut j = join(left, right, true, vec![CExpr::Column(0)], None, 2);
        let (rows, sizes, err) = drain(&mut j);
        assert!(err.is_none());
        let row = |a: &Value, b: &Value, y: &Value| vec![a.clone(), b.clone(), y.clone()];
        assert_eq!(
            rows,
            vec![
                row(&int(1), &int(1), &int(10)),
                row(&int(1), &int(1), &int(11)),
                row(&int(1), &int(1), &int(12)),
                row(&n, &n, &n),
                row(&int(2), &int(2), &int(20)),
                row(&int(2), &int(2), &int(21)),
                row(&int(7), &n, &n),
            ]
        );
        assert!(sizes.iter().all(|&s| s <= 2), "{sizes:?}");
    }

    #[test]
    fn hash_join_residual_error_follows_earlier_null_extension() {
        // `r.y + MAX > 0`: false at MIN, an overflow at 1.
        let residual = bin(
            rustql_sql::ast::BinaryOp::Gt,
            Box::new(bin(
                rustql_sql::ast::BinaryOp::Add,
                Box::new(CExpr::Column(2)),
                lit(i64::MAX),
            )),
            lit(0),
        );
        let left = vec![vec![int(1)], vec![int(5)], vec![int(2)]];
        let right = vec![vec![int(1), int(i64::MIN)], vec![int(2), int(1)]];
        let mut j = join(left, right, true, vec![CExpr::Column(0)], Some(residual), 8);
        let (rows, _, err) = drain(&mut j);
        let n = Value::Null;
        assert_eq!(
            rows,
            vec![
                vec![int(1), n.clone(), n.clone()],
                vec![int(5), n.clone(), n]
            ]
        );
        assert!(err.is_some_and(|e| e.to_string().contains("out of range")));
    }

    #[test]
    fn hash_join_key_errors_and_null_keys_follow_the_row_order() {
        // `col0 + MAX` fails at the third left row, after two matches.
        let left = vec![vec![int(0)], vec![int(-1)], vec![int(1)], vec![int(0)]];
        let right = vec![vec![int(i64::MAX), int(7)], vec![int(i64::MAX - 1), int(8)]];
        let mut j = join(left, right, false, vec![plus(i64::MAX)], None, 1);
        let (rows, sizes, err) = drain(&mut j);
        assert_eq!(
            rows,
            vec![
                vec![int(0), int(i64::MAX), int(7)],
                vec![int(-1), int(i64::MAX - 1), int(8)],
            ]
        );
        assert_eq!(sizes, vec![1, 1]);
        assert!(err.is_some_and(|e| e.to_string().contains("out of range")));

        // A NULL first key stops the row's keys: the second, which would
        // overflow, is never evaluated.
        let second = bin(
            rustql_sql::ast::BinaryOp::Add,
            Box::new(CExpr::Column(1)),
            lit(i64::MAX),
        );
        let left = vec![vec![Value::Null, int(1)], vec![int(0), int(0)]];
        let right = vec![vec![int(0), int(i64::MAX)]];
        let mut j = join(left, right, false, vec![CExpr::Column(0), second], None, 8);
        let (rows, _, err) = drain(&mut j);
        assert!(err.is_none(), "{err:?}");
        assert_eq!(rows, vec![vec![int(0), int(0), int(0), int(i64::MAX)]]);
    }
}
