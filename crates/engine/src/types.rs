use crate::error::{Error, Result};
use crate::value::{Value, parse_date, parse_datetime};
use rustql_sql::DataType;

const SECS_PER_DAY: i64 = 86_400;
const TEXT_MAX_BYTES: usize = 65_535;
/// 2^63 as f64: every finite f64 in `[-2^63, 2^63)` converts to i64 exactly after rounding.
const I64_LIMIT: f64 = 9_223_372_036_854_775_808.0;

/// The lowercase MySQL spelling shown by `DESCRIBE`.
pub fn type_name(ty: &DataType) -> String {
    match ty {
        DataType::TinyInt => "tinyint".to_string(),
        DataType::Boolean => "tinyint(1)".to_string(),
        DataType::Int => "int".to_string(),
        DataType::BigInt => "bigint".to_string(),
        DataType::Double => "double".to_string(),
        DataType::Varchar(n) => format!("varchar({n})"),
        DataType::Text => "text".to_string(),
        DataType::Date => "date".to_string(),
        DataType::DateTime => "datetime".to_string(),
    }
}

fn out_of_range(column: &str, row: usize) -> Error {
    Error::sql(
        1264,
        format!("Out of range value for column '{column}' at row {row}"),
    )
}

fn too_long(column: &str, row: usize) -> Error {
    Error::sql(
        1406,
        format!("Data too long for column '{column}' at row {row}"),
    )
}

fn bad_value(kind: &str, code: u16, v: &Value, column: &str, row: usize) -> Error {
    Error::sql(
        code,
        format!("Incorrect {kind} value: '{v}' for column '{column}' at row {row}"),
    )
}

/// Rounds half away from zero and converts to i64; `None` if not finite or out of i64 range.
fn round_to_i64(f: f64) -> Option<i64> {
    let r = f.round();
    if r.is_finite() && (-I64_LIMIT..I64_LIMIT).contains(&r) {
        Some(r as i64)
    } else {
        None
    }
}

/// Parses a whole decimal number from `s` (spaces already trimmed). Only digits, sign,
/// `.` and exponent are accepted, so words like `inf` and `nan` are rejected.
fn parse_number(s: &str) -> Option<f64> {
    if s.is_empty() || !s.chars().all(|c| c.is_ascii_digit() || "+-.eE".contains(c)) {
        return None;
    }
    s.parse::<f64>().ok()
}

fn int_range(ty: &DataType) -> Option<(i64, i64)> {
    match ty {
        DataType::TinyInt | DataType::Boolean => Some((-128, 127)),
        DataType::Int => Some((i64::from(i32::MIN), i64::from(i32::MAX))),
        DataType::BigInt => Some((i64::MIN, i64::MAX)),
        _ => None,
    }
}

fn check_text(s: String, ty: &DataType, column: &str, row: usize) -> Result<Value> {
    let fits = match ty {
        DataType::Varchar(n) => s.chars().count() <= *n as usize,
        _ => s.len() <= TEXT_MAX_BYTES,
    };
    if fits {
        Ok(Value::Text(s))
    } else {
        Err(too_long(column, row))
    }
}

/// Converts `v` for storage in a column of type `ty`, following MySQL strict mode.
/// `row` is 1-based. `Null` passes through; NOT NULL is the caller's check.
pub fn coerce(v: Value, ty: &DataType, column: &str, row: usize) -> Result<Value> {
    if v == Value::Null {
        return Ok(Value::Null);
    }
    if let Some((min, max)) = int_range(ty) {
        let n = match &v {
            Value::Int(i) => *i,
            Value::Double(f) => round_to_i64(*f).ok_or_else(|| out_of_range(column, row))?,
            Value::Text(s) => {
                let t = s.trim_matches(' ');
                match t.parse::<i64>() {
                    Ok(i) => i,
                    Err(_) => {
                        let f = parse_number(t)
                            .ok_or_else(|| bad_value("integer", 1366, &v, column, row))?;
                        round_to_i64(f).ok_or_else(|| out_of_range(column, row))?
                    }
                }
            }
            _ => return Err(bad_value("integer", 1366, &v, column, row)),
        };
        if n < min || n > max {
            return Err(out_of_range(column, row));
        }
        return Ok(Value::Int(n));
    }
    match ty {
        DataType::Double => {
            let f = match &v {
                Value::Int(i) => *i as f64,
                Value::Double(f) => *f,
                Value::Text(s) => parse_number(s.trim_matches(' '))
                    .ok_or_else(|| bad_value("double", 1366, &v, column, row))?,
                _ => return Err(bad_value("double", 1366, &v, column, row)),
            };
            if f.is_finite() {
                Ok(Value::Double(f))
            } else {
                Err(out_of_range(column, row))
            }
        }
        DataType::Varchar(_) | DataType::Text => {
            let s = match v {
                Value::Text(s) => s,
                other => other.to_string(),
            };
            check_text(s, ty, column, row)
        }
        DataType::Date => match &v {
            Value::Date(_) => Ok(v),
            // A DATETIME stores its date part (as MySQL does); text stays strict.
            Value::DateTime(s) => i32::try_from(s.div_euclid(SECS_PER_DAY))
                .map(Value::Date)
                .map_err(|_| bad_value("date", 1292, &v, column, row)),
            Value::Text(s) => parse_date(s)
                .map(Value::Date)
                .ok_or_else(|| bad_value("date", 1292, &v, column, row)),
            _ => Err(bad_value("date", 1292, &v, column, row)),
        },
        DataType::DateTime => match &v {
            Value::DateTime(_) => Ok(v),
            Value::Date(d) => Ok(Value::DateTime(i64::from(*d) * SECS_PER_DAY)),
            Value::Text(s) => parse_datetime(s)
                .map(Value::DateTime)
                .ok_or_else(|| bad_value("datetime", 1292, &v, column, row)),
            _ => Err(bad_value("datetime", 1292, &v, column, row)),
        },
        // Integer types were handled above.
        _ => Err(bad_value("integer", 1366, &v, column, row)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn code(r: Result<Value>) -> u16 {
        match r {
            Err(Error::Sql { code, .. }) => code,
            other => panic!("expected SQL error, got {other:?}"),
        }
    }

    fn c(v: Value, ty: &DataType) -> Result<Value> {
        coerce(v, ty, "x", 1)
    }

    #[test]
    fn varchar_counts_chars() {
        let ty = DataType::Varchar(3);
        // three chars, six bytes: fits
        assert_eq!(
            c(Value::Text("héé".into()), &ty).unwrap(),
            Value::Text("héé".into())
        );
        assert_eq!(code(c(Value::Text("abcd".into()), &ty)), 1406);
    }

    #[test]
    fn text_limit_is_bytes() {
        assert!(c(Value::Text("a".repeat(65_535)), &DataType::Text).is_ok());
        assert_eq!(
            code(c(Value::Text("a".repeat(65_536)), &DataType::Text)),
            1406
        );
    }

    #[test]
    fn tinyint_range() {
        assert_eq!(
            c(Value::Int(127), &DataType::TinyInt).unwrap(),
            Value::Int(127)
        );
        assert_eq!(code(c(Value::Int(128), &DataType::TinyInt)), 1264);
        assert_eq!(code(c(Value::Int(-129), &DataType::Boolean)), 1264);
        assert_eq!(code(c(Value::Int(1 << 31), &DataType::Int)), 1264);
        let e = c(Value::Int(128), &DataType::TinyInt).unwrap_err();
        assert_eq!(
            e.to_string(),
            "ERROR 1264: Out of range value for column 'x' at row 1"
        );
    }

    #[test]
    fn double_rounds_into_int() {
        assert_eq!(
            c(Value::Double(2.5), &DataType::Int).unwrap(),
            Value::Int(3)
        );
        assert_eq!(
            c(Value::Double(-2.5), &DataType::Int).unwrap(),
            Value::Int(-3)
        );
        assert_eq!(code(c(Value::Double(1e30), &DataType::BigInt)), 1264);
    }

    #[test]
    fn string_to_int() {
        assert_eq!(
            c(Value::Text(" 12 ".into()), &DataType::Int).unwrap(),
            Value::Int(12)
        );
        assert_eq!(
            c(Value::Text("2.5".into()), &DataType::Int).unwrap(),
            Value::Int(3)
        );
        let e = c(Value::Text("12abc".into()), &DataType::Int).unwrap_err();
        assert_eq!(
            e.to_string(),
            "ERROR 1366: Incorrect integer value: '12abc' for column 'x' at row 1"
        );
        assert_eq!(code(c(Value::Text("".into()), &DataType::Int)), 1366);
        assert_eq!(code(c(Value::Text("inf".into()), &DataType::Int)), 1366);
    }

    #[test]
    fn int_to_text() {
        assert_eq!(
            c(Value::Int(5), &DataType::Varchar(10)).unwrap(),
            Value::Text("5".into())
        );
        assert_eq!(
            c(Value::Double(1.5), &DataType::Text).unwrap(),
            Value::Text("1.5".into())
        );
        assert_eq!(code(c(Value::Int(12345), &DataType::Varchar(4))), 1406);
        assert_eq!(
            c(Value::Date(0), &DataType::Varchar(10)).unwrap(),
            Value::Text("1970-01-01".into())
        );
    }

    #[test]
    fn rejects_nan() {
        assert_eq!(code(c(Value::Double(f64::NAN), &DataType::Double)), 1264);
        assert_eq!(
            code(c(Value::Double(f64::INFINITY), &DataType::Double)),
            1264
        );
        assert_eq!(code(c(Value::Double(f64::NAN), &DataType::Int)), 1264);
    }

    #[test]
    fn numeric_into_double() {
        assert_eq!(
            c(Value::Int(2), &DataType::Double).unwrap(),
            Value::Double(2.0)
        );
        assert_eq!(
            c(Value::Text("1.5".into()), &DataType::Double).unwrap(),
            Value::Double(1.5)
        );
        assert_eq!(code(c(Value::Text("x".into()), &DataType::Double)), 1366);
    }

    #[test]
    fn date_coercions() {
        assert_eq!(
            c(Value::Text("2000-02-29".into()), &DataType::Date).unwrap(),
            Value::Date(11_016)
        );
        assert_eq!(
            code(c(Value::Text("2001-02-29".into()), &DataType::Date)),
            1292
        );
        assert_eq!(
            c(Value::Date(1), &DataType::DateTime).unwrap(),
            Value::DateTime(86_400)
        );
        assert_eq!(
            c(Value::DateTime(86_400), &DataType::Date).unwrap(),
            Value::Date(1)
        );
        // A DATETIME stores its date part; text with a time stays strict.
        assert_eq!(
            c(Value::DateTime(86_401), &DataType::Date).unwrap(),
            Value::Date(1)
        );
        assert_eq!(
            code(c(
                Value::Text("2024-03-15 10:00:00".into()),
                &DataType::Date
            )),
            1292
        );
        assert_eq!(
            code(c(Value::Text("zzz".into()), &DataType::DateTime)),
            1292
        );
        assert_eq!(code(c(Value::Date(0), &DataType::Int)), 1366);
        assert_eq!(c(Value::Null, &DataType::Int).unwrap(), Value::Null);
    }

    #[test]
    fn type_names() {
        assert_eq!(type_name(&DataType::Boolean), "tinyint(1)");
        assert_eq!(type_name(&DataType::TinyInt), "tinyint");
        assert_eq!(type_name(&DataType::Varchar(10)), "varchar(10)");
        assert_eq!(type_name(&DataType::DateTime), "datetime");
    }
}
