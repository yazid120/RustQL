//! Built-in functions: one table shared by both engines.
//!
//! Each function has one entry (`FnDef`): its name and aliases, its number
//! of arguments, a type rule (argument types to result type, at plan time)
//! and one implementation over single values. The binder resolves every
//! call against the table (`resolve`: 1305 for an unknown name, 1582 for a
//! wrong argument count); the row engine calls the implementation directly
//! and the vectorized engine loops it over a batch.
//!
//! A call's result type is decided when the plan is made, and every value
//! it gives is converted to that type (`convert`), so a result column has
//! one class of values. The planner records the type by wrapping the call
//! (or `CASE`) in a typed node (`typed`), which evaluation reads; a call
//! evaluated without one (outside a planned `SELECT`) keeps its values as
//! they come.
//!
//! Some functions evaluate only the arguments they need (`IF`, `IFNULL`,
//! `COALESCE`, and `CASE`): their `lazy` rule says, from the arguments
//! evaluated so far, which one to evaluate next or what the result is.

mod control;
mod convert;
mod datetime;
mod numeric;
mod string;

use std::cell::RefCell;
use std::collections::HashMap;
use std::rc::Rc;

use rustql_sql::{DataType, Expr, Literal};

use crate::coltype::{Outside, expr_type_in};
use crate::error::{Error, Result};
use crate::eval::{no_such_function, numeric};
use crate::query::aggregate::map_expr;
use crate::query::bind::BoundTable;
use crate::value::{Value, parse_date, parse_datetime};

/// One built-in function.
pub(crate) struct FnDef {
    /// The name, upper-cased.
    pub name: &'static str,
    /// Other names for it, upper-cased.
    pub aliases: &'static [&'static str],
    pub min_args: usize,
    /// `None`: any number from `min_args` on.
    pub max_args: Option<usize>,
    /// The result type from the argument types (`None` for a NULL or an
    /// unknown type); `None` when it is not known.
    pub ret: fn(&[Option<DataType>]) -> Option<DataType>,
    /// The result from the argument values.
    pub call: fn(&[Value], &FnCtx) -> Result<Value>,
}

impl std::fmt::Debug for FnDef {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.name)
    }
}

pub(crate) use numeric::Rand;

/// What a function call may read besides its arguments: the state of one
/// statement. It is made when the statement starts (`begin_statement`) and
/// shared by every call in it, whichever engine evaluates it, so `RAND`'s
/// generator goes on from row to row and `now` is one instant.
pub(crate) struct FnCtx {
    /// The statement's instant: epoch seconds, UTC. Every current-time
    /// function reads it.
    pub now: i64,
    /// `RAND()`'s generator, started on first use.
    pub rand: RefCell<Option<Rand>>,
    /// The generator of each constant seed `RAND(seed)` has used.
    pub seeded: RefCell<HashMap<i64, Rand>>,
}

impl FnCtx {
    /// The context of a statement starting now.
    pub(crate) fn new() -> FnCtx {
        FnCtx::at(clock())
    }

    /// The context of a statement whose instant is `now`.
    fn at(now: i64) -> FnCtx {
        FnCtx {
            now,
            rand: RefCell::new(None),
            seeded: RefCell::new(HashMap::new()),
        }
    }

    /// A context with no clock, for tests of single functions.
    #[cfg(test)]
    pub(crate) fn placeholder() -> FnCtx {
        FnCtx {
            now: 0,
            ..FnCtx::new()
        }
    }
}

thread_local! {
    /// The running statement's context on this thread.
    static STATEMENT: RefCell<Option<Rc<FnCtx>>> = const { RefCell::new(None) };
}

/// Ends the statement `begin_statement` started when dropped, restoring the
/// context of the one it interrupted, if any.
pub(crate) struct StatementScope {
    previous: Option<Rc<FnCtx>>,
}

impl Drop for StatementScope {
    fn drop(&mut self) {
        let previous = self.previous.take();
        STATEMENT.with(|s| *s.borrow_mut() = previous);
    }
}

/// The time now: epoch seconds, UTC.
fn clock() -> i64 {
    #[cfg(test)]
    if let Some(t) = FAKE_CLOCK.with(|c| {
        let t = c.get();
        c.set(t.map(|t| t + 1));
        t
    }) {
        return t;
    }
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| i64::try_from(d.as_secs()).unwrap_or(0))
}

#[cfg(test)]
thread_local! {
    /// Set by `advancing_clock`: the next value `clock` gives on this thread.
    static FAKE_CLOCK: std::cell::Cell<Option<i64>> = const { std::cell::Cell::new(None) };
}

/// Restores the real clock when dropped.
#[cfg(test)]
pub(crate) struct FakeClock;

#[cfg(test)]
impl Drop for FakeClock {
    fn drop(&mut self) {
        FAKE_CLOCK.with(|c| c.set(None));
    }
}

/// Makes `clock` on this thread give `start`, then one second more on each
/// read, until the returned guard is dropped.
#[cfg(test)]
pub(crate) fn advancing_clock(start: i64) -> FakeClock {
    FAKE_CLOCK.with(|c| c.set(Some(start)));
    FakeClock
}

/// Carries the fake clock of a thread to the worker thread a statement
/// runs on (`Session::on_worker`) and back.
#[cfg(test)]
pub(crate) struct ClockHandoff(std::sync::Mutex<Option<i64>>);

#[cfg(test)]
impl ClockHandoff {
    /// The calling thread's fake clock.
    pub(crate) fn from_caller() -> ClockHandoff {
        ClockHandoff(std::sync::Mutex::new(FAKE_CLOCK.with(std::cell::Cell::get)))
    }

    /// Installs it on the worker thread.
    pub(crate) fn enter(&self) {
        let t = *self
            .0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        FAKE_CLOCK.with(|c| c.set(t));
    }

    /// Takes the worker thread's clock back.
    pub(crate) fn leave(&self) {
        *self
            .0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) =
            FAKE_CLOCK.with(std::cell::Cell::get);
    }

    /// Gives the calling thread the clock as the worker left it.
    pub(crate) fn back_to_caller(self) {
        let t = self
            .0
            .into_inner()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        FAKE_CLOCK.with(|c| c.set(t));
    }
}

/// The value the fake clock gives next.
#[cfg(test)]
pub(crate) fn peek_clock() -> i64 {
    FAKE_CLOCK.with(std::cell::Cell::get).unwrap_or(0)
}

/// Starts a statement on this thread: its calls share one `FnCtx` until the
/// returned scope is dropped. The clock is read here, before the statement
/// is planned; a statement started inside another (while its scope is
/// live) keeps the outer one's instant.
pub(crate) fn begin_statement() -> StatementScope {
    begin_with(clock)
}

/// `begin_statement`, reading the clock with `clock` when no statement is
/// running.
fn begin_with(clock: impl FnOnce() -> i64) -> StatementScope {
    let previous = STATEMENT.with(|s| {
        let mut s = s.borrow_mut();
        let now = s.as_ref().map_or_else(clock, |outer| outer.now);
        s.replace(Rc::new(FnCtx::at(now)))
    });
    StatementScope { previous }
}

/// Runs `f` with the running statement's context (a fresh one outside any
/// statement, as in a unit test of the evaluator).
pub(crate) fn with_ctx<R>(f: impl FnOnce(&FnCtx) -> R) -> R {
    let ctx = STATEMENT.with(|s| s.borrow().clone());
    match ctx {
        Some(ctx) => f(&ctx),
        None => f(&FnCtx::new()),
    }
}

/// Every function family's entries.
const FAMILIES: &[&[FnDef]] = &[
    control::FUNCTIONS,
    numeric::FUNCTIONS,
    string::FUNCTIONS,
    datetime::FUNCTIONS,
];

/// The function named `name` (any case), by its name or an alias.
pub(crate) fn lookup(name: &str) -> Option<&'static FnDef> {
    FAMILIES.iter().flat_map(|f| f.iter()).find(|d| {
        d.name.eq_ignore_ascii_case(name) || d.aliases.iter().any(|a| a.eq_ignore_ascii_case(name))
    })
}

/// `name` as the function table spells it, so calls written in another case
/// or by an alias compare equal; a name that is no function stays as written.
pub(crate) fn canonical_name(name: &str) -> String {
    lookup(name).map_or_else(|| name.to_string(), |d| d.name.to_string())
}

/// Whether `e` has no column, outer reference, subquery or aggregate: it
/// has one value in the whole statement.
pub(crate) fn is_constant(e: &Expr) -> bool {
    let mut constant = true;
    crate::query::subquery::walk(e, &mut |x| {
        constant &= !matches!(
            x,
            Expr::Column { .. }
                | Expr::Aggregate { .. }
                | Expr::Subquery(_)
                | Expr::Exists { .. }
                | Expr::InSubquery { .. }
                | Expr::Quantified { .. }
        );
    });
    constant
}

/// The implementation a call of `def` with argument expressions `args`
/// runs: `RAND` with a seed that varies per row starts afresh from each
/// row's seed (`numeric::RAND_PER_ROW`); every other call is `def` itself.
pub(crate) fn bind_call(def: &'static FnDef, args: &[Expr]) -> &'static FnDef {
    match args {
        [seed] if def.name == "RAND" && !is_constant(seed) => &numeric::RAND_PER_ROW,
        _ => def,
    }
}

/// ERROR 1582 unless `n` arguments suit `def`; `written` is the name as the
/// call spells it.
pub(crate) fn check_arity(def: &FnDef, written: &str, n: usize) -> Result<()> {
    if n < def.min_args || def.max_args.is_some_and(|max| n > max) {
        return Err(Error::sql(
            1582,
            format!(
                "Incorrect parameter count in the call to native function '{}'",
                written.to_ascii_uppercase()
            ),
        ));
    }
    Ok(())
}

/// The function a call of `name` with `n` arguments calls: 1305 for an
/// unknown name, 1582 for a wrong count.
pub(crate) fn resolve(name: &str, n: usize) -> Result<&'static FnDef> {
    let def = lookup(name).ok_or_else(|| no_such_function(name))?;
    check_arity(def, name, n)?;
    Ok(def)
}

/// What a lazy function or `CASE` does next for one row.
pub(crate) enum Step {
    /// Evaluate argument `i`.
    Eval(usize),
    /// The result.
    Done(Value),
}

/// The rule of a function that evaluates only the arguments it needs:
/// from the values of the arguments evaluated so far (`None`: not
/// evaluated), the next step. `None` for a function that needs them all.
pub(crate) type Lazy = fn(&[Option<Value>]) -> Step;

/// `def`'s lazy rule, if it has one.
pub(crate) fn lazy(def: &FnDef) -> Option<Lazy> {
    control::lazy(def.name)
}

pub(crate) use control::case_step;
#[allow(unused_imports)] // Tests use the relaxed readings.
pub(crate) use convert::{cast, to_date_relaxed, to_datetime_relaxed, to_f64, to_i64, to_text};
pub(crate) use datetime::{check_interval_use, extract, misplaced, shift, shift_of, special_type};
pub(crate) use string::trim_values;

/// What a type is, for type aggregation.
enum Kind {
    Integer,
    Double,
    Temporal,
    Text,
}

fn kind(ty: &DataType) -> Kind {
    match ty {
        DataType::TinyInt | DataType::Boolean | DataType::Int | DataType::BigInt => Kind::Integer,
        DataType::Double => Kind::Double,
        DataType::Date | DataType::DateTime => Kind::Temporal,
        DataType::Varchar(_) | DataType::Text => Kind::Text,
    }
}

/// The characters a value of type `ty` takes as text (`Text` has none).
pub(crate) fn display_width(ty: &DataType) -> Option<u32> {
    match ty {
        DataType::TinyInt | DataType::Boolean | DataType::Int | DataType::BigInt => Some(20),
        DataType::Double => Some(22),
        DataType::Date => Some(10),
        DataType::DateTime => Some(19),
        DataType::Varchar(n) => Some(*n),
        DataType::Text => None,
    }
}

/// The one type of a result made of values of types `tys` (the branches of
/// `CASE`, the arguments of `COALESCE`...); a `None` entry (a NULL) takes no
/// part:
/// - all integer: `BigInt`; integer and `Double`: `Double`;
/// - one temporal type: that type; `Date` with `DateTime`: `DateTime`;
/// - any text, or temporal with number: `Text` if one is `Text`, else
///   `Varchar` as long as the longest entry as text (a number or a date
///   counts its display width);
/// - all `None`: `Varchar(0)`.
pub(crate) fn aggregate_types(tys: &[Option<DataType>]) -> Option<DataType> {
    let known: Vec<&DataType> = tys.iter().flatten().collect();
    let all = |f: fn(&Kind) -> bool| known.iter().all(|t| f(&kind(t)));
    if known.is_empty() {
        return Some(DataType::Varchar(0));
    }
    if all(|k| matches!(k, Kind::Integer)) {
        return Some(DataType::BigInt);
    }
    if all(|k| matches!(k, Kind::Integer | Kind::Double)) {
        return Some(DataType::Double);
    }
    if all(|k| matches!(k, Kind::Temporal)) {
        return Some(if known.contains(&&DataType::DateTime) {
            DataType::DateTime
        } else {
            DataType::Date
        });
    }
    if known.contains(&&DataType::Text) {
        return Some(DataType::Text);
    }
    let longest = known.iter().filter_map(|t| display_width(t)).max();
    Some(DataType::Varchar(longest.unwrap_or(0)))
}

/// The result type of calling `name` with arguments of types `args`, each
/// with whether it is a NULL literal: `None` for an unknown function or
/// count, or when an argument other than a NULL has no known type.
pub(crate) fn call_type(name: &str, args: &[(Option<DataType>, bool)]) -> Option<DataType> {
    let def = lookup(name)?;
    check_arity(def, name, args.len()).ok()?;
    let tys = known_types(args)?;
    (def.ret)(&tys)
}

/// The types of `args` for a type rule, or `None` when one that is not a
/// NULL literal has no known type (the result's type is then unknown too).
pub(crate) fn known_types(args: &[(Option<DataType>, bool)]) -> Option<Vec<Option<DataType>>> {
    args.iter()
        .map(|(ty, null)| match ty {
            Some(_) => Some(ty.clone()),
            None if *null => Some(None),
            None => None,
        })
        .collect()
}

/// The start of the name of a typed node, `\0typed:<type>(expr)`: `expr`
/// (a call or `CASE`) whose values are converted to `<type>`. It starts
/// with NUL, so no SQL can spell it.
const TYPED: &str = "\u{0}typed:";

fn type_code(ty: &DataType) -> String {
    match ty {
        DataType::TinyInt => "tinyint".into(),
        DataType::Boolean => "boolean".into(),
        DataType::Int => "int".into(),
        DataType::BigInt => "bigint".into(),
        DataType::Double => "double".into(),
        DataType::Varchar(n) => format!("varchar:{n}"),
        DataType::Text => "text".into(),
        DataType::Date => "date".into(),
        DataType::DateTime => "datetime".into(),
    }
}

fn parse_type_code(code: &str) -> Option<DataType> {
    Some(match code {
        "tinyint" => DataType::TinyInt,
        "boolean" => DataType::Boolean,
        "int" => DataType::Int,
        "bigint" => DataType::BigInt,
        "double" => DataType::Double,
        "text" => DataType::Text,
        "date" => DataType::Date,
        "datetime" => DataType::DateTime,
        other => DataType::Varchar(other.strip_prefix("varchar:")?.parse().ok()?),
    })
}

/// `e` with its values converted to `ty`.
pub(crate) fn typed(e: Expr, ty: &DataType) -> Expr {
    Expr::Function {
        name: format!("{TYPED}{}", type_code(ty)),
        args: vec![e],
    }
}

/// The expression a typed node wraps and its type, if `e` is one.
pub(crate) fn typed_parts(e: &Expr) -> Option<(&Expr, DataType)> {
    let Expr::Function { name, args } = e else {
        return None;
    };
    let ty = parse_type_code(name.strip_prefix(TYPED)?)?;
    match args.as_slice() {
        [inner] => Some((inner, ty)),
        _ => None,
    }
}

/// `e` without its typed nodes, as SQL text shows it.
pub(crate) fn untyped(e: &Expr) -> Expr {
    map_expr(e, &mut |x| {
        Ok(typed_parts(x).map(|(inner, _)| untyped(inner)))
    })
    .unwrap_or_else(|_| e.clone())
}

/// `e` with each call and `CASE` in it wrapped in a typed node of its
/// result type, where that is known (see the module docs). `tables` are
/// the FROM tables of `e`'s query level, `outside` what typing needs from
/// beyond it.
pub(crate) fn annotate(e: &Expr, tables: &[BoundTable], outside: &dyn Outside) -> Expr {
    let sub = |x: &Expr| annotate(x, tables, outside);
    map_expr(e, &mut |x| {
        let inner = match x {
            Expr::Function { .. } if typed_parts(x).is_some() => return Ok(Some(x.clone())),
            Expr::Function { name, args } => Expr::Function {
                name: name.clone(),
                args: args.iter().map(sub).collect(),
            },
            Expr::Case {
                operand,
                whens,
                else_,
            } => Expr::Case {
                operand: operand.as_deref().map(|o| Box::new(sub(o))),
                whens: whens.iter().map(|(w, t)| (sub(w), sub(t))).collect(),
                else_: else_.as_deref().map(|o| Box::new(sub(o))),
            },
            _ => return Ok(None),
        };
        Ok(Some(match expr_type_in(&inner, tables, outside).ty {
            Some(ty) => typed(inner, &ty),
            None => inner,
        }))
    })
    .unwrap_or_else(|_| e.clone())
}

/// Whether `e` is the literal NULL.
pub(crate) fn is_null_literal(e: &Expr) -> bool {
    matches!(e, Expr::Literal(Literal::Null))
}

const SECS_PER_DAY: i64 = 86_400;

/// `v` converted to type `ty`'s class of values: an integer type gives
/// `Int` (a double rounded half away from zero, saturating), `Double`
/// gives `Double`, text types give `Text` in the display form, `Date` and
/// `DateTime` give that value (text read in `YYYY-MM-DD[ HH:MM:SS]`, else
/// NULL). NULL stays NULL.
pub(crate) fn convert(v: Value, ty: &DataType) -> Value {
    match (kind(ty), v) {
        (_, Value::Null) => Value::Null,
        (Kind::Integer, Value::Text(s)) => convert(numeric(&Value::Text(s)), ty),
        (Kind::Integer, Value::Double(f)) => Value::Int(f.round() as i64),
        (Kind::Double, Value::Int(i)) => Value::Double(i as f64),
        (Kind::Double, Value::Text(s)) => convert(numeric(&Value::Text(s)), ty),
        (Kind::Text, v @ Value::Text(_)) => v,
        (Kind::Text, v) => to_text(&v).map_or(Value::Null, Value::Text),
        (Kind::Temporal, Value::Text(s)) => match ty {
            DataType::Date => parse_date(&s)
                .map(Value::Date)
                .or_else(|| {
                    let secs = parse_datetime(&s)?;
                    i32::try_from(secs.div_euclid(SECS_PER_DAY))
                        .ok()
                        .map(Value::Date)
                })
                .unwrap_or(Value::Null),
            _ => parse_datetime(&s).map_or(Value::Null, Value::DateTime),
        },
        (Kind::Temporal, Value::Date(d)) if *ty == DataType::DateTime => {
            Value::DateTime(i64::from(d) * SECS_PER_DAY)
        }
        (Kind::Temporal, Value::DateTime(s)) if *ty == DataType::Date => {
            i32::try_from(s.div_euclid(SECS_PER_DAY)).map_or(Value::Null, Value::Date)
        }
        (_, v) => v,
    }
}

/// `v` converted to `ty` when it is known.
pub(crate) fn convert_opt(v: Value, ty: Option<&DataType>) -> Value {
    match ty {
        Some(ty) => convert(v, ty),
        None => v,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rustql_sql::DataType::{
        BigInt, Boolean, Date, DateTime, Double, Int, Text, TinyInt, Varchar,
    };

    #[test]
    fn aggregate_types_rules() {
        let cases: [(&[Option<DataType>], Option<DataType>); 19] = [
            // `None` entries are skipped.
            (&[None, Some(Int)], Some(BigInt)),
            // All integer: BIGINT.
            (&[Some(TinyInt), Some(Boolean), Some(Int)], Some(BigInt)),
            (&[Some(BigInt)], Some(BigInt)),
            // Integer and DOUBLE: DOUBLE.
            (&[Some(Int), None, Some(Double)], Some(Double)),
            (&[Some(Double), Some(Double)], Some(Double)),
            // A single temporal type: that type.
            (&[Some(Date), None, Some(Date)], Some(Date)),
            (&[Some(DateTime)], Some(DateTime)),
            // DATE with DATETIME: DATETIME.
            (&[Some(Date), Some(DateTime)], Some(DateTime)),
            // Any text: VARCHAR as long as the longest entry as text (a
            // number or date by its display width), or TEXT.
            (&[Some(Varchar(3)), Some(Varchar(10))], Some(Varchar(10))),
            (&[Some(Int), Some(Varchar(2))], Some(Varchar(20))),
            (&[Some(Double), Some(Varchar(2))], Some(Varchar(22))),
            (&[Some(Varchar(3)), Some(Text)], Some(Text)),
            (&[Some(Date), Some(Varchar(4))], Some(Varchar(10))),
            (&[Some(DateTime), Some(Varchar(1))], Some(Varchar(19))),
            // Temporal mixed with number: VARCHAR.
            (&[Some(Date), Some(Int)], Some(Varchar(20))),
            (
                &[Some(DateTime), Some(Double), Some(Varchar(30))],
                Some(Varchar(30)),
            ),
            (&[Some(Int), Some(Text)], Some(Text)),
            // All `None`: VARCHAR(0).
            (&[None, None], Some(Varchar(0))),
            (&[], Some(Varchar(0))),
        ];
        for (tys, want) in cases {
            assert_eq!(aggregate_types(tys), want, "{tys:?}");
        }
    }

    #[test]
    fn nested_statement_keeps_the_outer_instant() {
        let current = || with_ctx(|c| c.now);
        let outer = begin_with(|| 5);
        assert_eq!(current(), 5);
        {
            let _inner = begin_with(|| 9);
            assert_eq!(current(), 5);
        }
        assert_eq!(current(), 5);
        drop(outer);
        let next = begin_with(|| 9);
        assert_eq!(current(), 9);
        drop(next);
    }

    #[test]
    fn lookup_is_case_insensitive() {
        for name in ["if", "IF", "IfNull", "coalesce", "NULLIF", "isnull"] {
            assert!(lookup(name).is_some(), "{name}");
        }
        assert_eq!(lookup("ifnull").map(|d| d.name), Some("IFNULL"));
        assert!(lookup("nosuch").is_none());
    }

    #[test]
    fn arity_is_1582_with_the_name_upper_cased() {
        let def = lookup("ifnull").unwrap();
        assert!(check_arity(def, "ifNull", 2).is_ok());
        assert_eq!(
            check_arity(def, "ifNull", 1).unwrap_err().to_string(),
            "ERROR 1582: Incorrect parameter count in the call to native function 'IFNULL'"
        );
        let coalesce = lookup("COALESCE").unwrap();
        assert!(check_arity(coalesce, "coalesce", 9).is_ok());
        assert!(check_arity(coalesce, "coalesce", 0).is_err());
        assert_eq!(
            resolve("foo", 1).err().map(|e| e.to_string()),
            Some("ERROR 1305: FUNCTION foo does not exist".to_string())
        );
    }

    #[test]
    fn typed_nodes_round_trip() {
        let e = Expr::Literal(Literal::Int(1));
        for ty in [
            TinyInt,
            Boolean,
            Int,
            BigInt,
            Double,
            Varchar(0),
            Varchar(20),
            Text,
            Date,
            DateTime,
        ] {
            let t = typed(e.clone(), &ty);
            assert_eq!(typed_parts(&t), Some((&e, ty.clone())));
            assert_eq!(untyped(&t), e);
        }
        assert_eq!(typed_parts(&e), None);
    }

    #[test]
    fn convert_to_a_class() {
        let t = |s: &str| Value::Text(s.to_string());
        assert_eq!(convert(Value::Int(2), &Varchar(20)), t("2"));
        assert_eq!(convert(Value::Double(2.5), &Text), t("2.5"));
        assert_eq!(convert(t("x"), &Varchar(1)), t("x"));
        assert_eq!(convert(Value::Int(2), &Double), Value::Double(2.0));
        assert_eq!(convert(Value::Double(2.5), &BigInt), Value::Int(3));
        assert_eq!(convert(Value::Double(-2.5), &Int), Value::Int(-3));
        assert_eq!(convert(t("12abc"), &BigInt), Value::Int(12));
        assert_eq!(convert(t("1.5"), &Double), Value::Double(1.5));
        assert_eq!(convert(Value::Null, &BigInt), Value::Null);
        let day = parse_date("2024-03-05").unwrap();
        assert_eq!(convert(t("2024-03-05"), &Date), Value::Date(day));
        assert_eq!(
            convert(Value::Date(day), &DateTime),
            Value::DateTime(i64::from(day) * 86_400)
        );
        assert_eq!(
            convert(Value::DateTime(i64::from(day) * 86_400 + 5), &Date),
            Value::Date(day)
        );
        assert_eq!(convert(t("junk"), &Date), Value::Null);
        assert_eq!(convert(Value::Date(day), &Text), t("2024-03-05"));
    }
}
