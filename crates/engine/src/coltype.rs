//! Column types of a result set, for the wire protocol's column definitions.
//!
//! A select-list output gets its type when the plan is made (`expr_type`):
//! a plain column takes its table column's declared type and flags, every
//! other expression the type its operands' types give it. A column still
//! without one (a NULL, or a type only the values tell) is filled from its
//! first non-NULL value (`fill_from_rows`); results not made by a `SELECT`
//! (SHOW, DESCRIBE, EXPLAIN) are typed from their values only.

use rustql_sql::{AggFunc, BinaryOp, CastType, DataType, Expr, Literal, UnaryOp};

use crate::eval::param_of;
use crate::functions::{
    aggregate_types, call_type, display_width, is_null_literal, known_types, special_type,
    typed_parts,
};
use crate::query::bind::BoundTable;
use crate::query::subquery::placeholder_id;
use crate::sysvars::var_type;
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

fn is_temporal(ty: &DataType) -> bool {
    matches!(ty, DataType::Date | DataType::DateTime)
}

/// The type the values of a column of type `ty` have, as `fill_from_rows`
/// types them: an integer is `BigInt`, text is `Text`. A computed result
/// whose type comes from its operands' types is typed so, as before plan-time
/// typing, when its values gave its type.
fn value_class(ty: &DataType) -> DataType {
    match ty {
        DataType::TinyInt | DataType::Boolean | DataType::Int | DataType::BigInt => {
            DataType::BigInt
        }
        DataType::Varchar(_) | DataType::Text => DataType::Text,
        other => other.clone(),
    }
}

/// What typing an expression needs from outside its own query level.
pub(crate) trait Outside {
    /// The type of the one column of subquery `id` (planned already).
    fn subquery_type(&self, id: usize) -> Option<DataType>;
    /// The type of the enclosing query's column that parameter `j` of
    /// subquery `id` reads (see `eval::param_marker`).
    fn param_type(&self, id: usize, j: usize) -> Option<DataType>;
}

/// No subqueries planned and no enclosing query.
impl Outside for () {
    fn subquery_type(&self, _: usize) -> Option<DataType> {
        None
    }

    fn param_type(&self, _: usize, _: usize) -> Option<DataType> {
        None
    }
}

/// `expr_type_in` without subqueries or enclosing queries to look at.
#[allow(dead_code)] // The tests, and the function tasks of this milestone.
pub(crate) fn expr_type(e: &Expr, tables: &[BoundTable]) -> ColumnType {
    expr_type_in(e, tables, &())
}

/// The type of `l op r` (`op` arithmetic) from its operands' types, as
/// evaluation gives it: integer `+ - * %` integer is `BigInt`, `/` or a
/// `Double` operand `Double`, `DIV` `BigInt`. None when an operand is NULL
/// or unknown, when a text operand makes it an integer or a double by its
/// value, or for date arithmetic (an error).
fn arithmetic_type(op: &BinaryOp, l: Option<DataType>, r: Option<DataType>) -> Option<DataType> {
    let (l, r) = (l?, r?);
    if is_temporal(&l) || is_temporal(&r) {
        return None;
    }
    match op {
        BinaryOp::Div => Some(DataType::Double),
        BinaryOp::IntDiv => Some(DataType::BigInt),
        _ if l == DataType::Double || r == DataType::Double => Some(DataType::Double),
        _ if is_integer(&l) && is_integer(&r) => Some(DataType::BigInt),
        _ => None,
    }
}

/// The type of select-list output `e` (qualified over `tables`, its level's
/// FROM), known when the plan is made: a column has its table column's type
/// and flags; a computed result the type its values have; a function call
/// or `CASE` the type its type rule gives its arguments' types (see
/// `functions`); `ty: None` for a NULL, an unknown type (a text operand of
/// arithmetic, or a call with an argument of unknown type), and the
/// expressions not typed yet (`CAST`...). The types of scalar subqueries
/// and outer references come from `outside`.
pub(crate) fn expr_type_in(e: &Expr, tables: &[BoundTable], outside: &dyn Outside) -> ColumnType {
    use BinaryOp as B;
    if let Some((_, ty)) = typed_parts(e) {
        return ColumnType::of(Some(ty));
    }
    let sub = |e: &Expr| expr_type_in(e, tables, outside).ty;
    // Each part's type, with whether it is a NULL literal.
    let part = |e: &Expr| (sub(e), is_null_literal(e));
    if let Some(ty) = special_type(e, &part) {
        return ColumnType::of(ty);
    }
    let ty = match e {
        Expr::Column { table, name, .. } => {
            if let Some(t) = column_type(table.as_deref(), name, tables) {
                return t;
            }
            param_of(name).and_then(|(id, j)| outside.param_type(id, j))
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
        | Expr::Extract { .. }
        | Expr::Aggregate {
            func: AggFunc::Count,
            ..
        } => Some(DataType::BigInt),
        Expr::Binary { op, left, right } => arithmetic_type(op, sub(left), sub(right)),
        Expr::Unary {
            op: UnaryOp::Neg,
            expr,
        } => sub(expr).and_then(|ty| match value_class(&ty) {
            t @ (DataType::BigInt | DataType::Double) => Some(t),
            // Text is an integer or a double by its value; a date is an error.
            _ => None,
        }),
        Expr::Unary {
            op: UnaryOp::Plus,
            expr,
        } => sub(expr).map(|ty| value_class(&ty)),
        Expr::Aggregate {
            func: AggFunc::Avg, ..
        } => Some(DataType::Double),
        Expr::Aggregate {
            func: func @ (AggFunc::Sum | AggFunc::Min | AggFunc::Max),
            arg: Some(arg),
            ..
        } => {
            let declared = match &**arg {
                Expr::Column { table, name, .. } => {
                    column_type(table.as_deref(), name, tables).and_then(|c| c.ty)
                }
                _ => None,
            };
            // A column's declared type is kept by MIN/MAX; anything else is
            // typed as its values are.
            let (ty, declared) = match declared {
                Some(ty) => (Some(ty), true),
                None => (sub(arg).map(|ty| value_class(&ty)), false),
            };
            ty.and_then(|ty| match func {
                AggFunc::Sum if is_integer(&ty) => Some(DataType::BigInt),
                AggFunc::Sum if ty == DataType::Double => Some(DataType::Double),
                AggFunc::Sum => None,
                _ if declared => Some(ty),
                _ => Some(value_class(&ty)),
            })
        }
        Expr::Subquery(sel) => placeholder_id(sel)
            .and_then(|id| outside.subquery_type(id))
            .map(|ty| value_class(&ty)),
        Expr::SysVar { scope, name } => var_type(*scope, name),
        Expr::Literal(Literal::Str(s)) => Some(DataType::Varchar(
            u32::try_from(s.chars().count()).unwrap_or(u32::MAX),
        )),
        Expr::Literal(Literal::Int(_) | Literal::Bool(_)) => Some(DataType::BigInt),
        Expr::Literal(Literal::Double(_)) => Some(DataType::Double),
        Expr::Function { name, args } => {
            let args: Vec<_> = args.iter().map(part).collect();
            call_type(name, &args)
        }
        Expr::Cast { target, .. } => Some(match target {
            CastType::Signed => DataType::BigInt,
            CastType::Double => DataType::Double,
            CastType::Char(Some(n)) => DataType::Varchar(*n),
            CastType::Char(None) => DataType::Text,
            CastType::Date => DataType::Date,
            CastType::DateTime => DataType::DateTime,
        }),
        Expr::Trim { expr, .. } => match part(expr) {
            (None, true) => Some(DataType::Varchar(0)),
            (None, false) => None,
            (Some(t), _) => Some(display_width(&t).map_or(DataType::Text, DataType::Varchar)),
        },
        Expr::Case { whens, else_, .. } => {
            let results: Vec<_> = whens
                .iter()
                .map(|(_, then)| part(then))
                .chain(else_.as_deref().map(part))
                .collect();
            known_types(&results).and_then(|tys| aggregate_types(&tys))
        }
        Expr::Literal(Literal::Null)
        | Expr::Aggregate { arg: None, .. }
        | Expr::Interval { .. } => None,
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::catalog::{Column, TableDef};
    use crate::eval::param_marker;
    use crate::query::subquery::number_subqueries;
    use rustql_sql::{Select, SelectItem, Statement, VarScope, parse};
    use rustql_storage::PageId;
    use std::sync::Arc;

    /// Table `t`: `i INT`, `b BIGINT`, `x DOUBLE`, `s VARCHAR(5)`, `d DATE`.
    fn tables() -> Vec<BoundTable> {
        let col = |name: &str, ty: DataType| Column {
            name: name.to_string(),
            ty,
            nullable: true,
            default: None,
            auto_increment: false,
            instant: None,
        };
        let def = TableDef {
            name: "t".to_string(),
            columns: vec![
                col("i", DataType::Int),
                col("b", DataType::BigInt),
                col("x", DataType::Double),
                col("s", DataType::Varchar(5)),
                col("d", DataType::Date),
            ],
            primary_key: Vec::new(),
            tree_meta: PageId(0),
            next_auto_inc: 0,
            next_row_id: 0,
            indexes: Vec::new(),
            foreign_keys: Vec::new(),
            other_db: None,
        };
        vec![BoundTable {
            def: Arc::new(def),
            db: None,
            label: "t".to_string(),
            written: "t".to_string(),
            derived: None,
        }]
    }

    fn select(sql: &str) -> Select {
        match parse(sql).unwrap().pop() {
            Some(Statement::Select(s)) => s,
            other => panic!("expected select, got {other:?}"),
        }
    }

    fn first_expr(sel: &Select) -> Expr {
        match sel.items.first() {
            Some(SelectItem::Expr { expr, .. }) => expr.clone(),
            other => panic!("expected an expression, got {other:?}"),
        }
    }

    /// The type of select-list expression `e`, written over table `t`.
    fn ty(e: &str) -> Option<DataType> {
        expr_type(&first_expr(&select(&format!("SELECT {e}"))), &tables()).ty
    }

    #[test]
    fn arithmetic_types() {
        let cases = [
            ("1 + 1", Some(DataType::BigInt)),
            ("t.i + t.b", Some(DataType::BigInt)),
            ("t.i - 1", Some(DataType::BigInt)),
            ("t.i * t.i", Some(DataType::BigInt)),
            ("t.i % 2", Some(DataType::BigInt)),
            ("t.i DIV 2", Some(DataType::BigInt)),
            ("1 / 2", Some(DataType::Double)),
            ("t.i / t.b", Some(DataType::Double)),
            ("t.s / 2", Some(DataType::Double)),
            ("t.i + t.x", Some(DataType::Double)),
            ("t.x * 2", Some(DataType::Double)),
            ("1 + 1.5", Some(DataType::Double)),
            ("t.s + t.x", Some(DataType::Double)),
            // A text operand is an integer or a double by its value.
            ("t.s + 1", None),
            // Date arithmetic is an error when run.
            ("t.d + 1", None),
            ("1 + NULL", None),
            ("NULL / 2", None),
            // Comparison and logic, as before.
            ("t.i = 1", Some(DataType::BigInt)),
            ("t.i < 1 AND t.x > 2", Some(DataType::BigInt)),
            ("NOT t.i", Some(DataType::BigInt)),
            ("t.s LIKE 'a%'", Some(DataType::BigInt)),
            // Literals.
            ("1.5", Some(DataType::Double)),
            ("TRUE", Some(DataType::BigInt)),
            ("'abc'", Some(DataType::Varchar(3))),
            // Aggregates over expressions.
            ("SUM(t.i + 1)", Some(DataType::BigInt)),
            ("SUM(t.x * 2)", Some(DataType::Double)),
            ("MAX(t.i + 1)", Some(DataType::BigInt)),
            ("MIN('abc')", Some(DataType::Text)),
            ("MAX(t.s)", Some(DataType::Varchar(5))),
        ];
        for (e, want) in cases {
            assert_eq!(ty(e), want, "{e}");
        }
    }

    #[test]
    fn unary_minus_type() {
        // Typed as its values are: an integer is BIGINT, as `fill_from_rows`
        // gave it.
        let cases = [
            ("-t.i", Some(DataType::BigInt)),
            ("-t.b", Some(DataType::BigInt)),
            ("-t.x", Some(DataType::Double)),
            ("-(t.i + t.x)", Some(DataType::Double)),
            ("-t.s", None),
            ("-NULL", None),
        ];
        for (e, want) in cases {
            assert_eq!(ty(e), want, "{e}");
        }
    }

    /// The types `scalar_subquery_type` and `outer_reference_type` give
    /// subquery #2 and parameter 0 of subquery #2.
    struct Stub(Option<DataType>);

    impl Outside for Stub {
        fn subquery_type(&self, id: usize) -> Option<DataType> {
            if id == 2 { self.0.clone() } else { None }
        }

        fn param_type(&self, id: usize, j: usize) -> Option<DataType> {
            if (id, j) == (2, 0) {
                self.0.clone()
            } else {
                None
            }
        }
    }

    #[test]
    fn scalar_subquery_type() {
        let (top, _) = number_subqueries(&select("SELECT (SELECT MAX(a) FROM u)")).unwrap();
        let e = first_expr(&top);
        // Typed as its values are.
        let cases = [
            (Some(DataType::Int), Some(DataType::BigInt)),
            (Some(DataType::BigInt), Some(DataType::BigInt)),
            (Some(DataType::Double), Some(DataType::Double)),
            (Some(DataType::Varchar(5)), Some(DataType::Text)),
            (Some(DataType::Date), Some(DataType::Date)),
            (None, None),
        ];
        for (inner, want) in cases {
            let got = expr_type_in(&e, &tables(), &Stub(inner.clone())).ty;
            assert_eq!(got, want, "{inner:?}");
        }
        // Without its plan, nothing is known.
        assert_eq!(expr_type(&e, &tables()).ty, None);
    }

    #[test]
    fn outer_reference_type() {
        let e = param_marker(2, 0);
        let got = expr_type_in(&e, &tables(), &Stub(Some(DataType::Varchar(7)))).ty;
        assert_eq!(got, Some(DataType::Varchar(7)));
        assert_eq!(expr_type(&e, &tables()).ty, None);
    }

    #[test]
    fn sysvar_type() {
        let var = |scope, name: &str| Expr::SysVar {
            scope,
            name: name.to_string(),
        };
        let cases = [
            (
                var(VarScope::Session, "wait_timeout"),
                Some(DataType::BigInt),
            ),
            (var(VarScope::Global, "autocommit"), Some(DataType::BigInt)),
            (var(VarScope::Session, "version"), Some(DataType::Text)),
            (var(VarScope::Session, "sql_mode"), Some(DataType::Text)),
            (var(VarScope::Session, "no_such_variable"), None),
        ];
        for (e, want) in cases {
            assert_eq!(expr_type(&e, &tables()).ty, want, "{e:?}");
        }
    }

    #[test]
    fn function_and_case_types() {
        let cases = [
            // The branches' types aggregated; a NULL takes no part.
            ("IF(t.i > 1, t.i, t.b)", Some(DataType::BigInt)),
            ("IF(t.i > 1, t.i, 'x')", Some(DataType::Varchar(20))),
            ("IF(1, t.s, t.x)", Some(DataType::Varchar(22))),
            ("IFNULL(t.i, t.x)", Some(DataType::Double)),
            ("COALESCE(NULL, t.d)", Some(DataType::Date)),
            ("COALESCE(NULL, NULL)", Some(DataType::Varchar(0))),
            ("CASE WHEN t.i THEN t.d ELSE NULL END", Some(DataType::Date)),
            (
                "CASE t.i WHEN 1 THEN 'ab' WHEN 2 THEN 'abc' END",
                Some(DataType::Varchar(3)),
            ),
            ("CASE WHEN t.s THEN 1 END", Some(DataType::BigInt)),
            // NULLIF: the first argument's type; ISNULL: BIGINT.
            ("NULLIF(t.i, 0)", Some(DataType::Int)),
            ("NULLIF(NULL, 0)", None),
            ("ISNULL(t.s)", Some(DataType::BigInt)),
            // Nested calls, and calls inside other expressions.
            ("IFNULL(IF(t.i, t.i, NULL), 0)", Some(DataType::BigInt)),
            ("IFNULL(t.i, 0) + 1", Some(DataType::BigInt)),
            ("SUM(IF(t.i > 1, 1, 0))", Some(DataType::BigInt)),
            // An argument of unknown type: unknown.
            ("IFNULL(t.s + 1, 0)", None),
            // Unknown function or count: unknown.
            ("NOSUCH(1)", None),
            // CAST: the target's type.
            ("CAST(t.i AS CHAR(3))", Some(DataType::Varchar(3))),
            ("CAST(t.i AS CHAR)", Some(DataType::Text)),
            ("CAST(t.s AS SIGNED)", Some(DataType::BigInt)),
            ("CAST(t.s AS DOUBLE)", Some(DataType::Double)),
            ("CAST(t.s AS DATE)", Some(DataType::Date)),
            ("CAST(NULL AS DATETIME)", Some(DataType::DateTime)),
            ("IFNULL(1)", None),
        ];
        for (e, want) in cases {
            assert_eq!(ty(e), want, "{e}");
        }
    }

    #[test]
    fn typed_node_has_its_type() {
        let e = crate::functions::typed(Expr::Literal(Literal::Int(1)), &DataType::Text);
        assert_eq!(expr_type(&e, &tables()).ty, Some(DataType::Text));
    }

    #[test]
    fn null_literal_has_no_type() {
        assert_eq!(ty("NULL"), None);
        assert_eq!(
            expr_type(&Expr::Literal(Literal::Null), &[]),
            ColumnType::of(None)
        );
    }
}
