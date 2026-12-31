//! Expression evaluation with MySQL NULL semantics.

use std::cell::RefCell;
use std::cmp::Ordering;
use std::collections::HashMap;

use rustql_sql::ast::{BinaryOp, Expr, Literal, UnaryOp};

use crate::error::{Error, Result};
use crate::functions::{
    Step, bind_call, case_step, cast, convert, lazy, resolve, trim_values, typed_parts, with_ctx,
};
use crate::query::Sources;
use crate::query::bind::BoundTable;
use crate::query::subquery::{OuterRef, SubqueryRun, sources};
use crate::value::{Value, parse_date, parse_datetime};

const SECS_PER_DAY: i64 = 86_400;

/// Clause name in ERROR 1052/1054 messages for `WHERE`.
pub(crate) const WHERE_CLAUSE: &str = "where clause";

/// One column an expression can refer to.
#[derive(Debug, Clone, PartialEq)]
pub struct ScopeColumn {
    /// Lowercased name of the table's database, if known; `None` for an
    /// aliased table, which hides it.
    pub db: Option<String>,
    /// Lowercased alias or table name, if any.
    pub table: Option<String>,
    /// Column name as written.
    pub name: String,
    /// The label bound expressions name the column's table by, when it is
    /// not `table`: `db.table` for a table of another database read without
    /// an alias (see `query::bind`). `None` otherwise.
    pub bound: Option<String>,
}

/// The columns an expression can refer to: the columns of one or more tables, in row order.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct Scope {
    pub columns: Vec<ScopeColumn>,
}

/// The result of looking a column name up in a scope.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Lookup {
    Found(usize),
    Missing,
    Ambiguous,
}

impl Scope {
    /// A scope over one table (or none) with the given column names.
    pub fn single(table: Option<&str>, names: &[String]) -> Scope {
        Scope::single_in(None, table, names)
    }

    /// `single`, for a table of database `db`.
    pub fn single_in(db: Option<&str>, table: Option<&str>, names: &[String]) -> Scope {
        let db = db.map(str::to_ascii_lowercase);
        let table = table.map(str::to_ascii_lowercase);
        Scope {
            columns: names
                .iter()
                .map(|n| ScopeColumn {
                    db: db.clone(),
                    table: table.clone(),
                    name: n.clone(),
                    bound: None,
                })
                .collect(),
        }
    }

    /// This scope's columns followed by `other`'s.
    pub fn concat(&self, other: &Scope) -> Scope {
        let mut columns = self.columns.clone();
        columns.extend(other.columns.iter().cloned());
        Scope { columns }
    }

    /// Looks a column up, matching names and qualifiers case-insensitively.
    pub fn lookup(&self, table: Option<&str>, name: &str) -> Lookup {
        self.lookup_in(None, table, name)
    }

    /// `lookup` for `db.table.name` (`db` needs `table`): a column matches
    /// `db` only if its table is in that database.
    pub fn lookup_in(&self, db: Option<&str>, table: Option<&str>, name: &str) -> Lookup {
        let mut found = None;
        for (i, c) in self.columns.iter().enumerate() {
            if !c.name.eq_ignore_ascii_case(name) {
                continue;
            }
            if let Some(d) = db
                && !c
                    .db
                    .as_deref()
                    .is_some_and(|own| own.eq_ignore_ascii_case(d))
            {
                continue;
            }
            if let Some(t) = table
                && !c
                    .table
                    .as_deref()
                    .is_some_and(|own| own.eq_ignore_ascii_case(t))
            {
                continue;
            }
            if found.is_some() {
                return Lookup::Ambiguous;
            }
            found = Some(i);
        }
        found.map_or(Lookup::Missing, Lookup::Found)
    }

    /// Index of the column, or `None` unless it is found uniquely.
    pub fn resolve(&self, table: Option<&str>, name: &str) -> Option<usize> {
        match self.lookup(table, name) {
            Lookup::Found(i) => Some(i),
            _ => None,
        }
    }
}

fn unknown_column(db: Option<&str>, table: Option<&str>, name: &str, clause: &str) -> Error {
    let full = match (db, table) {
        (Some(d), Some(t)) => format!("{d}.{t}.{name}"),
        (_, Some(t)) => format!("{t}.{name}"),
        _ => name.to_string(),
    };
    Error::sql(1054, format!("Unknown column '{full}' in '{clause}'"))
}

fn ambiguous_column(name: &str, clause: &str) -> Error {
    Error::sql(1052, format!("Column '{name}' in {clause} is ambiguous"))
}

pub(crate) fn group_function_misuse() -> Error {
    Error::sql(1111, "Invalid use of group function")
}

pub(crate) fn no_such_function(name: &str) -> Error {
    Error::sql(1305, format!("FUNCTION {name} does not exist"))
}

/// 1305 for a node of special function syntax (`INTERVAL`,
/// `EXTRACT`) that is not evaluated yet; an internal error for any
/// other node.
pub(crate) fn special_form_unsupported(expr: &Expr) -> Error {
    no_such_function(match expr {
        Expr::Interval { .. } => "INTERVAL",
        Expr::Extract { .. } => "EXTRACT",
        other => {
            return Error::sql(
                1105,
                format!("Unknown error: '{other}' is not special function syntax"),
            );
        }
    })
}

/// Fails with ERROR 1054 or 1052 if any column in `expr` does not resolve uniquely in
/// `scope`, with 1305 on a call of an unknown function and 1582 on a call
/// with the wrong number of arguments.
pub fn check_columns(expr: &Expr, scope: &Scope, clause: &str) -> Result<()> {
    match expr {
        Expr::Literal(_) | Expr::SysVar { .. } => Ok(()),
        Expr::Column { db, table, name } => {
            match scope.lookup_in(db.as_deref(), table.as_deref(), name) {
                Lookup::Found(_) => Ok(()),
                Lookup::Missing => Err(unknown_column(
                    db.as_deref(),
                    table.as_deref(),
                    name,
                    clause,
                )),
                Lookup::Ambiguous => Err(ambiguous_column(name, clause)),
            }
        }
        Expr::Unary { expr, .. } | Expr::IsNull { expr, .. } | Expr::IsBool { expr, .. } => {
            check_columns(expr, scope, clause)
        }
        Expr::Binary { left, right, .. } => {
            check_columns(left, scope, clause)?;
            check_columns(right, scope, clause)
        }
        Expr::Like { expr, pattern, .. } => {
            check_columns(expr, scope, clause)?;
            check_columns(pattern, scope, clause)
        }
        Expr::InList { expr, list, .. } => {
            check_columns(expr, scope, clause)?;
            list.iter()
                .try_for_each(|e| check_columns(e, scope, clause))
        }
        Expr::Between {
            expr, low, high, ..
        } => {
            check_columns(expr, scope, clause)?;
            check_columns(low, scope, clause)?;
            check_columns(high, scope, clause)
        }
        Expr::Aggregate { arg, .. } => arg
            .as_deref()
            .map_or(Ok(()), |a| check_columns(a, scope, clause)),
        // A subquery's own columns are checked when it is planned.
        Expr::Subquery(_) | Expr::Exists { .. } => Ok(()),
        Expr::InSubquery { expr, .. } | Expr::Quantified { expr, .. } => {
            check_columns(expr, scope, clause)
        }
        Expr::Function { name, args } => {
            if let Some((inner, _)) = typed_parts(expr) {
                return check_columns(inner, scope, clause);
            }
            resolve(name, args.len())?;
            args.iter()
                .try_for_each(|e| check_columns(e, scope, clause))
        }
        Expr::Case {
            operand,
            whens,
            else_,
        } => operand
            .iter()
            .map(|o| &**o)
            .chain(whens.iter().flat_map(|(w, t)| [w, t]))
            .chain(else_.as_deref())
            .try_for_each(|e| check_columns(e, scope, clause)),
        Expr::Cast { expr, .. } => check_columns(expr, scope, clause),
        Expr::Trim { remove, expr, .. } => {
            if let Some(r) = remove {
                check_columns(r, scope, clause)?;
            }
            check_columns(expr, scope, clause)
        }
        Expr::Interval { .. } | Expr::Extract { .. } => Err(special_form_unsupported(expr)),
    }
}

/// The parts of a `CASE` in evaluation order (see `functions::case_step`):
/// the operand, each arm's `WHEN` and `THEN`, the `ELSE`.
pub(crate) fn case_parts<'e>(
    operand: Option<&'e Expr>,
    whens: &'e [(Expr, Expr)],
    else_: Option<&'e Expr>,
) -> Vec<&'e Expr> {
    operand
        .into_iter()
        .chain(whens.iter().flat_map(|(w, t)| [w, t]))
        .chain(else_)
        .collect()
}

/// Runs a lazy rule (`step`) over `parts`, evaluating each part it asks
/// for with `ev`.
fn eval_stepped(
    parts: &[&Expr],
    step: impl Fn(&[Option<Value>]) -> Step,
    ev: impl Fn(&Expr) -> Result<Value>,
) -> Result<Value> {
    let mut vals = vec![None; parts.len()];
    loop {
        match step(&vals) {
            Step::Done(v) => return Ok(v),
            Step::Eval(i) => {
                let part = parts
                    .get(i)
                    .ok_or_else(|| chain_invariant("a lazy rule asked for a missing part"))?;
                let v = ev(part)?;
                if let Some(slot) = vals.get_mut(i) {
                    *slot = Some(v);
                }
            }
        }
    }
}

/// A number after numeric-context conversion.
#[derive(Debug, Clone, Copy)]
enum Num {
    I(i64),
    F(f64),
}

impl Num {
    fn as_f64(self) -> f64 {
        match self {
            Num::I(i) => i as f64,
            Num::F(f) => f,
        }
    }

    fn is_zero(self) -> bool {
        match self {
            Num::I(i) => i == 0,
            Num::F(f) => f == 0.0,
        }
    }
}

/// Leading numeric prefix of text: optional spaces, sign, digits, fraction, exponent.
fn text_to_num(s: &str) -> Num {
    let b = s.as_bytes();
    let mut i = 0;
    while i < b.len() && b[i].is_ascii_whitespace() {
        i += 1;
    }
    let start = i;
    if i < b.len() && (b[i] == b'+' || b[i] == b'-') {
        i += 1;
    }
    let int_start = i;
    while i < b.len() && b[i].is_ascii_digit() {
        i += 1;
    }
    let mut digits = i - int_start;
    let mut is_float = false;
    if i < b.len() && b[i] == b'.' {
        let mut j = i + 1;
        while j < b.len() && b[j].is_ascii_digit() {
            j += 1;
        }
        if digits > 0 || j > i + 1 {
            digits += j - i - 1;
            is_float = true;
            i = j;
        }
    }
    if digits == 0 {
        return Num::I(0);
    }
    if i < b.len() && (b[i] == b'e' || b[i] == b'E') {
        let mut j = i + 1;
        if j < b.len() && (b[j] == b'+' || b[j] == b'-') {
            j += 1;
        }
        let exp_start = j;
        while j < b.len() && b[j].is_ascii_digit() {
            j += 1;
        }
        if j > exp_start {
            is_float = true;
            i = j;
        }
    }
    let Some(prefix) = s.get(start..i) else {
        return Num::I(0);
    };
    if !is_float && let Ok(n) = prefix.parse::<i64>() {
        return Num::I(n);
    }
    Num::F(prefix.parse::<f64>().unwrap_or(0.0))
}

pub(crate) fn date_arith_error() -> Error {
    Error::sql(1210, "Incorrect arguments to date arithmetic")
}

pub(crate) fn bigint_overflow() -> Error {
    Error::sql(1690, "BIGINT value is out of range")
}

pub(crate) fn double_overflow() -> Error {
    Error::sql(1690, "DOUBLE value is out of range")
}

/// Converts a value to a number for arithmetic; `None` for NULL.
fn to_num(v: &Value) -> Result<Option<Num>> {
    match v {
        Value::Null => Ok(None),
        Value::Int(i) => Ok(Some(Num::I(*i))),
        Value::Double(d) => Ok(Some(Num::F(*d))),
        Value::Text(s) => Ok(Some(text_to_num(s))),
        Value::Date(_) | Value::DateTime(_) => Err(date_arith_error()),
    }
}

/// The number a text value means in arithmetic (its numeric prefix), as `Int` or
/// `Double`; every other value is returned unchanged.
pub(crate) fn numeric(v: &Value) -> Value {
    match v {
        Value::Text(s) => match text_to_num(s) {
            Num::I(i) => Value::Int(i),
            Num::F(f) => Value::Double(f),
        },
        other => other.clone(),
    }
}

/// Whether the value counts as TRUE in a condition.
pub fn is_true(v: &Value) -> bool {
    match v {
        Value::Null => false,
        Value::Int(i) => *i != 0,
        Value::Double(d) => *d != 0.0,
        Value::Text(s) => !text_to_num(s).is_zero(),
        Value::Date(_) | Value::DateTime(_) => true,
    }
}

fn num_cmp(a: Num, b: Num) -> Option<Ordering> {
    match (a, b) {
        (Num::I(x), Num::I(y)) => Some(x.cmp(&y)),
        _ => a.as_f64().partial_cmp(&b.as_f64()),
    }
}

/// Number for comparison: ints, doubles, and text via its numeric prefix.
fn cmp_num(v: &Value) -> Option<Num> {
    match v {
        Value::Int(i) => Some(Num::I(*i)),
        Value::Double(d) => Some(Num::F(*d)),
        Value::Text(s) => Some(text_to_num(s)),
        _ => None,
    }
}

/// Compares a temporal value with text (temporal on the left).
fn temporal_vs_text(t: &Value, s: &str) -> Option<Ordering> {
    match t {
        Value::Date(d) => {
            if let Some(p) = parse_date(s) {
                Some(d.cmp(&p))
            } else {
                let p = parse_datetime(s)?;
                Some((i64::from(*d) * SECS_PER_DAY).cmp(&p))
            }
        }
        Value::DateTime(dt) => Some(dt.cmp(&parse_datetime(s)?)),
        _ => None,
    }
}

fn temporal_secs(v: &Value) -> Option<i64> {
    match v {
        Value::Date(d) => Some(i64::from(*d) * SECS_PER_DAY),
        Value::DateTime(s) => Some(*s),
        _ => None,
    }
}

/// Orders two values; `None` when either is NULL or they are incomparable.
pub fn compare(a: &Value, b: &Value) -> Option<Ordering> {
    match (a, b) {
        (Value::Null, _) | (_, Value::Null) => None,
        (Value::Text(x), Value::Text(y)) => Some(x.as_bytes().cmp(y.as_bytes())),
        (Value::Date(x), Value::Date(y)) => Some(x.cmp(y)),
        (Value::Date(_) | Value::DateTime(_), Value::Date(_) | Value::DateTime(_)) => {
            Some(temporal_secs(a)?.cmp(&temporal_secs(b)?))
        }
        (Value::Date(_) | Value::DateTime(_), Value::Text(s)) => temporal_vs_text(a, s),
        (Value::Text(s), Value::Date(_) | Value::DateTime(_)) => {
            temporal_vs_text(b, s).map(Ordering::reverse)
        }
        (Value::Date(_) | Value::DateTime(_), _) | (_, Value::Date(_) | Value::DateTime(_)) => None,
        _ => num_cmp(cmp_num(a)?, cmp_num(b)?),
    }
}

/// SQL pattern matching: `%` any run, `_` one char, `\` escapes. Case-sensitive.
pub fn like(text: &str, pattern: &str) -> bool {
    LikePattern::new(pattern).matches(text)
}

#[derive(Debug, PartialEq)]
enum LikeTok {
    Any,
    One,
    Lit(char),
}

/// A LIKE pattern parsed once, to match many texts.
#[derive(Debug)]
pub(crate) struct LikePattern(Vec<LikeTok>);

impl LikePattern {
    pub(crate) fn new(pattern: &str) -> LikePattern {
        let mut toks = Vec::new();
        let mut chars = pattern.chars();
        while let Some(c) = chars.next() {
            toks.push(match c {
                '%' => LikeTok::Any,
                '_' => LikeTok::One,
                '\\' => LikeTok::Lit(chars.next().unwrap_or('\\')),
                c => LikeTok::Lit(c),
            });
        }
        LikePattern(toks)
    }

    /// Whether `text` matches. Text positions are byte offsets, always at
    /// char boundaries, so matching allocates nothing.
    pub(crate) fn matches(&self, text: &str) -> bool {
        let toks = &self.0;
        let char_at = |i: usize| text[i..].chars().next();
        let char_len = |i: usize| char_at(i).map_or(1, char::len_utf8);
        let (mut ti, mut pi) = (0, 0);
        // Position of the last `%` and the text offset it currently absorbs up to.
        let mut star: Option<(usize, usize)> = None;
        while ti < text.len() {
            match toks.get(pi) {
                Some(LikeTok::Any) => {
                    star = Some((pi, ti));
                    pi += 1;
                    continue;
                }
                Some(LikeTok::One) => {
                    ti += char_len(ti);
                    pi += 1;
                    continue;
                }
                Some(LikeTok::Lit(c)) if char_at(ti) == Some(*c) => {
                    ti += c.len_utf8();
                    pi += 1;
                    continue;
                }
                _ => {}
            }
            match star {
                Some((sp, st)) => {
                    let st = st + char_len(st);
                    pi = sp + 1;
                    ti = st;
                    star = Some((sp, st));
                }
                None => return false,
            }
        }
        toks.get(pi..)
            .is_none_or(|rest| rest.iter().all(|k| *k == LikeTok::Any))
    }
}

fn bool_val(b: bool) -> Value {
    Value::Int(i64::from(b))
}

fn is_null(v: &Value) -> bool {
    matches!(v, Value::Null)
}

fn cmp_value(a: &Value, b: &Value, f: impl Fn(Ordering) -> bool) -> Value {
    match compare(a, b) {
        Some(o) => bool_val(f(o)),
        None => Value::Null,
    }
}

fn check_finite(f: f64) -> Result<Value> {
    if f.is_finite() {
        Ok(Value::Double(f))
    } else {
        Err(double_overflow())
    }
}

fn to_i64_trunc(n: Num) -> Result<i64> {
    match n {
        Num::I(i) => Ok(i),
        Num::F(f) => {
            let t = f.trunc();
            if (i64::MIN as f64..-(i64::MIN as f64)).contains(&t) {
                Ok(t as i64)
            } else {
                Err(bigint_overflow())
            }
        }
    }
}

fn arithmetic(op: &BinaryOp, l: &Value, r: &Value) -> Result<Value> {
    // Date operands are errors even when the other side is NULL.
    let (a, b) = (to_num(l)?, to_num(r)?);
    let (Some(a), Some(b)) = (a, b) else {
        return Ok(Value::Null);
    };
    match op {
        BinaryOp::Add | BinaryOp::Sub | BinaryOp::Mul => match (a, b) {
            (Num::I(x), Num::I(y)) => {
                let res = match op {
                    BinaryOp::Add => x.checked_add(y),
                    BinaryOp::Sub => x.checked_sub(y),
                    _ => x.checked_mul(y),
                };
                res.map(Value::Int).ok_or_else(bigint_overflow)
            }
            _ => {
                let (x, y) = (a.as_f64(), b.as_f64());
                check_finite(match op {
                    BinaryOp::Add => x + y,
                    BinaryOp::Sub => x - y,
                    _ => x * y,
                })
            }
        },
        BinaryOp::Div => {
            let y = b.as_f64();
            if y == 0.0 {
                return Ok(Value::Null);
            }
            check_finite(a.as_f64() / y)
        }
        BinaryOp::IntDiv => {
            let (x, y) = (to_i64_trunc(a)?, to_i64_trunc(b)?);
            if y == 0 {
                return Ok(Value::Null);
            }
            x.checked_div(y).map(Value::Int).ok_or_else(bigint_overflow)
        }
        BinaryOp::Mod => match (a, b) {
            (Num::I(x), Num::I(y)) => {
                if y == 0 {
                    Ok(Value::Null)
                } else {
                    Ok(Value::Int(x.wrapping_rem(y)))
                }
            }
            _ => {
                let y = b.as_f64();
                if y == 0.0 {
                    return Ok(Value::Null);
                }
                check_finite(a.as_f64() % y)
            }
        },
        _ => Ok(Value::Null),
    }
}

/// Three-valued AND over already-evaluated operands.
fn and3(l: &Value, r: &Value) -> Value {
    let lf = !is_null(l) && !is_true(l);
    let rf = !is_null(r) && !is_true(r);
    if lf || rf {
        bool_val(false)
    } else if is_null(l) || is_null(r) {
        Value::Null
    } else {
        bool_val(true)
    }
}

fn not3(v: &Value) -> Value {
    if is_null(v) {
        Value::Null
    } else {
        bool_val(!is_true(v))
    }
}

/// Whether `l`, the left side of AND, decides the result (it is FALSE), so
/// the right side is not evaluated.
pub(crate) fn decides_and(l: &Value) -> bool {
    !is_null(l) && !is_true(l)
}

/// Whether `l`, the left side of OR, decides the result (it is TRUE), so the
/// right side is not evaluated.
pub(crate) fn decides_or(l: &Value) -> bool {
    is_true(l)
}

/// `l AND r` over evaluated operands.
pub(crate) fn and_values(l: &Value, r: &Value) -> Value {
    and3(l, r)
}

/// `l OR r` over evaluated operands (three-valued).
pub(crate) fn or_values(l: &Value, r: &Value) -> Value {
    if is_true(l) || is_true(r) {
        bool_val(true)
    } else if is_null(l) || is_null(r) {
        Value::Null
    } else {
        bool_val(false)
    }
}

/// A binary operator over evaluated operands. AND and OR are given here for
/// completeness; their short-circuit lives with the caller (`decides_and`,
/// `decides_or`).
pub(crate) fn binary_values(op: &BinaryOp, l: &Value, r: &Value) -> Result<Value> {
    Ok(match op {
        BinaryOp::And => and_values(l, r),
        BinaryOp::Or => or_values(l, r),
        BinaryOp::Eq => cmp_value(l, r, |o| o == Ordering::Equal),
        BinaryOp::NotEq => cmp_value(l, r, |o| o != Ordering::Equal),
        BinaryOp::Lt => cmp_value(l, r, |o| o == Ordering::Less),
        BinaryOp::LtEq => cmp_value(l, r, |o| o != Ordering::Greater),
        BinaryOp::Gt => cmp_value(l, r, |o| o == Ordering::Greater),
        BinaryOp::GtEq => cmp_value(l, r, |o| o != Ordering::Less),
        BinaryOp::NullSafeEq => match (l, r) {
            (Value::Null, Value::Null) => bool_val(true),
            (Value::Null, _) | (_, Value::Null) => bool_val(false),
            _ => bool_val(compare(l, r) == Some(Ordering::Equal)),
        },
        _ => return arithmetic(op, l, r),
    })
}

/// A unary operator over an evaluated operand.
pub(crate) fn unary_value(op: &UnaryOp, v: Value) -> Result<Value> {
    match op {
        UnaryOp::Not => Ok(not3(&v)),
        UnaryOp::Plus => Ok(v),
        UnaryOp::Neg => match to_num(&v)? {
            None => Ok(Value::Null),
            Some(Num::I(i)) => i.checked_neg().map(Value::Int).ok_or_else(bigint_overflow),
            Some(Num::F(f)) => Ok(Value::Double(-f)),
        },
    }
}

/// `v IS [NOT] {TRUE | FALSE}`.
pub(crate) fn is_bool_value(v: &Value, value: bool, negated: bool) -> Value {
    let hit = !is_null(v) && is_true(v) == value;
    bool_val(hit != negated)
}

/// `v [NOT] LIKE p`.
pub(crate) fn like_values(v: &Value, p: &Value, negated: bool) -> Value {
    if is_null(v) || is_null(p) {
        return Value::Null;
    }
    let hit = like(&v.to_string(), &p.to_string());
    bool_val(hit != negated)
}

/// `v [NOT] IN (items)`.
pub(crate) fn in_values(v: &Value, items: &[Value], negated: bool) -> Value {
    if is_null(v) {
        return Value::Null;
    }
    let mut saw_null = false;
    for item in items {
        match compare(v, item) {
            Some(Ordering::Equal) => return bool_val(!negated),
            Some(_) => {}
            None => saw_null = true,
        }
    }
    if saw_null {
        Value::Null
    } else {
        bool_val(negated)
    }
}

/// `v [NOT] BETWEEN lo AND hi`.
pub(crate) fn between_values(v: &Value, lo: &Value, hi: &Value, negated: bool) -> Value {
    let ge = cmp_value(v, lo, |o| o != Ordering::Less);
    let le = cmp_value(v, hi, |o| o != Ordering::Greater);
    let res = and3(&ge, &le);
    if negated { not3(&res) } else { res }
}

/// The value of a literal.
pub(crate) fn literal_value(l: &Literal) -> Value {
    match l {
        Literal::Null => Value::Null,
        Literal::Int(i) => Value::Int(*i),
        Literal::Double(d) => Value::Double(*d),
        Literal::Str(s) => Value::Text(s.clone()),
        Literal::Bool(b) => bool_val(*b),
    }
}

/// The error a system variable reference raises when evaluated.
pub(crate) fn sysvar_unsupported() -> Error {
    // Placeholder until system variables are evaluated.
    Error::sql(
        1235,
        "This version of RustQL doesn't yet support 'system variables'",
    )
}

/// The position of a column, or the error evaluating it raises when it does
/// not resolve uniquely.
pub(crate) fn column_position(
    scope: &Scope,
    db: Option<&str>,
    table: Option<&str>,
    name: &str,
) -> Result<usize> {
    match scope.lookup_in(db, table, name) {
        Lookup::Found(i) => Ok(i),
        Lookup::Missing => Err(unknown_column(db, table, name, "field list")),
        Lookup::Ambiguous => Err(ambiguous_column(name, "field list")),
    }
}

/// The start of a parameter marker's name: `\0p<id>.<j>` stands for
/// parameter `j` of subquery `id`. It starts with NUL, so no SQL can spell it.
const PARAM: &str = "\u{0}p";

/// The column standing for parameter `j` of correlated subquery `id`: the
/// value of an enclosing query's column, filled at each run.
pub(crate) fn param_marker(id: usize, j: usize) -> Expr {
    Expr::Column {
        db: None,
        table: None,
        name: format!("{PARAM}{id}.{j}"),
    }
}

/// The subquery and parameter numbers of a parameter marker's name.
pub(crate) fn param_of(name: &str) -> Option<(usize, usize)> {
    let (id, j) = name.strip_prefix(PARAM)?.split_once('.')?;
    Some((id.parse().ok()?, j.parse().ok()?))
}

/// One query level as the subqueries inside it see it while it is planned.
pub(crate) struct Frame {
    /// The level's subquery number; `None` for the statement itself.
    pub(crate) id: Option<usize>,
    /// The columns of the level its subqueries see: its FROM scope once
    /// bound, narrowed to the tables an `ON` sees while the subqueries of
    /// that `ON` are planned.
    pub(crate) scope: RefCell<Option<Scope>>,
    /// The level's FROM tables once bound, for the types of the columns its
    /// subqueries read (see `coltype::Outside`).
    pub(crate) tables: RefCell<Vec<BoundTable>>,
    /// The enclosing levels' columns the level reads, its parameters, in
    /// first-use order (`param_marker(id, j)` reads `params[j]`).
    pub(crate) params: RefCell<Vec<OuterRef>>,
}

impl Frame {
    pub(crate) fn new(id: Option<usize>) -> Frame {
        Frame {
            id,
            scope: RefCell::new(None),
            tables: RefCell::new(Vec::new()),
            params: RefCell::new(Vec::new()),
        }
    }
}

/// The query levels a name may resolve in, innermost first: the level being
/// bound, then the levels enclosing it. A column the level's own scope lacks
/// is looked up outward, one level at a time; ambiguity (1052) is judged in
/// the level that has the name.
#[derive(Clone, Copy, Default)]
pub(crate) struct ScopeChain<'a> {
    levels: &'a [&'a Frame],
}

impl<'a> ScopeChain<'a> {
    pub(crate) fn new(levels: &'a [&'a Frame]) -> ScopeChain<'a> {
        ScopeChain { levels }
    }

    /// Whether there are enclosing levels to look names up in.
    pub(crate) fn has_outer(&self) -> bool {
        self.levels.len() > 1
    }

    /// Resolves `[[db.]table.]name`, missing from the own level's scope, in
    /// the enclosing levels: the marker of the own level's parameter for it,
    /// else 1054, or 1052 if the first level that has it has it twice.
    pub(crate) fn outer_column(
        &self,
        db: Option<&str>,
        table: Option<&str>,
        name: &str,
        clause: &str,
    ) -> Result<Expr> {
        for (k, level) in self.levels.iter().enumerate().skip(1) {
            let scope = level.scope.borrow();
            let Some(scope) = scope.as_ref() else {
                continue;
            };
            match scope.lookup_in(db, table, name) {
                Lookup::Missing => {}
                Lookup::Ambiguous => return Err(ambiguous_column(name, clause)),
                Lookup::Found(i) => {
                    let c = scope
                        .columns
                        .get(i)
                        .ok_or_else(|| chain_invariant("a found column is missing"))?;
                    let column = Expr::Column {
                        db: None,
                        table: c.bound.clone().or_else(|| c.table.clone()),
                        name: c.name.clone(),
                    };
                    return self.param(0, k, i, column);
                }
            }
        }
        Err(unknown_column(db, table, name, clause))
    }

    /// The expression of level `level` that reads `column`, the column at
    /// position `index` of level `target`'s scope: the column itself at
    /// `target`; else a parameter of `level` whose value is that expression
    /// one level out. Every level between is so correlated too.
    fn param(&self, level: usize, target: usize, index: usize, column: Expr) -> Result<Expr> {
        if level >= target {
            return Ok(column);
        }
        let source = self.param(level + 1, target, index, column)?;
        let frame = self
            .levels
            .get(level)
            .ok_or_else(|| chain_invariant("a level is missing"))?;
        let id = frame
            .id
            .ok_or_else(|| chain_invariant("the statement has a parameter"))?;
        let mut params = frame.params.borrow_mut();
        let j = match params.iter().position(|p| p.source == source) {
            Some(j) => j,
            None => {
                params.push(OuterRef {
                    depth: target - level,
                    index,
                    source,
                });
                params.len() - 1
            }
        };
        Ok(param_marker(id, j))
    }
}

fn chain_invariant(what: &str) -> Error {
    Error::sql(
        1105,
        format!("Unknown error: scope chain invariant broken: {what}"),
    )
}

/// What evaluating an expression with subqueries needs: the statement's
/// subquery plans and their kept results (`SubqueryRun`), the `Sources`
/// their tables are read through, and the parameter values of each
/// correlated subquery's current run.
pub(crate) struct EvalCtx<'a> {
    pub(crate) run: SubqueryRun<'a>,
    pub(crate) src: &'a Sources<'a>,
    pub(crate) params: RefCell<HashMap<usize, Vec<Value>>>,
}

impl<'a> EvalCtx<'a> {
    pub(crate) fn new(run: SubqueryRun<'a>, src: &'a Sources<'a>) -> EvalCtx<'a> {
        EvalCtx {
            run,
            src,
            params: RefCell::new(HashMap::new()),
        }
    }

    /// Parameter `j` of subquery `id`'s current run.
    fn param(&self, id: usize, j: usize) -> Result<Value> {
        self.params
            .borrow()
            .get(&id)
            .and_then(|v| v.get(j))
            .cloned()
            .ok_or_else(|| chain_invariant("a parameter has no value"))
    }
}

/// The context a subquery needs; reaching one without it is a bug.
fn need_ctx<'c, 'a>(ctx: Option<&'c EvalCtx<'a>>) -> Result<&'c EvalCtx<'a>> {
    ctx.ok_or_else(|| {
        Error::sql(
            1105,
            "Unknown error: subquery evaluated without an execution context",
        )
    })
}

/// Evaluates `expr` against one row.
pub fn eval(expr: &Expr, scope: &Scope, row: &[Value]) -> Result<Value> {
    eval_ctx(expr, scope, row, None)
}

/// `eval`, with `ctx` to run the subqueries `expr` contains (an internal
/// error without it). Expressions without subqueries evaluate as `eval`.
pub(crate) fn eval_ctx(
    expr: &Expr,
    scope: &Scope,
    row: &[Value],
    ctx: Option<&EvalCtx<'_>>,
) -> Result<Value> {
    let ev = |e: &Expr| eval_ctx(e, scope, row, ctx);
    match expr {
        Expr::Literal(l) => Ok(literal_value(l)),
        Expr::Column {
            db: None,
            table: None,
            name,
        } if name.starts_with(PARAM) => {
            let (id, j) = param_of(name).ok_or_else(|| chain_invariant("a bad parameter"))?;
            need_ctx(ctx)?.param(id, j)
        }
        Expr::Column { db, table, name } => {
            let i = column_position(scope, db.as_deref(), table.as_deref(), name)?;
            row.get(i)
                .cloned()
                .ok_or_else(|| unknown_column(db.as_deref(), table.as_deref(), name, "field list"))
        }
        Expr::Unary { op, expr } => unary_value(op, ev(expr)?),
        Expr::Binary { op, left, right } => {
            let l = ev(left)?;
            match op {
                BinaryOp::And if decides_and(&l) => Ok(bool_val(false)),
                BinaryOp::Or if decides_or(&l) => Ok(bool_val(true)),
                _ => binary_values(op, &l, &ev(right)?),
            }
        }
        Expr::IsNull { expr, negated } => Ok(bool_val(is_null(&ev(expr)?) != *negated)),
        Expr::IsBool {
            expr,
            value,
            negated,
        } => Ok(is_bool_value(&ev(expr)?, *value, *negated)),
        Expr::Like {
            expr,
            pattern,
            negated,
        } => {
            let v = ev(expr)?;
            Ok(like_values(&v, &ev(pattern)?, *negated))
        }
        Expr::InList {
            expr,
            list,
            negated,
        } => {
            let v = ev(expr)?;
            let items = list.iter().map(ev).collect::<Result<Vec<_>>>()?;
            Ok(in_values(&v, &items, *negated))
        }
        Expr::Between {
            expr,
            low,
            high,
            negated,
        } => {
            let v = ev(expr)?;
            let lo = ev(low)?;
            Ok(between_values(&v, &lo, &ev(high)?, *negated))
        }
        Expr::SysVar { .. } => Err(sysvar_unsupported()),
        Expr::Aggregate { .. } => Err(group_function_misuse()),
        Expr::Subquery(select) | Expr::Exists { select, .. } => {
            let params = sources(select).map(ev).collect::<Result<Vec<_>>>()?;
            need_ctx(ctx)?.subquery(expr, None, params)
        }
        Expr::InSubquery {
            expr: left, select, ..
        }
        | Expr::Quantified {
            expr: left, select, ..
        } => {
            let v = ev(left)?;
            let params = sources(select).map(ev).collect::<Result<Vec<_>>>()?;
            need_ctx(ctx)?.subquery(expr, Some(v), params)
        }
        Expr::Function { name, args } => {
            if let Some((inner, ty)) = typed_parts(expr) {
                return Ok(convert(ev(inner)?, &ty));
            }
            let def = bind_call(resolve(name, args.len())?, args);
            match lazy(def) {
                Some(step) => {
                    let parts: Vec<&Expr> = args.iter().collect();
                    eval_stepped(&parts, step, ev)
                }
                None => {
                    let vals = args.iter().map(ev).collect::<Result<Vec<_>>>()?;
                    with_ctx(|ctx| (def.call)(&vals, ctx))
                }
            }
        }
        Expr::Case {
            operand,
            whens,
            else_,
        } => {
            let parts = case_parts(operand.as_deref(), whens, else_.as_deref());
            let (has_operand, has_else) = (operand.is_some(), else_.is_some());
            let step = |v: &[Option<Value>]| case_step(has_operand, whens.len(), has_else, v);
            eval_stepped(&parts, step, ev)
        }
        Expr::Cast { expr, target } => cast(&ev(expr)?, target),
        Expr::Trim { mode, remove, expr } => {
            let remove = remove.as_deref().map(ev).transpose()?;
            Ok(trim_values(*mode, remove.as_ref(), &ev(expr)?))
        }
        Expr::Interval { .. } | Expr::Extract { .. } => Err(special_form_unsupported(expr)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn int(i: i64) -> Expr {
        Expr::Literal(Literal::Int(i))
    }
    fn txt(s: &str) -> Expr {
        Expr::Literal(Literal::Str(s.to_string()))
    }
    fn null() -> Expr {
        Expr::Literal(Literal::Null)
    }
    fn bin(op: BinaryOp, l: Expr, r: Expr) -> Expr {
        Expr::Binary {
            op,
            left: Box::new(l),
            right: Box::new(r),
        }
    }
    fn neg(e: Expr) -> Expr {
        Expr::Unary {
            op: UnaryOp::Neg,
            expr: Box::new(e),
        }
    }
    fn col(name: &str) -> Expr {
        Expr::Column {
            db: None,
            table: None,
            name: name.to_string(),
        }
    }
    fn scope() -> Scope {
        Scope::single(Some("t"), &["a".to_string(), "B".to_string()])
    }
    fn ev(e: &Expr) -> Result<Value> {
        eval(e, &scope(), &[])
    }
    fn evv(e: &Expr) -> Value {
        ev(e).unwrap()
    }
    fn code(r: Result<Value>) -> u16 {
        match r {
            Err(Error::Sql { code, .. }) => code,
            other => panic!("expected sql error, got {other:?}"),
        }
    }

    #[test]
    fn three_valued_logic() {
        let t = || Expr::Literal(Literal::Bool(true));
        let f = || Expr::Literal(Literal::Bool(false));
        let cases: Vec<(Expr, Expr, Value, Value)> = vec![
            (t(), null(), Value::Null, Value::Int(1)),
            (f(), null(), Value::Int(0), Value::Null),
            (null(), null(), Value::Null, Value::Null),
            (t(), f(), Value::Int(0), Value::Int(1)),
        ];
        for (l, r, and, or) in cases {
            assert_eq!(evv(&bin(BinaryOp::And, l.clone(), r.clone())), and);
            assert_eq!(evv(&bin(BinaryOp::And, r.clone(), l.clone())), and);
            assert_eq!(evv(&bin(BinaryOp::Or, l.clone(), r.clone())), or);
            assert_eq!(evv(&bin(BinaryOp::Or, r, l)), or);
        }
        let not = |e| Expr::Unary {
            op: UnaryOp::Not,
            expr: Box::new(e),
        };
        assert_eq!(evv(&not(null())), Value::Null);
        assert_eq!(evv(&not(t())), Value::Int(0));
        assert_eq!(evv(&not(f())), Value::Int(1));
    }

    #[test]
    fn null_comparisons() {
        let nse = |l, r| evv(&bin(BinaryOp::NullSafeEq, l, r));
        assert_eq!(evv(&bin(BinaryOp::Eq, null(), null())), Value::Null);
        assert_eq!(nse(null(), null()), Value::Int(1));
        assert_eq!(nse(null(), int(1)), Value::Int(0));
        assert_eq!(nse(int(1), int(1)), Value::Int(1));
        assert_eq!(evv(&bin(BinaryOp::Lt, int(1), null())), Value::Null);
    }

    #[test]
    fn arithmetic() {
        let b = |op, l, r| evv(&bin(op, l, r));
        let d = Expr::Literal(Literal::Double(3.5));
        assert_eq!(b(BinaryOp::Div, int(7), int(2)), Value::Double(3.5));
        assert_eq!(b(BinaryOp::IntDiv, int(7), int(2)), Value::Int(3));
        assert_eq!(b(BinaryOp::Mod, int(7), int(0)), Value::Null);
        assert_eq!(b(BinaryOp::Div, int(7), int(0)), Value::Null);
        assert_eq!(b(BinaryOp::IntDiv, int(7), int(0)), Value::Null);
        assert_eq!(b(BinaryOp::Mod, neg(int(7)), int(3)), Value::Int(-1));
        assert_eq!(b(BinaryOp::Add, int(1), d), Value::Double(4.5));
        assert_eq!(b(BinaryOp::Add, txt("12abc"), int(1)), Value::Int(13));
        assert_eq!(b(BinaryOp::Add, txt("1.5"), int(1)), Value::Double(2.5));
        assert_eq!(b(BinaryOp::Add, txt("abc"), int(1)), Value::Int(1));
        assert_eq!(b(BinaryOp::Mul, null(), int(1)), Value::Null);
        assert_eq!(code(ev(&bin(BinaryOp::Add, col("a"), int(1)))), 1054);
    }

    #[test]
    fn overflow_errors() {
        let c = |op, l, r| code(ev(&bin(op, l, r)));
        assert_eq!(c(BinaryOp::Add, int(i64::MAX), int(1)), 1690);
        assert_eq!(c(BinaryOp::Mul, int(i64::MAX), int(2)), 1690);
        assert_eq!(c(BinaryOp::Sub, int(i64::MIN), int(1)), 1690);
        assert_eq!(c(BinaryOp::IntDiv, int(i64::MIN), int(-1)), 1690);
        assert_eq!(
            evv(&bin(BinaryOp::Mod, int(i64::MIN), int(-1))),
            Value::Int(0)
        );
        assert_eq!(code(ev(&neg(int(i64::MIN)))), 1690);
        let big = Expr::Literal(Literal::Double(1e308));
        assert_eq!(c(BinaryOp::Mul, big, int(10)), 1690);
    }

    #[test]
    fn text_number_compare() {
        let b = |op, l, r| evv(&bin(op, l, r));
        assert_eq!(b(BinaryOp::Gt, txt("10"), int(9)), Value::Int(1));
        assert_eq!(b(BinaryOp::Eq, txt("abc"), int(0)), Value::Int(1));
        let d = Expr::Literal(Literal::Double(1.5));
        assert_eq!(b(BinaryOp::Eq, txt("1.5"), d), Value::Int(1));
    }

    #[test]
    fn text_compare_is_binary() {
        let b = |op, l, r| evv(&bin(op, l, r));
        assert_eq!(b(BinaryOp::Lt, txt("a"), txt("b")), Value::Int(1));
        assert_eq!(b(BinaryOp::Lt, txt("B"), txt("a")), Value::Int(1));
        assert_eq!(b(BinaryOp::Eq, txt("a"), txt("A")), Value::Int(0));
    }

    #[test]
    fn like_patterns() {
        assert!(like("hello", "h%"));
        assert!(like("hello", "%llo"));
        assert!(like("hello", "h_llo"));
        assert!(like("hello", "%"));
        assert!(like("", "%"));
        assert!(!like("hello", "h_lo"));
        assert!(like("50%", "50\\%"));
        assert!(!like("500", "50\\%"));
        assert!(like("héllo", "h_llo"));
        assert!(like("日本語x", "%本_x"));
        assert!(!like("日本語", "%本"));
        assert!(like("", ""));
        assert!(!like("a", ""));
        assert!(like("é", "_"));
        assert!(!like("é", "__"));
        assert!(like("abcabc", "%abc"));
        assert!(like("a\\", "a\\"));
        assert!(!like("Hello", "hello"));
        assert!(like("axxbxxc", "a%b%c"));
        assert!(!like("axxbxx", "a%b%c"));
        let e = Expr::Like {
            expr: Box::new(int(123)),
            pattern: Box::new(txt("1_3")),
            negated: false,
        };
        assert_eq!(evv(&e), Value::Int(1));
        let e = Expr::Like {
            expr: Box::new(null()),
            pattern: Box::new(txt("%")),
            negated: true,
        };
        assert_eq!(evv(&e), Value::Null);
    }

    #[test]
    fn in_and_between() {
        let inl = |x: Expr, list: Vec<Expr>, negated| {
            evv(&Expr::InList {
                expr: Box::new(x),
                list,
                negated,
            })
        };
        assert_eq!(inl(int(1), vec![int(2), int(1)], false), Value::Int(1));
        assert_eq!(inl(int(1), vec![int(2), null()], false), Value::Null);
        assert_eq!(inl(int(1), vec![int(1), null()], false), Value::Int(1));
        assert_eq!(inl(int(1), vec![int(2)], false), Value::Int(0));
        assert_eq!(inl(int(1), vec![int(2)], true), Value::Int(1));
        assert_eq!(inl(int(1), vec![int(2), null()], true), Value::Null);
        assert_eq!(inl(null(), vec![int(1)], false), Value::Null);
        let btw = |x: Expr, lo: Expr, hi: Expr, negated| {
            evv(&Expr::Between {
                expr: Box::new(x),
                low: Box::new(lo),
                high: Box::new(hi),
                negated,
            })
        };
        assert_eq!(btw(int(5), int(1), int(10), false), Value::Int(1));
        assert_eq!(btw(int(5), int(1), int(10), true), Value::Int(0));
        assert_eq!(btw(int(11), int(1), int(10), false), Value::Int(0));
        assert_eq!(btw(int(5), null(), int(10), false), Value::Null);
        // x >= NULL is NULL but x <= 3 is FALSE, so the AND is FALSE.
        assert_eq!(btw(int(5), null(), int(3), false), Value::Int(0));
        assert_eq!(btw(null(), int(1), int(3), false), Value::Null);
    }

    #[test]
    fn is_checks() {
        let isb = |e: Expr, value, negated| {
            evv(&Expr::IsBool {
                expr: Box::new(e),
                value,
                negated,
            })
        };
        assert_eq!(isb(null(), true, false), Value::Int(0));
        assert_eq!(isb(null(), true, true), Value::Int(1));
        assert_eq!(isb(null(), false, false), Value::Int(0));
        assert_eq!(isb(int(0), false, false), Value::Int(1));
        let isn = Expr::IsNull {
            expr: Box::new(null()),
            negated: false,
        };
        assert_eq!(evv(&isn), Value::Int(1));
    }

    #[test]
    fn date_vs_text() {
        let d = Value::Date(parse_date("2020-01-02").unwrap());
        let same = Value::Text("2020-01-02".into());
        assert_eq!(compare(&d, &same), Some(Ordering::Equal));
        let later = Value::Text("2020-01-03".into());
        assert_eq!(compare(&later, &d), Some(Ordering::Greater));
        assert_eq!(compare(&d, &Value::Text("junk".into())), None);
        assert_eq!(compare(&d, &Value::Int(1)), None);
        let sc = Scope::single(None, &["d".to_string()]);
        let e = bin(BinaryOp::Eq, col("d"), txt("junk"));
        assert_eq!(
            eval(&e, &sc, std::slice::from_ref(&d)).unwrap(),
            Value::Null
        );
        let plus = bin(BinaryOp::Add, col("d"), int(1));
        assert_eq!(code(eval(&plus, &sc, &[d])), 1210);
    }

    #[test]
    fn date_vs_datetime_midnight() {
        let days = parse_date("2020-01-02").unwrap();
        let secs = i64::from(days) * 86_400;
        let d = Value::Date(days);
        let midnight = Value::DateTime(secs);
        assert_eq!(compare(&d, &midnight), Some(Ordering::Equal));
        assert_eq!(compare(&midnight, &d), Some(Ordering::Equal));
        assert_eq!(
            compare(&d, &Value::DateTime(secs + 1)),
            Some(Ordering::Less)
        );
        let dt = Value::DateTime(parse_datetime("2020-01-02 10:00:00").unwrap());
        let day = Value::Text("2020-01-02".into());
        assert_eq!(compare(&dt, &day), Some(Ordering::Greater));
    }

    #[test]
    fn unknown_column_names_clause() {
        let sc = scope();
        let msg = |e: Result<()>| e.unwrap_err().to_string();
        assert_eq!(
            msg(check_columns(&col("x"), &sc, "where clause")),
            "ERROR 1054: Unknown column 'x' in 'where clause'"
        );
        let q = Expr::Column {
            db: None,
            table: Some("t".into()),
            name: "zz".into(),
        };
        assert_eq!(
            msg(check_columns(&q, &sc, "field list")),
            "ERROR 1054: Unknown column 't.zz' in 'field list'"
        );
        let wrong = Expr::Column {
            db: None,
            table: Some("u".into()),
            name: "a".into(),
        };
        assert!(check_columns(&wrong, &sc, "field list").is_err());
        let and = bin(BinaryOp::Eq, col("a"), int(1));
        let nested = bin(BinaryOp::And, and, col("nope"));
        assert!(check_columns(&nested, &sc, "where clause").is_err());
        let ok = Expr::Column {
            db: None,
            table: Some("T".into()),
            name: "b".into(),
        };
        assert!(check_columns(&ok, &sc, "where clause").is_ok());
        let row = [Value::Int(1), Value::Int(2)];
        assert_eq!(eval(&ok, &sc, &row).unwrap(), Value::Int(2));
        assert_eq!(code(eval(&ok, &sc, &[])), 1054);
    }

    fn two_tables() -> Scope {
        let a = Scope::single(Some("a"), &["id".to_string(), "x".to_string()]);
        let b = Scope::single(Some("b"), &["id".to_string()]);
        a.concat(&b)
    }

    #[test]
    fn lookup_ambiguous() {
        let sc = two_tables();
        assert_eq!(sc.lookup(None, "id"), Lookup::Ambiguous);
        assert_eq!(sc.lookup(Some("b"), "id"), Lookup::Found(2));
        assert_eq!(sc.lookup(Some("A"), "ID"), Lookup::Found(0));
        assert_eq!(sc.lookup(None, "x"), Lookup::Found(1));
        assert_eq!(sc.lookup(Some("b"), "x"), Lookup::Missing);
        assert_eq!(sc.resolve(None, "id"), None);
        assert_eq!(sc.resolve(Some("b"), "id"), Some(2));
    }

    #[test]
    fn check_columns_reports_1052() {
        let sc = two_tables();
        assert_eq!(
            check_columns(&col("id"), &sc, "where clause")
                .unwrap_err()
                .to_string(),
            "ERROR 1052: Column 'id' in where clause is ambiguous"
        );
        assert_eq!(code(eval(&col("id"), &sc, &[])), 1052);
    }

    #[test]
    fn aggregate_eval_is_1111() {
        let agg = Expr::Aggregate {
            func: rustql_sql::ast::AggFunc::Count,
            distinct: false,
            arg: None,
        };
        assert_eq!(
            ev(&agg).unwrap_err().to_string(),
            "ERROR 1111: Invalid use of group function"
        );
    }

    #[test]
    fn function_is_1305() {
        let f = Expr::Function {
            name: "foo".into(),
            args: vec![],
        };
        assert_eq!(
            ev(&f).unwrap_err().to_string(),
            "ERROR 1305: FUNCTION foo does not exist"
        );
        assert_eq!(
            check_columns(&f, &scope(), "field list")
                .unwrap_err()
                .to_string(),
            "ERROR 1305: FUNCTION foo does not exist"
        );
    }

    /// `expr` of `SELECT expr`.
    fn parsed(sql: &str) -> Expr {
        let stmt = rustql_sql::parse(&format!("SELECT {sql}"))
            .unwrap()
            .remove(0);
        let rustql_sql::Statement::Select(mut sel) = stmt else {
            panic!("{sql}");
        };
        let rustql_sql::SelectItem::Expr { expr, .. } = sel.items.remove(0) else {
            panic!("{sql}");
        };
        expr
    }

    #[test]
    fn control_flow_evaluates_lazily() {
        let cases = [
            ("IF(1, 2, 3)", Value::Int(2)),
            ("IF(NULL, 2, 3)", Value::Int(3)),
            ("IFNULL(NULL, 'b')", Value::Text("b".into())),
            ("NULLIF(2, 2)", Value::Null),
            ("COALESCE(NULL, NULL, 4)", Value::Int(4)),
            ("ISNULL(NULL)", Value::Int(1)),
            ("CASE WHEN 0 THEN 1 WHEN 2 THEN 3 END", Value::Int(3)),
            ("CASE WHEN 0 THEN 1 END", Value::Null),
            (
                "CASE 2 WHEN 1 THEN 'a' WHEN 2 THEN 'b' ELSE 'c' END",
                txt_v("b"),
            ),
            ("CASE NULL WHEN NULL THEN 1 ELSE 2 END", Value::Int(2)),
            // The branch not taken would overflow.
            ("IF(0, 9223372036854775807 + 1, 5)", Value::Int(5)),
            ("COALESCE(1, 9223372036854775807 + 1)", Value::Int(1)),
            (
                "CASE WHEN 1 THEN 1 ELSE 9223372036854775807 + 1 END",
                Value::Int(1),
            ),
            // Without a plan there is no result type: values as they come.
            ("IF(1, 1, 'x')", Value::Int(1)),
        ];
        for (sql, want) in cases {
            assert_eq!(ev(&parsed(sql)).unwrap(), want, "{sql}");
        }
        assert_eq!(
            code(ev(&parsed("NULLIF(1, 9223372036854775807 + 1)"))),
            1690
        );
        assert_eq!(code(ev(&parsed("IFNULL(1)"))), 1582);
        assert_eq!(
            check_columns(&parsed("IF(1, 2)"), &scope(), "field list")
                .unwrap_err()
                .to_string(),
            "ERROR 1582: Incorrect parameter count in the call to native function 'IF'"
        );
        assert_eq!(
            check_columns(&parsed("CASE WHEN zz THEN 1 END"), &scope(), "field list")
                .unwrap_err()
                .to_string(),
            "ERROR 1054: Unknown column 'zz' in 'field list'"
        );
        // A typed node converts its values.
        let typed = crate::functions::typed(parsed("IF(1, 1, 'x')"), &rustql_sql::DataType::Text);
        assert_eq!(ev(&typed).unwrap(), txt_v("1"));
        assert_eq!(
            special_form_unsupported(&parsed("CASE WHEN 1 THEN 2 END")).code(),
            1105
        );
    }

    fn txt_v(s: &str) -> Value {
        Value::Text(s.to_string())
    }

    #[test]
    fn special_forms_are_1305_until_implemented() {
        for (sql, name) in [
            ("DATE_ADD(1, INTERVAL 1 DAY)", "DATE_ADD"),
            ("EXTRACT(DAY FROM 1)", "EXTRACT"),
        ] {
            let stmt = rustql_sql::parse(&format!("SELECT {sql}"))
                .unwrap()
                .remove(0);
            let rustql_sql::Statement::Select(mut sel) = stmt else {
                panic!("{sql}");
            };
            let rustql_sql::SelectItem::Expr { expr, .. } = sel.items.remove(0) else {
                panic!("{sql}");
            };
            let want = format!("ERROR 1305: FUNCTION {name} does not exist");
            assert_eq!(ev(&expr).unwrap_err().to_string(), want, "{sql}");
            assert_eq!(
                check_columns(&expr, &scope(), "field list")
                    .unwrap_err()
                    .to_string(),
                want,
                "{sql}"
            );
        }
        let iv = Expr::Interval {
            value: Box::new(int(1)),
            unit: rustql_sql::ast::IntervalUnit::Day,
        };
        assert_eq!(
            ev(&iv).unwrap_err().to_string(),
            "ERROR 1305: FUNCTION INTERVAL does not exist"
        );
    }
}
