//! Aggregate accumulators (`COUNT`, `SUM`, `AVG`, `MIN`, `MAX`, each optionally
//! `DISTINCT`) and expression helpers the planner uses to place aggregates.

use std::cmp::Ordering;
use std::collections::HashSet;

use rustql_sql::{AggFunc, Expr};

use crate::error::{Error, Result};
use crate::eval::{EvalCtx, Scope, eval_ctx, numeric};
use crate::functions::untyped;
use crate::query::keys::{hash_key, sort_cmp};
use crate::query::subquery::map_sources;
use crate::value::Value;

/// True if `e` contains an aggregate call anywhere.
pub(crate) fn contains_aggregate(e: &Expr) -> bool {
    match e {
        Expr::Aggregate { .. } => true,
        Expr::Literal(_) | Expr::Column { .. } | Expr::SysVar { .. } => false,
        Expr::Unary { expr, .. } | Expr::IsNull { expr, .. } | Expr::IsBool { expr, .. } => {
            contains_aggregate(expr)
        }
        Expr::Binary { left, right, .. } => contains_aggregate(left) || contains_aggregate(right),
        Expr::Like { expr, pattern, .. } => contains_aggregate(expr) || contains_aggregate(pattern),
        Expr::InList { expr, list, .. } => {
            contains_aggregate(expr) || list.iter().any(contains_aggregate)
        }
        Expr::Between {
            expr, low, high, ..
        } => contains_aggregate(expr) || contains_aggregate(low) || contains_aggregate(high),
        // A subquery's own aggregates aggregate its rows, not this query's.
        Expr::Subquery(_) | Expr::Exists { .. } => false,
        Expr::InSubquery { expr, .. } | Expr::Quantified { expr, .. } => contains_aggregate(expr),
        Expr::Function { args, .. } => args.iter().any(contains_aggregate),
        Expr::Case {
            operand,
            whens,
            else_,
        } => {
            operand.as_deref().is_some_and(contains_aggregate)
                || whens
                    .iter()
                    .any(|(w, t)| contains_aggregate(w) || contains_aggregate(t))
                || else_.as_deref().is_some_and(contains_aggregate)
        }
        Expr::Cast { expr, .. }
        | Expr::Interval { value: expr, .. }
        | Expr::Extract { expr, .. } => contains_aggregate(expr),
        Expr::Trim { remove, expr, .. } => {
            remove.as_deref().is_some_and(contains_aggregate) || contains_aggregate(expr)
        }
    }
}

/// The replacement callback of `map_expr`.
pub(crate) type Rewriter<'a> = dyn FnMut(&Expr) -> Result<Option<Expr>> + 'a;

fn bx(e: &Expr, f: &mut Rewriter<'_>) -> Result<Box<Expr>> {
    map_expr(e, f).map(Box::new)
}

/// Rebuilds `e` top-down: where `f` returns a replacement for a node, that replacement
/// is used as is (its children are not visited); otherwise the node is copied with its
/// children rebuilt the same way. A subquery's `SELECT` is not visited (only the left
/// operand of `IN`/`ANY`/`ALL`, and the parameter sources a correlated subquery's
/// placeholder carries, see `subquery::sources`): it is a query of its own.
pub(crate) fn map_expr(e: &Expr, f: &mut Rewriter<'_>) -> Result<Expr> {
    if let Some(r) = f(e)? {
        return Ok(r);
    }
    Ok(match e {
        Expr::Literal(_) | Expr::Column { .. } | Expr::SysVar { .. } => e.clone(),
        Expr::Unary { op, expr } => Expr::Unary {
            op: op.clone(),
            expr: bx(expr, f)?,
        },
        Expr::Binary { op, left, right } => Expr::Binary {
            op: op.clone(),
            left: bx(left, f)?,
            right: bx(right, f)?,
        },
        Expr::IsNull { expr, negated } => Expr::IsNull {
            expr: bx(expr, f)?,
            negated: *negated,
        },
        Expr::IsBool {
            expr,
            value,
            negated,
        } => Expr::IsBool {
            expr: bx(expr, f)?,
            value: *value,
            negated: *negated,
        },
        Expr::Like {
            expr,
            pattern,
            negated,
        } => Expr::Like {
            expr: bx(expr, f)?,
            pattern: bx(pattern, f)?,
            negated: *negated,
        },
        Expr::InList {
            expr,
            list,
            negated,
        } => {
            let expr = bx(expr, f)?;
            let list = list
                .iter()
                .map(|x| map_expr(x, f))
                .collect::<Result<Vec<_>>>()?;
            Expr::InList {
                expr,
                list,
                negated: *negated,
            }
        }
        Expr::Between {
            expr,
            low,
            high,
            negated,
        } => Expr::Between {
            expr: bx(expr, f)?,
            low: bx(low, f)?,
            high: bx(high, f)?,
            negated: *negated,
        },
        Expr::Aggregate {
            func,
            distinct,
            arg,
        } => Expr::Aggregate {
            func: *func,
            distinct: *distinct,
            arg: arg.as_deref().map(|a| bx(a, f)).transpose()?,
        },
        // The subquery itself is copied as is: it is a query of its own.
        Expr::Subquery(s) => Expr::Subquery(map_sources(s, f)?),
        Expr::Exists { select, negated } => Expr::Exists {
            select: map_sources(select, f)?,
            negated: *negated,
        },
        Expr::InSubquery {
            expr,
            select,
            negated,
        } => Expr::InSubquery {
            expr: bx(expr, f)?,
            select: map_sources(select, f)?,
            negated: *negated,
        },
        Expr::Quantified {
            op,
            quantifier,
            expr,
            select,
        } => Expr::Quantified {
            op: op.clone(),
            quantifier: *quantifier,
            expr: bx(expr, f)?,
            select: map_sources(select, f)?,
        },
        Expr::Function { name, args } => Expr::Function {
            name: name.clone(),
            args: args
                .iter()
                .map(|x| map_expr(x, f))
                .collect::<Result<Vec<_>>>()?,
        },
        Expr::Case {
            operand,
            whens,
            else_,
        } => Expr::Case {
            operand: operand.as_deref().map(|o| bx(o, f)).transpose()?,
            whens: whens
                .iter()
                .map(|(w, t)| Ok((map_expr(w, f)?, map_expr(t, f)?)))
                .collect::<Result<Vec<_>>>()?,
            else_: else_.as_deref().map(|e| bx(e, f)).transpose()?,
        },
        Expr::Cast { expr, target } => Expr::Cast {
            expr: bx(expr, f)?,
            target: *target,
        },
        Expr::Interval { value, unit } => Expr::Interval {
            value: bx(value, f)?,
            unit: *unit,
        },
        Expr::Extract { unit, expr } => Expr::Extract {
            unit: *unit,
            expr: bx(expr, f)?,
        },
        Expr::Trim { mode, remove, expr } => Expr::Trim {
            mode: *mode,
            remove: remove.as_deref().map(|r| bx(r, f)).transpose()?,
            expr: bx(expr, f)?,
        },
    })
}

/// A running `SUM`: integer while every input is an integer, else a double.
enum Sum {
    Empty,
    Int(i64),
    Double(f64),
}

enum Acc {
    Count(i64),
    Sum(Sum),
    Avg {
        sum: f64,
        count: i64,
    },
    Min(Option<Value>),
    Max(Option<Value>),
    /// The expression is not an aggregate call (a planner bug).
    Invalid,
}

struct Slot {
    acc: Acc,
    /// `DISTINCT`: the keys of the inputs already counted.
    seen: Option<HashSet<Vec<u8>>>,
}

/// One accumulator per aggregate of an `Aggregate` node, for one group.
pub(crate) struct AggState {
    slots: Vec<Slot>,
}

/// `e` with every function name in lowercase, as MySQL shows an expression.
fn lower_names(e: &Expr) -> Expr {
    map_expr(e, &mut |x| match x {
        Expr::Function { name, args } => Ok(Some(Expr::Function {
            name: name.to_ascii_lowercase(),
            args: args.iter().map(lower_names).collect(),
        })),
        _ => Ok(None),
    })
    .unwrap_or_else(|_| e.clone())
}

fn out_of_range(kind: &str, agg: &Expr) -> Error {
    let agg = lower_names(&untyped(agg));
    Error::sql(1690, format!("{kind} value is out of range in '{agg}'"))
}

fn incorrect_arguments(func: &str) -> Error {
    Error::sql(1210, format!("Incorrect arguments to {func}"))
}

fn not_an_aggregate(agg: &Expr) -> Error {
    Error::sql(
        1105,
        format!("Unknown error: planner invariant broken: '{agg}' is not an aggregate"),
    )
}

/// A finite double as a value, else the 1690 `DOUBLE` error for `agg`.
fn finite(f: f64, agg: &Expr) -> Result<Value> {
    if f.is_finite() {
        Ok(Value::Double(f))
    } else {
        Err(out_of_range("DOUBLE", agg))
    }
}

impl AggState {
    pub(crate) fn new(aggs: &[Expr]) -> AggState {
        let slots = aggs
            .iter()
            .map(|a| match a {
                Expr::Aggregate { func, distinct, .. } => Slot {
                    acc: match func {
                        AggFunc::Count => Acc::Count(0),
                        AggFunc::Sum => Acc::Sum(Sum::Empty),
                        AggFunc::Avg => Acc::Avg { sum: 0.0, count: 0 },
                        AggFunc::Min => Acc::Min(None),
                        AggFunc::Max => Acc::Max(None),
                    },
                    seen: distinct.then(HashSet::new),
                },
                _ => Slot {
                    acc: Acc::Invalid,
                    seen: None,
                },
            })
            .collect();
        AggState { slots }
    }

    /// Adds one input row (over `scope`) to every accumulator. Each
    /// argument is evaluated just before its accumulator takes it, so an
    /// error is the one the first failing aggregate raises.
    pub(crate) fn update(
        &mut self,
        aggs: &[Expr],
        scope: &Scope,
        row: &[Value],
        ctx: Option<&EvalCtx<'_>>,
    ) -> Result<()> {
        for (k, agg) in aggs.iter().enumerate() {
            let Expr::Aggregate { arg, .. } = agg else {
                return Err(not_an_aggregate(agg));
            };
            match arg {
                None => self.add_row(k, agg)?,
                Some(arg) => self.add_value(k, agg, eval_ctx(arg, scope, row, ctx)?)?,
            }
        }
        Ok(())
    }

    /// `COUNT(*)` at slot `k` (aggregate `agg`) takes one row; other
    /// accumulators ignore it, and a slot that is not an aggregate fails.
    pub(crate) fn add_row(&mut self, k: usize, agg: &Expr) -> Result<()> {
        match &mut self.slots[k].acc {
            Acc::Count(n) => *n = n.saturating_add(1),
            Acc::Invalid => return Err(not_an_aggregate(agg)),
            _ => {}
        }
        Ok(())
    }

    /// Slot `k` (aggregate `agg`) takes the evaluated argument `v`.
    pub(crate) fn add_value(&mut self, k: usize, agg: &Expr, v: Value) -> Result<()> {
        let slot = &mut self.slots[k];
        if v == Value::Null {
            return Ok(());
        }
        if let Some(seen) = &mut slot.seen
            && !seen.insert(hash_key(std::slice::from_ref(&v)))
        {
            return Ok(());
        }
        match &mut slot.acc {
            Acc::Count(n) => *n = n.saturating_add(1),
            Acc::Sum(sum) => {
                if matches!(v, Value::Date(_) | Value::DateTime(_)) {
                    return Err(incorrect_arguments("sum"));
                }
                *sum = match (&*sum, numeric(&v)) {
                    (Sum::Empty, Value::Int(i)) => Sum::Int(i),
                    (Sum::Int(s), Value::Int(i)) => Sum::Int(
                        s.checked_add(i)
                            .ok_or_else(|| out_of_range("BIGINT", agg))?,
                    ),
                    (Sum::Double(s), Value::Int(i)) => Sum::Double(s + i as f64),
                    (Sum::Empty, Value::Double(d)) => Sum::Double(d),
                    (Sum::Int(s), Value::Double(d)) => Sum::Double(*s as f64 + d),
                    (Sum::Double(s), Value::Double(d)) => Sum::Double(s + d),
                    _ => return Err(incorrect_arguments("sum")),
                };
            }
            Acc::Avg { sum, count } => {
                let d = match numeric(&v) {
                    Value::Int(i) => i as f64,
                    Value::Double(d) => d,
                    _ => return Err(incorrect_arguments("avg")),
                };
                *sum += d;
                *count = count.saturating_add(1);
            }
            Acc::Min(cur) => {
                if cur
                    .as_ref()
                    .is_none_or(|c| sort_cmp(&v, c) == Ordering::Less)
                {
                    *cur = Some(v);
                }
            }
            Acc::Max(cur) => {
                if cur
                    .as_ref()
                    .is_none_or(|c| sort_cmp(&v, c) == Ordering::Greater)
                {
                    *cur = Some(v);
                }
            }
            Acc::Invalid => return Err(not_an_aggregate(agg)),
        }
        Ok(())
    }

    /// `add_value(k, agg, Value::Int(i))` without the generic dispatch for
    /// the plain (non-`DISTINCT`) `COUNT`, `SUM` and `AVG`.
    pub(crate) fn add_int(&mut self, k: usize, agg: &Expr, i: i64) -> Result<()> {
        let slot = &mut self.slots[k];
        if slot.seen.is_none() {
            match &mut slot.acc {
                Acc::Count(n) => {
                    *n = n.saturating_add(1);
                    return Ok(());
                }
                Acc::Sum(sum) => {
                    *sum = match *sum {
                        Sum::Empty => Sum::Int(i),
                        Sum::Int(s) => Sum::Int(
                            s.checked_add(i)
                                .ok_or_else(|| out_of_range("BIGINT", agg))?,
                        ),
                        Sum::Double(s) => Sum::Double(s + i as f64),
                    };
                    return Ok(());
                }
                Acc::Avg { sum, count } => {
                    *sum += i as f64;
                    *count = count.saturating_add(1);
                    return Ok(());
                }
                _ => {}
            }
        }
        self.add_value(k, agg, Value::Int(i))
    }

    /// `add_value(k, agg, Value::Double(d))` without the generic dispatch for
    /// the plain (non-`DISTINCT`) `COUNT`, `SUM` and `AVG`.
    pub(crate) fn add_double(&mut self, k: usize, agg: &Expr, d: f64) -> Result<()> {
        let slot = &mut self.slots[k];
        if slot.seen.is_none() {
            match &mut slot.acc {
                Acc::Count(n) => {
                    *n = n.saturating_add(1);
                    return Ok(());
                }
                Acc::Sum(sum) => {
                    *sum = match *sum {
                        Sum::Empty => Sum::Double(d),
                        Sum::Int(s) => Sum::Double(s as f64 + d),
                        Sum::Double(s) => Sum::Double(s + d),
                    };
                    return Ok(());
                }
                Acc::Avg { sum, count } => {
                    *sum += d;
                    *count = count.saturating_add(1);
                    return Ok(());
                }
                _ => {}
            }
        }
        self.add_value(k, agg, Value::Double(d))
    }

    /// The result of every aggregate, in order.
    pub(crate) fn finish(self, aggs: &[Expr]) -> Result<Vec<Value>> {
        self.slots
            .into_iter()
            .zip(aggs)
            .map(|(slot, agg)| match slot.acc {
                Acc::Count(n) => Ok(Value::Int(n)),
                Acc::Sum(Sum::Empty) => Ok(Value::Null),
                Acc::Sum(Sum::Int(i)) => Ok(Value::Int(i)),
                Acc::Sum(Sum::Double(d)) => finite(d, agg),
                Acc::Avg { count: 0, .. } => Ok(Value::Null),
                Acc::Avg { sum, count } => finite(sum / count as f64, agg),
                Acc::Min(v) | Acc::Max(v) => Ok(v.unwrap_or(Value::Null)),
                Acc::Invalid => Err(not_an_aggregate(agg)),
            })
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn agg(func: AggFunc, distinct: bool, star: bool) -> Expr {
        Expr::Aggregate {
            func,
            distinct,
            arg: (!star).then(|| {
                Box::new(Expr::Column {
                    db: None,
                    table: Some("t".into()),
                    name: "x".into(),
                })
            }),
        }
    }

    /// Runs `aggs` over one-column rows `t.x`.
    fn run(aggs: &[Expr], values: &[Value]) -> Result<Vec<Value>> {
        let scope = Scope::single(Some("t"), &["x".to_string()]);
        let mut st = AggState::new(aggs);
        for v in values {
            st.update(aggs, &scope, std::slice::from_ref(v), None)?;
        }
        st.finish(aggs)
    }

    fn one(func: AggFunc, distinct: bool, values: &[Value]) -> Value {
        run(&[agg(func, distinct, false)], values)
            .unwrap()
            .pop()
            .unwrap()
    }

    fn i(n: i64) -> Value {
        Value::Int(n)
    }

    fn t(s: &str) -> Value {
        Value::Text(s.into())
    }

    #[test]
    fn sum_ints_stays_int() {
        assert_eq!(one(AggFunc::Sum, false, &[i(1), i(2), Value::Null]), i(3));
        // Text with an integer prefix stays integral too.
        assert_eq!(one(AggFunc::Sum, false, &[i(1), t("2abc")]), i(3));
    }

    #[test]
    fn sum_switches_to_double() {
        assert_eq!(
            one(AggFunc::Sum, false, &[i(1), Value::Double(2.5)]),
            Value::Double(3.5)
        );
        assert_eq!(
            one(AggFunc::Sum, false, &[Value::Double(0.5), i(1), t("1.5")]),
            Value::Double(3.0)
        );
    }

    #[test]
    fn sum_overflow_is_1690() {
        let err = run(&[agg(AggFunc::Sum, false, false)], &[i(i64::MAX), i(1)])
            .unwrap_err()
            .to_string();
        assert_eq!(
            err,
            "ERROR 1690: BIGINT value is out of range in 'sum(t.x)'"
        );
    }

    #[test]
    fn avg_is_double() {
        assert_eq!(one(AggFunc::Avg, false, &[i(1), i(2)]), Value::Double(1.5));
    }

    #[test]
    fn count_distinct() {
        assert_eq!(
            one(
                AggFunc::Count,
                true,
                &[i(1), Value::Double(1.0), i(2), Value::Null]
            ),
            i(2)
        );
        // COUNT(*) counts every row, NULL included; COUNT(x) skips NULL.
        let both = [
            agg(AggFunc::Count, false, true),
            agg(AggFunc::Count, false, false),
        ];
        assert_eq!(run(&both, &[i(1), Value::Null]).unwrap(), vec![i(2), i(1)]);
    }

    #[test]
    fn min_max_text() {
        let vals = [t("b"), t("a"), Value::Null, t("c")];
        assert_eq!(one(AggFunc::Min, false, &vals), t("a"));
        assert_eq!(one(AggFunc::Max, false, &vals), t("c"));
    }

    #[test]
    fn empty_input() {
        let aggs = [
            agg(AggFunc::Count, false, true),
            agg(AggFunc::Count, false, false),
            agg(AggFunc::Sum, false, false),
            agg(AggFunc::Avg, false, false),
            agg(AggFunc::Min, false, false),
            agg(AggFunc::Max, false, false),
        ];
        let n = Value::Null;
        assert_eq!(
            run(&aggs, &[]).unwrap(),
            vec![i(0), i(0), n.clone(), n.clone(), n.clone(), n]
        );
    }

    #[test]
    fn dates_rejected_by_sum_and_avg() {
        let d = [Value::Date(1)];
        assert_eq!(
            run(&[agg(AggFunc::Sum, false, false)], &d)
                .unwrap_err()
                .to_string(),
            "ERROR 1210: Incorrect arguments to sum"
        );
        assert_eq!(
            run(&[agg(AggFunc::Avg, false, false)], &d)
                .unwrap_err()
                .to_string(),
            "ERROR 1210: Incorrect arguments to avg"
        );
        // MIN/MAX accept dates.
        assert_eq!(
            one(AggFunc::Max, false, &[Value::Date(1), Value::Date(5)]),
            Value::Date(5)
        );
    }

    #[test]
    fn contains_aggregate_finds_nested() {
        let plus = Expr::Binary {
            op: rustql_sql::BinaryOp::Add,
            left: Box::new(Expr::Literal(rustql_sql::Literal::Int(1))),
            right: Box::new(agg(AggFunc::Count, false, true)),
        };
        assert!(contains_aggregate(&plus));
        assert!(!contains_aggregate(&Expr::Literal(
            rustql_sql::Literal::Int(1)
        )));
    }
}
