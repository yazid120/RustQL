//! Built-in functions.

use rustql_sql::DataType;

/// What a type is, for type aggregation.
enum Kind {
    Integer,
    Double,
    Temporal,
    Text,
}

fn kind(ty: &DataType) -> Kind {
    match ty {
        DataType::TinyInt | DataType::Boolean | DataType::Int | DataType::BigInt => Kind::Integer,
        DataType::Double => Kind::Double,
        DataType::Date | DataType::DateTime => Kind::Temporal,
        DataType::Varchar(_) | DataType::Text => Kind::Text,
    }
}

/// The one type of a result made of values of types `tys` (the branches of
/// `CASE`, the arguments of `COALESCE`...); a `None` entry (a NULL) takes no
/// part:
/// - all integer: `BigInt`; integer and `Double`: `Double`;
/// - one temporal type: that type; `Date` with `DateTime`: `DateTime`;
/// - any text, or temporal with number: `Varchar` of the largest known
///   length (`Text` if one is `Text`);
/// - all `None`: `Varchar(0)`.
#[allow(dead_code)] // The functions of the next tasks use it.
pub(crate) fn aggregate_types(tys: &[Option<DataType>]) -> Option<DataType> {
    let known: Vec<&DataType> = tys.iter().flatten().collect();
    let all = |f: fn(&Kind) -> bool| known.iter().all(|t| f(&kind(t)));
    if known.is_empty() {
        return Some(DataType::Varchar(0));
    }
    if all(|k| matches!(k, Kind::Integer)) {
        return Some(DataType::BigInt);
    }
    if all(|k| matches!(k, Kind::Integer | Kind::Double)) {
        return Some(DataType::Double);
    }
    if all(|k| matches!(k, Kind::Temporal)) {
        return Some(if known.contains(&&DataType::DateTime) {
            DataType::DateTime
        } else {
            DataType::Date
        });
    }
    if known.contains(&&DataType::Text) {
        return Some(DataType::Text);
    }
    let longest = known
        .iter()
        .filter_map(|t| match t {
            DataType::Varchar(n) => Some(*n),
            _ => None,
        })
        .max();
    Some(DataType::Varchar(longest.unwrap_or(0)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use rustql_sql::DataType::{
        BigInt, Boolean, Date, DateTime, Double, Int, Text, TinyInt, Varchar,
    };

    #[test]
    fn aggregate_types_rules() {
        let cases: [(&[Option<DataType>], Option<DataType>); 16] = [
            // `None` entries are skipped.
            (&[None, Some(Int)], Some(BigInt)),
            // All integer: BIGINT.
            (&[Some(TinyInt), Some(Boolean), Some(Int)], Some(BigInt)),
            (&[Some(BigInt)], Some(BigInt)),
            // Integer and DOUBLE: DOUBLE.
            (&[Some(Int), None, Some(Double)], Some(Double)),
            (&[Some(Double), Some(Double)], Some(Double)),
            // A single temporal type: that type.
            (&[Some(Date), None, Some(Date)], Some(Date)),
            (&[Some(DateTime)], Some(DateTime)),
            // DATE with DATETIME: DATETIME.
            (&[Some(Date), Some(DateTime)], Some(DateTime)),
            // Any text: VARCHAR of the largest known length, or TEXT.
            (&[Some(Varchar(3)), Some(Varchar(10))], Some(Varchar(10))),
            (&[Some(Int), Some(Varchar(2))], Some(Varchar(2))),
            (&[Some(Varchar(3)), Some(Text)], Some(Text)),
            (&[Some(Date), Some(Varchar(4))], Some(Varchar(4))),
            // Temporal mixed with number: VARCHAR.
            (&[Some(Date), Some(Int)], Some(Varchar(0))),
            (
                &[Some(DateTime), Some(Double), Some(Varchar(30))],
                Some(Varchar(30)),
            ),
            // All `None`: VARCHAR(0).
            (&[None, None], Some(Varchar(0))),
            (&[], Some(Varchar(0))),
        ];
        for (tys, want) in cases {
            assert_eq!(aggregate_types(tys), want, "{tys:?}");
        }
    }
}
