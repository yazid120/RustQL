//! Typed loops behind `CExpr::eval`.
//!
//! A node whose shape a kernel handles has its operands evaluated here, with
//! the generic path's error rule (each operand only on the rows before the
//! earliest failure so far). Column operands are borrowed from the batch and
//! literal operands stay scalars. When the operand types fit a typed loop,
//! that loop computes the node; otherwise the node is computed row by row
//! over the operands already evaluated, through the same value-level helpers
//! the generic path uses. Either way results and errors are the generic
//! path's.
//!
//! Loops run over the active rows. When every row is active they run over
//! whole slices, with NULL and error flags folded in branch-free, so the
//! compiler can vectorize them.

use std::borrow::{Borrow, Cow};
use std::cmp::Ordering;

use rustql_sql::ast::{BinaryOp, UnaryOp};

use crate::error::{Error, Result};
use crate::eval::{
    LikePattern, and_values, between_values, bigint_overflow, binary_values, decides_and,
    decides_or, double_overflow, in_values, is_bool_value, like_values, literal_value, or_values,
    unary_value,
};
use crate::value::Value;
use crate::vector::batch::{Batch, Column, ColumnData};
use crate::vector::expr::{CExpr, Evaluated};

/// Evaluates `expr` through kernels where its shape allows. `None` leaves
/// the node to the generic path, before anything was evaluated. The flag
/// says whether a typed loop computed the node (rather than a per-row
/// fallback over operands of other types).
pub(super) fn eval(expr: &CExpr, batch: &Batch, rows: &[u32]) -> Option<(Evaluated, bool)> {
    let len = batch.len;
    Some(match expr {
        CExpr::Literal(_)
        | CExpr::Column(_)
        | CExpr::Error(_)
        | CExpr::Call { .. }
        | CExpr::Case { .. }
        | CExpr::Cast { .. }
        | CExpr::Shift { .. }
        | CExpr::Extract { .. }
        | CExpr::Trim { .. } => return None,
        CExpr::Binary {
            op: op @ (BinaryOp::And | BinaryOp::Or),
            left,
            right,
        } => and_or(matches!(op, BinaryOp::And), left, right, batch, rows),
        CExpr::Binary { op, left, right } => Ops::of(&[&**left, &**right], batch, rows).finish(
            len,
            |o, rows| binary(op, &o[0], &o[1], len, rows),
            |a| binary_values(op, &a[0], &a[1]),
        ),
        CExpr::Unary { op, expr } => Ops::of(&[&**expr], batch, rows).finish(
            len,
            |o, rows| unary(op, &o[0], len, rows),
            |a| unary_value(op, a[0].clone()),
        ),
        CExpr::IsNull { expr, negated } => Ops::of(&[&**expr], batch, rows).finish(
            len,
            |o, rows| is_null(&o[0], *negated, len, rows),
            |a| Ok(Value::Int(i64::from((a[0] == Value::Null) != *negated))),
        ),
        CExpr::IsBool {
            expr,
            value,
            negated,
        } => Ops::of(&[&**expr], batch, rows).finish(
            len,
            |o, rows| is_bool(&o[0], *value, *negated, len, rows),
            |a| Ok(is_bool_value(&a[0], *value, *negated)),
        ),
        CExpr::Like {
            expr,
            pattern: p,
            negated,
        } => {
            let CExpr::Literal(p) = &**p else {
                return None;
            };
            let p = literal_value(p);
            Ops::of(&[&**expr], batch, rows).finish(
                len,
                |o, rows| like(&o[0], &p, *negated, len, rows),
                |a| Ok(like_values(&a[0], &p, *negated)),
            )
        }
        CExpr::InList {
            expr,
            list,
            negated,
        } => {
            let items = list
                .iter()
                .map(literal_of)
                .collect::<Option<Vec<Value>>>()?;
            Ops::of(&[&**expr], batch, rows).finish(
                len,
                |o, rows| in_list(&o[0], &items, *negated, len, rows),
                |a| Ok(in_values(&a[0], &items, *negated)),
            )
        }
        CExpr::Between {
            expr,
            low,
            high,
            negated,
        } => {
            let (lo, hi) = (literal_of(low)?, literal_of(high)?);
            Ops::of(&[&**expr], batch, rows).finish(
                len,
                |o, rows| between(&o[0], &lo, &hi, *negated, len, rows),
                |a| Ok(between_values(&a[0], &lo, &hi, *negated)),
            )
        }
    })
}

/// The value of a literal, or of a negated numeric literal (as in
/// `BETWEEN -3 AND 4`), which is the same on every row and cannot fail.
fn literal_of(e: &CExpr) -> Option<Value> {
    match e {
        CExpr::Literal(l) => Some(literal_value(l)),
        CExpr::Unary {
            op: UnaryOp::Neg,
            expr,
        } => match literal_of(expr)? {
            Value::Int(i) => i.checked_neg().map(Value::Int),
            Value::Double(d) => Some(Value::Double(-d)),
            _ => None,
        },
        _ => None,
    }
}

// ---------------------------------------------------------------------------
// Operands

/// An evaluated operand: a literal's value, the same on every row, or a
/// column (borrowed from the batch, or computed).
enum Opnd<'a> {
    Scalar(Value),
    Col(Cow<'a, Column>),
}

impl Opnd<'_> {
    fn get(&self, r: usize) -> Value {
        match self {
            Opnd::Scalar(v) => v.clone(),
            Opnd::Col(c) => c.get(r),
        }
    }
}

/// Operands evaluated left to right, each only on the rows before the
/// earliest failure so far.
struct Ops<'a> {
    opnds: Vec<Opnd<'a>>,
    /// The rows every operand was evaluated on without failing.
    rows: Cow<'a, [u32]>,
    failed: Option<(u32, Error)>,
}

/// A node's result from a typed loop, before the operands' failure is added.
struct Done {
    column: Column,
    err: Option<(u32, Error)>,
}

impl<'a> Ops<'a> {
    fn of(children: &[&CExpr], batch: &'a Batch, rows: &'a [u32]) -> Ops<'a> {
        let mut ops = Ops {
            opnds: Vec::with_capacity(children.len()),
            rows: Cow::Borrowed(rows),
            failed: None,
        };
        for child in children {
            let opnd = match literal_of(child) {
                Some(v) => Opnd::Scalar(v),
                None => {
                    let (col, failed) = child.eval_cow(batch, &ops.rows);
                    if let Some((f, e)) = failed {
                        ops.rows.to_mut().retain(|&r| r < f);
                        ops.failed = Some((f, e));
                    }
                    Opnd::Col(col)
                }
            };
            ops.opnds.push(opnd);
        }
        ops
    }

    /// The node's result: from `typed` over the surviving rows when it
    /// applies, otherwise from `generic` row by row. A failure there is at a
    /// lower row than any operand's, so it replaces it.
    fn finish(
        self,
        len: usize,
        typed: impl FnOnce(&[Opnd], &[u32]) -> Option<Done>,
        generic: impl Fn(&[Value]) -> Result<Value>,
    ) -> (Evaluated, bool) {
        if let Some(done) = typed(&self.opnds, &self.rows) {
            let ev = Evaluated {
                column: done.column,
                failed: done.err.or(self.failed),
            };
            return (ev, true);
        }
        let mut out = vec![Value::Null; len];
        let mut failed = self.failed;
        let mut args = Vec::with_capacity(self.opnds.len());
        for &r in self.rows.iter() {
            args.clear();
            args.extend(self.opnds.iter().map(|o| o.get(r as usize)));
            match generic(&args) {
                Ok(v) => out[r as usize] = v,
                Err(e) => {
                    failed = Some((r, e));
                    break;
                }
            }
        }
        let ev = Evaluated {
            column: Column::from_values(out),
            failed,
        };
        (ev, false)
    }
}

// ---------------------------------------------------------------------------
// Typed views and the loop driver

/// A typed operand: a column's values, or a literal's.
enum Src<'a, X> {
    Col(&'a [X]),
    Lit(&'a X),
}

impl<X> Clone for Src<'_, X> {
    fn clone(&self) -> Self {
        *self
    }
}
impl<X> Copy for Src<'_, X> {}

/// An operand's typed values.
#[derive(Clone, Copy)]
enum Typed<'a> {
    Int(Src<'a, i64>),
    Double(Src<'a, f64>),
    Text(Src<'a, String>),
    Date(Src<'a, i32>),
    DateTime(Src<'a, i64>),
}

/// An operand's typed values and NULL flags; `None` for `Values` columns
/// and NULL literals, which have no single type.
fn typed<'a>(o: &'a Opnd) -> Option<(Typed<'a>, Option<&'a [bool]>)> {
    match o {
        Opnd::Scalar(v) => Some((
            match v {
                Value::Null => return None,
                Value::Int(x) => Typed::Int(Src::Lit(x)),
                Value::Double(x) => Typed::Double(Src::Lit(x)),
                Value::Text(x) => Typed::Text(Src::Lit(x)),
                Value::Date(x) => Typed::Date(Src::Lit(x)),
                Value::DateTime(x) => Typed::DateTime(Src::Lit(x)),
            },
            None,
        )),
        Opnd::Col(c) => Some((
            match &c.data {
                ColumnData::Int(v) => Typed::Int(Src::Col(v)),
                ColumnData::Double(v) => Typed::Double(Src::Col(v)),
                ColumnData::Text(v) => Typed::Text(Src::Col(v)),
                ColumnData::Date(v) => Typed::Date(Src::Col(v)),
                ColumnData::DateTime(v) => Typed::DateTime(Src::Col(v)),
                ColumnData::Values(_) => return None,
            },
            c.nulls.as_deref(),
        )),
    }
}

/// The rows where either operand is NULL.
fn either_null<'a>(a: Option<&'a [bool]>, b: Option<&'a [bool]>) -> Option<Cow<'a, [bool]>> {
    match (a, b) {
        (None, None) => None,
        (Some(n), None) | (None, Some(n)) => Some(Cow::Borrowed(n)),
        (Some(x), Some(y)) => Some(Cow::Owned(x.iter().zip(y).map(|(p, q)| *p | *q).collect())),
    }
}

/// Per-position access to an operand, resolved before the loop.
trait Lane: Copy {
    type Item;
    fn at(self, i: usize) -> Self::Item;
    fn covers(self, len: usize) -> bool;
}

struct Slice<'a, X>(&'a [X]);

impl<X> Clone for Slice<'_, X> {
    fn clone(&self) -> Self {
        *self
    }
}
impl<X> Copy for Slice<'_, X> {}

impl<'a, X> Lane for Slice<'a, X> {
    type Item = &'a X;
    #[inline(always)]
    fn at(self, i: usize) -> &'a X {
        &self.0[i]
    }
    fn covers(self, len: usize) -> bool {
        self.0.len() >= len
    }
}

#[derive(Clone, Copy)]
struct Splat<T>(T);

impl<T: Copy> Lane for Splat<T> {
    type Item = T;
    #[inline(always)]
    fn at(self, _: usize) -> T {
        self.0
    }
    fn covers(self, _: usize) -> bool {
        true
    }
}

/// One row's result: its value, whether it is NULL, and whether computing
/// it failed (ignored where the row is NULL).
#[derive(Clone, Copy)]
struct Out<O> {
    v: O,
    null: bool,
    err: bool,
}

impl<O: Default> Out<O> {
    #[inline(always)]
    fn ok(v: O) -> Out<O> {
        Out {
            v,
            null: false,
            err: false,
        }
    }

    #[inline(always)]
    fn null() -> Out<O> {
        Out {
            v: O::default(),
            null: true,
            err: false,
        }
    }
}

/// A typed loop's output over `len` positions.
struct Mapped<O> {
    values: Vec<O>,
    nulls: Option<Vec<bool>>,
    /// The first active row that failed.
    err: Option<u32>,
}

impl Mapped<i64> {
    /// A predicate's or comparison's result, which never fails.
    fn bools(self) -> Done {
        debug_assert!(self.err.is_none());
        Done {
            column: Column {
                data: ColumnData::Int(self.values),
                nulls: self.nulls,
            },
            err: None,
        }
    }
}

impl<O> Mapped<O> {
    fn done(self, wrap: fn(Vec<O>) -> ColumnData, error: fn() -> Error) -> Done {
        Done {
            column: Column {
                data: wrap(self.values),
                nulls: self.nulls,
            },
            err: self.err.map(|r| (r, error())),
        }
    }
}

/// `f` over the active `rows` of two operands; a row is NULL where `nulls`
/// says so or `f` does. Unary operations pass `Src::Lit(&())` as `b`.
fn run2<A, B, O, F>(
    len: usize,
    rows: &[u32],
    a: Src<A>,
    b: Src<B>,
    nulls: Option<&[bool]>,
    f: F,
) -> Mapped<O>
where
    O: Copy + Default,
    F: Fn(&A, &B) -> Out<O>,
{
    macro_rules! go {
        ($la:expr, $lb:expr) => {
            match nulls {
                Some(n) => map2(len, rows, $la, $lb, Slice(n), &f),
                None => map2(len, rows, $la, $lb, Splat(false), &f),
            }
        };
    }
    match (a, b) {
        (Src::Col(x), Src::Col(y)) => go!(Slice(x), Slice(y)),
        (Src::Col(x), Src::Lit(y)) => go!(Slice(x), Splat(y)),
        (Src::Lit(x), Src::Col(y)) => go!(Splat(x), Slice(y)),
        (Src::Lit(x), Src::Lit(y)) => go!(Splat(x), Splat(y)),
    }
}

/// `run2` with one operand.
fn run1<A, O, F>(len: usize, rows: &[u32], a: Src<A>, nulls: Option<&[bool]>, f: F) -> Mapped<O>
where
    O: Copy + Default,
    F: Fn(&A) -> Out<O>,
{
    run2(len, rows, a, Src::Lit(&()), nulls, |x, _: &()| f(x))
}

#[inline(always)]
fn map2<LA, LB, LN, O, F>(len: usize, rows: &[u32], a: LA, b: LB, n: LN, f: &F) -> Mapped<O>
where
    LA: Lane,
    LB: Lane,
    LN: Lane,
    LN::Item: Borrow<bool>,
    O: Copy + Default,
    F: Fn(LA::Item, LB::Item) -> Out<O>,
{
    let null_at = |i: usize| -> bool { *Borrow::<bool>::borrow(&n.at(i)) };
    let mut values = vec![O::default(); len];
    let mut nulls = vec![false; len];
    let mut any_null = false;
    let mut err = None;
    if rows.len() == len {
        // Every row is active (`rows` is 0..len): whole slices, no branches.
        assert!(a.covers(len) && b.covers(len) && n.covers(len));
        let (vs, ns) = (&mut values[..len], &mut nulls[..len]);
        let mut bad = false;
        for i in 0..len {
            let o = f(a.at(i), b.at(i));
            let null = null_at(i) | o.null;
            vs[i] = o.v;
            ns[i] = null;
            any_null |= null;
            bad |= o.err & !null;
        }
        if bad {
            err = (0..len)
                .find(|&i| {
                    let o = f(a.at(i), b.at(i));
                    o.err && !(null_at(i) | o.null)
                })
                .map(|i| i as u32);
        }
    } else {
        for &r in rows {
            let i = r as usize;
            let o = f(a.at(i), b.at(i));
            let null = null_at(i) | o.null;
            if o.err && !null {
                err = Some(r);
                break;
            }
            values[i] = o.v;
            nulls[i] = null;
            any_null |= null;
        }
    }
    Mapped {
        values,
        nulls: any_null.then_some(nulls),
        err,
    }
}

/// Sets `values[r]` to `v(r)` at the active rows where `nulls` is set.
fn patch_nulls(values: &mut [i64], rows: &[u32], nulls: &[bool], v: impl Fn(usize) -> i64) {
    for &r in rows {
        let i = r as usize;
        if nulls[i] {
            values[i] = v(i);
        }
    }
}

// ---------------------------------------------------------------------------
// Binary operators

fn binary(op: &BinaryOp, a: &Opnd, b: &Opnd, len: usize, rows: &[u32]) -> Option<Done> {
    let (ta, na) = typed(a)?;
    let (tb, nb) = typed(b)?;
    match op {
        BinaryOp::Eq
        | BinaryOp::NotEq
        | BinaryOp::Lt
        | BinaryOp::LtEq
        | BinaryOp::Gt
        | BinaryOp::GtEq
        | BinaryOp::NullSafeEq => compare(op, ta, tb, na, nb, len, rows),
        BinaryOp::Add
        | BinaryOp::Sub
        | BinaryOp::Mul
        | BinaryOp::Div
        | BinaryOp::IntDiv
        | BinaryOp::Mod => {
            let nulls = either_null(na, nb);
            arithmetic(op, ta, tb, nulls.as_deref(), len, rows)
        }
        _ => None,
    }
}

/// Comparisons between operands of the same type, and Int against Double.
fn compare(
    op: &BinaryOp,
    a: Typed,
    b: Typed,
    na: Option<&[bool]>,
    nb: Option<&[bool]>,
    len: usize,
    rows: &[u32],
) -> Option<Done> {
    let to_f64 = |x: &i64| *x as f64;
    match (a, b) {
        (Typed::Int(x), Typed::Int(y)) | (Typed::DateTime(x), Typed::DateTime(y)) => {
            compare_with(op, x, y, na, nb, len, rows, |p, q| Some(p.cmp(q)))
        }
        (Typed::Double(x), Typed::Double(y)) => {
            compare_with(op, x, y, na, nb, len, rows, f64::partial_cmp)
        }
        (Typed::Int(x), Typed::Double(y)) => {
            compare_with(op, x, y, na, nb, len, rows, |p, q| to_f64(p).partial_cmp(q))
        }
        (Typed::Double(x), Typed::Int(y)) => compare_with(op, x, y, na, nb, len, rows, |p, q| {
            p.partial_cmp(&to_f64(q))
        }),
        (Typed::Text(x), Typed::Text(y)) => compare_with(op, x, y, na, nb, len, rows, |p, q| {
            Some(p.as_bytes().cmp(q.as_bytes()))
        }),
        (Typed::Date(x), Typed::Date(y)) => {
            compare_with(op, x, y, na, nb, len, rows, |p, q| Some(p.cmp(q)))
        }
        _ => None,
    }
}

/// `op` over two typed operands ordered by `ord`; `None` from `ord` (NaN)
/// makes the comparison NULL, as `eval::compare` does.
#[allow(clippy::too_many_arguments)]
fn compare_with<A, B>(
    op: &BinaryOp,
    x: Src<A>,
    y: Src<B>,
    na: Option<&[bool]>,
    nb: Option<&[bool]>,
    len: usize,
    rows: &[u32],
    ord: impl Fn(&A, &B) -> Option<Ordering>,
) -> Option<Done> {
    use Ordering::{Equal, Greater, Less};
    if matches!(op, BinaryOp::NullSafeEq) {
        // Never NULL: two NULLs are equal, one NULL is not.
        let mut m = run2(len, rows, x, y, None, |p, q| {
            Out::ok(i64::from(ord(p, q) == Some(Equal)))
        });
        if na.is_some() || nb.is_some() {
            let none = vec![false; len];
            let (an, bn) = (na.unwrap_or(&none), nb.unwrap_or(&none));
            let either = either_null(na, nb).expect("one side has NULLs");
            patch_nulls(&mut m.values, rows, &either, |i| i64::from(an[i] && bn[i]));
        }
        return Some(m.bools());
    }
    let nulls = either_null(na, nb);
    let nulls = nulls.as_deref();
    macro_rules! cmp {
        ($test:expr) => {
            run2(len, rows, x, y, nulls, |p, q| match ord(p, q) {
                Some(o) => Out::ok(i64::from(($test)(o))),
                None => Out::null(),
            })
        };
    }
    let m = match op {
        BinaryOp::Eq => cmp!(|o| o == Equal),
        BinaryOp::NotEq => cmp!(|o| o != Equal),
        BinaryOp::Lt => cmp!(|o| o == Less),
        BinaryOp::LtEq => cmp!(|o| o != Greater),
        BinaryOp::Gt => cmp!(|o| o == Greater),
        BinaryOp::GtEq => cmp!(|o| o != Less),
        _ => return None,
    };
    Some(m.bools())
}

/// `+ - * / DIV %` on Int pairs (checked), and `+ - * /` on Double pairs
/// and Int-Double mixes, as `eval::arithmetic` computes them.
fn arithmetic(
    op: &BinaryOp,
    a: Typed,
    b: Typed,
    nulls: Option<&[bool]>,
    len: usize,
    rows: &[u32],
) -> Option<Done> {
    let to_f64 = |x: &i64| *x as f64;
    let id = |x: &f64| *x;
    match (a, b) {
        (Typed::Int(x), Typed::Int(y)) => int_arithmetic(op, x, y, nulls, len, rows),
        (Typed::Double(x), Typed::Double(y)) => {
            float_arithmetic(op, x, y, nulls, len, rows, id, id)
        }
        (Typed::Int(x), Typed::Double(y)) => {
            float_arithmetic(op, x, y, nulls, len, rows, to_f64, id)
        }
        (Typed::Double(x), Typed::Int(y)) => {
            float_arithmetic(op, x, y, nulls, len, rows, id, to_f64)
        }
        _ => None,
    }
}

fn int_arithmetic(
    op: &BinaryOp,
    x: Src<i64>,
    y: Src<i64>,
    nulls: Option<&[bool]>,
    len: usize,
    rows: &[u32],
) -> Option<Done> {
    macro_rules! checked {
        ($f:path) => {
            run2(len, rows, x, y, nulls, |p, q| {
                let (v, err) = $f(*p, *q);
                Out {
                    v,
                    null: false,
                    err,
                }
            })
            .done(ColumnData::Int, bigint_overflow)
        };
    }
    Some(match op {
        BinaryOp::Add => checked!(i64::overflowing_add),
        BinaryOp::Sub => checked!(i64::overflowing_sub),
        BinaryOp::Mul => checked!(i64::overflowing_mul),
        BinaryOp::Div => run2(len, rows, x, y, nulls, |p, q| {
            let d = *q as f64;
            let v = *p as f64 / d;
            Out {
                v,
                null: d == 0.0,
                err: !v.is_finite(),
            }
        })
        .done(ColumnData::Double, double_overflow),
        // Zero divisors give NULL; `i64::MIN DIV -1` overflows.
        BinaryOp::IntDiv => run2(len, rows, x, y, nulls, |p, q| {
            let (v, err) = p.overflowing_div(if *q == 0 { 1 } else { *q });
            Out {
                v,
                null: *q == 0,
                err,
            }
        })
        .done(ColumnData::Int, bigint_overflow),
        BinaryOp::Mod => run2(len, rows, x, y, nulls, |p, q| Out {
            v: p.wrapping_rem(if *q == 0 { 1 } else { *q }),
            null: *q == 0,
            err: false,
        })
        .done(ColumnData::Int, bigint_overflow),
        _ => return None,
    })
}

#[allow(clippy::too_many_arguments)]
fn float_arithmetic<A, B>(
    op: &BinaryOp,
    x: Src<A>,
    y: Src<B>,
    nulls: Option<&[bool]>,
    len: usize,
    rows: &[u32],
    fa: impl Fn(&A) -> f64,
    fb: impl Fn(&B) -> f64,
) -> Option<Done> {
    let finite = |v: f64| Out {
        v,
        null: false,
        err: !v.is_finite(),
    };
    let m = match op {
        BinaryOp::Add => run2(len, rows, x, y, nulls, |p, q| finite(fa(p) + fb(q))),
        BinaryOp::Sub => run2(len, rows, x, y, nulls, |p, q| finite(fa(p) - fb(q))),
        BinaryOp::Mul => run2(len, rows, x, y, nulls, |p, q| finite(fa(p) * fb(q))),
        BinaryOp::Div => run2(len, rows, x, y, nulls, |p, q| {
            let d = fb(q);
            Out {
                null: d == 0.0,
                ..finite(fa(p) / d)
            }
        }),
        _ => return None,
    };
    Some(m.done(ColumnData::Double, double_overflow))
}

// ---------------------------------------------------------------------------
// AND / OR

/// `left AND right` / `left OR right`, the right side evaluated only on the
/// rows the left does not decide. Typed when both sides are Int columns.
fn and_or(
    and: bool,
    left: &CExpr,
    right: &CExpr,
    batch: &Batch,
    rows: &[u32],
) -> (Evaluated, bool) {
    let len = batch.len;
    let (l, mut failed) = left.eval_cow(batch, rows);
    let mut live = Cow::Borrowed(rows);
    if let Some((f, _)) = &failed {
        let f = *f;
        live.to_mut().retain(|&r| r < f);
    }
    let lnull = |i: usize| l.nulls.as_ref().is_some_and(|n| n[i]);
    // The left side decides AND where it is FALSE, OR where it is TRUE.
    let undecided: Vec<u32> = match &l.data {
        ColumnData::Int(v) => live
            .iter()
            .copied()
            .filter(|&r| lnull(r as usize) || (v[r as usize] != 0) == and)
            .collect(),
        _ => {
            let decides = if and { decides_and } else { decides_or };
            live.iter()
                .copied()
                .filter(|&r| !decides(&l.get(r as usize)))
                .collect()
        }
    };
    let (r, rfailed) = right.eval_cow(batch, &undecided);
    if let Some((f, e)) = rfailed {
        live.to_mut().retain(|&row| row < f);
        failed = Some((f, e));
    }
    if let (ColumnData::Int(lv), ColumnData::Int(rv)) = (&l.data, &r.data) {
        let rnull = |i: usize| r.nulls.as_ref().is_some_and(|n| n[i]);
        let decided = i64::from(!and);
        let mut values = vec![0; len];
        let mut nulls = vec![false; len];
        let mut any_null = false;
        for &row in live.iter() {
            let i = row as usize;
            let ln = lnull(i);
            if !ln && (lv[i] != 0) != and {
                values[i] = decided;
                continue;
            }
            let rn = rnull(i);
            if !rn && (rv[i] != 0) != and {
                values[i] = decided;
            } else if ln || rn {
                nulls[i] = true;
                any_null = true;
            } else {
                values[i] = i64::from(and);
            }
        }
        let column = Column {
            data: ColumnData::Int(values),
            nulls: any_null.then_some(nulls),
        };
        return (Evaluated { column, failed }, true);
    }
    let decides = if and { decides_and } else { decides_or };
    let mut out = vec![Value::Null; len];
    for &row in live.iter() {
        let i = row as usize;
        let lv = l.get(i);
        out[i] = match (decides(&lv), and) {
            (true, true) => Value::Int(0),
            (true, false) => Value::Int(1),
            (false, true) => and_values(&lv, &r.get(i)),
            (false, false) => or_values(&lv, &r.get(i)),
        };
    }
    let ev = Evaluated {
        column: Column::from_values(out),
        failed,
    };
    (ev, false)
}

// ---------------------------------------------------------------------------
// Unary operators and predicates

fn unary(op: &UnaryOp, a: &Opnd, len: usize, rows: &[u32]) -> Option<Done> {
    if let (UnaryOp::Plus, Opnd::Col(c)) = (op, a) {
        return Some(Done {
            column: c.clone().into_owned(),
            err: None,
        });
    }
    let (t, nulls) = typed(a)?;
    Some(match (op, t) {
        (UnaryOp::Neg, Typed::Int(x)) => run1(len, rows, x, nulls, |p| {
            let (v, err) = p.overflowing_neg();
            Out {
                v,
                null: false,
                err,
            }
        })
        .done(ColumnData::Int, bigint_overflow),
        (UnaryOp::Neg, Typed::Double(x)) => {
            run1(len, rows, x, nulls, |p| Out::ok(-*p)).done(ColumnData::Double, double_overflow)
        }
        (UnaryOp::Not, Typed::Int(x)) => {
            run1(len, rows, x, nulls, |p| Out::ok(i64::from(*p == 0))).bools()
        }
        (UnaryOp::Not, Typed::Double(x)) => {
            run1(len, rows, x, nulls, |p| Out::ok(i64::from(*p == 0.0))).bools()
        }
        _ => return None,
    })
}

/// `IS [NOT] NULL` on a typed column.
fn is_null(a: &Opnd, negated: bool, len: usize, rows: &[u32]) -> Option<Done> {
    let Opnd::Col(c) = a else {
        return None;
    };
    if matches!(c.data, ColumnData::Values(_)) {
        return None;
    }
    let src = match &c.nulls {
        Some(n) => Src::Col(n.as_slice()),
        None => Src::Lit(&false),
    };
    Some(run1(len, rows, src, None, |p| Out::ok(i64::from(*p != negated))).bools())
}

/// `IS [NOT] TRUE/FALSE` on Int and Double operands. Never NULL: a NULL
/// row is neither TRUE nor FALSE.
fn is_bool(a: &Opnd, value: bool, negated: bool, len: usize, rows: &[u32]) -> Option<Done> {
    let (t, nulls) = typed(a)?;
    let hit = |truth: bool| Out::ok(i64::from((truth == value) != negated));
    let mut m = match t {
        Typed::Int(x) => run1(len, rows, x, None, |p| hit(*p != 0)),
        Typed::Double(x) => run1(len, rows, x, None, |p| hit(*p != 0.0)),
        _ => return None,
    };
    if let Some(n) = nulls {
        patch_nulls(&mut m.values, rows, n, |_| i64::from(negated));
    }
    Some(m.bools())
}

/// `[NOT] LIKE` of a Text operand against a text literal, compiled once.
fn like(a: &Opnd, pattern: &Value, negated: bool, len: usize, rows: &[u32]) -> Option<Done> {
    let (Typed::Text(x), nulls) = typed(a)? else {
        return None;
    };
    let Value::Text(p) = pattern else {
        return None;
    };
    let p = LikePattern::new(p);
    Some(
        run1(len, rows, x, nulls, |s| {
            Out::ok(i64::from(p.matches(s) != negated))
        })
        .bools(),
    )
}

/// The items when every one has the operand's type.
fn items_of<'v, X>(items: &'v [Value], pick: impl Fn(&'v Value) -> Option<X>) -> Option<Vec<X>> {
    items.iter().map(pick).collect()
}

/// `[NOT] IN` with literal items of the operand's type.
fn in_list(a: &Opnd, items: &[Value], negated: bool, len: usize, rows: &[u32]) -> Option<Done> {
    let (t, nulls) = typed(a)?;
    let hit = |found: bool| Out::ok(i64::from(found != negated));
    Some(
        match t {
            Typed::Int(x) => {
                let set = items_of(items, |v| match v {
                    Value::Int(i) => Some(*i),
                    _ => None,
                })?;
                run1(len, rows, x, nulls, |p| hit(set.contains(p)))
            }
            Typed::Double(x) => {
                let set = items_of(items, |v| match v {
                    Value::Double(d) => Some(*d),
                    _ => None,
                })?;
                // NaN compares as NULL with every item.
                run1(len, rows, x, nulls, |p| {
                    if p.is_nan() {
                        Out::null()
                    } else {
                        hit(set.contains(p))
                    }
                })
            }
            Typed::Text(x) => {
                let set = items_of(items, |v| match v {
                    Value::Text(s) => Some(s.as_str()),
                    _ => None,
                })?;
                run1(len, rows, x, nulls, |p| hit(set.contains(&p.as_str())))
            }
            _ => return None,
        }
        .bools(),
    )
}

/// `[NOT] BETWEEN` with literal bounds of the operand's type.
fn between(
    a: &Opnd,
    lo: &Value,
    hi: &Value,
    negated: bool,
    len: usize,
    rows: &[u32],
) -> Option<Done> {
    let (t, nulls) = typed(a)?;
    let hit = |inside: bool| Out::ok(i64::from(inside != negated));
    Some(
        match (t, lo, hi) {
            (Typed::Int(x), Value::Int(lo), Value::Int(hi)) => {
                run1(len, rows, x, nulls, |p| hit(lo <= p && p <= hi))
            }
            // NaN compares as NULL with both bounds.
            (Typed::Double(x), Value::Double(lo), Value::Double(hi)) => {
                run1(len, rows, x, nulls, |p| {
                    if p.is_nan() {
                        Out::null()
                    } else {
                        hit(lo <= p && p <= hi)
                    }
                })
            }
            (Typed::Text(x), Value::Text(lo), Value::Text(hi)) => run1(len, rows, x, nulls, |p| {
                hit(lo.as_bytes() <= p.as_bytes() && p.as_bytes() <= hi.as_bytes())
            }),
            _ => return None,
        }
        .bools(),
    )
}

#[cfg(test)]
mod tests {
    use rustql_sql::ast::{Expr, SelectItem, Statement};

    use crate::eval::Scope;
    use crate::value::Value;
    use crate::vector::batch::{Batch, Column};
    use crate::vector::expr::compile;

    /// a, b: Int; c, d: Double; s, t: Text; dt: Date; ts: DateTime; m: mixed.
    const NAMES: [&str; 9] = ["a", "b", "c", "d", "s", "t", "dt", "ts", "m"];
    const TEXTS: [&str; 10] = ["abc", "a", "xa", "b%", "A", "10", "1e2", "", "b", "ab"];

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
        let names: Vec<String> = NAMES.iter().map(|n| n.to_string()).collect();
        Scope::single(Some("x"), &names)
    }

    /// A seeded linear congruential generator.
    struct Lcg(u64);

    impl Lcg {
        fn below(&mut self, n: u64) -> u64 {
            self.0 = self
                .0
                .wrapping_mul(6_364_136_223_846_793_005)
                .wrapping_add(1_442_695_040_888_963_407);
            (self.0 >> 33) % n
        }
    }

    /// A random value for `column`. With `extremes`, about 1.5% of the
    /// numbers are at the edges of their range, so arithmetic overflows
    /// early in a batch; without, no operation of the test expressions
    /// overflows, and every row is compared.
    fn value(column: usize, g: &mut Lcg, extremes: bool) -> Value {
        let edge = if extremes { g.below(200) } else { u64::MAX };
        match column {
            0 | 1 => Value::Int(match edge {
                0 => i64::MAX,
                1 => i64::MIN,
                2 => i64::MAX - 1,
                _ => g.below(21) as i64 - 10,
            }),
            2 | 3 => Value::Double(match edge {
                0 => 1e308,
                1 => -1e308,
                2 => 0.0,
                3 => -0.0,
                _ => (g.below(4001) as f64 - 2000.0) / 8.0,
            }),
            4 | 5 => Value::Text(TEXTS[g.below(10) as usize].to_string()),
            6 => Value::Date(19_000 + g.below(5) as i32),
            7 => Value::DateTime((19_000 + g.below(5) as i64) * 86_400 + g.below(3) as i64),
            _ => match g.below(2) {
                0 => Value::Int(g.below(5) as i64),
                _ => Value::Text(TEXTS[g.below(10) as usize].to_string()),
            },
        }
    }

    /// `n` rows with 10% NULLs in every column.
    fn batch(seed: u64, n: usize, extremes: bool) -> Batch {
        let mut g = Lcg(seed);
        let mut columns = vec![Vec::with_capacity(n); NAMES.len()];
        for _ in 0..n {
            for (c, col) in columns.iter_mut().enumerate() {
                let v = if g.below(10) == 0 {
                    Value::Null
                } else {
                    value(c, &mut g, extremes)
                };
                col.push(v);
            }
        }
        Batch {
            columns: columns.into_iter().map(Column::from_values).collect(),
            len: n,
            sel: None,
        }
    }

    /// About two rows in three, ascending.
    fn some_rows(seed: u64, n: usize) -> Vec<u32> {
        let mut g = Lcg(seed ^ 0x5eed);
        (0..n as u32).filter(|_| g.below(3) != 0).collect()
    }

    /// The expressions of the compiled-expression tests (Task 5).
    const TASK5: &[&str] = &[
        "a + b",
        "a - b",
        "a * b",
        "a / b",
        "-a",
        "a DIV b",
        "a % b",
        "a = s",
        "s > 9",
        "s + 1",
        "s <=> NULL",
        "s <> 'abc'",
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
        "a = 0 AND a + 9223372036854775807 > 0",
        "a = 0 OR a + 9223372036854775807 > 0",
        "a = 1 OR a + 9223372036854775807 > 0",
        "a = 1 AND a + 9223372036854775807 > 0",
        "(a + 9223372036854775807) + (1 / 0)",
        "(a + 9223372036854775807) - (b + 9223372036854775807)",
        "(a + 0) + 1",
        "zz + yy",
        "a IN (1, zz, yy)",
        "a BETWEEN zz AND yy",
        "(a + 9223372036854775807) = zz",
        "a = 0 AND zz = 1",
        "a = 1 OR x.zz = 1",
        "a = 2 AND COUNT(a) = 1",
        "a = 0 AND f(a)",
        "a = 0 AND @@autocommit",
        "1",
        "2.5",
        "'s'",
        "NULL",
        "TRUE",
        "a",
        "b",
        "x.s",
    ];

    /// Typed cases, and neighbours that must fall back.
    const TYPED: &[&str] = &[
        "a = b",
        "a <> b",
        "a < b",
        "a <= b",
        "a > b",
        "a >= b",
        "a <=> b",
        "c = d",
        "c < d",
        "c >= d",
        "c <=> d",
        "a = c",
        "a < c",
        "c > a",
        "c <=> a",
        "s = t",
        "s < t",
        "s >= t",
        "s <=> t",
        "dt < dt",
        "dt = dt",
        "ts > ts",
        "ts <=> ts",
        "dt < ts",
        "a < 3",
        "3 < a",
        "c >= 1.5",
        "a = 2.5",
        "c = 2",
        "s = 'abc'",
        "a <=> 3",
        "NULL <=> a",
        "a = NULL",
        "c + d",
        "c - d",
        "c * d",
        "c / d",
        "a + c",
        "c - b",
        "a * c",
        "b / c",
        "a + 1",
        "9223372036854775807 + a",
        "a - 9223372036854775807",
        "c * 1e300",
        "a / 0",
        "c / 0",
        "a DIV 0",
        "a % 0",
        "a DIV -1",
        "a % -1",
        "b DIV 3",
        "b % 3",
        "c DIV d",
        "c % d",
        "a DIV c",
        "-c",
        "-b",
        "NOT b",
        "NOT c",
        "+c",
        "+s",
        "a IS FALSE",
        "a IS NOT TRUE",
        "c IS TRUE",
        "c IS NOT FALSE",
        "s IS NULL",
        "dt IS NOT NULL",
        "m IS NULL",
        "m + 1",
        "m = 1",
        "a + s",
        "dt + 1",
        "a BETWEEN -3 AND 4",
        "a NOT BETWEEN 0 AND 9223372036854775807",
        "c BETWEEN -10.5 AND 20.0",
        "c NOT BETWEEN -10.5 AND 20.0",
        "s BETWEEN 'a' AND 'b'",
        "a BETWEEN 1 AND 2.5",
        "a IN (1, 2, -3)",
        "a NOT IN (0, 9223372036854775807)",
        "c IN (0.0, 2.5)",
        "s IN ('abc', 'xa')",
        "s NOT IN ('A')",
        "a IN (1, 2.5)",
        "a IN (1, NULL)",
        "s LIKE '%b%'",
        "s LIKE '_'",
        "t NOT LIKE 'a%'",
        "s LIKE NULL",
        "a LIKE '1%'",
        "(a < b) AND (c > d)",
        "(a < 3) OR (b IS NULL)",
        "a AND (b DIV 0)",
        "NOT (a = b)",
        "(a + b) * 2 > c",
        "a > 0 AND a + 9223372036854775807 > 0",
        "a < 5 OR a * b > 0",
        "c AND d",
        "c OR a",
        "TRUE AND a",
        "(a + b) - (a * b)",
        "a = 1 AND s LIKE 'a%'",
        "(b + 1) IN (1, 2)",
        "(b * 2) BETWEEN 0 AND 6",
    ];

    /// Expressions a typed loop must compute over the dense test batch.
    const MUST_USE_KERNEL: &[&str] = &[
        "a + b",
        "a - 1",
        "c * d",
        "a / c",
        "a DIV b",
        "a % b",
        "a < b",
        "c = d",
        "a >= c",
        "s <> t",
        "dt < dt",
        "ts = ts",
        "a <=> b",
        "a < 3",
        "-a",
        "NOT a",
        "+a",
        "a IS NULL",
        "c IS TRUE",
        "a AND b",
        "a OR b",
        "a BETWEEN -3 AND 4",
        "a IN (1, 2)",
        "s LIKE 'a%'",
        "(a + b) > 2",
    ];

    /// Shapes or types that must take a fallback.
    const MUST_FALL_BACK: &[&str] = &["a + s", "m = 1", "dt < ts", "a IN (1, b)", "c DIV d"];

    /// Asserts kernel dispatch and generic-only evaluation agree on `rows`:
    /// the same failure, and the same values at the active rows before it.
    fn assert_kernel_same(fragment: &str, batch: &Batch, rows: &[u32]) {
        let ce = compile(&expr_of(fragment), &scope());
        let got = ce.eval(batch, rows);
        let want = ce.eval_generic_only(batch, rows);
        assert_eq!(got.column.len(), batch.len, "{fragment}: column length");
        let failure = |ev: &crate::vector::expr::Evaluated| {
            ev.failed
                .as_ref()
                .map(|(r, e)| (*r, e.code(), e.to_string()))
        };
        assert_eq!(failure(&got), failure(&want), "{fragment}: failure");
        let end = want.failed.as_ref().map_or(u32::MAX, |(r, _)| *r);
        for &r in rows.iter().take_while(|&&r| r < end) {
            assert_eq!(
                got.column.get(r as usize),
                want.column.get(r as usize),
                "{fragment}: row {r}"
            );
        }
    }

    #[test]
    fn kernel_matches_generic() {
        let all = |b: &Batch| (0..b.len as u32).collect::<Vec<u32>>();
        let dense = batch(1, 2_000, true);
        for sql in MUST_USE_KERNEL {
            let ce = compile(&expr_of(sql), &scope());
            assert!(ce.uses_kernel(&dense, &all(&dense)), "{sql}: no kernel");
        }
        for sql in MUST_FALL_BACK {
            let ce = compile(&expr_of(sql), &scope());
            assert!(!ce.uses_kernel(&dense, &all(&dense)), "{sql}: a kernel");
        }
        // Seeds 1-3 with extremes, 4-5 without (the typed arithmetic loops
        // compared over every row).
        for (seed, extremes) in [(1, true), (2, true), (3, true), (4, false), (5, false)] {
            let mut b = batch(seed, 2_000, extremes);
            let every = all(&b);
            let some = some_rows(seed, b.len);
            for sql in TASK5.iter().chain(TYPED) {
                b.sel = None;
                assert_kernel_same(sql, &b, &every);
                b.sel = Some(some.clone());
                assert_kernel_same(sql, &b, &some);
                assert_kernel_same(sql, &b, &[]);
            }
            if !extremes {
                // Nothing to cut the comparison short.
                b.sel = None;
                for sql in ["a + b", "a - b", "a * b", "c * d", "(a + b) - (a * b)"] {
                    let ce = compile(&expr_of(sql), &scope());
                    assert!(ce.uses_kernel(&b, &every), "{sql}: no kernel");
                    assert!(ce.eval(&b, &every).failed.is_none(), "{sql}: failed");
                }
            }
        }
    }
}
