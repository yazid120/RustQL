use crate::error::{Error, Result};
use crate::value::Value;
use crate::vector::batch::ColumnBuilder;
use rustql_sql::DataType;

pub(crate) const TAG_NULL: u8 = 0x00;
const TAG_INT: u8 = 0x01;
const TAG_DOUBLE: u8 = 0x02;
const TAG_TEXT: u8 = 0x03;
const TAG_DATE: u8 = 0x04;
const TAG_DATETIME: u8 = 0x05;

fn corrupt(msg: &str) -> Error {
    Error::Storage(rustql_storage::Error::Corrupt(msg.to_string()))
}

fn push_i64_key(out: &mut Vec<u8>, i: i64) {
    out.extend_from_slice(&((i as u64) ^ (1 << 63)).to_be_bytes());
}

/// Order-preserving encoding: byte order of the result equals value order.
pub fn encode_key(values: &[Value]) -> Vec<u8> {
    let mut out = Vec::new();
    for v in values {
        match v {
            // Primary keys are NOT NULL; this keeps the function total.
            Value::Null => out.push(TAG_NULL),
            Value::Int(i) => {
                out.push(TAG_INT);
                push_i64_key(&mut out, *i);
            }
            Value::Double(d) => {
                out.push(TAG_DOUBLE);
                // -0.0 and 0.0 are equal, so they must share one key.
                let d = if *d == 0.0 { 0.0 } else { *d };
                let bits = d.to_bits();
                let bits = if bits >> 63 == 1 {
                    !bits
                } else {
                    bits ^ (1 << 63)
                };
                out.extend_from_slice(&bits.to_be_bytes());
            }
            Value::Text(s) => {
                out.push(TAG_TEXT);
                for &b in s.as_bytes() {
                    out.push(b);
                    if b == 0 {
                        out.push(0xFF);
                    }
                }
                out.extend_from_slice(&[0x00, 0x00]);
            }
            Value::Date(d) => {
                out.push(TAG_DATE);
                push_i64_key(&mut out, i64::from(*d));
            }
            Value::DateTime(s) => {
                out.push(TAG_DATETIME);
                push_i64_key(&mut out, *s);
            }
        }
    }
    out
}

/// The byte offset just past the column that starts at `at` in an
/// `encode_key` key; `Err` (corrupt) if the column is cut short or its tag
/// is unknown.
pub(crate) fn key_column_end(key: &[u8], at: usize) -> Result<usize> {
    let truncated = || corrupt("key is truncated");
    let fixed = |n: usize| {
        let end = at + 1 + n;
        if end <= key.len() {
            Ok(end)
        } else {
            Err(truncated())
        }
    };
    match key.get(at) {
        None => Err(truncated()),
        Some(&TAG_NULL) => Ok(at + 1),
        Some(&(TAG_INT | TAG_DOUBLE | TAG_DATE | TAG_DATETIME)) => fixed(8),
        Some(&TAG_TEXT) => {
            // Bytes up to the 0x00 0x00 terminator; 0x00 0xFF is an escaped NUL.
            let mut i = at + 1;
            loop {
                match (key.get(i), key.get(i + 1)) {
                    (Some(0), Some(0)) => return Ok(i + 2),
                    (Some(0), Some(0xFF)) => i += 2,
                    (Some(0), Some(_)) => return Err(corrupt("bad text key escape")),
                    (Some(_), _) => i += 1,
                    (None, _) => return Err(truncated()),
                }
            }
        }
        Some(_) => Err(corrupt("unknown key tag")),
    }
}

/// The byte offset just past each column of an `encode_key` key, in
/// order: `key[ends[i - 1]..ends[i]]` is column `i`'s encoding. `Err` if
/// the key does not split exactly into columns.
pub fn key_column_ends(key: &[u8]) -> Result<Vec<usize>> {
    let mut ends = Vec::new();
    let mut at = 0;
    while at < key.len() {
        at = key_column_end(key, at)?;
        ends.push(at);
    }
    Ok(ends)
}

/// The hidden row id key of a table without a primary key: 6 bytes big-endian.
pub fn row_id_key(id: u64) -> Vec<u8> {
    let b = id.to_be_bytes();
    vec![b[2], b[3], b[4], b[5], b[6], b[7]]
}

/// Row encoding: column count u16 LE, NULL bitmap, then each non-NULL value.
pub fn encode_row(values: &[Value]) -> Vec<u8> {
    let mut out = Vec::new();
    out.extend_from_slice(&(values.len() as u16).to_le_bytes());
    let mut bitmap = vec![0u8; values.len().div_ceil(8)];
    for (i, v) in values.iter().enumerate() {
        if *v == Value::Null
            && let Some(byte) = bitmap.get_mut(i / 8)
        {
            *byte |= 1 << (i % 8);
        }
    }
    out.extend_from_slice(&bitmap);
    for v in values {
        match v {
            Value::Null => {}
            Value::Int(i) | Value::DateTime(i) => out.extend_from_slice(&i.to_le_bytes()),
            Value::Double(d) => out.extend_from_slice(&d.to_le_bytes()),
            Value::Text(s) => {
                out.extend_from_slice(&(s.len() as u32).to_le_bytes());
                out.extend_from_slice(s.as_bytes());
            }
            Value::Date(d) => out.extend_from_slice(&d.to_le_bytes()),
        }
    }
    out
}

struct Reader<'a> {
    bytes: &'a [u8],
}

impl<'a> Reader<'a> {
    fn take(&mut self, n: usize) -> Result<&'a [u8]> {
        if self.bytes.len() < n {
            return Err(corrupt("row is truncated"));
        }
        let (head, tail) = self.bytes.split_at(n);
        self.bytes = tail;
        Ok(head)
    }

    fn array<const N: usize>(&mut self) -> Result<[u8; N]> {
        <[u8; N]>::try_from(self.take(N)?).map_err(|_| corrupt("row is truncated"))
    }
}

/// One decoded column value, borrowing its text from the row bytes.
enum Cell<'a> {
    Null,
    Int(i64),
    Double(f64),
    Text(&'a str),
    Date(i32),
    DateTime(i64),
}

/// Validates a row written by `encode_row` and hands each column's value to
/// `visit` in order; `types` gives the table's column types. The one reader
/// behind `decode_row` and `decode_row_into`.
fn walk<'a>(
    bytes: &'a [u8],
    types: &[DataType],
    mut visit: impl FnMut(usize, Cell<'a>),
) -> Result<()> {
    let mut r = Reader { bytes };
    let count = usize::from(u16::from_le_bytes(r.array::<2>()?));
    if count != types.len() {
        return Err(corrupt("row column count does not match the table"));
    }
    let bitmap = r.take(count.div_ceil(8))?;
    for (i, ty) in types.iter().enumerate() {
        let is_null = bitmap.get(i / 8).is_some_and(|b| b >> (i % 8) & 1 == 1);
        if is_null {
            visit(i, Cell::Null);
            continue;
        }
        visit(
            i,
            match ty {
                DataType::TinyInt | DataType::Boolean | DataType::Int | DataType::BigInt => {
                    Cell::Int(i64::from_le_bytes(r.array::<8>()?))
                }
                DataType::Double => Cell::Double(f64::from_le_bytes(r.array::<8>()?)),
                DataType::Varchar(_) | DataType::Text => {
                    let len = u32::from_le_bytes(r.array::<4>()?) as usize;
                    Cell::Text(
                        std::str::from_utf8(r.take(len)?)
                            .map_err(|_| corrupt("row text is not valid UTF-8"))?,
                    )
                }
                DataType::Date => Cell::Date(i32::from_le_bytes(r.array::<4>()?)),
                DataType::DateTime => Cell::DateTime(i64::from_le_bytes(r.array::<8>()?)),
            },
        );
    }
    if !r.bytes.is_empty() {
        return Err(corrupt("row has trailing bytes"));
    }
    Ok(())
}

/// Decodes a row written by `encode_row`; `types` gives the table's column types.
pub fn decode_row(bytes: &[u8], types: &[DataType]) -> Result<Vec<Value>> {
    let mut out = Vec::with_capacity(types.len());
    walk(bytes, types, |_, cell| {
        out.push(match cell {
            Cell::Null => Value::Null,
            Cell::Int(x) => Value::Int(x),
            Cell::Double(x) => Value::Double(x),
            Cell::Text(s) => Value::Text(s.to_string()),
            Cell::Date(x) => Value::Date(x),
            Cell::DateTime(x) => Value::DateTime(x),
        });
    })?;
    Ok(out)
}

/// As `decode_row`, appending column `i`'s value to `out[i]` instead of
/// building a row. `out` must hold one builder per column. On an error the
/// builders may hold a partial row, so they must be discarded.
pub(crate) fn decode_row_into(
    bytes: &[u8],
    types: &[DataType],
    out: &mut [ColumnBuilder],
) -> Result<()> {
    if out.len() != types.len() {
        return Err(corrupt("row builders do not match the table"));
    }
    walk(bytes, types, |i, cell| {
        let Some(b) = out.get_mut(i) else { return };
        match cell {
            Cell::Null => b.push_null(),
            Cell::Int(x) => b.push_int(x),
            Cell::Double(x) => b.push_double(x),
            Cell::Text(s) => b.push_text(s.to_string()),
            Cell::Date(x) => b.push_date(x),
            Cell::DateTime(x) => b.push_datetime(x),
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key(v: Value) -> Vec<u8> {
        encode_key(&[v])
    }

    #[test]
    fn int_keys_sort_numerically() {
        let xs = [i64::MIN, -1_000_000, -256, -1, 0, 1, 255, 256, i64::MAX];
        for w in xs.windows(2) {
            assert!(key(Value::Int(w[0])) < key(Value::Int(w[1])), "{w:?}");
        }
        // 0 -> 0x01 80 00.. ; -1 -> 0x01 7F FF..
        assert_eq!(key(Value::Int(0))[..2], [0x01, 0x80]);
        assert_eq!(key(Value::Int(-1))[..2], [0x01, 0x7F]);
        assert!(key(Value::Date(-1)) < key(Value::Date(0)));
        assert!(key(Value::DateTime(-5)) < key(Value::DateTime(5)));
    }

    #[test]
    fn double_keys_sort_numerically() {
        let xs = [
            f64::NEG_INFINITY,
            -1e300,
            -2.5,
            -1.0,
            -1e-300,
            0.0,
            1e-300,
            1.0,
            2.5,
            1e300,
            f64::INFINITY,
        ];
        for w in xs.windows(2) {
            assert!(key(Value::Double(w[0])) < key(Value::Double(w[1])), "{w:?}");
        }
    }

    #[test]
    fn negative_zero_key_equals_zero() {
        assert_eq!(key(Value::Double(-0.0)), key(Value::Double(0.0)));
        assert_eq!(
            key(Value::Double(-0.0)),
            [TAG_DOUBLE, 0x80, 0, 0, 0, 0, 0, 0, 0]
        );
        assert!(key(Value::Double(-1e-300)) < key(Value::Double(-0.0)));
    }

    #[test]
    fn text_keys_sort_like_strings() {
        let xs = ["", "a", "a\0", "a\0b", "aa", "b", "é"];
        for w in xs.windows(2) {
            assert!(
                key(Value::Text(w[0].into())) < key(Value::Text(w[1].into())),
                "{w:?}"
            );
        }
        assert_eq!(
            key(Value::Text("a\0b".into())),
            [0x03, b'a', 0x00, 0xFF, b'b', 0x00, 0x00]
        );
    }

    #[test]
    fn composite_keys_sort_lexicographically() {
        let k = |i: i64, s: &str| encode_key(&[Value::Int(i), Value::Text(s.into())]);
        assert!(k(1, "b") < k(2, "a"));
        assert!(k(1, "a") < k(1, "ab"));
        // A text column followed by another column does not bleed across the terminator.
        let t = |a: &str, b: i64| encode_key(&[Value::Text(a.into()), Value::Int(b)]);
        assert!(t("a", 9) < t("ab", 0));
    }

    #[test]
    fn null_key_sorts_first_without_panic() {
        assert_eq!(key(Value::Null), [0x00]);
        assert!(key(Value::Null) < key(Value::Int(i64::MIN)));
    }

    #[test]
    fn key_column_ends_roundtrip() {
        let values = [
            Value::Int(-3),
            Value::Text("a\0b".into()),
            Value::Null,
            Value::Double(2.5),
            Value::Date(19000),
        ];
        let key = encode_key(&values);
        let ends = key_column_ends(&key).unwrap();
        assert_eq!(ends.len(), values.len());
        let mut start = 0;
        for (v, &end) in values.iter().zip(&ends) {
            assert_eq!(key[start..end], encode_key(std::slice::from_ref(v)));
            start = end;
        }
        assert_eq!(start, key.len());
        assert_eq!(key_column_ends(&[]).unwrap(), Vec::<usize>::new());
        // Every cut short of a column boundary is an error.
        for cut in 1..key.len() {
            if !ends.contains(&cut) {
                assert!(key_column_ends(&key[..cut]).is_err(), "cut {cut}");
            }
        }
        assert!(key_column_ends(&[0x09]).is_err());
        assert!(key_column_ends(&[TAG_TEXT, b'a', 0x00, 0x01]).is_err());
    }

    #[test]
    fn row_id_key_is_six_bytes_big_endian() {
        assert_eq!(row_id_key(1), [0, 0, 0, 0, 0, 1]);
        assert_eq!(row_id_key(0x0102_0304_0506), [1, 2, 3, 4, 5, 6]);
        assert!(row_id_key(255) < row_id_key(256));
    }

    #[test]
    fn row_roundtrip() {
        let types = [
            DataType::Int,
            DataType::Double,
            DataType::Varchar(10),
            DataType::Date,
            DataType::DateTime,
            DataType::TinyInt,
        ];
        let row = vec![
            Value::Int(-7),
            Value::Double(1.5),
            Value::Text("héllo\0".into()),
            Value::Date(-3),
            Value::DateTime(1_700_000_000),
            Value::Int(1),
        ];
        assert_eq!(decode_row(&encode_row(&row), &types).unwrap(), row);

        // NULL in first, middle and last positions.
        for null_at in [0, 3, 5] {
            let mut r = row.clone();
            r[null_at] = Value::Null;
            assert_eq!(decode_row(&encode_row(&r), &types).unwrap(), r);
        }

        // Nine columns: the bitmap spans two bytes.
        let types9 = [const { DataType::BigInt }; 9];
        let mut r9: Vec<Value> = (0..9).map(Value::Int).collect();
        r9[8] = Value::Null;
        r9[1] = Value::Null;
        let bytes = encode_row(&r9);
        assert_eq!(bytes[..2], [9, 0]);
        assert_eq!(bytes[2..4], [0b0000_0010, 0b0000_0001]);
        assert_eq!(decode_row(&bytes, &types9).unwrap(), r9);

        assert_eq!(decode_row(&encode_row(&[]), &[]).unwrap(), vec![]);
    }

    #[test]
    fn decode_rejects_truncated_row() {
        let types = [DataType::Int, DataType::Text];
        let bytes = encode_row(&[Value::Int(1), Value::Text("abc".into())]);
        for n in 0..bytes.len() {
            assert!(decode_row(&bytes[..n], &types).is_err(), "len {n}");
        }
        assert!(decode_row(&bytes, &types).is_ok());
        // trailing bytes
        let mut extra = bytes.clone();
        extra.push(0);
        assert!(decode_row(&extra, &types).is_err());
        // wrong column count
        assert!(decode_row(&bytes, &[DataType::Int]).is_err());
        // invalid UTF-8
        let mut bad = bytes.clone();
        let last = bad.len() - 1;
        bad[last] = 0xFF;
        let e = decode_row(&bad, &types).unwrap_err();
        assert!(matches!(
            e,
            Error::Storage(rustql_storage::Error::Corrupt(_))
        ));
        // huge claimed text length must not allocate or panic
        let mut huge = encode_row(&[Value::Int(1), Value::Text(String::new())]);
        let n = huge.len();
        huge[n - 4..].copy_from_slice(&u32::MAX.to_le_bytes());
        assert!(decode_row(&huge, &types).is_err());
    }
}
