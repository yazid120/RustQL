//! Conversions between values: `CAST`/`CONVERT`, the implicit rules of
//! text, number and date, and the relaxed reading of dates the date
//! functions use.
//!
//! The strict `parse_date`/`parse_datetime` (comparisons, `INSERT`, index
//! keys) are not touched; the relaxed forms here are read only where a
//! conversion is asked for.

use rustql_sql::ast::CastType;

use crate::error::Result;
use crate::eval::{bigint_overflow, date_arith_error, numeric};
use crate::value::{Value, civil_from_days, days_from_civil, days_in_month};

const SECS_PER_DAY: i64 = 86_400;

/// `v` as text (the display form); `None` for NULL.
pub(crate) fn to_text(v: &Value) -> Option<String> {
    match v {
        Value::Null => None,
        other => Some(other.to_string()),
    }
}

/// `v` as a number: text gives its leading numeric prefix (0 when it has
/// none), a date is ERROR 1210; `None` for NULL.
pub(crate) fn to_f64(v: &Value) -> Result<Option<f64>> {
    Ok(match v {
        Value::Null => None,
        Value::Date(_) | Value::DateTime(_) => return Err(date_arith_error()),
        Value::Int(i) => Some(*i as f64),
        Value::Double(d) => Some(*d),
        Value::Text(_) => match numeric(v) {
            Value::Int(i) => Some(i as f64),
            Value::Double(d) => Some(d),
            _ => None,
        },
    })
}

/// `v` as an integer: a double rounds half away from zero (1690 beyond
/// the range of `BIGINT`), text gives its leading numeric prefix, a date is
/// ERROR 1210; `None` for NULL.
pub(crate) fn to_i64(v: &Value) -> Result<Option<i64>> {
    match v {
        Value::Int(i) => Ok(Some(*i)),
        Value::Text(_) => match numeric(v) {
            Value::Int(i) => Ok(Some(i)),
            other => to_i64(&other),
        },
        Value::Double(d) => {
            let r = d.round();
            // The range of `i64`, as exactly representable bounds.
            if (-9_223_372_036_854_775_808.0..9_223_372_036_854_775_808.0).contains(&r) {
                Ok(Some(r as i64))
            } else {
                Err(bigint_overflow())
            }
        }
        other => to_f64(other).map(|_| None),
    }
}

/// A reading of a date and time: days since the epoch and seconds of day.
struct Moment {
    days: i64,
    secs: i64,
}

/// The value of 1 or 2 digits at the start of `b`, and the rest.
fn small(b: &[u8], max_len: usize) -> Option<(i64, &[u8])> {
    let n = b
        .iter()
        .take(max_len)
        .take_while(|c| c.is_ascii_digit())
        .count();
    if n == 0 {
        return None;
    }
    let v = b
        .get(..n)?
        .iter()
        .fold(0i64, |a, d| a * 10 + i64::from(d - b'0'));
    Some((v, b.get(n..)?))
}

/// The rest of `b` after one ASCII punctuation character.
fn punct(b: &[u8]) -> Option<&[u8]> {
    match b.split_first()? {
        (c, rest) if c.is_ascii_punctuation() => Some(rest),
        _ => None,
    }
}

fn moment(y: i64, mo: i64, d: i64, h: i64, mi: i64, s: i64) -> Option<Moment> {
    if !(1000..=9999).contains(&y)
        || !(1..=12).contains(&mo)
        || d < 1
        || d > days_in_month(y, mo)
        || h > 23
        || mi > 59
        || s > 59
    {
        return None;
    }
    Some(Moment {
        days: days_from_civil(y, mo, d),
        secs: h * 3600 + mi * 60 + s,
    })
}

/// Reads `YYYYMMDD`, `YYYYMMDDHHMMSS`, or `YYYY-MM-DD[ HH:MM:SS]` with any
/// punctuation between the parts (and a space or `T` before the time).
fn parse_relaxed(s: &str) -> Option<Moment> {
    let b = s.trim().as_bytes();
    if b.iter().all(u8::is_ascii_digit) {
        let n = |from: usize, to: usize| {
            b.get(from..to)?
                .iter()
                .try_fold(0i64, |a, d| Some(a * 10 + i64::from(d - b'0')))
        };
        return match b.len() {
            8 => moment(n(0, 4)?, n(4, 6)?, n(6, 8)?, 0, 0, 0),
            14 => moment(
                n(0, 4)?,
                n(4, 6)?,
                n(6, 8)?,
                n(8, 10)?,
                n(10, 12)?,
                n(12, 14)?,
            ),
            _ => None,
        };
    }
    let (y, rest) = small(b, 4)?;
    if b.len() - rest.len() != 4 {
        return None;
    }
    let (mo, rest) = small(punct(rest)?, 2)?;
    let (d, rest) = small(punct(rest)?, 2)?;
    if rest.is_empty() {
        return moment(y, mo, d, 0, 0, 0);
    }
    let rest = match rest.split_first()? {
        (b' ' | b'T', r) => r,
        _ => return None,
    };
    let rest = rest.trim_ascii_start();
    let (h, rest) = small(rest, 2)?;
    let (mi, rest) = small(punct(rest)?, 2)?;
    let (sec, rest) = small(punct(rest)?, 2)?;
    if !rest.is_empty() {
        return None;
    }
    moment(y, mo, d, h, mi, sec)
}

/// The moment a value means, for the relaxed conversions: text is read in
/// the relaxed forms, an integer as `YYYYMMDD` or `YYYYMMDDHHMMSS`.
fn read(v: &Value) -> Option<Moment> {
    match v {
        Value::Date(d) => Some(Moment {
            days: i64::from(*d),
            secs: 0,
        }),
        Value::DateTime(s) => Some(Moment {
            days: s.div_euclid(SECS_PER_DAY),
            secs: s.rem_euclid(SECS_PER_DAY),
        }),
        Value::Text(s) => parse_relaxed(s),
        Value::Int(i) if *i > 0 => parse_relaxed(&i.to_string()),
        _ => None,
    }
}

/// `v` read in the relaxed forms: days since the epoch, seconds of day, and
/// whether it has a time part (a `DateTime`, or text or a number written
/// with one); `None` when it can't be read.
pub(crate) fn read_relaxed(v: &Value) -> Option<(i64, i64, bool)> {
    let m = read(v)?;
    let timed = match v {
        Value::DateTime(_) => true,
        Value::Text(s) => {
            let s = s.trim();
            // A date alone is at most `YYYY-MM-DD` (or `YYYYMMDD`).
            if s.bytes().all(|c| c.is_ascii_digit()) {
                s.len() == 14
            } else {
                s.len() > 10
            }
        }
        Value::Int(i) => i.to_string().len() == 14,
        _ => false,
    };
    Some((m.days, m.secs, timed))
}

/// `v` as a `Date` in the relaxed forms (a time is dropped); NULL when it
/// can't be read.
pub(crate) fn to_date_relaxed(v: &Value) -> Value {
    read(v)
        .and_then(|m| i32::try_from(m.days).ok())
        .map_or(Value::Null, Value::Date)
}

/// `v` as a `DateTime` in the relaxed forms (a bare date is midnight); NULL
/// when it can't be read.
pub(crate) fn to_datetime_relaxed(v: &Value) -> Value {
    read(v).map_or(Value::Null, |m| {
        Value::DateTime(m.days * SECS_PER_DAY + m.secs)
    })
}

/// A date or datetime as the number `YYYYMMDD` or `YYYYMMDDHHMMSS`.
fn temporal_number(v: &Value) -> Option<i64> {
    let (days, secs) = match v {
        Value::Date(d) => (i64::from(*d), None),
        Value::DateTime(s) => (s.div_euclid(SECS_PER_DAY), Some(s.rem_euclid(SECS_PER_DAY))),
        _ => return None,
    };
    let (y, m, d) = civil_from_days(days);
    let date = y * 10_000 + m * 100 + d;
    Some(match secs {
        None => date,
        Some(s) => date * 1_000_000 + s / 3600 * 10_000 + s % 3600 / 60 * 100 + s % 60,
    })
}

/// The leading integer of text (`[+-]?digits` after whitespace, else 0): no
/// fraction or exponent is read; 1690 when it does not fit `BIGINT`.
fn integer_prefix(s: &str) -> Result<i64> {
    let s = s.trim_start();
    let digits_at = usize::from(s.starts_with(['+', '-']));
    let n = s
        .get(digits_at..)
        .map_or(0, |r| r.bytes().take_while(u8::is_ascii_digit).count());
    if n == 0 {
        return Ok(0);
    }
    s.get(..digits_at + n)
        .and_then(|p| p.parse::<i64>().ok())
        .ok_or_else(bigint_overflow)
}

/// `CAST(v AS target)`.
pub(crate) fn cast(v: &Value, target: &CastType) -> Result<Value> {
    if matches!(v, Value::Null) {
        return Ok(Value::Null);
    }
    Ok(match target {
        CastType::Signed => match temporal_number(v) {
            Some(n) => Value::Int(n),
            None if let Value::Text(s) = v => Value::Int(integer_prefix(s)?),
            None => to_i64(v)?.map_or(Value::Null, Value::Int),
        },
        CastType::Double => match temporal_number(v) {
            Some(n) => Value::Double(n as f64),
            None => to_f64(v)?.map_or(Value::Null, Value::Double),
        },
        CastType::Char(n) => to_text(v).map_or(Value::Null, |s| match n {
            Some(n) => Value::Text(s.chars().take(*n as usize).collect()),
            None => Value::Text(s),
        }),
        CastType::Date => to_date_relaxed(v),
        CastType::DateTime => to_datetime_relaxed(v),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn t(s: &str) -> Value {
        Value::Text(s.to_string())
    }

    #[test]
    fn relaxed_forms() {
        let day = |y, m, d| days_from_civil(y, m, d);
        let at = |y, m, d, h: i64, mi: i64, s: i64| {
            Value::DateTime(day(y, m, d) * SECS_PER_DAY + h * 3600 + mi * 60 + s)
        };
        assert_eq!(
            to_datetime_relaxed(&t("2024/3/5 1:2:3")),
            at(2024, 3, 5, 1, 2, 3)
        );
        assert_eq!(
            to_datetime_relaxed(&t("2024-03-05T01:02:03")),
            at(2024, 3, 5, 1, 2, 3)
        );
        assert_eq!(
            to_datetime_relaxed(&t("20240305010203")),
            at(2024, 3, 5, 1, 2, 3)
        );
        assert_eq!(
            to_datetime_relaxed(&Value::Int(20240305)),
            at(2024, 3, 5, 0, 0, 0)
        );
        assert_eq!(
            to_date_relaxed(&t("2024@03@05")),
            Value::Date(day(2024, 3, 5) as i32)
        );
        for bad in [
            "2024-02-30",
            "2024-3",
            "24-03-05",
            "2024-03-05 25:00:00",
            "x",
            "",
            "2024030",
        ] {
            assert_eq!(to_date_relaxed(&t(bad)), Value::Null, "{bad}");
        }
    }

    #[test]
    fn numbers() {
        assert_eq!(to_i64(&t("12abc")).unwrap(), Some(12));
        assert_eq!(to_i64(&Value::Double(-2.5)).unwrap(), Some(-3));
        assert_eq!(to_i64(&Value::Double(9.3e18)).unwrap_err().code(), 1690);
        assert_eq!(to_i64(&Value::Date(0)).unwrap_err().code(), 1210);
        assert_eq!(to_f64(&t("1.5x")).unwrap(), Some(1.5));
        assert_eq!(to_f64(&Value::Null).unwrap(), None);
        assert_eq!(to_text(&Value::Int(4)), Some("4".into()));
    }
}
