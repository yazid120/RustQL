use std::fmt;

const SECS_PER_DAY: i64 = 86_400;

/// A runtime value. `Date` is days since 1970-01-01, `DateTime` seconds since the epoch.
#[derive(Debug, Clone, PartialEq)]
pub enum Value {
    Null,
    Int(i64),
    Double(f64),
    Text(String),
    Date(i32),
    DateTime(i64),
}

impl fmt::Display for Value {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Value::Null => f.write_str("NULL"),
            Value::Int(i) => write!(f, "{i}"),
            Value::Double(d) => write!(f, "{d}"),
            Value::Text(s) => f.write_str(s),
            Value::Date(d) => f.write_str(&format_date(*d)),
            Value::DateTime(s) => f.write_str(&format_datetime(*s)),
        }
    }
}

/// Days since 1970-01-01 for a proleptic Gregorian date (Howard Hinnant's algorithm).
pub(crate) fn days_from_civil(y: i64, m: i64, d: i64) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = y.div_euclid(400);
    let yoe = y.rem_euclid(400);
    let mp = (m + 9) % 12;
    let doy = (153 * mp + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

/// Inverse of `days_from_civil`: (year, month, day).
pub(crate) fn civil_from_days(z: i64) -> (i64, i64, i64) {
    let z = z + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    (if m <= 2 { y + 1 } else { y }, m, d)
}

fn is_leap(y: i64) -> bool {
    (y % 4 == 0 && y % 100 != 0) || y % 400 == 0
}

pub(crate) fn days_in_month(y: i64, m: i64) -> i64 {
    match m {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        _ if is_leap(y) => 29,
        _ => 28,
    }
}

/// Parses a non-empty run of ASCII digits.
fn digits(b: &[u8]) -> Option<i64> {
    if b.is_empty() || !b.iter().all(u8::is_ascii_digit) {
        return None;
    }
    b.iter().try_fold(0i64, |acc, d| {
        acc.checked_mul(10)?.checked_add(i64::from(d - b'0'))
    })
}

/// Parses `YYYY-MM-DD` into days since the epoch.
fn parse_date_days(b: &[u8]) -> Option<i64> {
    if b.len() != 10 || b.get(4) != Some(&b'-') || b.get(7) != Some(&b'-') {
        return None;
    }
    let y = digits(b.get(0..4)?)?;
    let m = digits(b.get(5..7)?)?;
    let d = digits(b.get(8..10)?)?;
    if !(1000..=9999).contains(&y) || !(1..=12).contains(&m) {
        return None;
    }
    if d < 1 || d > days_in_month(y, m) {
        return None;
    }
    Some(days_from_civil(y, m, d))
}

/// Parses `YYYY-MM-DD` (years 1000..=9999, real calendar day) into days since 1970-01-01.
pub fn parse_date(s: &str) -> Option<i32> {
    i32::try_from(parse_date_days(s.as_bytes())?).ok()
}

/// Parses `YYYY-MM-DD HH:MM:SS`, or a bare date meaning midnight, into epoch seconds.
pub fn parse_datetime(s: &str) -> Option<i64> {
    let b = s.as_bytes();
    if b.len() == 10 {
        return Some(parse_date_days(b)? * SECS_PER_DAY);
    }
    if b.len() != 19 || b.get(10) != Some(&b' ') {
        return None;
    }
    let days = parse_date_days(b.get(0..10)?)?;
    if b.get(13) != Some(&b':') || b.get(16) != Some(&b':') {
        return None;
    }
    let h = digits(b.get(11..13)?)?;
    let mi = digits(b.get(14..16)?)?;
    let sec = digits(b.get(17..19)?)?;
    if h > 23 || mi > 59 || sec > 59 {
        return None;
    }
    Some(days * SECS_PER_DAY + h * 3600 + mi * 60 + sec)
}

fn format_days(days: i64) -> String {
    let (y, m, d) = civil_from_days(days);
    format!("{y:04}-{m:02}-{d:02}")
}

pub fn format_date(days: i32) -> String {
    format_days(i64::from(days))
}

pub fn format_datetime(secs: i64) -> String {
    let days = secs.div_euclid(SECS_PER_DAY);
    let rem = secs.rem_euclid(SECS_PER_DAY);
    format!(
        "{} {:02}:{:02}:{:02}",
        format_days(days),
        rem / 3600,
        rem % 3600 / 60,
        rem % 60
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn date_roundtrip() {
        assert_eq!(parse_date("1970-01-01"), Some(0));
        assert_eq!(parse_date("1970-01-02"), Some(1));
        assert_eq!(parse_date("1969-12-31"), Some(-1));
        for s in ["1970-01-01", "2000-02-29", "9999-12-31", "1000-01-01"] {
            let d = parse_date(s).unwrap();
            assert_eq!(format_date(d), s);
        }
        assert_eq!(parse_date("2000-02-29"), Some(11_016));
    }

    #[test]
    fn rejects_bad_dates() {
        for s in [
            "2001-02-29",
            "0999-01-01",
            "2020-13-01",
            "abc",
            "2020-1-01",
            "2020-00-10",
            "2020-01-32",
            "",
            "+020-01-01",
        ] {
            assert_eq!(parse_date(s), None, "{s}");
        }
    }

    #[test]
    fn datetime_roundtrip() {
        assert_eq!(parse_datetime("1970-01-01 00:00:00"), Some(0));
        assert_eq!(parse_datetime("1970-01-01 01:02:03"), Some(3723));
        for s in [
            "2024-03-15 13:45:59",
            "9999-12-31 23:59:59",
            "1000-01-01 00:00:00",
        ] {
            let t = parse_datetime(s).unwrap();
            assert_eq!(format_datetime(t), s);
        }
        assert_eq!(parse_datetime("2024-03-15 24:00:00"), None);
        assert_eq!(parse_datetime("2024-03-15 12:60:00"), None);
        assert_eq!(parse_datetime("2024-03-15T12:00:00"), None);
    }

    #[test]
    fn bare_date_is_midnight() {
        assert_eq!(parse_datetime("1970-01-02"), Some(86_400));
        assert_eq!(parse_datetime("2000-02-29"), Some(11_016 * 86_400));
    }

    #[test]
    fn display() {
        assert_eq!(Value::Null.to_string(), "NULL");
        assert_eq!(Value::Double(1.0).to_string(), "1");
        assert_eq!(Value::Double(1.5).to_string(), "1.5");
        assert_eq!(Value::Date(0).to_string(), "1970-01-01");
        assert_eq!(Value::DateTime(3723).to_string(), "1970-01-01 01:02:03");
    }
}
