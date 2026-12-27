//! Batch operators over a batch input: Filter, Project and Aggregate.
//!
//! Errors are deferred the way row-at-a-time execution raises them: when an
//! expression fails at a row, the rows before it are returned first, and the
//! error on the next call. A consumer that stops early (a LIMIT) never sees
//! an error that lies past the rows it took. (Aggregate reads all its input
//! before returning a row, so an input error comes at once.)

use std::collections::BTreeMap;

use rustql_sql::Expr;

use crate::error::{Error, Result};
use crate::eval::is_true;
use crate::query::aggregate::AggState;
use crate::query::exec::Row;
use crate::query::keys::hash_key;
use crate::vector::batch::{BOp, Batch, BatchOperator, Column, ColumnData};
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
            let ev = self.cond.eval(&batch, &rows);
            let end = ev
                .failed
                .as_ref()
                .map_or(rows.len(), |(f, _)| rows.partition_point(|r| r < f));
            let keep: Vec<u32> = rows[..end]
                .iter()
                .copied()
                .filter(|&r| is_true(&ev.column.get(r as usize)))
                .collect();
            if let Some((_, e)) = ev.failed {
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
        while let Some(batch) = self.input.next_batch()? {
            // Each expression runs only on the rows before the earliest
            // failure so far, so the error kept is the one at the lowest
            // row, and on a tie the leftmost expression's.
            let mut rows = active_rows(&batch);
            let mut failed = None;
            let mut columns = Vec::with_capacity(self.exprs.len());
            for e in &self.exprs {
                let ev = e.eval(&batch, &rows);
                if let Some((f, err)) = ev.failed {
                    rows.retain(|&r| r < f);
                    failed = Some(err);
                }
                columns.push(ev.column);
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
            let len = batch.len;
            let out = Batch {
                columns,
                len,
                sel: (rows.len() != len).then_some(rows),
            };
            return Ok(Some(out.compact()));
        }
        Ok(None)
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
                let ev = e.eval(&batch, &rows);
                if let Some((f, err)) = ev.failed {
                    rows.retain(|&r| r < f);
                    failed = Some((f, None, err));
                }
                group_cols.push(ev.column);
            }
            let mut arg_cols = Vec::with_capacity(self.arg_exprs.len());
            for (k, e) in self.arg_exprs.iter().enumerate() {
                let column = e.as_ref().map(|e| {
                    let ev = e.eval(&batch, &rows);
                    if let Some((f, err)) = ev.failed {
                        rows.retain(|&r| r < f);
                        failed = Some((f, Some(k), err));
                    }
                    ev.column
                });
                arg_cols.push(column);
            }
            let args: Vec<Arg<'_>> = arg_cols.iter().map(|c| Arg::of(c.as_ref())).collect();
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
        Ok(Some(Batch::from_rows(&out, width)))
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
        let mut b = Batch::from_rows(&rows, 1);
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
        let input = Batch::from_rows(&rows, 2);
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
        let input = Batch::from_rows(&rows, 2);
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
}
