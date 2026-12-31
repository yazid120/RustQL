//! Column types of a result set, for the wire protocol's column definitions.
//!
//! A select-list output gets its type when the plan is made (`expr_type`):
//! a plain column takes its table column's declared type and flags, a few
//! expressions have a certain type. The rest are filled from the first
//! non-NULL value of the column (`fill_from_rows`); results not made by a
//! `SELECT` (SHOW, DESCRIBE, EXPLAIN) are typed from their values only.

use rustql_sql::{AggFunc, BinaryOp, DataType, Expr, Literal, UnaryOp};

use crate::query::bind::BoundTable;
use crate::value::Value;

/// The type of one result column.
#[derive(Debug, Clone, PartialEq)]
pub struct ColumnType {
    /// None: every value is NULL / unknown (MySQL's NULL type).
    pub ty: Option<DataType>,
    pub not_null: bool,
    pub primary_key: bool,
    pub auto_increment: bool,
}

impl ColumnType {
    /// A column of type `ty` without flags.
    pub(crate) fn of(ty: Option<DataType>) -> ColumnType {
        ColumnType {
            ty,
            not_null: false,
            primary_key: false,
            auto_increment: false,
        }
    }
}

/// The declared type and flags of the table column a qualified column
/// reference names, if it names one. A derived table's column has its
/// query's result type, and is never a key.
fn column_type(table: Option<&str>, name: &str, tables: &[BoundTable]) -> Option<ColumnType> {
    let t = tables.iter().find(|t| Some(t.label.as_str()) == table)?;
    let i = t
        .def
        .columns
        .iter()
        .position(|c| c.name.eq_ignore_ascii_case(name))?;
    if let Some(d) = &t.derived {
        let ty = d.planned.types.get(i)?;
        return Some(ColumnType {
            primary_key: false,
            auto_increment: false,
            ..ty.clone()
        });
    }
    let c = t.def.columns.get(i)?;
    Some(ColumnType {
        ty: Some(c.ty.clone()),
        not_null: !c.nullable,
        primary_key: t.def.primary_key.contains(&i),
        auto_increment: c.auto_increment,
    })
}

fn is_integer(ty: &DataType) -> bool {
    matches!(
        ty,
        DataType::TinyInt | DataType::Boolean | DataType::Int | DataType::BigInt
    )
}

/// The type of select-list output `e` (qualified over `tables`) when it is
/// cheap and certain; `ty: None` otherwise (a scalar subquery's comes from
/// its values).
pub(crate) fn expr_type(e: &Expr, tables: &[BoundTable]) -> ColumnType {
    use BinaryOp as B;
    let ty = match e {
        Expr::Column { table, name, .. } => {
            if let Some(t) = column_type(table.as_deref(), name, tables) {
                return t;
            }
            None
        }
        Expr::Binary {
            op:
                B::Or | B::And | B::Eq | B::NullSafeEq | B::NotEq | B::Lt | B::LtEq | B::Gt | B::GtEq,
            ..
        }
        | Expr::Unary {
            op: UnaryOp::Not, ..
        }
        | Expr::IsNull { .. }
        | Expr::IsBool { .. }
        | Expr::Like { .. }
        | Expr::InList { .. }
        | Expr::Between { .. }
        | Expr::Exists { .. }
        | Expr::InSubquery { .. }
        | Expr::Quantified { .. }
        | Expr::Aggregate {
            func: AggFunc::Count,
            ..
        } => Some(DataType::BigInt),
        Expr::Aggregate {
            func: AggFunc::Avg, ..
        } => Some(DataType::Double),
        Expr::Aggregate {
            func: func @ (AggFunc::Sum | AggFunc::Min | AggFunc::Max),
            arg: Some(arg),
            ..
        } => match &**arg {
            Expr::Column { table, name, .. } => column_type(table.as_deref(), name, tables)
                .and_then(|c| c.ty)
                .and_then(|ty| match func {
                    AggFunc::Sum if is_integer(&ty) => Some(DataType::BigInt),
                    AggFunc::Sum if ty == DataType::Double => Some(DataType::Double),
                    AggFunc::Sum => None,
                    _ => Some(ty),
                }),
            _ => None,
        },
        Expr::Literal(Literal::Str(s)) => Some(DataType::Varchar(
            u32::try_from(s.chars().count()).unwrap_or(u32::MAX),
        )),
        Expr::Literal(Literal::Int(_)) => Some(DataType::BigInt),
        _ => None,
    };
    ColumnType::of(ty)
}

/// The type a value of this kind has; None for NULL.
fn value_type(v: &Value) -> Option<DataType> {
    match v {
        Value::Null => None,
        Value::Int(_) => Some(DataType::BigInt),
        Value::Double(_) => Some(DataType::Double),
        Value::Text(_) => Some(DataType::Text),
        Value::Date(_) => Some(DataType::Date),
        Value::DateTime(_) => Some(DataType::DateTime),
    }
}

/// Gives each column still without a type the type of its first non-NULL
/// value in `rows`, if it has one.
pub(crate) fn fill_from_rows(types: &mut [ColumnType], rows: &[Vec<Value>]) {
    for (i, t) in types.iter_mut().enumerate() {
        if t.ty.is_none() {
            t.ty = rows.iter().filter_map(|r| r.get(i)).find_map(value_type);
        }
    }
}

/// The types of `columns` result columns from their values alone (for
/// results not made by a `SELECT`).
pub(crate) fn types_from_rows(columns: usize, rows: &[Vec<Value>]) -> Vec<ColumnType> {
    let mut types = vec![ColumnType::of(None); columns];
    fill_from_rows(&mut types, rows);
    types
}
