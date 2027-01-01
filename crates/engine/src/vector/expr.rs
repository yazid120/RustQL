//! Expressions compiled to column positions and evaluated over a batch.
//!
//! Evaluation keeps the row path's results and error timing. AND/OR evaluate
//! their right side only on rows the left side does not decide. When a child
//! fails at row `f`, later children are evaluated only on rows before `f`, so
//! the reported error is the one at the lowest active row, and on a tie the
//! one of the left-to-right first sub-expression, as row-at-a-time
//! evaluation would report it.

use std::borrow::Cow;

use rustql_sql::DataType;
use rustql_sql::ast::{BinaryOp, CastType, Expr, IntervalUnit, Literal, TrimMode, UnaryOp};

use crate::error::{Error, Result};
use crate::eval::{
    Scope, and_values, between_values, binary_values, column_position, decides_and, decides_or,
    group_function_misuse, in_values, is_bool_value, like_values, literal_value, or_values,
    sysvar_unsupported, unary_value,
};
use crate::functions::{
    FnDef, Step, bind_call, case_step, cast, convert_opt, extract, lazy, misplaced, resolve, shift,
    shift_of, trim_values, typed_parts, with_ctx,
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
    /// A function call: its arguments evaluated as columns, then the
    /// function called per row, its result converted to `ret` when known.
    /// A lazy function evaluates each argument only on the rows that need
    /// it (see `functions::Lazy`).
    Call {
        def: &'static FnDef,
        args: Vec<CExpr>,
        ret: Option<DataType>,
    },
    /// `CAST(expr AS target)`.
    Cast {
        expr: Box<CExpr>,
        target: CastType,
    },
    /// `TRIM` (NULL when `remove` or `expr` is).
    Trim {
        mode: TrimMode,
        remove: Option<Box<CExpr>>,
        expr: Box<CExpr>,
    },
    /// A date shift (`d + INTERVAL n unit`, `DATE_ADD(d, INTERVAL n unit)`,
    /// see `functions::shift`).
    Shift {
        base: Box<CExpr>,
        amount: Box<CExpr>,
        unit: IntervalUnit,
        subtract: bool,
    },
    /// `EXTRACT(unit FROM expr)`.
    Extract {
        unit: IntervalUnit,
        expr: Box<CExpr>,
    },
    /// `CASE`, evaluated as lazily as a lazy function (see
    /// `functions::case_step`), its result converted to `ret` when known.
    Case {
        operand: Option<Box<CExpr>>,
        whens: Vec<(CExpr, CExpr)>,
        else_: Option<Box<CExpr>>,
        ret: Option<DataType>,
    },
    /// A sub-expression that failed to compile. It raises its error on every
    /// row it is evaluated on, as the row path would.
    Error(Error),
}

/// Compiles `expr` against `scope`. Never fails: whatever the row path would
/// reject while evaluating becomes an `Error` node.
pub(crate) fn compile(expr: &Expr, scope: &Scope) -> CExpr {
    let sub = |e: &Expr| Box::new(compile(e, scope));
    if let Some(s) = shift_of(expr) {
        return CExpr::Shift {
            base: sub(s.base),
            amount: sub(s.amount),
            unit: s.unit,
            subtract: s.subtract,
        };
    }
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
        Expr::Function { name, args } => {
            if let Some((inner, ty)) = typed_parts(expr) {
                return match compile(inner, scope) {
                    CExpr::Call { def, args, .. } => CExpr::Call {
                        def,
                        args,
                        ret: Some(ty),
                    },
                    CExpr::Case {
                        operand,
                        whens,
                        else_,
                        ..
                    } => CExpr::Case {
                        operand,
                        whens,
                        else_,
                        ret: Some(ty),
                    },
                    other => other,
                };
            }
            match resolve(name, args.len()) {
                Ok(def) => CExpr::Call {
                    def: bind_call(def, args),
                    args: args.iter().map(|e| compile(e, scope)).collect(),
                    ret: None,
                },
                Err(e) => CExpr::Error(e),
            }
        }
        Expr::Case {
            operand,
            whens,
            else_,
        } => CExpr::Case {
            operand: operand.as_deref().map(sub),
            whens: whens
                .iter()
                .map(|(w, t)| (compile(w, scope), compile(t, scope)))
                .collect(),
            else_: else_.as_deref().map(sub),
            ret: None,
        },
        Expr::Cast { expr, target } => CExpr::Cast {
            expr: sub(expr),
            target: *target,
        },
        Expr::Trim { mode, remove, expr } => CExpr::Trim {
            mode: *mode,
            remove: remove.as_deref().map(sub),
            expr: sub(expr),
        },
        Expr::Interval { .. } => CExpr::Error(misplaced(expr)),
        Expr::Extract { unit, expr } => CExpr::Extract {
            unit: *unit,
            expr: sub(expr),
        },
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
            CExpr::Call { def, args, ret } => {
                let parts: Vec<&CExpr> = args.iter().collect();
                match lazy(def) {
                    Some(step) => eval_stepped(&parts, step, ret.as_ref(), batch, rows),
                    None => strict(&parts).apply(len, |a| {
                        with_ctx(|ctx| Ok(convert_opt((def.call)(a, ctx)?, ret.as_ref())))
                    }),
                }
            }
            CExpr::Cast { expr, target } => strict(&[expr]).apply(len, |a| cast(&a[0], target)),
            CExpr::Shift {
                base,
                amount,
                unit,
                subtract,
            } => strict(&[base, amount]).apply(len, |a| shift(&a[0], &a[1], *unit, *subtract)),
            CExpr::Extract { unit, expr } => {
                strict(&[expr]).apply(len, |a| Ok(extract(*unit, &a[0])))
            }
            CExpr::Trim { mode, remove, expr } => {
                let children: Vec<&CExpr> =
                    remove.as_deref().into_iter().chain([&**expr]).collect();
                strict(&children).apply(len, |a| {
                    let (remove, s) = if remove.is_some() {
                        (Some(&a[0]), &a[1])
                    } else {
                        (None, &a[0])
                    };
                    Ok(trim_values(*mode, remove, s))
                })
            }
            CExpr::Case {
                operand,
                whens,
                else_,
                ret,
            } => {
                let parts: Vec<&CExpr> = operand
                    .as_deref()
                    .into_iter()
                    .chain(whens.iter().flat_map(|(w, t)| [w, t]))
                    .chain(else_.as_deref())
                    .collect();
                let (has_operand, has_else) = (operand.is_some(), else_.is_some());
                let step = |v: &[Option<Value>]| case_step(has_operand, whens.len(), has_else, v);
                eval_stepped(&parts, step, ret.as_ref(), batch, rows)
            }
        }
    }
}

/// Evaluates a lazy function or `CASE` over `parts` on the active `rows`:
/// in rounds, each row asks its rule (`step`) for the next part it needs,
/// and each part is evaluated, as a column, on just the rows that asked for
/// it, until every row has its result (converted to `ret` when known). A
/// row so evaluates exactly the parts the row path evaluates, in the same
/// order, so it fails where the row path fails; rows from the lowest
/// failing row on are dropped.
fn eval_stepped(
    parts: &[&CExpr],
    step: impl Fn(&[Option<Value>]) -> Step,
    ret: Option<&DataType>,
    batch: &Batch,
    rows: &[u32],
) -> Evaluated {
    let mut out = vec![Value::Null; batch.len];
    let mut failed: Option<(u32, Error)> = None;
    // The parts evaluated so far, per active row (by its index in `rows`).
    let mut vals: Vec<Vec<Option<Value>>> = vec![vec![None; parts.len()]; rows.len()];
    let mut pending: Vec<usize> = (0..rows.len()).collect();
    while !pending.is_empty() {
        let mut asked: Vec<Vec<usize>> = vec![Vec::new(); parts.len()];
        for &k in &pending {
            let (Some(&r), Some(v)) = (rows.get(k), vals.get(k)) else {
                continue;
            };
            match step(v) {
                Step::Done(v) => out[r as usize] = convert_opt(v, ret),
                Step::Eval(i) => match asked.get_mut(i) {
                    Some(a) => a.push(k),
                    None => {
                        let e =
                            Error::sql(1105, "Unknown error: a lazy rule asked for a missing part");
                        if failed.as_ref().is_none_or(|(f, _)| r < *f) {
                            failed = Some((r, e));
                        }
                    }
                },
            }
        }
        let mut next = Vec::new();
        for (i, (part, ks)) in parts.iter().zip(asked).enumerate() {
            let before = |r: u32| failed.as_ref().is_none_or(|(f, _)| r < *f);
            let ks: Vec<usize> = ks.into_iter().filter(|&k| before(rows[k])).collect();
            if ks.is_empty() {
                continue;
            }
            let rs: Vec<u32> = ks.iter().map(|&k| rows[k]).collect();
            let (column, f) = part.eval_cow(batch, &rs);
            if let Some((f, e)) = f
                && before(f)
            {
                failed = Some((f, e));
            }
            for k in ks {
                let r = rows[k];
                if failed.as_ref().is_some_and(|(f, _)| r >= *f) {
                    continue;
                }
                if let Some(slot) = vals.get_mut(k).and_then(|v| v.get_mut(i)) {
                    *slot = Some(column.get(r as usize));
                }
                next.push(k);
            }
        }
        next.sort_unstable();
        pending = next;
    }
    Evaluated {
        column: Column::from_values(out),
        failed,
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
    fn control_flow_matches_row_path() {
        let rows = vec![
            r(i(1), i(2), N),
            r(i(0), i(MAX), N),
            r(N, i(3), t("s")),
            r(i(5), N, N),
            r(i(0), i(MAX), t("10")),
        ];
        for (sql, first_error) in [
            ("IF(a > 0, b, a)", None),
            ("IF(a, b, 'x')", None),
            ("IF(a = 0, b + 1, a)", Some(1)),
            ("IF(a = 0, a, b + 1)", None),
            ("COALESCE(a, b + 9223372036854775807)", Some(2)),
            ("COALESCE(s, a, b)", None),
            ("IFNULL(b, a + 9223372036854775807)", Some(3)),
            ("NULLIF(a, 0)", None),
            ("ISNULL(s) + ISNULL(a)", None),
            (
                "CASE WHEN a = 0 THEN b + 1 WHEN a IS NULL THEN 1 ELSE a END",
                Some(1),
            ),
            ("CASE a WHEN 1 THEN b WHEN 0 THEN s ELSE 'z' END", None),
            (
                "CASE a WHEN 5 THEN a + 9223372036854775807 WHEN b THEN 0 END",
                Some(3),
            ),
            ("CASE WHEN a = 5 THEN zz END", Some(3)),
            ("IF(a = 5, zz, 1) + (a + 9223372036854775807)", Some(0)),
            ("(a + 9223372036854775807) + IF(a = 5, zz, 1)", Some(0)),
            ("nosuch(a)", Some(0)),
        ] {
            assert_eq!(check(sql, &rows), first_error, "{sql}");
        }
        // Only the active rows: the failing ones are skipped.
        assert_eq!(check_rows("IF(a = 0, b + 1, a)", &rows, &[0, 2, 3]), None);
        assert_eq!(
            check_rows("COALESCE(a, b + 9223372036854775807)", &rows, &[3, 4]),
            None
        );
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
