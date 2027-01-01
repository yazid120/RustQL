//! Control flow: `IF`, `IFNULL`, `NULLIF`, `COALESCE`, `ISNULL`, and the
//! evaluation rule of `CASE`.

use std::cmp::Ordering;

use rustql_sql::DataType;

use super::{FnCtx, FnDef, Lazy, Step, aggregate_types};
use crate::error::Result;
use crate::eval::{compare, is_true};
use crate::value::Value;

pub(super) const FUNCTIONS: &[FnDef] = &[
    FnDef {
        name: "IF",
        aliases: &[],
        min_args: 3,
        max_args: Some(3),
        ret: |tys| aggregate_types(tys.get(1..).unwrap_or_default()),
        call: if_call,
    },
    FnDef {
        name: "IFNULL",
        aliases: &[],
        min_args: 2,
        max_args: Some(2),
        ret: aggregate_types,
        call: ifnull_call,
    },
    FnDef {
        name: "NULLIF",
        aliases: &[],
        min_args: 2,
        max_args: Some(2),
        ret: |tys| tys.first().cloned().flatten(),
        call: nullif_call,
    },
    FnDef {
        name: "COALESCE",
        aliases: &[],
        min_args: 1,
        max_args: None,
        ret: aggregate_types,
        call: coalesce_call,
    },
    FnDef {
        name: "ISNULL",
        aliases: &[],
        min_args: 1,
        max_args: Some(1),
        ret: |_| Some(DataType::BigInt),
        call: isnull_call,
    },
];

fn arg(args: &[Value], i: usize) -> Value {
    args.get(i).cloned().unwrap_or(Value::Null)
}

/// `IF(c, a, b)`: `a` if `c` is TRUE, else `b`.
fn if_call(args: &[Value], _: &FnCtx) -> Result<Value> {
    Ok(arg(args, if is_true(&arg(args, 0)) { 1 } else { 2 }))
}

/// `IFNULL(a, b)`: `a` unless it is NULL, else `b`.
fn ifnull_call(args: &[Value], _: &FnCtx) -> Result<Value> {
    Ok(match arg(args, 0) {
        Value::Null => arg(args, 1),
        a => a,
    })
}

/// `NULLIF(a, b)`: NULL if `a = b`, else `a`.
fn nullif_call(args: &[Value], _: &FnCtx) -> Result<Value> {
    let a = arg(args, 0);
    Ok(match compare(&a, &arg(args, 1)) {
        Some(Ordering::Equal) => Value::Null,
        _ => a,
    })
}

/// `COALESCE(a, ...)`: the first argument that is not NULL, else NULL.
fn coalesce_call(args: &[Value], _: &FnCtx) -> Result<Value> {
    Ok(args
        .iter()
        .find(|v| **v != Value::Null)
        .cloned()
        .unwrap_or(Value::Null))
}

/// `ISNULL(a)`: 1 if `a` is NULL, else 0.
fn isnull_call(args: &[Value], _: &FnCtx) -> Result<Value> {
    Ok(Value::Int(i64::from(arg(args, 0) == Value::Null)))
}

/// The lazy rule of the function named `name` (upper-cased), if it has one.
pub(super) fn lazy(name: &str) -> Option<Lazy> {
    match name {
        "IF" => Some(if_step),
        "IFNULL" | "COALESCE" => Some(first_not_null_step),
        _ => None,
    }
}

/// The value of argument `i`, or the step that evaluates it.
fn value_or_eval(vals: &[Option<Value>], i: usize) -> Step {
    match vals.get(i) {
        Some(Some(v)) => Step::Done(v.clone()),
        Some(None) => Step::Eval(i),
        None => Step::Done(Value::Null),
    }
}

/// `IF`: the condition, then only the branch it picks.
fn if_step(vals: &[Option<Value>]) -> Step {
    match vals.first() {
        Some(Some(c)) => value_or_eval(vals, if is_true(c) { 1 } else { 2 }),
        _ => Step::Eval(0),
    }
}

/// `IFNULL` and `COALESCE`: the arguments in order, up to the first that
/// is not NULL.
fn first_not_null_step(vals: &[Option<Value>]) -> Step {
    for (i, v) in vals.iter().enumerate() {
        match v {
            None => return Step::Eval(i),
            Some(Value::Null) => {}
            Some(v) => return Step::Done(v.clone()),
        }
    }
    Step::Done(Value::Null)
}

/// The next step of a `CASE` with `whens` `WHEN` arms, over its parts in
/// order: the operand (if `has_operand`), each arm's `WHEN` and `THEN`,
/// then the `ELSE` (if `has_else`). Each `WHEN` is evaluated in turn up to
/// the first that matches (TRUE, or equal to the operand: a NULL operand
/// matches none), then only that arm's `THEN`; with no match, the `ELSE`
/// or NULL.
pub(crate) fn case_step(
    has_operand: bool,
    whens: usize,
    has_else: bool,
    vals: &[Option<Value>],
) -> Step {
    let base = usize::from(has_operand);
    let operand = if has_operand {
        match vals.first() {
            Some(Some(v)) => Some(v),
            _ => return Step::Eval(0),
        }
    } else {
        None
    };
    for k in 0..whens {
        let w = base + 2 * k;
        let Some(Some(when)) = vals.get(w) else {
            return Step::Eval(w);
        };
        let hit = match operand {
            Some(o) => compare(o, when) == Some(Ordering::Equal),
            None => is_true(when),
        };
        if hit {
            return value_or_eval(vals, w + 1);
        }
    }
    if has_else {
        value_or_eval(vals, base + 2 * whens)
    } else {
        Step::Done(Value::Null)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::functions::lookup;

    fn call(name: &str, args: &[Value]) -> Value {
        (lookup(name).unwrap().call)(args, &FnCtx::placeholder()).unwrap()
    }

    /// Runs a lazy rule to its result, recording the arguments it evaluated.
    fn run(step: impl Fn(&[Option<Value>]) -> Step, args: &[Value]) -> (Value, Vec<usize>) {
        let mut vals = vec![None; args.len()];
        let mut seen = Vec::new();
        loop {
            match step(&vals) {
                Step::Eval(i) => {
                    seen.push(i);
                    vals[i] = Some(args[i].clone());
                }
                Step::Done(v) => return (v, seen),
            }
        }
    }

    const N: Value = Value::Null;
    fn i(v: i64) -> Value {
        Value::Int(v)
    }

    #[test]
    fn calls() {
        assert_eq!(call("IF", &[i(1), i(2), i(3)]), i(2));
        assert_eq!(call("IF", &[N, i(2), i(3)]), i(3));
        assert_eq!(call("IFNULL", &[N, i(3)]), i(3));
        assert_eq!(call("IFNULL", &[i(0), i(3)]), i(0));
        assert_eq!(call("NULLIF", &[i(1), i(1)]), N);
        assert_eq!(call("NULLIF", &[i(1), N]), i(1));
        assert_eq!(call("COALESCE", &[N, N, i(4)]), i(4));
        assert_eq!(call("COALESCE", &[N]), N);
        assert_eq!(call("ISNULL", &[N]), i(1));
        assert_eq!(call("ISNULL", &[i(0)]), i(0));
    }

    #[test]
    fn lazy_rules_evaluate_only_what_they_need() {
        let if_ = lazy("IF").unwrap();
        assert_eq!(run(if_, &[i(1), i(2), i(3)]), (i(2), vec![0, 1]));
        assert_eq!(run(if_, &[i(0), i(2), i(3)]), (i(3), vec![0, 2]));
        let coalesce = lazy("COALESCE").unwrap();
        assert_eq!(run(coalesce, &[N, i(2), i(3)]), (i(2), vec![0, 1]));
        assert_eq!(run(coalesce, &[N, N]), (N, vec![0, 1]));
        assert!(lazy("NULLIF").is_none());
        assert!(lazy("ISNULL").is_none());
        // Each lazy result is the strict one.
        for args in [[i(1), N, i(3)], [N, i(2), i(3)], [i(0), N, N]] {
            assert_eq!(run(if_, &args).0, call("IF", &args));
            assert_eq!(run(coalesce, &args).0, call("COALESCE", &args));
        }
    }

    /// Review focus 2: an integer and a text branch make one VARCHAR
    /// column, so DISTINCT and ORDER BY see text on both engines.
    #[test]
    fn mixed_branch_types_sort_as_text() {
        use crate::database::{Database, QueryResult};
        use crate::query::cost::Estimator;
        use crate::query::plan::plan_select;
        use rustql_sql::{Statement, parse};

        let (_g, p) = crate::test_util::tmp();
        let mut db = Database::open(&p).unwrap();
        db.execute("CREATE TABLE t (a INT); INSERT INTO t VALUES (1), (2), (3), (10)")
            .unwrap();
        let sql = "SELECT DISTINCT IF(a > 1, a, 'x') FROM t ORDER BY 1";
        let text = |s: &str| vec![Value::Text(s.to_string())];
        for on in ["ON", "OFF"] {
            db.execute(&format!("SET rustql_vectorized = {on}"))
                .unwrap();
            let Some(QueryResult::Rows { rows, .. }) = db.execute(sql).unwrap().pop() else {
                panic!("{sql}: no rows");
            };
            assert_eq!(
                rows,
                vec![text("10"), text("2"), text("3"), text("x")],
                "vectorized {on}"
            );
        }
        let Some(Statement::Select(sel)) = parse(sql).unwrap().pop() else {
            panic!("{sql}");
        };
        let planned = plan_select(&Estimator::new(&db.shared), &sel).unwrap();
        assert_eq!(planned.types[0].ty, Some(DataType::Varchar(20)));
    }

    #[test]
    fn case_rule() {
        // CASE WHEN 0 THEN 1 WHEN 1 THEN 2 ELSE 3 END
        let searched = |v: &[Option<Value>]| case_step(false, 2, true, v);
        assert_eq!(
            run(searched, &[i(0), i(1), i(1), i(2), i(3)]),
            (i(2), vec![0, 2, 3])
        );
        assert_eq!(
            run(searched, &[i(0), i(1), N, i(2), i(3)]),
            (i(3), vec![0, 2, 4])
        );
        // CASE x WHEN 1 THEN 'a' END, x = NULL, 2, 1.
        let simple = |v: &[Option<Value>]| case_step(true, 1, false, v);
        assert_eq!(run(simple, &[N, N, i(9)]), (N, vec![0, 1]));
        assert_eq!(run(simple, &[i(2), i(1), i(9)]), (N, vec![0, 1]));
        assert_eq!(run(simple, &[i(1), i(1), i(9)]), (i(9), vec![0, 1, 2]));
    }
}
