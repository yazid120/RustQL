//! Date and time functions, `INTERVAL` arithmetic and `EXTRACT`.
//!
//! Every current-time function reads the statement's instant (`FnCtx.now`,
//! UTC), so they agree with each other on every row. Date arguments are
//! read in the relaxed forms (`convert::read_relaxed`); one that can't be
//! read gives NULL.
//!
//! A date shift (`d + INTERVAL n unit`, `INTERVAL n unit + d`,
//! `d - INTERVAL n unit`, `DATE_ADD`/`DATE_SUB`/`ADDDATE`/`SUBDATE` with an
//! `INTERVAL`) is recognized in the tree (`shift_of`), since a value can't
//! carry a unit; anywhere else an `INTERVAL` is ERROR 1064
//! (`check_interval_use`).

use std::collections::HashSet;

use rustql_sql::{BinaryOp, DataType, Expr, IntervalUnit, Literal};

use super::convert::read_relaxed;
use super::{FnCtx, FnDef, to_f64, to_i64, to_text};
use crate::error::{Error, Result};
use crate::value::{Value, civil_from_days, days_from_civil, days_in_month};

const SECS_PER_DAY: i64 = 86_400;

const DAY_NAMES: [&str; 7] = [
    "Sunday",
    "Monday",
    "Tuesday",
    "Wednesday",
    "Thursday",
    "Friday",
    "Saturday",
];

const MONTH_NAMES: [&str; 12] = [
    "January",
    "February",
    "March",
    "April",
    "May",
    "June",
    "July",
    "August",
    "September",
    "October",
    "November",
    "December",
];

// ------------------------------------------------------------------ moments

/// A date and time broken into its parts.
#[derive(Debug, Clone, Copy)]
struct Parts {
    days: i64,
    year: i64,
    month: i64,
    day: i64,
    hour: i64,
    minute: i64,
    second: i64,
}

impl Parts {
    fn of(days: i64, secs: i64) -> Parts {
        let (year, month, day) = civil_from_days(days);
        Parts {
            days,
            year,
            month,
            day,
            hour: secs / 3600,
            minute: secs % 3600 / 60,
            second: secs % 60,
        }
    }

    /// 0 for Sunday.
    fn weekday_from_sunday(&self) -> i64 {
        (self.days + 4).rem_euclid(7)
    }

    /// 1 for Sunday.
    fn day_of_week(&self) -> i64 {
        self.weekday_from_sunday() + 1
    }

    /// 0 for Monday.
    fn weekday(&self) -> i64 {
        (self.weekday_from_sunday() + 6) % 7
    }

    fn day_name(&self) -> &'static str {
        DAY_NAMES[self.weekday_from_sunday() as usize]
    }

    fn month_name(&self) -> &'static str {
        MONTH_NAMES[(self.month - 1) as usize]
    }

    /// 1 for January 1st.
    fn day_of_year(&self) -> i64 {
        self.days - days_from_civil(self.year, 1, 1) + 1
    }

    /// `WEEK(d)` in MySQL's default mode 0: weeks start on Sunday, and the
    /// days before the year's first Sunday are week 0.
    fn week(&self) -> i64 {
        let jan1 = days_from_civil(self.year, 1, 1);
        let first_sunday = (7 - (jan1 + 4).rem_euclid(7)) % 7;
        let yday = self.days - jan1;
        if yday < first_sunday {
            0
        } else {
            (yday - first_sunday) / 7 + 1
        }
    }
}

/// `v` in the relaxed reading (`convert::read_relaxed`): `None` when it
/// can't be read or falls outside the years 1000 to 9999, so the
/// arithmetic on what it gives can't overflow.
fn read(v: &Value) -> Option<(i64, i64, bool)> {
    read_relaxed(v).filter(|&(days, _, _)| in_range(days))
}

/// `v`'s parts in the relaxed reading; `None` when it can't be read.
fn parts(v: &Value) -> Option<Parts> {
    let (days, secs, _) = read(v)?;
    Some(Parts::of(days, secs))
}

/// The seconds since the epoch `v` means; `None` when it can't be read.
fn epoch_secs(v: &Value) -> Option<i64> {
    let (days, secs, _) = read(v)?;
    Some(days * SECS_PER_DAY + secs)
}

/// Whether day `days` is in the years `DATE` and `DATETIME` hold (checked
/// on a rough bound first, so the calendar arithmetic can't overflow).
fn in_range(days: i64) -> bool {
    (-400_000..=3_000_000).contains(&days) && (1000..=9999).contains(&civil_from_days(days).0)
}

fn date_value(days: i64) -> Value {
    match i32::try_from(days) {
        Ok(d) if in_range(days) => Value::Date(d),
        _ => Value::Null,
    }
}

fn datetime_value(secs: i64) -> Value {
    if in_range(secs.div_euclid(SECS_PER_DAY)) {
        Value::DateTime(secs)
    } else {
        Value::Null
    }
}

// ------------------------------------------------------------------ shifts

/// A date shift found in the tree: `base` moved by `amount` `unit`s
/// (backward when `subtract`).
pub(crate) struct Shift<'e> {
    pub base: &'e Expr,
    pub amount: &'e Expr,
    pub unit: IntervalUnit,
    pub subtract: bool,
    /// The `INTERVAL` node, if there is one (`ADDDATE(d, n)` has none).
    interval: Option<&'e Expr>,
}

/// The functions that shift a date; `true` for those that subtract.
fn shift_function(name: &str) -> Option<bool> {
    ["DATE_ADD", "ADDDATE", "DATE_SUB", "SUBDATE"]
        .iter()
        .position(|n| n.eq_ignore_ascii_case(name))
        .map(|i| i >= 2)
}

/// The shift `e` is, if it is one: `base ± INTERVAL`, `INTERVAL + base`,
/// or a shift function with an `INTERVAL` argument.
pub(crate) fn shift_of(e: &Expr) -> Option<Shift<'_>> {
    fn interval(x: &Expr) -> Option<(&Expr, IntervalUnit)> {
        match x {
            Expr::Interval { value, unit } => Some((value, *unit)),
            _ => None,
        }
    }
    let (base, iv, subtract) = match e {
        Expr::Binary {
            op: op @ (BinaryOp::Add | BinaryOp::Sub),
            left,
            right,
        } => match (interval(left), interval(right)) {
            (None, Some(_)) => (&**left, &**right, matches!(op, BinaryOp::Sub)),
            (Some(_), None) if matches!(op, BinaryOp::Add) => (&**right, &**left, false),
            _ => return None,
        },
        Expr::Function { name, args } => match (shift_function(name), args.as_slice()) {
            (Some(subtract), [base, iv]) if interval(iv).is_some() => (base, iv, subtract),
            _ => return None,
        },
        _ => return None,
    };
    let (amount, unit) = interval(iv)?;
    Some(Shift {
        base,
        amount,
        unit,
        subtract,
        interval: Some(iv),
    })
}

/// ERROR 1064 for an `INTERVAL` where it can't stand.
pub(crate) fn misplaced(e: &Expr) -> Error {
    syntax_error_near(&e.to_string())
}

fn syntax_error_near(text: &str) -> Error {
    Error::sql(
        1064,
        format!(
            "You have an error in your SQL syntax; check the manual that corresponds to your \
             RustQL server version for the right syntax to use near '{text}'"
        ),
    )
}

/// ERROR 1064 for an `INTERVAL` in `e` that is not part of a date shift (an
/// argument of another function, an operand of anything but `+`/`-`, both
/// operands of a `+`), and for `DATE_ADD`/`DATE_SUB` without one.
pub(crate) fn check_interval_use(e: &Expr) -> Result<()> {
    let mut allowed: HashSet<*const Expr> = HashSet::new();
    let mut found = None;
    crate::query::subquery::walk(e, &mut |x| {
        if found.is_some() {
            return;
        }
        if let Some(iv) = shift_of(x).and_then(|s| s.interval) {
            allowed.insert(iv);
        }
        match x {
            Expr::Interval { .. } if !allowed.contains(&std::ptr::from_ref(x)) => found = Some(x),
            Expr::Function { name, args }
                if args.len() == 2
                    && (name.eq_ignore_ascii_case("DATE_ADD")
                        || name.eq_ignore_ascii_case("DATE_SUB"))
                    && !matches!(args[1], Expr::Interval { .. }) =>
            {
                found = Some(&args[1]);
            }
            _ => {}
        }
    });
    found.map_or(Ok(()), |x| Err(misplaced(x)))
}

fn is_time_unit(unit: IntervalUnit) -> bool {
    matches!(
        unit,
        IntervalUnit::Second | IntervalUnit::Minute | IntervalUnit::Hour
    )
}

/// The value of `base` moved by `amount` `unit`s (backward when
/// `subtract`):
/// - `MONTH`/`QUARTER`/`YEAR` keep the day, clamped to the target month's
///   last day;
/// - a `Date` moved by a time unit becomes a `DateTime`; text or a number
///   gives text, a date or a date and time as it was written;
/// - NULL when either is NULL, `base` can't be read, or the result falls
///   outside the years 1000 to 9999.
pub(crate) fn shift(
    base: &Value,
    amount: &Value,
    unit: IntervalUnit,
    subtract: bool,
) -> Result<Value> {
    if matches!(base, Value::Null) {
        return Ok(Value::Null);
    }
    let Some(n) = to_i64(amount)? else {
        return Ok(Value::Null);
    };
    let Some((days, secs, timed)) = read(base) else {
        return Ok(Value::Null);
    };
    let n = if subtract { n.checked_neg() } else { Some(n) };
    let moved = n.and_then(|n| shifted(days, secs, n, unit));
    let v = match moved {
        Some((days, _)) if !in_range(days) => Value::Null,
        None => Value::Null,
        Some((days, secs)) if timed || is_time_unit(unit) => {
            datetime_value(days * SECS_PER_DAY + secs)
        }
        Some((days, _)) => date_value(days),
    };
    Ok(match (base, v) {
        (Value::Date(_) | Value::DateTime(_), v) | (_, v @ Value::Null) => v,
        (_, v) => Value::Text(v.to_string()),
    })
}

/// Day `days` at second `secs` moved by `n` `unit`s; `None` on overflow.
fn shifted(days: i64, secs: i64, n: i64, unit: IntervalUnit) -> Option<(i64, i64)> {
    let by_secs = |k: i64| {
        let total = (days * SECS_PER_DAY + secs).checked_add(n.checked_mul(k)?)?;
        Some((
            total.div_euclid(SECS_PER_DAY),
            total.rem_euclid(SECS_PER_DAY),
        ))
    };
    let by_months = |k: i64| {
        let (y, m, d) = civil_from_days(days);
        let months = (y * 12 + m - 1).checked_add(n.checked_mul(k)?)?;
        let (y, m) = (months.div_euclid(12), months.rem_euclid(12) + 1);
        // Far outside the range: no calendar arithmetic needed.
        if !(0..=10_000).contains(&y) {
            return None;
        }
        Some((days_from_civil(y, m, d.min(days_in_month(y, m))), secs))
    };
    match unit {
        IntervalUnit::Second => by_secs(1),
        IntervalUnit::Minute => by_secs(60),
        IntervalUnit::Hour => by_secs(3600),
        IntervalUnit::Day => Some((days.checked_add(n)?, secs)),
        IntervalUnit::Week => Some((days.checked_add(n.checked_mul(7)?)?, secs)),
        IntervalUnit::Month => by_months(1),
        IntervalUnit::Quarter => by_months(3),
        IntervalUnit::Year => by_months(12),
    }
}

/// The type of a shift of a `base` of type `ty` (`None`: the NULL literal)
/// by `unit`: a `Date` stays a `Date` unless moved by a time unit, a
/// `DateTime` stays one, anything else gives text.
fn shifted_type(ty: Option<&DataType>, unit: IntervalUnit) -> DataType {
    match ty {
        Some(DataType::Date) if !is_time_unit(unit) => DataType::Date,
        Some(DataType::Date | DataType::DateTime) | None => DataType::DateTime,
        Some(_) => DataType::Varchar(19),
    }
}

/// The type of `e` when the date functions decide it from more than the
/// types of its arguments: a date shift (its unit), or `STR_TO_DATE` with a
/// constant format (whether it reads a time). `part` gives an expression's
/// type and whether it is the NULL literal.
pub(crate) fn special_type(
    e: &Expr,
    part: &dyn Fn(&Expr) -> (Option<DataType>, bool),
) -> Option<Option<DataType>> {
    if let Some(s) = shift_of(e) {
        return Some(match part(s.base) {
            (None, false) => None,
            (ty, _) => Some(shifted_type(ty.as_ref(), s.unit)),
        });
    }
    match e {
        Expr::Function { name, args } if name.eq_ignore_ascii_case("STR_TO_DATE") => {
            match args.as_slice() {
                [_, Expr::Literal(Literal::Str(fmt))] => Some(Some(if format_has_time(fmt) {
                    DataType::DateTime
                } else {
                    DataType::Date
                })),
                _ => None,
            }
        }
        _ => None,
    }
}

// ------------------------------------------------------------------ EXTRACT

/// `EXTRACT(unit FROM v)`: NULL when `v` can't be read. `WEEK` is
/// `WEEK(v)` in mode 0.
pub(crate) fn extract(unit: IntervalUnit, v: &Value) -> Value {
    let Some(p) = parts(v) else {
        return Value::Null;
    };
    Value::Int(match unit {
        IntervalUnit::Second => p.second,
        IntervalUnit::Minute => p.minute,
        IntervalUnit::Hour => p.hour,
        IntervalUnit::Day => p.day,
        IntervalUnit::Week => p.week(),
        IntervalUnit::Month => p.month,
        IntervalUnit::Quarter => (p.month - 1) / 3 + 1,
        IntervalUnit::Year => p.year,
    })
}

// ------------------------------------------------------------------ the table

fn big_int(_: &[Option<DataType>]) -> Option<DataType> {
    Some(DataType::BigInt)
}

fn date(_: &[Option<DataType>]) -> Option<DataType> {
    Some(DataType::Date)
}

fn datetime(_: &[Option<DataType>]) -> Option<DataType> {
    Some(DataType::DateTime)
}

fn name_type(_: &[Option<DataType>]) -> Option<DataType> {
    Some(DataType::Varchar(9))
}

fn text(_: &[Option<DataType>]) -> Option<DataType> {
    Some(DataType::Text)
}

fn unknown(_: &[Option<DataType>]) -> Option<DataType> {
    None
}

/// `ADDDATE(d, n)`: a shift by days (with an `INTERVAL`, `special_type`
/// decides).
fn add_days_type(tys: &[Option<DataType>]) -> Option<DataType> {
    Some(shifted_type(tys.first()?.as_ref(), IntervalUnit::Day))
}

fn from_unixtime_type(tys: &[Option<DataType>]) -> Option<DataType> {
    Some(if tys.len() == 2 {
        DataType::Text
    } else {
        DataType::DateTime
    })
}

/// An entry of the table.
const fn def(
    name: &'static str,
    aliases: &'static [&'static str],
    min_args: usize,
    max_args: usize,
    ret: fn(&[Option<DataType>]) -> Option<DataType>,
    call: fn(&[Value], &FnCtx) -> Result<Value>,
) -> FnDef {
    FnDef {
        name,
        aliases,
        min_args,
        max_args: Some(max_args),
        ret,
        call,
    }
}

pub(super) const FUNCTIONS: &[FnDef] = &[
    def(
        "NOW",
        &["CURRENT_TIMESTAMP", "LOCALTIME", "LOCALTIMESTAMP"],
        0,
        0,
        datetime,
        now,
    ),
    def("UTC_TIMESTAMP", &[], 0, 0, datetime, now),
    def("CURDATE", &["CURRENT_DATE"], 0, 0, date, curdate),
    def("UTC_DATE", &[], 0, 0, date, curdate),
    def("DATE", &[], 1, 1, date, date_of),
    def("YEAR", &[], 1, 1, big_int, |a, _| part(a, |p| p.year)),
    def("MONTH", &[], 1, 1, big_int, |a, _| part(a, |p| p.month)),
    def("DAY", &["DAYOFMONTH"], 1, 1, big_int, |a, _| {
        part(a, |p| p.day)
    }),
    def("HOUR", &[], 1, 1, big_int, |a, _| part(a, |p| p.hour)),
    def("MINUTE", &[], 1, 1, big_int, |a, _| part(a, |p| p.minute)),
    def("SECOND", &[], 1, 1, big_int, |a, _| part(a, |p| p.second)),
    def("DAYOFWEEK", &[], 1, 1, big_int, |a, _| {
        part(a, Parts::day_of_week)
    }),
    def("WEEKDAY", &[], 1, 1, big_int, |a, _| {
        part(a, Parts::weekday)
    }),
    def("DAYOFYEAR", &[], 1, 1, big_int, |a, _| {
        part(a, Parts::day_of_year)
    }),
    def("DAYNAME", &[], 1, 1, name_type, |a, _| {
        name(a, Parts::day_name)
    }),
    def("MONTHNAME", &[], 1, 1, name_type, |a, _| {
        name(a, Parts::month_name)
    }),
    def("LAST_DAY", &[], 1, 1, date, last_day),
    def("DATE_ADD", &[], 2, 2, unknown, needs_interval),
    def("DATE_SUB", &[], 2, 2, unknown, needs_interval),
    def("ADDDATE", &[], 2, 2, add_days_type, |a, _| {
        add_days(a, false)
    }),
    def("SUBDATE", &[], 2, 2, add_days_type, |a, _| {
        add_days(a, true)
    }),
    def("DATEDIFF", &[], 2, 2, big_int, datediff),
    def("TIMESTAMPDIFF", &[], 3, 3, big_int, timestampdiff),
    def("DATE_FORMAT", &[], 2, 2, text, date_format),
    def("STR_TO_DATE", &[], 2, 2, unknown, str_to_date),
    def("UNIX_TIMESTAMP", &[], 0, 1, big_int, unix_timestamp),
    def(
        "FROM_UNIXTIME",
        &[],
        1,
        2,
        from_unixtime_type,
        from_unixtime,
    ),
];

/// `ADDDATE(d, n)`/`SUBDATE(d, n)`: a shift by `n` days.
fn add_days(a: &[Value], subtract: bool) -> Result<Value> {
    shift(&a[0], &a[1], IntervalUnit::Day, subtract)
}

fn now(_: &[Value], ctx: &FnCtx) -> Result<Value> {
    Ok(Value::DateTime(ctx.now))
}

fn curdate(_: &[Value], ctx: &FnCtx) -> Result<Value> {
    Ok(date_value(ctx.now.div_euclid(SECS_PER_DAY)))
}

fn date_of(a: &[Value], _: &FnCtx) -> Result<Value> {
    Ok(parts(&a[0]).map_or(Value::Null, |p| date_value(p.days)))
}

/// A number from the parts of the argument.
fn part(a: &[Value], f: fn(&Parts) -> i64) -> Result<Value> {
    Ok(parts(&a[0]).map_or(Value::Null, |p| Value::Int(f(&p))))
}

/// A name from the parts of the argument.
fn name(a: &[Value], f: fn(&Parts) -> &'static str) -> Result<Value> {
    Ok(parts(&a[0]).map_or(Value::Null, |p| Value::Text(f(&p).to_string())))
}

fn last_day(a: &[Value], _: &FnCtx) -> Result<Value> {
    Ok(parts(&a[0]).map_or(Value::Null, |p| {
        date_value(days_from_civil(
            p.year,
            p.month,
            days_in_month(p.year, p.month),
        ))
    }))
}

/// `DATE_ADD`/`DATE_SUB` reached without an `INTERVAL` (a shift with one
/// is evaluated as a `Shift`).
fn needs_interval(a: &[Value], _: &FnCtx) -> Result<Value> {
    Err(syntax_error_near(&a[1].to_string()))
}

fn datediff(a: &[Value], _: &FnCtx) -> Result<Value> {
    Ok(match (parts(&a[0]), parts(&a[1])) {
        (Some(x), Some(y)) => Value::Int(x.days - y.days),
        _ => Value::Null,
    })
}

/// Whole `unit`s from `a` to `b`, truncated toward zero. Months (and
/// quarters and years) count a month only once `b`'s day and time reach
/// `a`'s.
fn timestampdiff(a: &[Value], _: &FnCtx) -> Result<Value> {
    let unit = match &a[0] {
        Value::Text(u) => IntervalUnit::from_name(u),
        _ => None,
    }
    .ok_or_else(|| Error::sql(1105, "Unknown error: TIMESTAMPDIFF without a unit"))?;
    let (Some(from), Some(to)) = (epoch_secs(&a[1]), epoch_secs(&a[2])) else {
        return Ok(Value::Null);
    };
    let secs = |k: i64| Value::Int((to - from) / k);
    let months = |k: i64| {
        let (lo, hi, sign) = if to >= from {
            (from, to, 1)
        } else {
            (to, from, -1)
        };
        let (l, h) = (
            Parts::of(lo.div_euclid(SECS_PER_DAY), lo.rem_euclid(SECS_PER_DAY)),
            Parts::of(hi.div_euclid(SECS_PER_DAY), hi.rem_euclid(SECS_PER_DAY)),
        );
        let mut n = (h.year * 12 + h.month) - (l.year * 12 + l.month);
        let rest = |p: &Parts| (p.day, p.hour, p.minute, p.second);
        if rest(&h) < rest(&l) {
            n -= 1;
        }
        Value::Int(sign * (n / k))
    };
    Ok(match unit {
        IntervalUnit::Second => secs(1),
        IntervalUnit::Minute => secs(60),
        IntervalUnit::Hour => secs(3600),
        IntervalUnit::Day => secs(SECS_PER_DAY),
        IntervalUnit::Week => secs(7 * SECS_PER_DAY),
        IntervalUnit::Month => months(1),
        IntervalUnit::Quarter => months(3),
        IntervalUnit::Year => months(12),
    })
}

fn unix_timestamp(a: &[Value], ctx: &FnCtx) -> Result<Value> {
    Ok(match a.first() {
        None => Value::Int(ctx.now),
        Some(v) => epoch_secs(v).map_or(Value::Null, |s| Value::Int(s.max(0))),
    })
}

fn from_unixtime(a: &[Value], ctx: &FnCtx) -> Result<Value> {
    let Some(n) = to_f64(&a[0])? else {
        return Ok(Value::Null);
    };
    // Up to the year 9999.
    if !(0.0..253_402_300_800.0).contains(&n) {
        return Ok(Value::Null);
    }
    let v = Value::DateTime(n.trunc() as i64);
    match a.get(1) {
        None => Ok(v),
        Some(fmt) => date_format(&[v, fmt.clone()], ctx),
    }
}

// ------------------------------------------------------------------ formats

/// The specifiers that read or print a time.
const TIME_SPECIFIERS: &[u8] = b"HkhIlisSpTrf";

/// Whether format `fmt` has a time specifier.
fn format_has_time(fmt: &str) -> bool {
    let b = fmt.as_bytes();
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'%' {
            if b.get(i + 1).is_some_and(|c| TIME_SPECIFIERS.contains(c)) {
                return true;
            }
            i += 2;
        } else {
            i += 1;
        }
    }
    false
}

/// `DATE_FORMAT(d, fmt)`: NULL when either is NULL or `d` can't be read.
fn date_format(a: &[Value], _: &FnCtx) -> Result<Value> {
    let (Some(p), Some(fmt)) = (parts(&a[0]), to_text(&a[1])) else {
        return Ok(Value::Null);
    };
    let mut out = String::new();
    let mut chars = fmt.chars();
    let h12 = (p.hour + 11) % 12 + 1;
    let ampm = if p.hour < 12 { "AM" } else { "PM" };
    while let Some(c) = chars.next() {
        if c != '%' {
            out.push(c);
            continue;
        }
        let Some(spec) = chars.next() else {
            out.push('%');
            break;
        };
        let piece = match spec {
            'Y' => format!("{:04}", p.year),
            'y' => format!("{:02}", p.year % 100),
            'm' => format!("{:02}", p.month),
            'c' => p.month.to_string(),
            'd' => format!("{:02}", p.day),
            'e' => p.day.to_string(),
            'H' => format!("{:02}", p.hour),
            'k' => p.hour.to_string(),
            'h' | 'I' => format!("{h12:02}"),
            'l' => h12.to_string(),
            'i' => format!("{:02}", p.minute),
            's' | 'S' => format!("{:02}", p.second),
            'p' => ampm.to_string(),
            'W' => p.day_name().to_string(),
            'a' => p.day_name()[..3].to_string(),
            'M' => p.month_name().to_string(),
            'b' => p.month_name()[..3].to_string(),
            'j' => format!("{:03}", p.day_of_year()),
            'w' => p.weekday_from_sunday().to_string(),
            'T' => format!("{:02}:{:02}:{:02}", p.hour, p.minute, p.second),
            'r' => format!("{h12:02}:{:02}:{:02} {ampm}", p.minute, p.second),
            'f' => "000000".to_string(),
            other => other.to_string(),
        };
        out.push_str(&piece);
    }
    Ok(Value::Text(out))
}

/// Up to `max` digits at the start of `s` (at least one), and the rest.
fn digits(s: &str, max: usize) -> Option<(i64, &str)> {
    let n = s.bytes().take(max).take_while(u8::is_ascii_digit).count();
    if n == 0 {
        return None;
    }
    Some((s[..n].parse().ok()?, &s[n..]))
}

/// The index of the name in `names` that `s` starts with (any case; the
/// first three letters when `short`), and the rest.
fn name_at<'s>(s: &'s str, names: &[&str], short: bool) -> Option<(usize, &'s str)> {
    names.iter().enumerate().find_map(|(i, n)| {
        let n = if short { &n[..3] } else { n };
        let head = s.get(..n.len())?;
        head.eq_ignore_ascii_case(n).then(|| (i, &s[n.len()..]))
    })
}

/// What `STR_TO_DATE` has read so far.
#[derive(Default)]
struct Read {
    year: Option<i64>,
    month: Option<i64>,
    day: Option<i64>,
    yday: Option<i64>,
    hour: i64,
    minute: i64,
    second: i64,
    /// `Some(true)` after `PM`.
    pm: Option<bool>,
}

/// Reads specifier `spec` at the start of `s` into `r`; the rest of `s`.
fn read_spec<'s>(spec: char, s: &'s str, r: &mut Read) -> Option<&'s str> {
    let num = |max: usize| digits(s, max);
    Some(match spec {
        'Y' => {
            let (v, rest) = num(4)?;
            r.year = Some(v);
            rest
        }
        'y' => {
            let (v, rest) = num(2)?;
            r.year = Some(if v < 70 { 2000 + v } else { 1900 + v });
            rest
        }
        'm' | 'c' => {
            let (v, rest) = num(2)?;
            r.month = Some(v);
            rest
        }
        'd' | 'e' => {
            let (v, rest) = num(2)?;
            r.day = Some(v);
            rest
        }
        'j' => {
            let (v, rest) = num(3)?;
            r.yday = Some(v);
            rest
        }
        'H' | 'k' | 'h' | 'I' | 'l' => {
            let (v, rest) = num(2)?;
            r.hour = v;
            rest
        }
        'i' => {
            let (v, rest) = num(2)?;
            r.minute = v;
            rest
        }
        's' | 'S' => {
            let (v, rest) = num(2)?;
            r.second = v;
            rest
        }
        'f' => num(6)?.1,
        'w' => num(1)?.1,
        'p' => {
            let (i, rest) = name_at(s, &["AM", "PM"], false)?;
            r.pm = Some(i == 1);
            rest
        }
        'M' | 'b' => {
            let (i, rest) = name_at(s, &MONTH_NAMES, spec == 'b')?;
            r.month = Some(i as i64 + 1);
            rest
        }
        'W' | 'a' => name_at(s, &DAY_NAMES, spec == 'a')?.1,
        'T' => {
            let rest = read_spec('H', s, r)?.strip_prefix(':')?;
            let rest = read_spec('i', rest, r)?.strip_prefix(':')?;
            read_spec('s', rest, r)?
        }
        'r' => {
            let rest = read_spec('T', s, r)?.trim_start();
            read_spec('p', rest, r)?
        }
        other => s.strip_prefix(other)?,
    })
}

/// `s` read by format `fmt`; `None` when it doesn't match or isn't a valid
/// date (a part missing, a day the month lacks...).
fn read_format(s: &str, fmt: &str) -> Option<Value> {
    let mut r = Read::default();
    let mut rest = s;
    let mut f = fmt.chars();
    while let Some(c) = f.next() {
        rest = match c {
            '%' => read_spec(f.next()?, rest, &mut r)?,
            c if c.is_whitespace() => rest.trim_start(),
            c => rest.strip_prefix(c)?,
        };
    }
    let year = r.year?;
    let days = match (r.month, r.day, r.yday) {
        (Some(m), Some(d), _) => {
            if !(1..=12).contains(&m) || d < 1 || d > days_in_month(year, m) {
                return None;
            }
            days_from_civil(year, m, d)
        }
        (None, None, Some(yd)) if (1..=366).contains(&yd) => {
            let days = days_from_civil(year, 1, 1) + yd - 1;
            (civil_from_days(days).0 == year).then_some(days)?
        }
        _ => return None,
    };
    let hour = match r.pm {
        Some(pm) if (1..=12).contains(&r.hour) => r.hour % 12 + if pm { 12 } else { 0 },
        Some(_) => return None,
        None => r.hour,
    };
    if hour > 23 || r.minute > 59 || r.second > 59 {
        return None;
    }
    Some(if format_has_time(fmt) {
        datetime_value(days * SECS_PER_DAY + hour * 3600 + r.minute * 60 + r.second)
    } else {
        date_value(days)
    })
}

/// `STR_TO_DATE(s, fmt)`: a `DateTime` when `fmt` reads a time, else a
/// `Date`; NULL when `s` doesn't match. Text after the match is ignored.
fn str_to_date(a: &[Value], _: &FnCtx) -> Result<Value> {
    let (Some(s), Some(fmt)) = (to_text(&a[0]), to_text(&a[1])) else {
        return Ok(Value::Null);
    };
    Ok(read_format(&s, &fmt).unwrap_or(Value::Null))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn d(s: &str) -> Value {
        Value::Text(s.to_string())
    }

    /// `shifted_type` (what the planner and the vectorized compiler report for
    /// a typed shift) agrees with the type of the value `shift` gives.
    #[test]
    fn shifted_type_matches_shift() {
        let units = [
            IntervalUnit::Second,
            IntervalUnit::Minute,
            IntervalUnit::Hour,
            IntervalUnit::Day,
            IntervalUnit::Week,
            IntervalUnit::Month,
            IntervalUnit::Quarter,
            IntervalUnit::Year,
        ];
        let bases = [
            (DataType::Date, Value::Date(19_000)),
            (DataType::DateTime, Value::DateTime(1_700_000_000)),
        ];
        for (ty, base) in &bases {
            for unit in units {
                for sub in [false, true] {
                    let v = shift(base, &Value::Int(1), unit, sub).unwrap();
                    let got = match &v {
                        Value::Date(_) => DataType::Date,
                        Value::DateTime(_) => DataType::DateTime,
                        other => panic!("{base:?} {unit:?}: {other:?}"),
                    };
                    assert_eq!(got, shifted_type(Some(ty), unit), "{base:?} {unit:?} {sub}");
                }
            }
        }
    }

    #[test]
    fn shifts() {
        let day = |s: &str| super::super::to_date_relaxed(&d(s));
        assert_eq!(
            shift(
                &day("2024-01-31"),
                &Value::Int(1),
                IntervalUnit::Month,
                false
            )
            .unwrap(),
            day("2024-02-29")
        );
        assert_eq!(
            shift(&d("2024-01-31"), &Value::Int(13), IntervalUnit::Month, true).unwrap(),
            d("2022-12-31")
        );
        assert_eq!(
            shift(
                &day("2024-03-01"),
                &Value::Int(-1),
                IntervalUnit::Second,
                false
            )
            .unwrap(),
            super::super::to_datetime_relaxed(&d("2024-02-29 23:59:59"))
        );
        assert_eq!(
            shift(
                &day("2024-03-01"),
                &Value::Int(i64::MAX),
                IntervalUnit::Year,
                false
            )
            .unwrap(),
            Value::Null
        );
        assert_eq!(
            shift(
                &day("2024-03-01"),
                &Value::Int(i64::MIN),
                IntervalUnit::Day,
                true
            )
            .unwrap(),
            Value::Null
        );
        assert_eq!(
            shift(&day("2024-03-01"), &Value::Null, IntervalUnit::Day, false).unwrap(),
            Value::Null
        );
    }

    /// Values far outside the years 1000 to 9999 (as no SQL stores, but a
    /// value can hold): NULL from every function, never an overflow.
    #[test]
    fn extreme_values_are_null() {
        let ctx = FnCtx::new();
        let unit = |u: &str| Value::Text(u.to_string());
        for (lo, hi) in [
            (Value::DateTime(i64::MIN), Value::DateTime(i64::MAX)),
            (Value::DateTime(i64::MAX), Value::DateTime(i64::MIN)),
            (Value::DateTime(0), Value::DateTime(i64::MAX)),
        ] {
            for u in ["second", "week", "month", "year"] {
                assert_eq!(
                    timestampdiff(&[unit(u), lo.clone(), hi.clone()], &ctx).unwrap(),
                    Value::Null,
                    "{u} {lo:?} {hi:?}"
                );
            }
        }
        for v in [Value::DateTime(i64::MAX), Value::DateTime(i64::MIN)] {
            assert_eq!(
                unix_timestamp(std::slice::from_ref(&v), &ctx).unwrap(),
                Value::Null
            );
            assert_eq!(extract(IntervalUnit::Year, &v), Value::Null);
            assert_eq!(extract(IntervalUnit::Week, &v), Value::Null);
            assert_eq!(
                datediff(&[v.clone(), Value::Date(0)], &ctx).unwrap(),
                Value::Null
            );
            assert_eq!(
                date_format(&[v.clone(), unit("%Y %j %W")], &ctx).unwrap(),
                Value::Null
            );
            for u in [IntervalUnit::Second, IntervalUnit::Day, IntervalUnit::Month] {
                for n in [1, -1, i64::MAX, i64::MIN] {
                    assert_eq!(
                        shift(&v, &Value::Int(n), u, false).unwrap(),
                        Value::Null,
                        "{v:?} {n} {u:?}"
                    );
                }
            }
        }
        // Huge amounts on a timed base.
        for base in [
            super::super::to_datetime_relaxed(&d("2024-01-01 10:00:00")),
            d("2024-01-01 10:00:00"),
        ] {
            for (n, u) in [
                (1_000_000_000_000_000, IntervalUnit::Day),
                (200_000_000_000_000, IntervalUnit::Week),
                (i64::MAX, IntervalUnit::Day),
                (i64::MIN, IntervalUnit::Week),
                (i64::MAX, IntervalUnit::Second),
                (i64::MIN, IntervalUnit::Hour),
                (i64::MAX, IntervalUnit::Minute),
                (i64::MAX, IntervalUnit::Year),
            ] {
                for subtract in [false, true] {
                    assert_eq!(
                        shift(&base, &Value::Int(n), u, subtract).unwrap(),
                        Value::Null,
                        "{base:?} {n} {u:?} {subtract}"
                    );
                }
            }
        }
        assert_eq!(
            from_unixtime(&[Value::Int(i64::MAX)], &ctx).unwrap(),
            Value::Null
        );
        assert_eq!(
            from_unixtime(&[Value::Int(i64::MIN)], &ctx).unwrap(),
            Value::Null
        );
    }

    #[test]
    fn weeks_in_mode_0() {
        let week = |s: &str| parts(&d(s)).unwrap().week();
        assert_eq!(week("2024-01-06"), 0);
        assert_eq!(week("2024-01-07"), 1);
        assert_eq!(week("2023-01-01"), 1);
        assert_eq!(week("2022-12-31"), 52);
    }

    #[test]
    fn formats_with_time() {
        assert!(format_has_time("%Y %H"));
        assert!(!format_has_time("%Y-%m-%d %%H"));
        assert!(!format_has_time("%"));
    }
}
