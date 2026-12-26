//! Column histograms (MySQL 8's `ANALYZE TABLE ... UPDATE HISTOGRAM`): a
//! singleton histogram (one entry per distinct value) when the column has
//! at most as many distinct values as buckets, else an equi-height one
//! (buckets of about the same number of rows, a value never split across
//! two). Built from every row of the column.

use crate::query::keys::sort_cmp;
use crate::value::Value;

/// Buckets when `WITH n BUCKETS` is not given.
pub(crate) const DEFAULT_BUCKETS: usize = 100;
/// The most buckets `WITH n BUCKETS` accepts.
pub(crate) const MAX_BUCKETS: usize = 1024;
/// Strings are kept (and compared) as their first this many characters.
pub(crate) const MAX_STRING_CHARS: usize = 42;

#[derive(Debug, Clone, PartialEq)]
pub(crate) enum Histogram {
    /// (value, cumulative fraction of non-NULL rows up to and including it), ascending.
    Singleton {
        values: Vec<(Value, f64)>,
        null_fraction: f64,
    },
    /// (lower, upper, cumulative fraction, distinct values in bucket), ascending.
    EquiHeight {
        buckets: Vec<(Value, Value, f64, u64)>,
        null_fraction: f64,
    },
}

/// `v` as the histogram keeps it: a string cut to `MAX_STRING_CHARS` characters.
fn truncated(v: &Value) -> Value {
    match v {
        Value::Text(s) if s.chars().count() > MAX_STRING_CHARS => {
            Value::Text(s.chars().take(MAX_STRING_CHARS).collect())
        }
        other => other.clone(),
    }
}

/// `v` on a number line, for interpolating inside a bucket.
fn as_number(v: &Value) -> Option<f64> {
    let n = match v {
        Value::Int(i) => *i as f64,
        Value::Double(d) => *d,
        Value::Date(d) => f64::from(*d),
        Value::DateTime(t) => *t as f64,
        _ => return None,
    };
    n.is_finite().then_some(n)
}

impl Histogram {
    /// Builds the histogram of a column's values (NULLs included) with at
    /// most `buckets` buckets (at least 1).
    pub fn build(values: Vec<Value>, buckets: usize) -> Histogram {
        let total = values.len();
        let mut present: Vec<Value> = values
            .iter()
            .filter(|v| !matches!(v, Value::Null))
            .map(truncated)
            .collect();
        let null_fraction = if total == 0 {
            0.0
        } else {
            (total - present.len()) as f64 / total as f64
        };
        present.sort_by(sort_cmp);
        let n = present.len();
        // (value, rows) per distinct value.
        let mut groups: Vec<(Value, usize)> = Vec::new();
        for v in present {
            match groups.last_mut() {
                Some((last, count)) if sort_cmp(last, &v).is_eq() => *count += 1,
                _ => groups.push((v, 1)),
            }
        }
        let buckets = buckets.max(1);
        if groups.len() <= buckets {
            let mut seen = 0;
            let values = groups
                .into_iter()
                .map(|(v, count)| {
                    seen += count;
                    (v, seen as f64 / n as f64)
                })
                .collect();
            return Histogram::Singleton {
                values,
                null_fraction,
            };
        }
        // Close a bucket once it holds a bucket's share of the rows.
        let target = n.div_ceil(buckets);
        let mut out: Vec<(Value, Value, f64, u64)> = Vec::new();
        let (mut seen, mut in_bucket, mut distinct) = (0, 0, 0u64);
        let mut lower: Option<Value> = None;
        for (i, (v, count)) in groups.iter().enumerate() {
            lower.get_or_insert_with(|| v.clone());
            seen += count;
            in_bucket += count;
            distinct += 1;
            if in_bucket >= target || i + 1 == groups.len() {
                let lo = lower.take().unwrap_or_else(|| v.clone());
                out.push((lo, v.clone(), seen as f64 / n as f64, distinct));
                in_bucket = 0;
                distinct = 0;
            }
        }
        Histogram::EquiHeight {
            buckets: out,
            null_fraction,
        }
    }

    /// The fraction of all rows equal to `v`.
    pub fn eq_fraction(&self, v: &Value) -> f64 {
        if matches!(v, Value::Null) {
            return self.null_fraction();
        }
        let v = truncated(v);
        let non_null = 1.0 - self.null_fraction();
        let f = match self {
            Histogram::Singleton { values, .. } => {
                let mut prev = 0.0;
                let mut found = 0.0;
                for (x, cum) in values {
                    if sort_cmp(x, &v).is_eq() {
                        found = cum - prev;
                        break;
                    }
                    prev = *cum;
                }
                found
            }
            Histogram::EquiHeight { buckets, .. } => {
                let mut prev = 0.0;
                let mut found = 0.0;
                for (lo, hi, cum, distinct) in buckets {
                    if sort_cmp(&v, lo).is_ge() && sort_cmp(&v, hi).is_le() {
                        found = (cum - prev) / (*distinct).max(1) as f64;
                        break;
                    }
                    prev = *cum;
                }
                found
            }
        };
        (f * non_null).clamp(0.0, 1.0)
    }

    /// The fraction of all rows between the bounds (a bool is whether the
    /// bound itself is inside); a missing bound is open. NULL rows are
    /// never in a range.
    pub fn range_fraction(
        &self,
        lower: Option<(&Value, bool)>,
        upper: Option<(&Value, bool)>,
    ) -> f64 {
        let non_null = 1.0 - self.null_fraction();
        if self.is_empty() {
            return 0.0;
        }
        let hi = match upper {
            None => 1.0,
            Some((v, inclusive)) => self.cdf(&truncated(v), inclusive),
        };
        let lo = match lower {
            None => 0.0,
            Some((v, inclusive)) => self.cdf(&truncated(v), !inclusive),
        };
        ((hi - lo).max(0.0) * non_null).clamp(0.0, 1.0)
    }

    pub fn null_fraction(&self) -> f64 {
        match self {
            Histogram::Singleton { null_fraction, .. }
            | Histogram::EquiHeight { null_fraction, .. } => *null_fraction,
        }
    }

    /// The distinct non-NULL values the histogram saw.
    pub fn distinct(&self) -> u64 {
        match self {
            Histogram::Singleton { values, .. } => values.len() as u64,
            Histogram::EquiHeight { buckets, .. } => buckets.iter().map(|b| b.3).sum(),
        }
    }

    fn is_empty(&self) -> bool {
        match self {
            Histogram::Singleton { values, .. } => values.is_empty(),
            Histogram::EquiHeight { buckets, .. } => buckets.is_empty(),
        }
    }

    /// The fraction of non-NULL rows below `v` (`or_equal`: up to and
    /// including it).
    fn cdf(&self, v: &Value, or_equal: bool) -> f64 {
        match self {
            Histogram::Singleton { values, .. } => values
                .iter()
                .take_while(|(x, _)| {
                    let c = sort_cmp(x, v);
                    c.is_lt() || (or_equal && c.is_eq())
                })
                .last()
                .map_or(0.0, |(_, cum)| *cum),
            Histogram::EquiHeight { buckets, .. } => {
                let mut prev = 0.0;
                for (lo, hi, cum, distinct) in buckets {
                    let frac = cum - prev;
                    if sort_cmp(v, lo).is_lt() {
                        return prev;
                    }
                    if sort_cmp(v, hi).is_le() {
                        let eq = frac / (*distinct).max(1) as f64;
                        let below = if sort_cmp(v, lo).is_eq() {
                            prev
                        } else if sort_cmp(v, hi).is_eq() {
                            (prev + frac - eq).max(prev)
                        } else {
                            // Inside the bucket: interpolate when the
                            // values are numbers, else assume the middle.
                            let pos = match (as_number(lo), as_number(hi), as_number(v)) {
                                (Some(l), Some(h), Some(x)) if h > l => {
                                    ((x - l) / (h - l)).clamp(0.0, 1.0)
                                }
                                _ => 0.5,
                            };
                            prev + frac * pos
                        };
                        return if or_equal {
                            (below + eq).min(*cum)
                        } else {
                            below
                        };
                    }
                    prev = *cum;
                }
                prev
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ints(it: impl IntoIterator<Item = i64>) -> Vec<Value> {
        it.into_iter().map(Value::Int).collect()
    }

    #[test]
    fn singleton_when_few_distinct() {
        let h = Histogram::build(ints([1, 1, 2, 3, 3, 3]), 10);
        assert!(matches!(h, Histogram::Singleton { .. }), "{h:?}");
        assert_eq!(h.eq_fraction(&Value::Int(3)), 0.5);
        assert_eq!(h.eq_fraction(&Value::Int(4)), 0.0);
        assert_eq!(h.range_fraction(None, Some((&Value::Int(2), true))), 0.5);
        assert_eq!(
            h.range_fraction(None, Some((&Value::Int(2), false))),
            2.0 / 6.0
        );
        assert_eq!(h.range_fraction(Some((&Value::Int(2), false)), None), 0.5);
        assert_eq!(h.null_fraction(), 0.0);
    }

    #[test]
    fn nulls_scale_the_fractions() {
        let mut v = ints([1, 2, 2, 3]);
        v.extend(std::iter::repeat_n(Value::Null, 4));
        let h = Histogram::build(v, 10);
        assert_eq!(h.null_fraction(), 0.5);
        assert_eq!(h.eq_fraction(&Value::Int(2)), 0.25);
        assert_eq!(h.range_fraction(None, None), 0.5);
    }

    #[test]
    fn equi_height_fractions() {
        let h = Histogram::build(ints(1..=10_000), 100);
        let Histogram::EquiHeight { buckets, .. } = &h else {
            panic!("{h:?}")
        };
        assert_eq!(buckets.len(), 100);
        let r = h.range_fraction(
            Some((&Value::Int(2500), true)),
            Some((&Value::Int(5000), true)),
        );
        assert!((r - 0.25).abs() <= 0.02, "{r}");
        let e = h.eq_fraction(&Value::Int(42));
        assert!((0.00005..=0.0005).contains(&e), "{e}");
        assert_eq!(h.eq_fraction(&Value::Int(20_000)), 0.0);
        assert_eq!(h.range_fraction(None, None), 1.0);
    }

    #[test]
    fn equi_height_never_splits_a_value() {
        // 5000 copies of 1, then 2..=1001 once each, 10 buckets.
        let mut v = ints(std::iter::repeat_n(1, 5000));
        v.extend(ints(2..=1001));
        let h = Histogram::build(v, 10);
        let Histogram::EquiHeight { buckets, .. } = &h else {
            panic!("{h:?}")
        };
        for w in buckets.windows(2) {
            assert!(sort_cmp(&w[0].1, &w[1].0).is_lt(), "{buckets:?}");
        }
        let e = h.eq_fraction(&Value::Int(1));
        assert!(e > 0.8, "{e}");
    }

    #[test]
    fn histogram_degenerate_columns() {
        let finite = |h: &Histogram| {
            for v in [Value::Int(1), Value::Null, Value::Text("x".into())] {
                assert!(h.eq_fraction(&v).is_finite());
            }
            assert!(h.range_fraction(None, None).is_finite());
            assert!(
                h.range_fraction(Some((&Value::Int(1), true)), Some((&Value::Int(0), true)))
                    .is_finite()
            );
            assert!(h.null_fraction().is_finite());
        };
        // All NULL.
        let h = Histogram::build(vec![Value::Null; 5], 10);
        finite(&h);
        assert_eq!(h.null_fraction(), 1.0);
        assert_eq!(h.eq_fraction(&Value::Int(1)), 0.0);
        assert_eq!(h.range_fraction(None, None), 0.0);
        // One distinct value.
        let h = Histogram::build(ints([7, 7, 7]), 10);
        finite(&h);
        assert_eq!(h.eq_fraction(&Value::Int(7)), 1.0);
        assert_eq!(h.range_fraction(Some((&Value::Int(7), true)), None), 1.0);
        assert_eq!(h.range_fraction(Some((&Value::Int(7), false)), None), 0.0);
        let h = Histogram::build(ints([7, 7, 7]), 1);
        finite(&h);
        assert_eq!(h.eq_fraction(&Value::Int(7)), 1.0);
        // Empty input.
        let h = Histogram::build(Vec::new(), 10);
        finite(&h);
        assert_eq!(h.null_fraction(), 0.0);
        assert_eq!(h.eq_fraction(&Value::Int(1)), 0.0);
        assert_eq!(h.range_fraction(None, None), 0.0);
        // A long string is kept as its first 42 characters.
        let long = "é".repeat(100);
        let h = Histogram::build(vec![Value::Text(long.clone())], 10);
        finite(&h);
        let Histogram::Singleton { values, .. } = &h else {
            panic!("{h:?}")
        };
        assert_eq!(values[0].0, Value::Text("é".repeat(MAX_STRING_CHARS)));
        assert_eq!(h.eq_fraction(&Value::Text(long)), 1.0);
        // One bucket over many values.
        let h = Histogram::build(ints(1..=100), 1);
        finite(&h);
        assert_eq!(h.range_fraction(None, None), 1.0);
    }
}
