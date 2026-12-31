//! String functions. Positions and lengths count characters (Unicode
//! scalar values), except `LENGTH` and `ASCII`, which count bytes. A string
//! result longer than `MAX_ALLOWED_PACKET` bytes is NULL; its length is
//! computed before it is built.

use std::cmp::Ordering;

use rustql_sql::{DataType, TrimMode};

use super::{FnCtx, FnDef, display_width, to_f64, to_i64, to_text};
use crate::error::Result;
use crate::value::Value;

/// The longest string a function gives, in bytes.
pub(crate) const MAX_ALLOWED_PACKET: usize = 67_108_864;

/// A type rule: `Varchar(n)` with `n` from the arguments' widths (`None`
/// for a NULL literal counts 0), `Text` when one has no width.
fn varchar(n: Option<u64>) -> Option<DataType> {
    Some(match n {
        Some(n) => DataType::Varchar(u32::try_from(n).unwrap_or(u32::MAX)),
        None => DataType::Text,
    })
}

/// The width of an argument of type `ty`: 0 for NULL, `None` for no limit.
fn width(ty: &Option<DataType>) -> Option<u64> {
    match ty {
        None => Some(0),
        Some(t) => display_width(t).map(u64::from),
    }
}

/// The result type: as wide as the first argument.
fn same_as_first(tys: &[Option<DataType>]) -> Option<DataType> {
    varchar(tys.first().and_then(width))
}

fn big_int(_: &[Option<DataType>]) -> Option<DataType> {
    Some(DataType::BigInt)
}

fn text(_: &[Option<DataType>]) -> Option<DataType> {
    Some(DataType::Text)
}

fn concat_type(tys: &[Option<DataType>]) -> Option<DataType> {
    varchar(tys.iter().map(width).sum::<Option<u64>>())
}

fn concat_ws_type(tys: &[Option<DataType>]) -> Option<DataType> {
    let sep = tys.first().and_then(width);
    let rest = tys[1..].iter().map(width).sum::<Option<u64>>();
    let gaps = tys.len().saturating_sub(2) as u64;
    varchar(sep.and_then(|s| Some(s * gaps + rest?)))
}

pub(super) const FUNCTIONS: &[FnDef] = &[
    FnDef {
        name: "CONCAT",
        aliases: &[],
        min_args: 1,
        max_args: None,
        ret: concat_type,
        call: concat,
    },
    FnDef {
        name: "CONCAT_WS",
        aliases: &[],
        min_args: 2,
        max_args: None,
        ret: concat_ws_type,
        call: concat_ws,
    },
    FnDef {
        name: "LENGTH",
        aliases: &["OCTET_LENGTH"],
        min_args: 1,
        max_args: Some(1),
        ret: big_int,
        call: length,
    },
    FnDef {
        name: "CHAR_LENGTH",
        aliases: &["CHARACTER_LENGTH"],
        min_args: 1,
        max_args: Some(1),
        ret: big_int,
        call: char_length,
    },
    FnDef {
        name: "UPPER",
        aliases: &["UCASE"],
        min_args: 1,
        max_args: Some(1),
        ret: same_as_first,
        call: upper,
    },
    FnDef {
        name: "LOWER",
        aliases: &["LCASE"],
        min_args: 1,
        max_args: Some(1),
        ret: same_as_first,
        call: lower,
    },
    FnDef {
        name: "SUBSTRING",
        aliases: &["SUBSTR", "MID"],
        min_args: 2,
        max_args: Some(3),
        ret: same_as_first,
        call: substring,
    },
    FnDef {
        name: "LEFT",
        aliases: &[],
        min_args: 2,
        max_args: Some(2),
        ret: same_as_first,
        call: left,
    },
    FnDef {
        name: "RIGHT",
        aliases: &[],
        min_args: 2,
        max_args: Some(2),
        ret: same_as_first,
        call: right,
    },
    FnDef {
        name: "LTRIM",
        aliases: &[],
        min_args: 1,
        max_args: Some(1),
        ret: same_as_first,
        call: ltrim,
    },
    FnDef {
        name: "RTRIM",
        aliases: &[],
        min_args: 1,
        max_args: Some(1),
        ret: same_as_first,
        call: rtrim,
    },
    FnDef {
        name: "LPAD",
        aliases: &[],
        min_args: 3,
        max_args: Some(3),
        ret: text,
        call: lpad,
    },
    FnDef {
        name: "RPAD",
        aliases: &[],
        min_args: 3,
        max_args: Some(3),
        ret: text,
        call: rpad,
    },
    FnDef {
        name: "REPLACE",
        aliases: &[],
        min_args: 3,
        max_args: Some(3),
        ret: text,
        call: replace,
    },
    FnDef {
        name: "REVERSE",
        aliases: &[],
        min_args: 1,
        max_args: Some(1),
        ret: same_as_first,
        call: reverse,
    },
    FnDef {
        name: "REPEAT",
        aliases: &[],
        min_args: 2,
        max_args: Some(2),
        ret: text,
        call: repeat,
    },
    FnDef {
        name: "SPACE",
        aliases: &[],
        min_args: 1,
        max_args: Some(1),
        ret: text,
        call: space,
    },
    FnDef {
        name: "LOCATE",
        aliases: &[],
        min_args: 2,
        max_args: Some(3),
        ret: big_int,
        call: locate,
    },
    FnDef {
        name: "INSTR",
        aliases: &[],
        min_args: 2,
        max_args: Some(2),
        ret: big_int,
        call: instr,
    },
    FnDef {
        name: "POSITION",
        aliases: &[],
        min_args: 2,
        max_args: Some(2),
        ret: big_int,
        call: locate,
    },
    FnDef {
        name: "STRCMP",
        aliases: &[],
        min_args: 2,
        max_args: Some(2),
        ret: big_int,
        call: strcmp,
    },
    FnDef {
        name: "ASCII",
        aliases: &[],
        min_args: 1,
        max_args: Some(1),
        ret: big_int,
        call: ascii,
    },
    FnDef {
        name: "FORMAT",
        aliases: &[],
        min_args: 2,
        max_args: Some(2),
        ret: text,
        call: format,
    },
];

fn arg(args: &[Value], i: usize) -> &Value {
    args.get(i).unwrap_or(&Value::Null)
}

fn string(args: &[Value], i: usize) -> Option<String> {
    to_text(arg(args, i))
}

fn int(args: &[Value], i: usize) -> Result<Option<i64>> {
    to_i64(arg(args, i))
}

/// `s` as a value, NULL when it is longer than `MAX_ALLOWED_PACKET`.
fn bounded(s: String) -> Value {
    if s.len() > MAX_ALLOWED_PACKET {
        Value::Null
    } else {
        Value::Text(s)
    }
}

/// Whether a result of `bytes` bytes is too long to build.
fn too_long(bytes: u128) -> bool {
    bytes > MAX_ALLOWED_PACKET as u128
}

fn text_value(s: Option<String>) -> Value {
    s.map_or(Value::Null, Value::Text)
}

fn number(n: usize) -> Value {
    Value::Int(i64::try_from(n).unwrap_or(i64::MAX))
}

fn concat(args: &[Value], _: &FnCtx) -> Result<Value> {
    let mut parts = Vec::with_capacity(args.len());
    let mut bytes = 0u128;
    for a in args {
        let Some(s) = to_text(a) else {
            return Ok(Value::Null);
        };
        bytes += s.len() as u128;
        parts.push(s);
    }
    Ok(if too_long(bytes) {
        Value::Null
    } else {
        Value::Text(parts.concat())
    })
}

fn concat_ws(args: &[Value], _: &FnCtx) -> Result<Value> {
    let Some(sep) = string(args, 0) else {
        return Ok(Value::Null);
    };
    let parts: Vec<String> = args[1..].iter().filter_map(to_text).collect();
    let bytes = parts.iter().map(|p| p.len() as u128).sum::<u128>()
        + sep.len() as u128 * parts.len().saturating_sub(1) as u128;
    Ok(if too_long(bytes) {
        Value::Null
    } else {
        Value::Text(parts.join(&sep))
    })
}

fn length(args: &[Value], _: &FnCtx) -> Result<Value> {
    Ok(string(args, 0).map_or(Value::Null, |s| number(s.len())))
}

fn char_length(args: &[Value], _: &FnCtx) -> Result<Value> {
    Ok(string(args, 0).map_or(Value::Null, |s| number(s.chars().count())))
}

/// Upper case, one character to one (a character whose full mapping is
/// longer keeps its own form).
fn upper(args: &[Value], _: &FnCtx) -> Result<Value> {
    Ok(text_value(string(args, 0).map(|s| {
        s.chars()
            .map(|c| single(c, c.to_uppercase().collect()))
            .collect()
    })))
}

fn lower(args: &[Value], _: &FnCtx) -> Result<Value> {
    Ok(text_value(string(args, 0).map(|s| {
        s.chars()
            .map(|c| single(c, c.to_lowercase().collect()))
            .collect()
    })))
}

fn single(c: char, mapped: Vec<char>) -> char {
    match mapped.as_slice() {
        [m] => *m,
        _ => c,
    }
}

/// `chars[start..start + len]`, clamped, as a string.
fn slice(chars: &[char], start: usize, len: usize) -> String {
    let start = start.min(chars.len());
    let end = start.saturating_add(len).min(chars.len());
    chars[start..end].iter().collect()
}

fn substring(args: &[Value], _: &FnCtx) -> Result<Value> {
    let (Some(s), Some(pos)) = (string(args, 0), int(args, 1)?) else {
        return Ok(Value::Null);
    };
    let len = match args.get(2) {
        None => usize::MAX,
        Some(v) => match to_i64(v)? {
            None => return Ok(Value::Null),
            Some(n) if n <= 0 => return Ok(Value::Text(String::new())),
            Some(n) => usize::try_from(n).unwrap_or(usize::MAX),
        },
    };
    let chars: Vec<char> = s.chars().collect();
    let start = match pos {
        0 => return Ok(Value::Text(String::new())),
        p if p > 0 => usize::try_from(p - 1).unwrap_or(usize::MAX),
        p => match chars
            .len()
            .checked_sub(usize::try_from(p.unsigned_abs()).unwrap_or(usize::MAX))
        {
            Some(start) => start,
            None => return Ok(Value::Text(String::new())),
        },
    };
    Ok(Value::Text(slice(&chars, start, len)))
}

fn left(args: &[Value], _: &FnCtx) -> Result<Value> {
    let (Some(s), Some(n)) = (string(args, 0), int(args, 1)?) else {
        return Ok(Value::Null);
    };
    let n = usize::try_from(n).unwrap_or(0);
    Ok(Value::Text(s.chars().take(n).collect()))
}

fn right(args: &[Value], _: &FnCtx) -> Result<Value> {
    let (Some(s), Some(n)) = (string(args, 0), int(args, 1)?) else {
        return Ok(Value::Null);
    };
    let n = usize::try_from(n).unwrap_or(0);
    let count = s.chars().count();
    Ok(Value::Text(
        s.chars().skip(count.saturating_sub(n)).collect(),
    ))
}

/// `s` without the leading and/or trailing copies of `remove` (a blank
/// `remove` removes nothing).
fn trim_str(mode: TrimMode, remove: &str, s: &str) -> String {
    let mut s = s;
    if remove.is_empty() {
        return s.to_string();
    }
    if mode != TrimMode::Trailing {
        while let Some(rest) = s.strip_prefix(remove) {
            s = rest;
        }
    }
    if mode != TrimMode::Leading {
        while let Some(rest) = s.strip_suffix(remove) {
            s = rest;
        }
    }
    s.to_string()
}

/// `TRIM([mode] [remove FROM] s)`: NULL if `remove` or `s` is NULL; with no
/// `remove`, spaces.
pub(crate) fn trim_values(mode: TrimMode, remove: Option<&Value>, s: &Value) -> Value {
    let remove = match remove {
        None => Some(" ".to_string()),
        Some(r) => to_text(r),
    };
    match (remove, to_text(s)) {
        (Some(r), Some(s)) => Value::Text(trim_str(mode, &r, &s)),
        _ => Value::Null,
    }
}

fn ltrim(args: &[Value], _: &FnCtx) -> Result<Value> {
    Ok(trim_values(TrimMode::Leading, None, arg(args, 0)))
}

fn rtrim(args: &[Value], _: &FnCtx) -> Result<Value> {
    Ok(trim_values(TrimMode::Trailing, None, arg(args, 0)))
}

/// `LPAD` and `RPAD`: `s` cut or padded with `pad` to `len` characters.
fn pad(args: &[Value], at_start: bool) -> Result<Value> {
    let (Some(s), Some(len), Some(pad)) = (string(args, 0), int(args, 1)?, string(args, 2)) else {
        return Ok(Value::Null);
    };
    // Every character takes a byte at least.
    let Ok(len) = usize::try_from(len) else {
        return Ok(Value::Null);
    };
    if len > MAX_ALLOWED_PACKET {
        return Ok(Value::Null);
    }
    let have = s.chars().count();
    if len <= have {
        return Ok(Value::Text(s.chars().take(len).collect()));
    }
    let pad_chars: Vec<char> = pad.chars().collect();
    if pad_chars.is_empty() {
        return Ok(Value::Null);
    }
    let missing = len - have;
    let (whole, part) = (missing / pad_chars.len(), missing % pad_chars.len());
    let part_bytes: usize = pad_chars[..part].iter().map(|c| c.len_utf8()).sum();
    if too_long(s.len() as u128 + whole as u128 * pad.len() as u128 + part_bytes as u128) {
        return Ok(Value::Null);
    }
    let mut fill = pad.repeat(whole);
    fill.extend(&pad_chars[..part]);
    Ok(Value::Text(if at_start { fill + &s } else { s + &fill }))
}

fn lpad(args: &[Value], _: &FnCtx) -> Result<Value> {
    pad(args, true)
}

fn rpad(args: &[Value], _: &FnCtx) -> Result<Value> {
    pad(args, false)
}

fn replace(args: &[Value], _: &FnCtx) -> Result<Value> {
    let (Some(s), Some(from), Some(to)) = (string(args, 0), string(args, 1), string(args, 2))
    else {
        return Ok(Value::Null);
    };
    if from.is_empty() {
        return Ok(Value::Text(s));
    }
    let n = s.matches(&from).count() as i128;
    let bytes = s.len() as i128 + n * (to.len() as i128 - from.len() as i128);
    Ok(if bytes > MAX_ALLOWED_PACKET as i128 {
        Value::Null
    } else {
        Value::Text(s.replace(&from, &to))
    })
}

fn reverse(args: &[Value], _: &FnCtx) -> Result<Value> {
    Ok(text_value(
        string(args, 0).map(|s| s.chars().rev().collect()),
    ))
}

fn repeat(args: &[Value], _: &FnCtx) -> Result<Value> {
    let (Some(s), Some(n)) = (string(args, 0), int(args, 1)?) else {
        return Ok(Value::Null);
    };
    let n = u128::try_from(n).unwrap_or(0);
    if s.is_empty() || n == 0 {
        return Ok(Value::Text(String::new()));
    }
    Ok(if too_long(s.len() as u128 * n) {
        Value::Null
    } else {
        bounded(s.repeat(n as usize))
    })
}

fn space(args: &[Value], _: &FnCtx) -> Result<Value> {
    let Some(n) = int(args, 0)? else {
        return Ok(Value::Null);
    };
    let n = u128::try_from(n).unwrap_or(0);
    Ok(if too_long(n) {
        Value::Null
    } else {
        Value::Text(" ".repeat(n as usize))
    })
}

/// The 1-based character position of the first `sub` in `s` from character
/// `pos` on; 0 when there is none.
fn locate_in(sub: &str, s: &str, pos: i64) -> i64 {
    if pos < 1 {
        return 0;
    }
    let from = usize::try_from(pos - 1).unwrap_or(usize::MAX);
    let Some((offset, _)) = s
        .char_indices()
        .chain(std::iter::once((s.len(), ' ')))
        .nth(from)
    else {
        return 0;
    };
    match s[offset..].find(sub) {
        Some(at) => pos + s[offset..offset + at].chars().count() as i64,
        None => 0,
    }
}

/// `LOCATE(sub, s[, pos])` and `POSITION(sub IN s)`.
fn locate(args: &[Value], _: &FnCtx) -> Result<Value> {
    let (Some(sub), Some(s)) = (string(args, 0), string(args, 1)) else {
        return Ok(Value::Null);
    };
    let pos = match args.get(2) {
        None => 1,
        Some(v) => match to_i64(v)? {
            Some(p) => p,
            None => return Ok(Value::Null),
        },
    };
    Ok(Value::Int(locate_in(&sub, &s, pos)))
}

fn instr(args: &[Value], _: &FnCtx) -> Result<Value> {
    let (Some(s), Some(sub)) = (string(args, 0), string(args, 1)) else {
        return Ok(Value::Null);
    };
    Ok(Value::Int(locate_in(&sub, &s, 1)))
}

fn strcmp(args: &[Value], _: &FnCtx) -> Result<Value> {
    let (Some(a), Some(b)) = (string(args, 0), string(args, 1)) else {
        return Ok(Value::Null);
    };
    Ok(Value::Int(match a.as_bytes().cmp(b.as_bytes()) {
        Ordering::Less => -1,
        Ordering::Equal => 0,
        Ordering::Greater => 1,
    }))
}

fn ascii(args: &[Value], _: &FnCtx) -> Result<Value> {
    Ok(string(args, 0).map_or(Value::Null, |s| {
        Value::Int(s.bytes().next().map_or(0, i64::from))
    }))
}

/// `number`, a plain decimal (`-123.456`), rounded half away from zero to
/// `places` decimals and written with exactly that many (no point for 0).
/// It rounds the decimal digits as written, not the binary value.
#[allow(dead_code)] // `ROUND` and `TRUNCATE` reuse it.
pub(crate) fn round_decimal_str(number: &str, places: usize) -> String {
    let (neg, digits) = match number.strip_prefix('-') {
        Some(rest) => (true, rest),
        None => (false, number),
    };
    let (int_part, frac) = digits.split_once('.').unwrap_or((digits, ""));
    let mut kept: Vec<u8> = int_part.bytes().collect();
    kept.extend(frac.bytes().chain(std::iter::repeat(b'0')).take(places));
    if frac.as_bytes().get(places).is_some_and(|d| *d >= b'5') {
        let mut i = kept.len();
        loop {
            if i == 0 {
                kept.insert(0, b'1');
                break;
            }
            i -= 1;
            if kept[i] == b'9' {
                kept[i] = b'0';
            } else {
                kept[i] += 1;
                break;
            }
        }
    }
    let split = kept.len() - places;
    let (int_digits, frac_digits) = kept.split_at(split);
    let nonzero = kept.iter().any(|d| *d != b'0');
    let mut out = String::new();
    if neg && nonzero {
        out.push('-');
    }
    out.push_str(std::str::from_utf8(int_digits).unwrap_or("0"));
    if places > 0 {
        out.push('.');
        out.push_str(std::str::from_utf8(frac_digits).unwrap_or(""));
    }
    out
}

/// `s`, a rounded decimal, with commas between the thousands of its integer
/// part.
fn group_thousands(s: &str) -> String {
    let (sign, rest) = match s.strip_prefix('-') {
        Some(rest) => ("-", rest),
        None => ("", s),
    };
    let (int_part, frac) = match rest.split_once('.') {
        Some((i, f)) => (i, Some(f)),
        None => (rest, None),
    };
    let mut out = String::from(sign);
    for (i, c) in int_part.chars().enumerate() {
        if i > 0 && (int_part.len() - i) % 3 == 0 {
            out.push(',');
        }
        out.push(c);
    }
    if let Some(f) = frac {
        out.push('.');
        out.push_str(f);
    }
    out
}

/// `FORMAT(x, d)`: `x` with `d` (0 to 30) decimals and `en_US` grouping.
fn format(args: &[Value], _: &FnCtx) -> Result<Value> {
    let (Some(places), true) = (int(args, 1)?, *arg(args, 0) != Value::Null) else {
        return Ok(Value::Null);
    };
    let places = usize::try_from(places.clamp(0, 30)).unwrap_or(0);
    let plain = match arg(args, 0) {
        Value::Int(i) => i.to_string(),
        other => match to_f64(other)? {
            Some(f) if f.is_finite() => f.to_string(),
            _ => return Ok(Value::Null),
        },
    };
    Ok(Value::Text(group_thousands(&round_decimal_str(
        &plain, places,
    ))))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rounds_the_decimal_digits_half_away_from_zero() {
        for (n, d, want) in [
            ("2.675", 2, "2.68"),
            ("-2.675", 2, "-2.68"),
            ("0.5", 0, "1"),
            ("999.999", 2, "1000.00"),
            ("9.9", 0, "10"),
            ("12", 3, "12.000"),
            ("-0.001", 2, "0.00"),
            ("1.249", 1, "1.2"),
        ] {
            assert_eq!(round_decimal_str(n, d), want, "{n} to {d}");
        }
    }

    #[test]
    fn oversized_results_are_null_and_fast() {
        let start = std::time::Instant::now();
        let ctx = FnCtx::placeholder();
        let t = |s: &str| Value::Text(s.to_string());
        let n = Value::Int(1_000_000_000_000);
        assert_eq!(repeat(&[t("a"), n.clone()], &ctx).unwrap(), Value::Null);
        assert_eq!(space(std::slice::from_ref(&n), &ctx).unwrap(), Value::Null);
        assert_eq!(
            lpad(&[t("a"), n.clone(), t("b")], &ctx).unwrap(),
            Value::Null
        );
        assert_eq!(rpad(&[t("a"), n, t("b")], &ctx).unwrap(), Value::Null);
        assert!(start.elapsed() < std::time::Duration::from_secs(1));
    }
}
