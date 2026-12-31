//! Numeric functions. An integer argument keeps integer results (`ABS`,
//! `ROUND`, `TRUNCATE`, `MOD`, `GREATEST`, `LEAST`); everything else is a
//! `DOUBLE`. A domain error (`LN(0)`, `SQRT(-1)`) is NULL, a result that
//! does not fit (`POW(10, 400)`, `ABS` of the least `BIGINT`) is 1690.

use std::sync::atomic::{AtomicU64, Ordering};

use rustql_sql::DataType;

use super::string::round_decimal_str;
use super::{FnCtx, FnDef, aggregate_types, to_f64, to_i64, to_text};
use crate::error::Result;
use crate::eval::{bigint_overflow, date_arith_error, double_overflow, numeric};
use crate::value::Value;

/// A small std-only generator (xorshift64*), keyed by its seed.
#[derive(Debug, Clone)]
pub(crate) struct Rand {
    state: u64,
}

impl Rand {
    /// The generator a seed starts: the seed is scrambled (splitmix64), so
    /// close seeds give unrelated sequences, and never gives state 0.
    pub(crate) fn seeded(seed: u64) -> Rand {
        let mut z = seed.wrapping_add(0x9E37_79B9_7F4A_7C15);
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^= z >> 31;
        Rand {
            state: if z == 0 { 0x2545_F491_4F6C_DD1D } else { z },
        }
    }

    /// A generator seeded from the clock and a process-wide counter.
    pub(crate) fn from_clock() -> Rand {
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos() as u64);
        let n = COUNTER.fetch_add(1, Ordering::Relaxed);
        Rand::seeded(nanos ^ n.wrapping_mul(0xA24B_AED4_963E_E407))
    }

    /// The next value, in `[0, 1)`.
    pub(crate) fn next_f64(&mut self) -> f64 {
        let mut x = self.state;
        x ^= x >> 12;
        x ^= x << 25;
        x ^= x >> 27;
        self.state = x;
        let r = x.wrapping_mul(0x2545_F491_4F6C_DD1D);
        (r >> 11) as f64 / (1u64 << 53) as f64
    }
}

/// `RAND()` draws from the statement's one generator (seeded from the
/// clock). `RAND(n)` with a constant seed draws from the statement's
/// generator for seed `n`, started on first use and advanced by each call
/// (so `RAND(1)` and `RAND(2)` have streams of their own). Never
/// constant-folded.
fn rand(args: &[Value], ctx: &FnCtx) -> Result<Value> {
    let Some(seed) = args.first() else {
        let mut gen_ = ctx.rand.borrow_mut();
        let g = gen_.get_or_insert_with(Rand::from_clock);
        return Ok(Value::Double(g.next_f64()));
    };
    let seed = to_i64(seed)?.unwrap_or(0);
    let mut seeded = ctx.seeded.borrow_mut();
    let g = seeded
        .entry(seed)
        .or_insert_with(|| Rand::seeded(seed as u64));
    Ok(Value::Double(g.next_f64()))
}

/// `RAND(seed)` where the seed varies per row: each row starts a generator
/// from its own seed, so equal seeds give equal values (as MySQL does).
fn rand_per_row(args: &[Value], _: &FnCtx) -> Result<Value> {
    let seed = to_i64(arg(args, 0))?.unwrap_or(0);
    Ok(Value::Double(Rand::seeded(seed as u64).next_f64()))
}

/// `RAND` as a call with a non-constant seed runs (see `rand_per_row`).
pub(super) static RAND_PER_ROW: FnDef = FnDef {
    name: "RAND",
    aliases: &[],
    min_args: 0,
    max_args: Some(1),
    ret: double,
    call: rand_per_row,
};

// ---------------------------------------------------------------- types

fn is_integer(t: &Option<DataType>) -> bool {
    matches!(
        t,
        None | Some(DataType::TinyInt | DataType::Boolean | DataType::Int | DataType::BigInt)
    )
}

/// `BigInt` when the first argument is an integer (or NULL), else `Double`.
fn int_or_double(tys: &[Option<DataType>]) -> Option<DataType> {
    Some(if tys.first().is_none_or(is_integer) {
        DataType::BigInt
    } else {
        DataType::Double
    })
}

/// `BigInt` when every argument is an integer, else `Double`.
fn all_int_or_double(tys: &[Option<DataType>]) -> Option<DataType> {
    Some(if tys.iter().all(is_integer) {
        DataType::BigInt
    } else {
        DataType::Double
    })
}

fn big_int(_: &[Option<DataType>]) -> Option<DataType> {
    Some(DataType::BigInt)
}

fn double(_: &[Option<DataType>]) -> Option<DataType> {
    Some(DataType::Double)
}

// ---------------------------------------------------------------- helpers

fn arg(args: &[Value], i: usize) -> &Value {
    args.get(i).unwrap_or(&Value::Null)
}

/// `v` as a number (`Int` or `Double`): text its numeric prefix, a date
/// 1210; `None` for NULL.
fn number(v: &Value) -> Result<Option<Value>> {
    match v {
        Value::Null => Ok(None),
        Value::Date(_) | Value::DateTime(_) => Err(date_arith_error()),
        other => Ok(Some(numeric(other))),
    }
}

/// A `DOUBLE` result: NaN or infinity is 1690 (a call outside its domain
/// is NULL before it gets here).
fn finite(f: f64) -> Result<Value> {
    if !f.is_finite() {
        Err(double_overflow())
    } else {
        Ok(Value::Double(f))
    }
}

/// The number `v` as `f64`, `None` for NULL.
fn float(v: &Value) -> Result<Option<f64>> {
    to_f64(v)
}

// ---------------------------------------------------------------- rounding

/// `x` as plain decimal digits (Rust's shortest form, never an exponent),
/// without sign.
fn plain(x: f64) -> String {
    x.abs().to_string()
}

/// `digits` (an unsigned plain decimal) with the point moved `n` places left.
fn shift_left(digits: &str, n: usize) -> String {
    let (int_part, frac) = digits.split_once('.').unwrap_or((digits, ""));
    let padded = format!("{int_part:0>width$}", width = n + 1);
    let (head, tail) = padded.split_at(padded.len() - n);
    format!("{head}.{tail}{frac}")
}

/// Beyond this many digits either side of the point every `f64` has none.
const MAX_DIGITS: i32 = 330;

/// Rounds or truncates `x` at `digits` places (negative: left of the point)
/// on its shortest decimal representation.
fn cut(x: f64, digits: i32, half_away: bool) -> f64 {
    if !x.is_finite() {
        return x;
    }
    let neg = x < 0.0;
    let plain = plain(x);
    let text = if digits >= 0 {
        if digits > MAX_DIGITS {
            return x;
        }
        let places = digits as usize;
        if half_away {
            round_decimal_str(&plain, places)
        } else {
            match plain.split_once('.') {
                Some((i, f)) => {
                    let f: String = f.chars().take(places).collect();
                    if f.is_empty() {
                        i.to_string()
                    } else {
                        format!("{i}.{f}")
                    }
                }
                None => plain,
            }
        }
    } else {
        let n = digits.unsigned_abs() as usize;
        if n > MAX_DIGITS as usize {
            return 0.0;
        }
        let shifted = shift_left(&plain, n);
        let whole = if half_away {
            round_decimal_str(&shifted, 0)
        } else {
            shifted
                .split_once('.')
                .map_or(shifted.clone(), |(i, _)| i.to_string())
        };
        format!("{whole}{}", "0".repeat(n))
    };
    let r: f64 = text.parse().unwrap_or(0.0);
    if r == 0.0 {
        0.0
    } else if neg {
        -r
    } else {
        r
    }
}

/// `x` rounded to `digits` places, half away from zero, on the shortest
/// decimal representation of `x` (`2.675` to 2 places is `2.68`).
pub(crate) fn round_half_away(x: f64, digits: i32) -> f64 {
    cut(x, digits, true)
}

/// An integer cut at `digits < 0` places left of the point.
fn cut_int(x: i64, digits: i32, half_away: bool) -> Result<i64> {
    let n = digits.unsigned_abs();
    if n > 19 {
        return Ok(0);
    }
    let p = 10i128.pow(n);
    let x = i128::from(x);
    let rem = x % p;
    let mut r = x - rem;
    if half_away && rem.abs() * 2 >= p {
        r += if x < 0 { -p } else { p };
    }
    i64::try_from(r).map_err(|_| bigint_overflow())
}

fn round_like(args: &[Value], half_away: bool) -> Result<Value> {
    let Some(x) = number(arg(args, 0))? else {
        return Ok(Value::Null);
    };
    let digits = match args.get(1) {
        Some(d) => match to_i64(d)? {
            Some(d) => d.clamp(-1000, 1000) as i32,
            None => return Ok(Value::Null),
        },
        None => 0,
    };
    Ok(match x {
        Value::Int(i) if digits >= 0 => Value::Int(i),
        Value::Int(i) => Value::Int(cut_int(i, digits, half_away)?),
        other => {
            let f = to_f64(&other)?.unwrap_or(0.0);
            Value::Double(if half_away {
                round_half_away(f, digits)
            } else {
                cut(f, digits, false)
            })
        }
    })
}

fn round(args: &[Value], _: &FnCtx) -> Result<Value> {
    round_like(args, true)
}

fn truncate(args: &[Value], _: &FnCtx) -> Result<Value> {
    round_like(args, false)
}

// ---------------------------------------------------------------- one argument

fn abs(args: &[Value], _: &FnCtx) -> Result<Value> {
    Ok(match number(arg(args, 0))? {
        None => Value::Null,
        Some(Value::Int(i)) => Value::Int(i.checked_abs().ok_or_else(bigint_overflow)?),
        Some(Value::Double(d)) => Value::Double(d.abs()),
        Some(other) => other,
    })
}

fn sign(args: &[Value], _: &FnCtx) -> Result<Value> {
    Ok(match number(arg(args, 0))? {
        None => Value::Null,
        Some(Value::Int(i)) => Value::Int(i.signum()),
        Some(Value::Double(d)) if d > 0.0 => Value::Int(1),
        Some(Value::Double(d)) if d < 0.0 => Value::Int(-1),
        Some(_) => Value::Int(0),
    })
}

/// `floor` or `ceil` of an integer-valued result in the range of `BIGINT`.
fn to_bigint(f: f64) -> Result<Value> {
    if (-9_223_372_036_854_775_808.0..9_223_372_036_854_775_808.0).contains(&f) {
        Ok(Value::Int(f as i64))
    } else {
        Err(bigint_overflow())
    }
}

fn floor(args: &[Value], _: &FnCtx) -> Result<Value> {
    match number(arg(args, 0))? {
        None => Ok(Value::Null),
        Some(Value::Double(d)) => to_bigint(d.floor()),
        Some(other) => Ok(other),
    }
}

fn ceil(args: &[Value], _: &FnCtx) -> Result<Value> {
    match number(arg(args, 0))? {
        None => Ok(Value::Null),
        Some(Value::Double(d)) => to_bigint(d.ceil()),
        Some(other) => Ok(other),
    }
}

fn mod_(args: &[Value], _: &FnCtx) -> Result<Value> {
    let (Some(a), Some(b)) = (number(arg(args, 0))?, number(arg(args, 1))?) else {
        return Ok(Value::Null);
    };
    Ok(match (a, b) {
        (Value::Int(_), Value::Int(0)) => Value::Null,
        (Value::Int(a), Value::Int(b)) => Value::Int(a.wrapping_rem(b)),
        (a, b) => {
            let (a, b) = (to_f64(&a)?.unwrap_or(0.0), to_f64(&b)?.unwrap_or(0.0));
            if b == 0.0 {
                Value::Null
            } else {
                finite(a % b)?
            }
        }
    })
}

/// A one-argument function of a `f64`, NULL outside `domain`.
fn unary(args: &[Value], domain: fn(f64) -> bool, f: fn(f64) -> f64) -> Result<Value> {
    match float(arg(args, 0))? {
        Some(x) if domain(x) => finite(f(x)),
        _ => Ok(Value::Null),
    }
}

fn sqrt(args: &[Value], _: &FnCtx) -> Result<Value> {
    unary(args, |x| x >= 0.0, f64::sqrt)
}

fn exp(args: &[Value], _: &FnCtx) -> Result<Value> {
    unary(args, |_| true, f64::exp)
}

fn ln(args: &[Value], _: &FnCtx) -> Result<Value> {
    unary(args, |x| x > 0.0, f64::ln)
}

fn log2(args: &[Value], _: &FnCtx) -> Result<Value> {
    unary(args, |x| x > 0.0, f64::log2)
}

fn log10(args: &[Value], _: &FnCtx) -> Result<Value> {
    unary(args, |x| x > 0.0, f64::log10)
}

fn log(args: &[Value], ctx: &FnCtx) -> Result<Value> {
    let [b, x] = args else {
        return ln(args, ctx);
    };
    let (Some(b), Some(x)) = (float(b)?, float(x)?) else {
        return Ok(Value::Null);
    };
    if b <= 0.0 || b == 1.0 || x <= 0.0 {
        return Ok(Value::Null);
    }
    finite(if b == 2.0 {
        x.log2()
    } else if b == 10.0 {
        x.log10()
    } else {
        x.ln() / b.ln()
    })
}

fn pow(args: &[Value], _: &FnCtx) -> Result<Value> {
    let (Some(x), Some(y)) = (float(arg(args, 0))?, float(arg(args, 1))?) else {
        return Ok(Value::Null);
    };
    finite(x.powf(y))
}

fn pi(_: &[Value], _: &FnCtx) -> Result<Value> {
    Ok(Value::Double(std::f64::consts::PI))
}

// ---------------------------------------------------------------- GREATEST, LEAST

/// The largest (`want_max`) or least argument, NULL if any is NULL: as
/// strings if one is text or a date meets a number, else as numbers or
/// dates. The value is the winning argument (the result type converts it).
fn extreme(args: &[Value], want_max: bool) -> Result<Value> {
    if args.contains(&Value::Null) {
        return Ok(Value::Null);
    }
    let temporal = |v: &Value| matches!(v, Value::Date(_) | Value::DateTime(_));
    let text = args.iter().any(|v| matches!(v, Value::Text(_)))
        || (args.iter().any(temporal) && !args.iter().all(temporal));
    let pick = |ord: std::cmp::Ordering| if want_max { ord.is_gt() } else { ord.is_lt() };
    if text {
        let mut best: Option<String> = None;
        for v in args {
            let s = to_text(v).unwrap_or_default();
            if best
                .as_ref()
                .is_none_or(|b| pick(s.as_bytes().cmp(b.as_bytes())))
            {
                best = Some(s);
            }
        }
        return Ok(best.map_or(Value::Null, Value::Text));
    }
    let key = |v: &Value| -> Result<f64> {
        Ok(match v {
            Value::Date(d) => f64::from(*d) * 86_400.0,
            Value::DateTime(s) => *s as f64,
            other => to_f64(other)?.unwrap_or(0.0),
        })
    };
    let mut best: Option<(&Value, f64)> = None;
    for v in args {
        let k = key(v)?;
        let better = match (&best, v) {
            (None, _) => true,
            // Integers compare exactly.
            (Some((Value::Int(b), _)), Value::Int(i)) => pick(i.cmp(b)),
            (Some((_, bk)), _) => pick(k.total_cmp(bk)),
        };
        if better {
            best = Some((v, k));
        }
    }
    Ok(best.map_or(Value::Null, |(v, _)| v.clone()))
}

fn greatest(args: &[Value], _: &FnCtx) -> Result<Value> {
    extreme(args, true)
}

fn least(args: &[Value], _: &FnCtx) -> Result<Value> {
    extreme(args, false)
}

pub(super) const FUNCTIONS: &[FnDef] = &[
    FnDef {
        name: "ABS",
        aliases: &[],
        min_args: 1,
        max_args: Some(1),
        ret: int_or_double,
        call: abs,
    },
    FnDef {
        name: "SIGN",
        aliases: &[],
        min_args: 1,
        max_args: Some(1),
        ret: big_int,
        call: sign,
    },
    FnDef {
        name: "ROUND",
        aliases: &[],
        min_args: 1,
        max_args: Some(2),
        ret: int_or_double,
        call: round,
    },
    FnDef {
        name: "TRUNCATE",
        aliases: &[],
        min_args: 2,
        max_args: Some(2),
        ret: int_or_double,
        call: truncate,
    },
    FnDef {
        name: "FLOOR",
        aliases: &[],
        min_args: 1,
        max_args: Some(1),
        ret: big_int,
        call: floor,
    },
    FnDef {
        name: "CEIL",
        aliases: &["CEILING"],
        min_args: 1,
        max_args: Some(1),
        ret: big_int,
        call: ceil,
    },
    FnDef {
        name: "MOD",
        aliases: &[],
        min_args: 2,
        max_args: Some(2),
        ret: all_int_or_double,
        call: mod_,
    },
    FnDef {
        name: "POW",
        aliases: &["POWER"],
        min_args: 2,
        max_args: Some(2),
        ret: double,
        call: pow,
    },
    FnDef {
        name: "SQRT",
        aliases: &[],
        min_args: 1,
        max_args: Some(1),
        ret: double,
        call: sqrt,
    },
    FnDef {
        name: "EXP",
        aliases: &[],
        min_args: 1,
        max_args: Some(1),
        ret: double,
        call: exp,
    },
    FnDef {
        name: "LN",
        aliases: &[],
        min_args: 1,
        max_args: Some(1),
        ret: double,
        call: ln,
    },
    FnDef {
        name: "LOG",
        aliases: &[],
        min_args: 1,
        max_args: Some(2),
        ret: double,
        call: log,
    },
    FnDef {
        name: "LOG2",
        aliases: &[],
        min_args: 1,
        max_args: Some(1),
        ret: double,
        call: log2,
    },
    FnDef {
        name: "LOG10",
        aliases: &[],
        min_args: 1,
        max_args: Some(1),
        ret: double,
        call: log10,
    },
    FnDef {
        name: "PI",
        aliases: &[],
        min_args: 0,
        max_args: Some(0),
        ret: double,
        call: pi,
    },
    FnDef {
        name: "RAND",
        aliases: &[],
        min_args: 0,
        max_args: Some(1),
        ret: double,
        call: rand,
    },
    FnDef {
        name: "GREATEST",
        aliases: &[],
        min_args: 1,
        max_args: None,
        ret: aggregate_types,
        call: greatest,
    },
    FnDef {
        name: "LEAST",
        aliases: &[],
        min_args: 1,
        max_args: None,
        ret: aggregate_types,
        call: least,
    },
];

#[cfg(test)]
mod tests {
    use super::*;
    use crate::database::{Database, QueryResult};
    use crate::test_util::tmp;

    fn table(n: i64) -> (crate::test_util::TempPath, Database) {
        let (g, p) = tmp();
        let mut db = Database::open(&p).unwrap();
        db.execute("CREATE TABLE t (id INT PRIMARY KEY)").unwrap();
        let rows: Vec<String> = (1..=n).map(|i| format!("({i})")).collect();
        db.execute(&format!("INSERT INTO t VALUES {}", rows.join(", ")))
            .unwrap();
        (g, db)
    }

    fn rows(db: &mut Database, sql: &str) -> Vec<Vec<Value>> {
        match db.execute(sql).unwrap().pop() {
            Some(QueryResult::Rows { rows, .. }) => rows,
            other => panic!("{sql}: expected rows, got {other:?}"),
        }
    }

    fn count(db: &mut Database, sql: &str) -> i64 {
        match rows(db, sql)[0][0] {
            Value::Int(n) => n,
            ref v => panic!("{sql}: {v:?}"),
        }
    }

    #[test]
    fn rand_differs_per_row() {
        let (_g, mut db) = table(100);
        for vectorized in ["OFF", "ON"] {
            db.execute(&format!("SET rustql_vectorized = {vectorized}"))
                .unwrap();
            assert!(count(&mut db, "SELECT COUNT(DISTINCT RAND()) FROM t") > 90);
            assert!(count(&mut db, "SELECT COUNT(DISTINCT RAND(3)) FROM t") > 90);
        }
    }

    #[test]
    fn rand_seed_repeatable() {
        let (_g, mut db) = table(100);
        for vectorized in ["OFF", "ON"] {
            db.execute(&format!("SET rustql_vectorized = {vectorized}"))
                .unwrap();
            let sql = "SELECT RAND(7) FROM t LIMIT 3";
            let (a, b) = (rows(&mut db, sql), rows(&mut db, sql));
            assert_eq!(a, b);
            assert_ne!(a[0], a[1]);
            assert_ne!(rows(&mut db, "SELECT RAND(8) FROM t LIMIT 3"), a);
        }
    }

    #[test]
    fn rand_subquery_not_cached() {
        let (_g, mut db) = table(100);
        let sqls = [
            "SELECT COUNT(DISTINCT (SELECT RAND())) FROM t",
            "SELECT COUNT(DISTINCT (SELECT RAND() + 0 * t.id)) FROM t",
            "SELECT COUNT(DISTINCT (SELECT (SELECT RAND()))) FROM t",
        ];
        for sql in sqls {
            assert!(count(&mut db, sql) > 90, "{sql}");
        }
        // Without RAND the uncorrelated subquery is still evaluated once.
        assert_eq!(
            count(&mut db, "SELECT COUNT(DISTINCT (SELECT 1)) FROM t"),
            1
        );
    }

    #[test]
    fn seeded_rand_streams_over_many_rows() {
        let (_g, mut db) = table(3036);
        let mut seen = Vec::new();
        for vectorized in ["OFF", "ON"] {
            db.execute(&format!("SET rustql_vectorized = {vectorized}"))
                .unwrap();
            assert_eq!(
                count(&mut db, "SELECT COUNT(DISTINCT RAND(1)) FROM t"),
                3036,
                "{vectorized}"
            );
            assert_eq!(
                count(&mut db, "SELECT COUNT(DISTINCT RAND(1) + RAND(2)) FROM t"),
                3036,
                "{vectorized}"
            );
            seen.push(rows(&mut db, "SELECT RAND(1), RAND(2) FROM t ORDER BY id"));
        }
        assert_eq!(seen[0], seen[1]);
        assert_ne!(seen[0][0][0], seen[0][0][1]);
    }

    #[test]
    fn rand_with_a_row_seed_reseeds_every_row() {
        let (_g, mut db) = table(12);
        for vectorized in ["OFF", "ON"] {
            db.execute(&format!("SET rustql_vectorized = {vectorized}"))
                .unwrap();
            let r = rows(&mut db, "SELECT RAND(id DIV 3) FROM t ORDER BY id");
            assert_eq!(r[0], r[1], "{vectorized}");
            assert_eq!(r[3], r[4]);
            assert_eq!(r[2], r[3]);
            assert_ne!(r[1], r[2]);
            assert_eq!(
                count(&mut db, "SELECT COUNT(DISTINCT RAND(id DIV 3)) FROM t"),
                5
            );
        }
    }

    #[test]
    fn rand_in_a_derived_table_of_a_subquery_is_not_cached() {
        let (_g, mut db) = table(100);
        let sql = "SELECT COUNT(DISTINCT (SELECT r FROM (SELECT RAND() r) d)) FROM t";
        assert!(count(&mut db, sql) > 90);
    }

    #[test]
    fn overflows_are_1690() {
        let (_g, mut db) = table(1);
        for sql in [
            "SELECT POW(-8, 0.5)",
            "SELECT ROUND(9223372036854775807, -1)",
            "SELECT ROUND(-9223372036854775807 - 1, -1)",
        ] {
            let e = db.execute(sql).unwrap_err().to_string();
            assert!(e.starts_with("ERROR 1690"), "{sql}: {e}");
        }
        // Toward zero it fits.
        assert_eq!(
            rows(&mut db, "SELECT TRUNCATE(-9223372036854775807 - 1, -1)")[0][0],
            Value::Int(-9_223_372_036_854_775_800)
        );
        assert_eq!(
            rows(&mut db, "SELECT TRUNCATE(9223372036854775807, -1)")[0][0],
            Value::Int(9_223_372_036_854_775_800)
        );
    }

    #[test]
    fn rounding_on_the_decimal_digits() {
        for (x, d, want) in [
            (2.5, 0, 3.0),
            (-2.5, 0, -3.0),
            (2.675, 2, 2.68),
            (1234.5678, -2, 1200.0),
            (5.0, -1, 10.0),
            (0.4, -1, 0.0),
            (-0.4, 0, 0.0),
            (1e20, 2, 1e20),
        ] {
            assert_eq!(round_half_away(x, d), want, "{x} to {d}");
        }
        assert_eq!(cut(-1.999, 1, false), -1.9);
        assert_eq!(cut(1234.5, -2, false), 1200.0);
        assert_eq!(cut_int(122, -2, false).unwrap(), 100);
        assert_eq!(cut_int(-155, -1, true).unwrap(), -160);
    }
}
