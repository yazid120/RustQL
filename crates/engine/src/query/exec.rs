//! The executor: pull-based operators built from a plan. Each `next` returns one row;
//! only the hash-join build side and the nested-loop right side are held in memory.

use std::collections::HashMap;

use rustql_sql::{DataType, Expr, JoinKind};
use rustql_storage::RangeIter;

use crate::database::{Database, unsupported};
use crate::encoding::decode_row;
use crate::error::{Error, Result};
use crate::eval::{Scope, eval, is_true};
use crate::query::keys::hash_key;
use crate::query::plan::Plan;
use crate::value::Value;

pub(crate) type Row = Vec<Value>;

/// A source of rows, pulled one at a time.
pub(crate) trait Operator {
    /// The next row, or `None` once the input is exhausted.
    fn next(&mut self) -> Result<Option<Row>>;
}

/// Turns a plan into a tree of operators.
pub(crate) fn build(plan: &Plan, db: &Database) -> Result<Box<dyn Operator>> {
    Ok(match plan {
        Plan::SingleRow => Box::new(SingleRow { done: false }),
        Plan::TableScan { table, .. } => Box::new(TableScan {
            iter: db.tree(table)?.iter()?,
            types: table.columns.iter().map(|c| c.ty.clone()).collect(),
        }),
        Plan::Filter { input, cond } => Box::new(Filter {
            input: build(input, db)?,
            cond: cond.clone(),
            scope: input.scope(),
        }),
        Plan::NestedLoopJoin {
            left,
            right,
            kind,
            cond,
        } => Box::new(NestedLoopJoin {
            left: build(left, db)?,
            right: Some(build(right, db)?),
            right_rows: Vec::new(),
            left_join: *kind == JoinKind::Left,
            cond: cond.clone(),
            scope: plan.scope(),
            right_width: right.scope().columns.len(),
            current: None,
        }),
        Plan::HashJoin {
            left,
            right,
            kind,
            keys,
            residual,
        } => Box::new(HashJoin {
            left: build(left, db)?,
            right: Some(build(right, db)?),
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
        }),
        Plan::Project { input, exprs } => Box::new(Project {
            input: build(input, db)?,
            exprs: exprs.clone(),
            scope: input.scope(),
        }),
        Plan::Aggregate { .. } => return Err(not_yet("aggregate functions")),
        Plan::Distinct { .. } => return Err(not_yet("DISTINCT")),
        Plan::Sort { .. } => return Err(not_yet("ORDER BY")),
        Plan::Limit { .. } => return Err(not_yet("LIMIT")),
    })
}

/// Plan nodes the executor cannot run yet (never produced by the planner yet).
fn not_yet(feature: &str) -> Error {
    Error::sql(1235, unsupported(feature))
}

/// `left` followed by `right`.
fn joined(left: &[Value], right: &[Value]) -> Row {
    let mut row = Vec::with_capacity(left.len() + right.len());
    row.extend_from_slice(left);
    row.extend_from_slice(right);
    row
}

/// `left` followed by `width` NULLs: a left-join row without a match.
fn null_extended(mut left: Row, width: usize) -> Row {
    left.resize(left.len() + width, Value::Null);
    left
}

/// True when `cond` is absent or evaluates to true on `row`.
fn passes(cond: Option<&Expr>, scope: &Scope, row: &[Value]) -> Result<bool> {
    match cond {
        Some(c) => Ok(is_true(&eval(c, scope, row)?)),
        None => Ok(true),
    }
}

/// Every remaining row of `input`.
fn drain(mut input: Box<dyn Operator>) -> Result<Vec<Row>> {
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

/// Every row of a table in key order, decoded as it is pulled.
struct TableScan {
    iter: RangeIter,
    types: Vec<DataType>,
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

struct Filter {
    input: Box<dyn Operator>,
    cond: Expr,
    scope: Scope,
}

impl Operator for Filter {
    fn next(&mut self) -> Result<Option<Row>> {
        while let Some(row) = self.input.next()? {
            if is_true(&eval(&self.cond, &self.scope, &row)?) {
                return Ok(Some(row));
            }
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
) -> Result<Option<Row>> {
    let Some(probe) = current.as_mut() else {
        return Ok(None);
    };
    while let Some(r) = candidates.get(probe.pos) {
        probe.pos += 1;
        let row = joined(&probe.row, r);
        if passes(cond, scope, &row)? {
            probe.matched = true;
            return Ok(Some(row));
        }
    }
    match current.take() {
        Some(done) if left_join && !done.matched => Ok(Some(null_extended(done.row, right_width))),
        _ => Ok(None),
    }
}

struct NestedLoopJoin {
    left: Box<dyn Operator>,
    /// The right input until it has been read into `right_rows`.
    right: Option<Box<dyn Operator>>,
    right_rows: Vec<Row>,
    left_join: bool,
    cond: Option<Expr>,
    /// Scope of the concatenated row.
    scope: Scope,
    right_width: usize,
    current: Option<Probe>,
}

impl Operator for NestedLoopJoin {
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
            )?;
            if out.is_some() {
                return Ok(out);
            }
        }
    }
}

struct HashJoin {
    left: Box<dyn Operator>,
    /// The right input until it has been read into `table`.
    right: Option<Box<dyn Operator>>,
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
}

/// The key of `row`, or `None` if any key value is NULL (a NULL key never matches).
fn key_of(exprs: &[Expr], scope: &Scope, row: &[Value]) -> Result<Option<Vec<u8>>> {
    let mut values = Vec::with_capacity(exprs.len());
    for e in exprs {
        let v = eval(e, scope, row)?;
        if v == Value::Null {
            return Ok(None);
        }
        values.push(v);
    }
    Ok(Some(hash_key(&values)))
}

impl HashJoin {
    fn build_table(&mut self, mut right: Box<dyn Operator>) -> Result<()> {
        while let Some(row) = right.next()? {
            if let Some(key) = key_of(&self.right_keys, &self.right_scope, &row)? {
                self.table.entry(key).or_default().push(row);
            }
        }
        Ok(())
    }
}

impl Operator for HashJoin {
    fn next(&mut self) -> Result<Option<Row>> {
        if let Some(right) = self.right.take() {
            self.build_table(right)?;
        }
        loop {
            if self.current.is_none() {
                match self.left.next()? {
                    None => return Ok(None),
                    Some(row) => {
                        let key = key_of(&self.left_keys, &self.left_scope, &row)?;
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
            )?;
            if out.is_some() {
                return Ok(out);
            }
        }
    }
}

struct Project {
    input: Box<dyn Operator>,
    exprs: Vec<Expr>,
    scope: Scope,
}

impl Operator for Project {
    fn next(&mut self) -> Result<Option<Row>> {
        let Some(row) = self.input.next()? else {
            return Ok(None);
        };
        let mut out = Vec::with_capacity(self.exprs.len());
        for e in &self.exprs {
            out.push(eval(e, &self.scope, &row)?);
        }
        Ok(Some(out))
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
        };
        let project = Project {
            input: Box::new(filter),
            exprs: vec![
                bin(BinaryOp::Mul, col("t", "a"), Expr::Literal(Literal::Int(2))),
                Expr::Literal(Literal::Int(0)),
            ],
            scope: s,
        };
        assert_eq!(collect(Box::new(project)), vec![vec![i(6), i(0)]]);
    }

    fn nested(left: Vec<Row>, right: Vec<Row>, left_join: bool) -> NestedLoopJoin {
        NestedLoopJoin {
            left: rows(left),
            right: Some(rows(right)),
            right_rows: Vec::new(),
            left_join,
            cond: Some(bin(BinaryOp::Lt, col("l", "a"), col("r", "b"))),
            scope: scope("l", &["a"]).concat(&scope("r", &["b"])),
            right_width: 1,
            current: None,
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
        };
        assert_eq!(collect(Box::new(join)).len(), 6);
        // Two rows plus the final `None`.
        assert_eq!(pulls.get(), 3);
    }

    fn hash(left: Vec<Row>, right: Vec<Row>, left_join: bool, residual: Option<Expr>) -> HashJoin {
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
