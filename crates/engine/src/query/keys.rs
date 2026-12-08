//! Keys for hashing and grouping, and the total order used for sorting.

use std::cmp::Ordering;

use crate::encoding::encode_key;
use crate::eval::compare;
use crate::value::Value;

const SECS_PER_DAY: i64 = 86_400;
/// 2^63 as a double: the first value past `i64::MAX`.
const I64_LIMIT: f64 = 9_223_372_036_854_775_808.0;

/// The value `compare` treats as equal that every equal value maps to: an integral
/// `Double` becomes `Int`, a `Date` the `DateTime` of its midnight.
fn normalize(v: &Value) -> Value {
    match v {
        Value::Double(d) if d.fract() == 0.0 && *d >= -I64_LIMIT && *d < I64_LIMIT => {
            Value::Int(*d as i64)
        }
        Value::Date(d) => Value::DateTime(i64::from(*d) * SECS_PER_DAY),
        other => other.clone(),
    }
}

/// The hash-join / group key of a list of values: normalized, then `encode_key`-ed.
pub(crate) fn hash_key(values: &[Value]) -> Vec<u8> {
    let normalized: Vec<Value> = values.iter().map(normalize).collect();
    encode_key(&normalized)
}

/// Type rank for values `compare` cannot order: numbers, then text, then temporal.
fn rank(v: &Value) -> u8 {
    match v {
        Value::Null => 0,
        Value::Int(_) | Value::Double(_) => 1,
        Value::Text(_) => 2,
        Value::Date(_) | Value::DateTime(_) => 3,
    }
}

/// The sort order: NULL first, else `compare`, else by type rank.
#[cfg_attr(not(test), allow(dead_code))] // used by Sort and MIN/MAX (later tasks)
pub(crate) fn sort_cmp(a: &Value, b: &Value) -> Ordering {
    match (a, b) {
        (Value::Null, Value::Null) => Ordering::Equal,
        (Value::Null, _) => Ordering::Less,
        (_, Value::Null) => Ordering::Greater,
        _ => compare(a, b).unwrap_or_else(|| rank(a).cmp(&rank(b))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hash_key_normalizes() {
        assert_eq!(hash_key(&[Value::Int(1)]), hash_key(&[Value::Double(1.0)]));
        assert_eq!(hash_key(&[Value::Int(0)]), hash_key(&[Value::Double(-0.0)]));
        let d = 19_000;
        assert_eq!(
            hash_key(&[Value::Date(d)]),
            hash_key(&[Value::DateTime(i64::from(d) * 86_400)])
        );
        assert_ne!(hash_key(&[Value::Double(1.5)]), hash_key(&[Value::Int(1)]));
        assert_ne!(
            hash_key(&[Value::Text("1".into())]),
            hash_key(&[Value::Int(1)])
        );
        // Too large for an i64: stays a double, no overflow.
        assert_ne!(
            hash_key(&[Value::Double(1e300)]),
            hash_key(&[Value::Int(i64::MAX)])
        );
        // Multi-value keys keep their boundaries.
        assert_ne!(
            hash_key(&[Value::Int(1), Value::Null]),
            hash_key(&[Value::Null, Value::Int(1)])
        );
    }

    #[test]
    fn sort_cmp_orders() {
        let asc = [
            Value::Null,
            Value::Int(-5),
            Value::Double(0.5),
            Value::Int(3),
        ];
        for w in asc.windows(2) {
            assert_eq!(sort_cmp(&w[0], &w[1]), Ordering::Less, "{w:?}");
            assert_eq!(sort_cmp(&w[1], &w[0]), Ordering::Greater, "{w:?}");
        }
        assert_eq!(sort_cmp(&Value::Null, &Value::Null), Ordering::Equal);
        assert_eq!(
            sort_cmp(&Value::Int(1), &Value::Double(1.0)),
            Ordering::Equal
        );
        // A number and a date cannot be compared: ordered by type rank.
        assert_eq!(sort_cmp(&Value::Int(1), &Value::Date(0)), Ordering::Less);
        assert_eq!(sort_cmp(&Value::Date(0), &Value::Int(1)), Ordering::Greater);
        // Unparseable text against a date: text before temporal.
        assert_eq!(
            sort_cmp(&Value::Text("zz".into()), &Value::Date(0)),
            Ordering::Less
        );
    }
}
