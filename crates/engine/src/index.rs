//! Helpers for secondary index keys: entry encoding, exact literal
//! conversion and byte ranges for index scans.

use std::ops::Bound;

use rustql_sql::DataType;

use crate::catalog::IndexDef;
use crate::encoding::{TAG_NULL, encode_key};
use crate::types::coerce;
use crate::value::{Value, parse_date, parse_datetime};

const SECS_PER_DAY: i64 = 86_400;
/// 2^63 as f64: integral doubles strictly inside `(-2^63, 2^63)` convert to i64 exactly.
const I64_LIMIT: f64 = 9_223_372_036_854_775_808.0;

/// The row's values for the index columns, in index order. Positions outside
/// the row (a corrupt definition) yield NULL rather than panicking.
pub(crate) fn index_values(idx: &IndexDef, row: &[Value]) -> Vec<Value> {
    idx.columns
        .iter()
        .map(|&c| row.get(c).cloned().unwrap_or(Value::Null))
        .collect()
}

/// An index entry key: the encoded index values followed by the clustered key.
pub(crate) fn entry_key(idx: &IndexDef, row: &[Value], ck: &[u8]) -> Vec<u8> {
    let mut k = encode_key(&index_values(idx, row));
    k.extend_from_slice(ck);
    k
}

pub(crate) fn has_null(values: &[Value]) -> bool {
    values.contains(&Value::Null)
}

/// The smallest byte string greater than every string starting with `p`;
/// `None` if `p` is empty or all 0xFF.
pub(crate) fn prefix_successor(p: &[u8]) -> Option<Vec<u8>> {
    let mut out = p.to_vec();
    while let Some(last) = out.pop() {
        if last != 0xFF {
            out.push(last + 1);
            return Some(out);
        }
    }
    None
}

fn is_int_type(ty: &DataType) -> bool {
    matches!(
        ty,
        DataType::TinyInt | DataType::Boolean | DataType::Int | DataType::BigInt
    )
}

/// Converts `v` to the column type `ty` only when the conversion loses nothing.
pub(crate) fn exact(v: &Value, ty: &DataType) -> Option<Value> {
    if *v == Value::Null {
        return Some(Value::Null);
    }
    match (v, ty) {
        (Value::Int(_), t) if is_int_type(t) => coerce(v.clone(), t, "", 0).ok(),
        (Value::Int(i), DataType::Double) => Some(Value::Double(*i as f64)),
        (Value::Double(d), DataType::Double) => Some(Value::Double(*d)),
        (Value::Double(d), t) if is_int_type(t) => {
            if d.fract() == 0.0 && d.abs() < I64_LIMIT {
                coerce(Value::Int(*d as i64), t, "", 0).ok()
            } else {
                None
            }
        }
        (Value::Text(_), DataType::Varchar(_) | DataType::Text) => {
            coerce(v.clone(), ty, "", 0).ok()
        }
        (Value::Date(_), DataType::Date) | (Value::DateTime(_), DataType::DateTime) => {
            Some(v.clone())
        }
        (Value::Date(d), DataType::DateTime) => Some(Value::DateTime(i64::from(*d) * SECS_PER_DAY)),
        (Value::DateTime(_), DataType::Date) => coerce(v.clone(), ty, "", 0).ok(),
        (Value::Text(s), DataType::Date) => parse_date(s).map(Value::Date),
        (Value::Text(s), DataType::DateTime) => parse_datetime(s).map(Value::DateTime),
        _ => None,
    }
}

/// Byte bounds for an index scan.
pub(crate) struct KeyRange {
    pub lower: Bound<Vec<u8>>,
    pub upper: Bound<Vec<u8>>,
}

fn with(eq: &[Value], v: &Value) -> Vec<u8> {
    let mut vals = eq.to_vec();
    vals.push(v.clone());
    encode_key(&vals)
}

/// Bounds over entries whose leading values equal `eq` and whose next value is
/// within the optional bounds (`bool` = inclusive). A lower bound never admits NULL.
pub(crate) fn key_range(
    eq: &[Value],
    lower: Option<(&Value, bool)>,
    upper: Option<(&Value, bool)>,
) -> KeyRange {
    let p = encode_key(eq);
    let lower_b = match lower {
        Some((v, true)) => Bound::Included(with(eq, v)),
        Some((v, false)) => {
            let b = with(eq, v);
            match prefix_successor(&b) {
                Some(s) => Bound::Included(s),
                // Nothing can sort above an all-0xFF key.
                None => Bound::Excluded(b),
            }
        }
        None if upper.is_some() => {
            let mut b = p.clone();
            b.push(TAG_NULL + 1);
            Bound::Included(b)
        }
        None => Bound::Included(p.clone()),
    };
    let upper_b = match upper {
        Some((v, true)) => match prefix_successor(&with(eq, v)) {
            Some(s) => Bound::Excluded(s),
            None => Bound::Unbounded,
        },
        Some((v, false)) => Bound::Excluded(with(eq, v)),
        None => match prefix_successor(&p) {
            Some(s) => Bound::Excluded(s),
            None => Bound::Unbounded,
        },
    };
    KeyRange {
        lower: lower_b,
        upper: upper_b,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rustql_storage::PageId;

    fn idx(columns: Vec<usize>) -> IndexDef {
        IndexDef {
            name: "i".into(),
            unique: false,
            columns,
            tree_meta: PageId(1),
        }
    }

    fn t(s: &str) -> Value {
        Value::Text(s.into())
    }

    #[test]
    fn entry_key_is_prefix_ordered() {
        let ix = idx(vec![0]);
        let a = entry_key(&ix, &[t("a")], &[9, 9]);
        let ab = entry_key(&ix, &[t("ab")], &[0]);
        assert!(a < ab);
        assert!(a.starts_with(&encode_key(&[t("a")])));
        assert!(has_null(&[Value::Int(1), Value::Null]));
        assert!(!has_null(&[Value::Int(1)]));
    }

    #[test]
    fn prefix_successor_cases() {
        assert_eq!(prefix_successor(&[1, 2]), Some(vec![1, 3]));
        assert_eq!(prefix_successor(&[1, 0xFF]), Some(vec![2]));
        assert_eq!(prefix_successor(&[0xFF]), None);
        assert_eq!(prefix_successor(&[]), None);
    }

    #[test]
    fn exact_conversions() {
        let i = &DataType::Int;
        assert_eq!(exact(&Value::Int(3), i), Some(Value::Int(3)));
        assert_eq!(exact(&Value::Double(2.5), i), None);
        assert_eq!(exact(&Value::Double(3.0), i), Some(Value::Int(3)));
        assert_eq!(exact(&Value::Double(1e30), i), None);
        assert_eq!(
            exact(&Value::Int(3), &DataType::Double),
            Some(Value::Double(3.0))
        );
        assert_eq!(
            exact(&t("2024-01-01"), &DataType::Date),
            parse_date("2024-01-01").map(Value::Date)
        );
        assert!(exact(&t("2024-01-01"), &DataType::Date).is_some());
        assert_eq!(exact(&t("2024-01-01 10:00:00"), &DataType::Date), None);
        assert_eq!(exact(&t("x"), i), None);
        assert_eq!(exact(&Value::Int(300), &DataType::TinyInt), None);
        assert_eq!(exact(&Value::Null, i), Some(Value::Null));
        assert_eq!(
            exact(&Value::DateTime(SECS_PER_DAY), &DataType::Date),
            Some(Value::Date(1))
        );
        assert_eq!(exact(&Value::DateTime(5), &DataType::Date), None);
        assert_eq!(
            exact(&t("2024-01-01 10:00:00"), &DataType::DateTime),
            parse_datetime("2024-01-01 10:00:00").map(Value::DateTime)
        );
        assert_eq!(exact(&t("abc"), &DataType::Varchar(2)), None);
    }

    fn in_range(r: &KeyRange, k: &[u8]) -> bool {
        let lo = match &r.lower {
            Bound::Included(b) => k >= b.as_slice(),
            Bound::Excluded(b) => k > b.as_slice(),
            Bound::Unbounded => true,
        };
        let hi = match &r.upper {
            Bound::Included(b) => k <= b.as_slice(),
            Bound::Excluded(b) => k < b.as_slice(),
            Bound::Unbounded => true,
        };
        lo && hi
    }

    #[test]
    fn key_range_contains() {
        let ix = idx(vec![0]);
        let vals = [
            Value::Null,
            Value::Int(-5),
            Value::Int(0),
            Value::Int(3),
            Value::Int(7),
        ];
        // Two entries per value with different clustered-key suffixes;
        // the tag is the position: 0=NULL, 1=-5, 2=0, 3=3, 4=7.
        let mut keys: Vec<(i64, Vec<u8>)> = Vec::new();
        for (n, v) in vals.iter().enumerate() {
            for ck in [[0u8, 1], [0xFF, 0xFF]] {
                keys.push((n as i64, entry_key(&ix, std::slice::from_ref(v), &ck)));
            }
        }
        let hits = |r: &KeyRange| -> Vec<i64> {
            let mut out: Vec<i64> = keys
                .iter()
                .filter(|(_, k)| in_range(r, k))
                .map(|(n, _)| *n)
                .collect();
            out.dedup();
            out
        };
        let v = Value::Int;
        assert_eq!(
            hits(&key_range(&[], Some((&v(3), true)), Some((&v(3), true)))),
            [3]
        );
        assert_eq!(hits(&key_range(&[], Some((&v(0), false)), None)), [3, 4]);
        assert_eq!(
            hits(&key_range(&[], Some((&v(0), true)), Some((&v(7), false)))),
            [2, 3]
        );
        assert_eq!(hits(&key_range(&[], None, Some((&v(3), false)))), [1, 2]);
        assert_eq!(hits(&key_range(&[], None, Some((&v(3), true)))), [1, 2, 3]);
        assert_eq!(hits(&key_range(&[], None, None)), [0, 1, 2, 3, 4]);
    }

    #[test]
    fn key_range_with_eq_prefix() {
        let ix = idx(vec![0, 1]);
        let mut keys = Vec::new();
        for a in [1i64, 2, 3] {
            for b in [Value::Null, Value::Int(1), Value::Int(5)] {
                keys.push((a, b.clone(), entry_key(&ix, &[Value::Int(a), b], &[7])));
            }
        }
        let r = key_range(&[Value::Int(2)], Some((&Value::Int(1), false)), None);
        let got: Vec<_> = keys
            .iter()
            .filter(|(_, _, k)| in_range(&r, k))
            .map(|(a, b, _)| (*a, b.clone()))
            .collect();
        assert_eq!(got, [(2, Value::Int(5))]);
        let r = key_range(&[Value::Int(2)], None, None);
        assert_eq!(keys.iter().filter(|(_, _, k)| in_range(&r, k)).count(), 3);
    }
}
