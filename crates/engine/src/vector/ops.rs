//! Batch operators over a batch input: Filter and Project.
//!
//! Errors are deferred the way row-at-a-time execution raises them: when an
//! expression fails at a row, the rows before it are returned first, and the
//! error on the next call. A consumer that stops early (a LIMIT) never sees
//! an error that lies past the rows it took.

use crate::error::{Error, Result};
use crate::eval::is_true;
use crate::vector::batch::{BOp, Batch, BatchOperator};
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
}
