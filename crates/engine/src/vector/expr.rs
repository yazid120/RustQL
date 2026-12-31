//! Expressions compiled to column positions and evaluated over a batch.
//!
//! Evaluation keeps the row path's results and error timing. AND/OR evaluate
//! their right side only on rows the left side does not decide. When a child
//! fails at row `f`, later children are evaluated only on rows before `f`, so
//! the reported error is the one at the lowest active row, and on a tie the
//! one of the left-to-right first sub-expression, as row-at-a-time
//! evaluation would report it.

use std::borrow::Cow;

use rustql_sql::ast::{BinaryOp, Expr, Literal, UnaryOp};

use crate::error::{Error, Result};
use crate::eval::{
    Scope, and_values, between_values, binary_values, column_position, decides_and, decides_or,
    group_function_misuse, in_values, is_bool_value, like_values, literal_value, no_such_function,
    or_values, special_form_unsupported, sysvar_unsupported, unary_value,
};
use crate::value::Value;
use crate::vector::batch::{Batch, Column};
use crate::vector::kernels;

#[cfg(test)]
thread_local! {
    /// Set while `eval_generic_only` runs: kernels are bypassed.
    static GENERIC_ONLY: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// An expression with its columns resolved to batch positions.
#[derive(Debug)]
pub(crate) enum CExpr {
    Literal(Literal),
    Column(usize),
    Unary {
        op: UnaryOp,
        expr: Box<CExpr>,
    },
    Binary {
        op: BinaryOp,
        left: Box<CExpr>,
        right: Box<CExpr>,
    },
    IsNull {
        expr: Box<CExpr>,
        negated: bool,
    },
    IsBool {
        expr: Box<CExpr>,
        value: bool,
        negated: bool,
    },
    Like {
        expr: Box<CExpr>,
        pattern: Box<CExpr>,
        negated: bool,
    },
    InList {
        expr: Box<CExpr>,
        list: Vec<CExpr>,
        negated: bool,
    },
    Between {
        expr: Box<CExpr>,
        low: Box<CExpr>,
        high: Box<CExpr>,
        negated: bool,
    },
    /// A sub-expression that failed to compile. It raises its error on every
    /// row it is evaluated on, as the row path would.
    Error(Error),
}

/// Compiles `expr` against `scope`. Never fails: whatever the row path would
/// reject while evaluating becomes an `Error` node.
pub(crate) fn compile(expr: &Expr, scope: &Scope) -> CExpr {
    let sub = |e: &Expr| Box::new(compile(e, scope));
    match expr {
        Expr::Literal(l) => CExpr::Literal(l.clone()),
        Expr::Column { db, table, name } => {
            match column_position(scope, db.as_deref(), table.as_deref(), name) {
                Ok(i) => CExpr::Column(i),
                Err(e) => CExpr::Error(e),
            }
        }
        Expr::Unary { op, expr } => CExpr::Unary {
            op: op.clone(),
            expr: sub(expr),
        },
        Expr::Binary { op, left, right } => CExpr::Binary {
            op: op.clone(),
            left: sub(left),
            right: sub(right),
        },
        Expr::IsNull { expr, negated } => CExpr::IsNull {
            expr: sub(expr),
            negated: *negated,
        },
        Expr::IsBool {
            expr,
            value,
            negated,
        } => CExpr::IsBool {
            expr: sub(expr),
            value: *value,
            negated: *negated,
        },
        Expr::Like {
            expr,
            pattern,
            negated,
        } => CExpr::Like {
            expr: sub(expr),
            pattern: sub(pattern),
            negated: *negated,
        },
        Expr::InList {
            expr,
            list,
            negated,
        } => CExpr::InList {
            expr: sub(expr),
            list: list.iter().map(|e| compile(e, scope)).collect(),
            negated: *negated,
        },
        Expr::Between {
            expr,
            low,
            high,
            negated,
        } => CExpr::Between {
            expr: sub(expr),
            low: sub(low),
            high: sub(high),
            negated: *negated,
        },
        Expr::Aggregate { .. } => CExpr::Error(group_function_misuse()),
        // Never compiled: `batchable` refuses a plan with a subquery first.
        Expr::Subquery(_)
        | Expr::Exists { .. }
        | Expr::InSubquery { .. }
        | Expr::Quantified { .. } => CExpr::Error(Error::sql(
            1105,
            "Unknown error: subquery in a batch expression",
        )),
        Expr::Function { name, .. } => CExpr::Error(no_such_function(name)),
        Expr::Case { .. }
        | Expr::Cast { .. }
        | Expr::Interval { .. }
        | Expr::Extract { .. }
        | Expr::Trim { .. } => CExpr::Error(special_form_unsupported(expr)),
        Expr::SysVar { .. } => CExpr::Error(sysvar_unsupported()),
    }
}

/// The result of evaluating a compiled expression over a batch.
#[derive(Debug)]
pub(crate) struct Evaluated {
    /// `batch.len` slots, valid at the active rows before the failing row.
    pub column: Column,
    /// The lowest active row whose evaluation failed, and its error.
    pub failed: Option<(u32, Error)>,
}

/// A copy of a compile-time error. Those are always `Error::Sql`.
fn copy_error(e: &Error) -> Error {
    match e {
        Error::Sql { code, message } => Error::sql(*code, message.clone()),
        other => Error::sql(other.code(), other.to_string()),
    }
}

/// Children evaluated left to right, each only on the rows before the
/// earliest failure so far.
struct Operands<'b> {
    columns: Vec<Cow<'b, Column>>,
    /// The rows every child was evaluated on without failing.
    rows: Vec<u32>,
    failed: Option<(u32, Error)>,
}

impl<'b> Operands<'b> {
    fn new(rows: &[u32]) -> Operands<'b> {
        Operands {
            columns: Vec::new(),
            rows: rows.to_vec(),
            failed: None,
        }
    }

    fn push(&mut self, child: &CExpr, batch: &'b Batch) {
        let (column, failed) = child.eval_cow(batch, &self.rows);
        if let Some((f, e)) = failed {
            self.rows.retain(|&r| r < f);
            self.failed = Some((f, e));
        }
        self.columns.push(column);
    }

    /// Applies `f` to each surviving row's operand values, stopping at the
    /// first row where it fails (which is before any child's failure).
    fn apply(self, len: usize, f: impl Fn(&[Value]) -> Result<Value>) -> Evaluated {
        let mut out = vec![Value::Null; len];
        let mut failed = self.failed;
        let mut args = Vec::with_capacity(self.columns.len());
        for &r in &self.rows {
            args.clear();
            args.extend(self.columns.iter().map(|c| c.get(r as usize)));
            match f(&args) {
                Ok(v) => out[r as usize] = v,
                Err(e) => {
                    failed = Some((r, e));
                    break;
                }
            }
        }
        Evaluated {
            column: Column::from_values(out),
            failed,
        }
    }
}

impl CExpr {
    /// Evaluates over the active positions `rows` (ascending) of `batch`:
    /// through a typed kernel where the node's shape and operand types allow,
    /// otherwise row by row.
    pub(crate) fn eval(&self, batch: &Batch, rows: &[u32]) -> Evaluated {
        #[cfg(test)]
        if GENERIC_ONLY.with(std::cell::Cell::get) {
            return self.eval_generic(batch, rows);
        }
        match kernels::eval(self, batch, rows) {
            Some((ev, _)) => ev,
            None => self.eval_generic(batch, rows),
        }
    }

    /// `eval`, but a bare batch column is borrowed rather than copied.
    pub(crate) fn eval_cow<'b>(
        &self,
        batch: &'b Batch,
        rows: &[u32],
    ) -> (Cow<'b, Column>, Option<(u32, Error)>) {
        match self {
            CExpr::Column(i) if *i < batch.columns.len() => {
                (Cow::Borrowed(&batch.columns[*i]), None)
            }
            _ => {
                let ev = self.eval(batch, rows);
                (Cow::Owned(ev.column), ev.failed)
            }
        }
    }

    /// `eval` with every node, this one and all below it, evaluated row by
    /// row: the reference the kernels are tested against.
    #[cfg(test)]
    pub(crate) fn eval_generic_only(&self, batch: &Batch, rows: &[u32]) -> Evaluated {
        GENERIC_ONLY.with(|g| g.set(true));
        let ev = self.eval(batch, rows);
        GENERIC_ONLY.with(|g| g.set(false));
        ev
    }

    /// Whether `eval` computes this node with a typed loop over `batch`.
    #[cfg(test)]
    pub(crate) fn uses_kernel(&self, batch: &Batch, rows: &[u32]) -> bool {
        matches!(kernels::eval(self, batch, rows), Some((_, true)))
    }

    /// Row-by-row evaluation through the value-level helpers of `eval`.
    fn eval_generic(&self, batch: &Batch, rows: &[u32]) -> Evaluated {
        let len = batch.len;
        let strict = |children: &[&CExpr]| {
            let mut ops = Operands::new(rows);
            for c in children {
                ops.push(c, batch);
            }
            ops
        };
        match self {
            CExpr::Literal(l) => {
                let v = literal_value(l);
                strict(&[]).apply(len, |_| Ok(v.clone()))
            }
            CExpr::Column(i) => match batch.columns.get(*i) {
                Some(c) => Evaluated {
                    column: c.clone(),
                    failed: None,
                },
                // Compiled against another scope than the batch's: a bug,
                // reported rather than a panic.
                None => Evaluated {
                    column: Column::from_values(vec![Value::Null; len]),
                    failed: rows.first().map(|&r| {
                        (
                            r,
                            Error::sql(
                                1105,
                                format!(
                                    "Unknown error: planner invariant broken: column {i} of a \
                                     {}-column batch",
                                    batch.columns.len()
                                ),
                            ),
                        )
                    }),
                },
            },
            CExpr::Error(e) => Evaluated {
                column: Column::from_values(vec![Value::Null; len]),
                failed: rows.first().map(|&r| (r, copy_error(e))),
            },
            CExpr::Unary { op, expr } => {
                strict(&[expr]).apply(len, |a| unary_value(op, a[0].clone()))
            }
            CExpr::Binary {
                op: op @ (BinaryOp::And | BinaryOp::Or),
                left,
                right,
            } => {
                let and = matches!(op, BinaryOp::And);
                let decides = |v: &Value| if and { decides_and(v) } else { decides_or(v) };
                let (l, mut failed) = left.eval_cow(batch, rows);
                let mut live = rows.to_vec();
                if let Some((f, _)) = &failed {
                    let f = *f;
                    live.retain(|&r| r < f);
                }
                let undecided: Vec<u32> = live
                    .iter()
                    .copied()
                    .filter(|&r| !decides(&l.get(r as usize)))
                    .collect();
                let (r, rfailed) = right.eval_cow(batch, &undecided);
                if let Some((f, e)) = rfailed {
                    live.retain(|&row| row < f);
                    failed = Some((f, e));
                }
                let mut out = vec![Value::Null; len];
                for &row in &live {
                    let lv = l.get(row as usize);
                    out[row as usize] = match (decides(&lv), and) {
                        (true, true) => Value::Int(0),
                        (true, false) => Value::Int(1),
                        (false, true) => and_values(&lv, &r.get(row as usize)),
                        (false, false) => or_values(&lv, &r.get(row as usize)),
                    };
                }
                Evaluated {
                    column: Column::from_values(out),
                    failed,
                }
            }
            CExpr::Binary { op, left, right } => {
                strict(&[left, right]).apply(len, |a| binary_values(op, &a[0], &a[1]))
            }
            CExpr::IsNull { expr, negated } => strict(&[expr]).apply(len, |a| {
                Ok(Value::Int(i64::from((a[0] == Value::Null) != *negated)))
            }),
            CExpr::IsBool {
                expr,
                value,
                negated,
            } => strict(&[expr]).apply(len, |a| Ok(is_bool_value(&a[0], *value, *negated))),
            CExpr::Like {
                expr,
                pattern,
                negated,
            } => strict(&[expr, pattern]).apply(len, |a| Ok(like_values(&a[0], &a[1], *negated))),
            CExpr::InList {
                expr,
                list,
                negated,
            } => {
                let children: Vec<&CExpr> = std::iter::once(&**expr).chain(list).collect();
                strict(&children).apply(len, |a| Ok(in_values(&a[0], &a[1..], *negated)))
            }
            CExpr::Between {
                expr,
                low,
                high,
                negated,
            } => strict(&[expr, low, high])
                .apply(len, |a| Ok(between_values(&a[0], &a[1], &a[2], *negated))),
        }
    }
}

#[cfg(test)]
mod tests {
    use rustql_sql::ast::{SelectItem, Statement};

    use super::*;
    use crate::eval::eval;
    use crate::query::exec::Row;

    const MAX: i64 = i64::MAX;

    fn expr_of(fragment: &str) -> Expr {
        match rustql_sql::parse(&format!("SELECT {fragment} FROM x"))
            .unwrap()
            .remove(0)
        {
            Statement::Select(mut sel) => match sel.items.remove(0) {
                SelectItem::Expr { expr, .. } => expr,
                other => panic!("not an expr item: {other:?}"),
            },
            other => panic!("not a select: {other:?}"),
        }
    }

    fn scope() -> Scope {
        Scope::single(Some("x"), &["a".into(), "b".into(), "s".into()])
    }

    fn i(v: i64) -> Value {
        Value::Int(v)
    }
    fn t(v: &str) -> Value {
        Value::Text(v.to_string())
    }
    const N: Value = Value::Null;

    fn r(a: Value, b: Value, s: Value) -> Row {
        vec![a, b, s]
    }

    /// Asserts the compiled expression agrees with the row path on `active`:
    /// the same values before the first error, and the same first error row
    /// and message. Returns the first error row, if any.
    fn check_rows(fragment: &str, rows: &[Row], active: &[u32]) -> Option<u32> {
        let expr = expr_of(fragment);
        let scope = scope();
        let mut expected = Vec::new();
        let mut want_err = None;
        for &k in active {
            match eval(&expr, &scope, &rows[k as usize]) {
                Ok(v) => expected.push((k, v)),
                Err(e) => {
                    want_err = Some((k, e.to_string()));
                    break;
                }
            }
        }
        let batch = Batch::from_rows(rows.to_vec(), 3);
        let got = compile(&expr, &scope).eval(&batch, active);
        assert_eq!(got.column.len(), batch.len, "{fragment}: column length");
        for (k, v) in &expected {
            assert_eq!(&got.column.get(*k as usize), v, "{fragment}: row {k}");
        }
        let got_err = got.failed.map(|(k, e)| (k, e.to_string()));
        assert_eq!(got_err, want_err, "{fragment}: first error");
        want_err.map(|(k, _)| k)
    }

    fn check(fragment: &str, rows: &[Row]) -> Option<u32> {
        let all: Vec<u32> = (0..rows.len() as u32).collect();
        check_rows(fragment, rows, &all)
    }

    fn ints() -> Vec<Row> {
        vec![
            r(i(1), i(2), N),
            r(i(-7), i(0), N),
            r(N, i(3), N),
            r(i(MAX), i(2), N),
            r(i(5), N, N),
        ]
    }

    #[test]
    fn arithmetic() {
        assert_eq!(check("a + b", &ints()), Some(3));
        assert_eq!(check("a - b", &ints()), None);
        assert_eq!(check("a * b", &ints()), Some(3));
        assert_eq!(check("a / b", &ints()), None);
        assert_eq!(check("-a", &ints()), None);
        assert_eq!(check("a DIV b", &ints()), None);
        assert_eq!(check("a % b", &ints()), None);
        let rows = vec![r(i(1), N, N), r(i(i64::MIN), N, N)];
        assert_eq!(check("-a", &rows), Some(1));
    }

    #[test]
    fn text_in_numeric_and_compare_context() {
        let rows = vec![
            r(i(10), N, t("10")),
            r(i(100), N, t("1e2")),
            r(i(0), N, t("abc")),
            r(i(1), N, N),
        ];
        assert_eq!(check("a = s", &rows), None);
        assert_eq!(check("s > 9", &rows), None);
        assert_eq!(check("s + 1", &rows), None);
        assert_eq!(check("s <=> NULL", &rows), None);
        assert_eq!(check("s <> 'abc'", &rows), None);
    }

    #[test]
    fn predicates() {
        let rows = vec![
            r(i(1), i(1), t("abc")),
            r(i(0), i(0), t("xa")),
            r(N, i(2), N),
            r(i(2), i(2), t("a")),
            r(i(11), i(3), t("b%")),
            r(i(3), N, t("A")),
        ];
        for sql in [
            "a IS NULL",
            "a IS NOT NULL",
            "a IS TRUE",
            "a IS NOT FALSE",
            "s LIKE 'a%'",
            "s NOT LIKE 'a%'",
            "a IN (1, b, NULL)",
            "a NOT IN (1, b)",
            "a BETWEEN b AND 10",
            "a NOT BETWEEN b AND 10",
            "NOT a",
            "+a",
            "a AND b",
            "a OR b",
        ] {
            assert_eq!(check(sql, &rows), None, "{sql}");
        }
    }

    #[test]
    fn and_skips_right_side_where_left_is_false() {
        // `a + MAX` would overflow at the row with `a = 5`.
        let rows = vec![r(i(0), N, N), r(i(5), N, N), r(i(0), N, N)];
        assert_eq!(check("a = 0 AND a + 9223372036854775807 > 0", &rows), None);
        let rows = vec![r(i(0), N, N), r(i(1), N, N), r(i(5), N, N)];
        assert_eq!(
            check("a = 0 OR a + 9223372036854775807 > 0", &rows),
            Some(1)
        );
    }

    #[test]
    fn or_skips_right_side_where_left_is_true() {
        // `a + MAX` would overflow at every row with `a = 1`.
        let rows = vec![r(i(1), N, N), r(i(0), N, N), r(i(1), N, N)];
        assert_eq!(check("a = 1 OR a + 9223372036854775807 > 0", &rows), None);
        let rows = vec![r(i(2), N, N), r(i(1), N, N)];
        assert_eq!(
            check("a = 1 AND a + 9223372036854775807 > 0", &rows),
            Some(1)
        );
    }

    #[test]
    fn first_error_is_the_lowest_row() {
        let rows = vec![
            r(i(0), i(0), N),
            r(i(0), i(0), N),
            r(i(1), i(0), N),
            r(i(0), i(1), N),
        ];
        assert_eq!(check("(a + 9223372036854775807) + (1 / 0)", &rows), Some(2));
        // The right side fails earlier than the left.
        let rows = vec![r(i(0), i(0), N), r(i(0), i(1), N), r(i(1), i(1), N)];
        assert_eq!(
            check(
                "(a + 9223372036854775807) - (b + 9223372036854775807)",
                &rows
            ),
            Some(1)
        );
        // The node itself fails before either child does.
        let rows = vec![r(i(MAX - 1), i(0), N), r(i(MAX), i(0), N)];
        assert_eq!(check("(a + 0) + 1", &rows), Some(1));
    }

    #[test]
    fn errors_tie_to_the_leftmost_sub_expression() {
        let rows = vec![r(i(1), i(2), N), r(i(3), i(4), N)];
        assert_eq!(check("zz + yy", &rows), Some(0));
        assert_eq!(check("a IN (1, zz, yy)", &rows), Some(0));
        assert_eq!(check("a BETWEEN zz AND yy", &rows), Some(0));
        let rows = vec![r(i(0), N, N), r(i(1), N, N)];
        assert_eq!(check("(a + 9223372036854775807) = zz", &rows), Some(0));
    }

    #[test]
    fn compile_errors_are_raised_lazily() {
        let rows = vec![r(i(1), N, N), r(i(0), N, N), r(i(1), N, N)];
        assert_eq!(check("a = 0 AND zz = 1", &rows), Some(1));
        assert_eq!(check("a = 1 OR x.zz = 1", &rows), Some(1));
        assert_eq!(check("a = 2 AND COUNT(a) = 1", &rows), None);
        assert_eq!(check("a = 0 AND f(a)", &rows), Some(1));
        assert_eq!(check("a = 0 AND @@autocommit", &rows), Some(1));
        let two = Scope::single(Some("x"), &["a".into()])
            .concat(&Scope::single(Some("y"), &["a".into()]));
        let batch = Batch::from_rows(vec![vec![i(1), i(2)]], 2);
        let got = compile(&expr_of("a + 1"), &two).eval(&batch, &[0]);
        let want = eval(&expr_of("a + 1"), &two, &[i(1), i(2)]).unwrap_err();
        assert_eq!(
            got.failed.map(|(k, e)| (k, e.to_string())),
            Some((0, want.to_string()))
        );
        // No active rows: nothing is evaluated, so nothing fails.
        assert_eq!(check_rows("zz", &rows, &[]), None);
    }

    #[test]
    fn evaluates_only_the_given_rows() {
        let rows = vec![
            r(i(1), N, N),
            r(i(2), N, N),
            r(i(MAX), N, N),
            r(i(4), N, N),
            r(i(5), N, N),
        ];
        assert_eq!(check_rows("a + 1", &rows, &[1, 4]), None);
        assert_eq!(check_rows("a + 1", &rows, &[0, 2, 4]), Some(2));
    }

    #[test]
    fn column_out_of_range_is_an_error() {
        let batch = Batch::from_rows(vec![vec![i(1)], vec![i(2)]], 1);
        let got = CExpr::Column(3).eval(&batch, &[1]);
        let (row, e) = got.failed.expect("an error, not a panic");
        assert_eq!(row, 1);
        assert_eq!(e.code(), 1105);
        assert!(
            e.to_string()
                .contains("Unknown error: planner invariant broken:"),
            "{e}"
        );
        assert_eq!(got.column.len(), 2);
        // No active rows: nothing is evaluated, so nothing fails.
        assert!(CExpr::Column(3).eval(&batch, &[]).failed.is_none());
    }

    #[test]
    fn literals_and_columns() {
        let rows = vec![r(i(1), t("x"), N), r(N, N, t("y"))];
        for sql in ["1", "2.5", "'s'", "NULL", "TRUE", "a", "b", "x.s"] {
            assert_eq!(check(sql, &rows), None, "{sql}");
        }
    }
}
