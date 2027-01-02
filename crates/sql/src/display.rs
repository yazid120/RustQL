//! Canonical text of an expression, as printed by `EXPLAIN`.

use crate::ast::{
    AggFunc, AlterAlgorithm, AlterItem, AlterLock, Analyze, BinaryOp, CastType, ColumnDef,
    ColumnPosition, DataType, Expr, ForeignKeyClause, HistogramOp, IntervalUnit, JoinKind, Literal,
    LockClause, LockStrength, LockWaitPolicy, Quantifier, RefAction, Select, SelectItem, Statement,
    TableName, TableRef, TableSource, TrimMode, UnaryOp, VarScope,
};
use std::fmt::{self, Display, Formatter};

fn op_text(op: &BinaryOp) -> &'static str {
    match op {
        BinaryOp::Or => "or",
        BinaryOp::And => "and",
        BinaryOp::Eq => "=",
        BinaryOp::NullSafeEq => "<=>",
        BinaryOp::NotEq => "<>",
        BinaryOp::Lt => "<",
        BinaryOp::LtEq => "<=",
        BinaryOp::Gt => ">",
        BinaryOp::GtEq => ">=",
        BinaryOp::Add => "+",
        BinaryOp::Sub => "-",
        BinaryOp::Mul => "*",
        BinaryOp::Div => "/",
        BinaryOp::IntDiv => "DIV",
        BinaryOp::Mod => "%",
    }
}

fn agg_text(func: AggFunc) -> &'static str {
    match func {
        AggFunc::Count => "count",
        AggFunc::Sum => "sum",
        AggFunc::Avg => "avg",
        AggFunc::Min => "min",
        AggFunc::Max => "max",
    }
}

fn unit_text(unit: IntervalUnit) -> &'static str {
    unit.name()
}

impl Display for CastType {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        match self {
            CastType::Signed => f.write_str("signed"),
            CastType::Char(None) => f.write_str("char"),
            CastType::Char(Some(n)) => write!(f, "char({n})"),
            CastType::Date => f.write_str("date"),
            CastType::DateTime => f.write_str("datetime"),
            CastType::Double => f.write_str("double"),
        }
    }
}

fn not_text(negated: bool) -> &'static str {
    if negated { "not " } else { "" }
}

fn write_list(f: &mut Formatter<'_>, list: &[Expr]) -> fmt::Result {
    for (i, e) in list.iter().enumerate() {
        if i > 0 {
            f.write_str(",")?;
        }
        write!(f, "{e}")?;
    }
    Ok(())
}

impl Display for LockClause {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        f.write_str(match self.mode {
            LockStrength::Share => "FOR SHARE",
            LockStrength::Update => "FOR UPDATE",
        })?;
        match self.wait {
            LockWaitPolicy::Wait => Ok(()),
            LockWaitPolicy::NoWait => f.write_str(" NOWAIT"),
            LockWaitPolicy::SkipLocked => f.write_str(" SKIP LOCKED"),
        }
    }
}

impl Display for Literal {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        match self {
            Literal::Null => f.write_str("NULL"),
            Literal::Int(i) => write!(f, "{i}"),
            Literal::Double(d) => write!(f, "{d}"),
            Literal::Str(s) => write!(f, "'{}'", s.replace('\'', "''")),
            Literal::Bool(b) => write!(f, "{b}"),
        }
    }
}

impl Display for Expr {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        match self {
            Expr::Literal(l) => write!(f, "{l}"),
            Expr::Column {
                db: Some(d),
                table: Some(t),
                name,
            } => write!(f, "{d}.{t}.{name}"),
            Expr::Column {
                db: _,
                table: Some(t),
                name,
            } => write!(f, "{t}.{name}"),
            Expr::Column { name, .. } => f.write_str(name),
            Expr::Subquery(select) => write!(f, "({select})"),
            Expr::Exists { select, negated } => {
                if *negated {
                    write!(f, "(not exists ({select}))")
                } else {
                    write!(f, "exists ({select})")
                }
            }
            Expr::InSubquery {
                expr,
                select,
                negated,
            } => write!(f, "({expr} {}in ({select}))", not_text(*negated)),
            Expr::Quantified {
                op,
                quantifier,
                expr,
                select,
            } => write!(
                f,
                "({expr} {} {} ({select}))",
                op_text(op),
                match quantifier {
                    Quantifier::Any => "any",
                    Quantifier::All => "all",
                }
            ),
            Expr::SysVar { scope, name } => match scope {
                VarScope::Session => write!(f, "@@session.{name}"),
                VarScope::Global => write!(f, "@@global.{name}"),
            },
            Expr::Unary { op, expr } => match op {
                UnaryOp::Neg => {
                    // `--` would start a SQL comment: parenthesize a negative operand.
                    let operand = expr.to_string();
                    if operand.starts_with('-') {
                        write!(f, "-({operand})")
                    } else {
                        write!(f, "-{operand}")
                    }
                }
                UnaryOp::Plus => write!(f, "+{expr}"),
                UnaryOp::Not => write!(f, "(not {expr})"),
            },
            Expr::Binary { op, left, right } => write!(f, "({left} {} {right})", op_text(op)),
            Expr::IsNull { expr, negated } => {
                write!(f, "({expr} is {}null)", not_text(*negated))
            }
            Expr::IsBool {
                expr,
                value,
                negated,
            } => write!(f, "({expr} is {}{value})", not_text(*negated)),
            Expr::Like {
                expr,
                pattern,
                negated,
            } => write!(f, "({expr} {}like {pattern})", not_text(*negated)),
            Expr::InList {
                expr,
                list,
                negated,
            } => {
                write!(f, "({expr} {}in (", not_text(*negated))?;
                write_list(f, list)?;
                f.write_str("))")
            }
            Expr::Between {
                expr,
                low,
                high,
                negated,
            } => write!(f, "({expr} {}between {low} and {high})", not_text(*negated)),
            Expr::Aggregate {
                func,
                distinct,
                arg,
            } => {
                f.write_str(agg_text(*func))?;
                f.write_str("(")?;
                if *distinct {
                    f.write_str("distinct ")?;
                }
                match arg {
                    Some(a) => write!(f, "{a}")?,
                    None => f.write_str("*")?,
                }
                f.write_str(")")
            }
            // `POSITION` has no comma form: print its `IN` syntax.
            Expr::Function { name, args }
                if args.len() == 2 && name.eq_ignore_ascii_case("POSITION") =>
            {
                write!(f, "{name}({} in {})", args[0], args[1])
            }
            // `TIMESTAMPDIFF`'s unit is a bare word.
            Expr::Function { name, args }
                if args.len() == 3 && name.eq_ignore_ascii_case("TIMESTAMPDIFF") =>
            {
                match &args[0] {
                    Expr::Literal(Literal::Str(u)) if IntervalUnit::from_name(u).is_some() => {
                        write!(f, "{name}({u},{},{})", args[1], args[2])
                    }
                    _ => {
                        write!(f, "{name}(")?;
                        write_list(f, args)?;
                        f.write_str(")")
                    }
                }
            }
            Expr::Function { name, args } => {
                write!(f, "{name}(")?;
                write_list(f, args)?;
                f.write_str(")")
            }
            Expr::Case {
                operand,
                whens,
                else_,
            } => {
                f.write_str("case")?;
                if let Some(o) = operand {
                    write!(f, " {o}")?;
                }
                for (when, then) in whens {
                    write!(f, " when {when} then {then}")?;
                }
                if let Some(e) = else_ {
                    write!(f, " else {e}")?;
                }
                f.write_str(" end")
            }
            Expr::Cast { expr, target } => write!(f, "cast({expr} as {target})"),
            Expr::Interval { value, unit } => write!(f, "interval {value} {}", unit_text(*unit)),
            Expr::Extract { unit, expr } => write!(f, "extract({} from {expr})", unit_text(*unit)),
            Expr::Trim { mode, remove, expr } => {
                f.write_str("trim(")?;
                match (mode, remove) {
                    (TrimMode::Both, None) => {}
                    (TrimMode::Both, Some(r)) => write!(f, "both {r} from ")?,
                    (TrimMode::Leading, None) => f.write_str("leading from ")?,
                    (TrimMode::Leading, Some(r)) => write!(f, "leading {r} from ")?,
                    (TrimMode::Trailing, None) => f.write_str("trailing from ")?,
                    (TrimMode::Trailing, Some(r)) => write!(f, "trailing {r} from ")?,
                }
                write!(f, "{expr})")
            }
        }
    }
}

fn quoted(name: &str) -> String {
    format!("`{}`", name.replace('`', "``"))
}

fn write_idents(f: &mut Formatter<'_>, names: &[String]) -> fmt::Result {
    for (i, n) in names.iter().enumerate() {
        if i > 0 {
            f.write_str(", ")?;
        }
        f.write_str(&quoted(n))?;
    }
    Ok(())
}

/// `` `db`.`t` `` or `` `t` ``.
impl Display for TableName {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        if let Some(db) = &self.db {
            write!(f, "{}.", quoted(db))?;
        }
        f.write_str(&quoted(&self.name))
    }
}

impl Display for TableRef {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        match &self.source {
            TableSource::Named(name) => write!(f, "{name}")?,
            TableSource::Derived(select) => write!(f, "({select})")?,
        }
        match &self.alias {
            Some(a) => write!(f, " AS {}", quoted(a)),
            None => Ok(()),
        }
    }
}

/// A `SELECT` as SQL text that parses back to the same statement.
impl Display for Select {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        f.write_str("SELECT ")?;
        if self.distinct {
            f.write_str("DISTINCT ")?;
        }
        for (i, item) in self.items.iter().enumerate() {
            if i > 0 {
                f.write_str(", ")?;
            }
            match item {
                SelectItem::Wildcard { db, table } => {
                    if let Some(d) = db {
                        write!(f, "{}.", quoted(d))?;
                    }
                    if let Some(t) = table {
                        write!(f, "{}.", quoted(t))?;
                    }
                    f.write_str("*")?;
                }
                SelectItem::Expr { expr, alias, .. } => {
                    write!(f, "{expr}")?;
                    if let Some(a) = alias {
                        write!(f, " AS {}", quoted(a))?;
                    }
                }
            }
        }
        for (i, chain) in self.from.iter().enumerate() {
            f.write_str(if i == 0 { " FROM " } else { ", " })?;
            write!(f, "{}", chain.base)?;
            for join in &chain.joins {
                f.write_str(match join.kind {
                    JoinKind::Inner => " JOIN ",
                    JoinKind::Left => " LEFT JOIN ",
                    JoinKind::Cross => " CROSS JOIN ",
                })?;
                write!(f, "{}", join.table)?;
                if let Some(on) = &join.on {
                    write!(f, " ON {on}")?;
                }
            }
        }
        if let Some(w) = &self.selection {
            write!(f, " WHERE {w}")?;
        }
        if !self.group_by.is_empty() {
            f.write_str(" GROUP BY ")?;
            write_list(f, &self.group_by)?;
        }
        if let Some(h) = &self.having {
            write!(f, " HAVING {h}")?;
        }
        for (i, o) in self.order_by.iter().enumerate() {
            f.write_str(if i == 0 { " ORDER BY " } else { ", " })?;
            write!(f, "{}{}", o.expr, if o.desc { " DESC" } else { "" })?;
        }
        match (self.limit, self.offset) {
            (Some(l), Some(o)) => write!(f, " LIMIT {l} OFFSET {o}")?,
            (Some(l), None) => write!(f, " LIMIT {l}")?,
            // An offset alone has no SQL form; MySQL's spelling is LIMIT max.
            (None, Some(o)) => write!(f, " LIMIT 18446744073709551615 OFFSET {o}")?,
            (None, None) => {}
        }
        if let Some(lock) = &self.lock {
            write!(f, " {lock}")?;
        }
        Ok(())
    }
}

impl Display for Analyze {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        f.write_str("ANALYZE TABLE ")?;
        for (i, t) in self.tables.iter().enumerate() {
            if i > 0 {
                f.write_str(", ")?;
            }
            write!(f, "{t}")?;
        }
        match &self.histogram {
            None => Ok(()),
            Some(HistogramOp::Update { columns, buckets }) => {
                f.write_str(" UPDATE HISTOGRAM ON ")?;
                write_idents(f, columns)?;
                match buckets {
                    Some(n) => write!(f, " WITH {n} BUCKETS"),
                    None => Ok(()),
                }
            }
            Some(HistogramOp::Drop { columns }) => {
                f.write_str(" DROP HISTOGRAM ON ")?;
                write_idents(f, columns)
            }
        }
    }
}

impl Display for DataType {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        match self {
            DataType::TinyInt => f.write_str("TINYINT"),
            DataType::Boolean => f.write_str("BOOLEAN"),
            DataType::Int => f.write_str("INT"),
            DataType::BigInt => f.write_str("BIGINT"),
            DataType::Double => f.write_str("DOUBLE"),
            DataType::Varchar(n) => write!(f, "VARCHAR({n})"),
            DataType::Text => f.write_str("TEXT"),
            DataType::Date => f.write_str("DATE"),
            DataType::DateTime => f.write_str("DATETIME"),
        }
    }
}

/// A column definition as it appears in `ADD`/`MODIFY`/`CHANGE COLUMN`.
impl Display for ColumnDef {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        write!(f, "{} {}", quoted(&self.name), self.ty)?;
        if self.not_null {
            f.write_str(" NOT NULL")?;
        }
        if let Some(d) = &self.default {
            write!(f, " DEFAULT {d}")?;
        }
        if self.auto_increment {
            f.write_str(" AUTO_INCREMENT")?;
        }
        if self.primary_key {
            f.write_str(" PRIMARY KEY")?;
        }
        Ok(())
    }
}

impl Display for ColumnPosition {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        match self {
            ColumnPosition::First => f.write_str("FIRST"),
            ColumnPosition::After(c) => write!(f, "AFTER {}", quoted(c)),
        }
    }
}

fn write_position(f: &mut Formatter<'_>, position: &Option<ColumnPosition>) -> fmt::Result {
    match position {
        Some(p) => write!(f, " {p}"),
        None => Ok(()),
    }
}

fn write_paren_idents(f: &mut Formatter<'_>, names: &[String]) -> fmt::Result {
    f.write_str("(")?;
    write_idents(f, names)?;
    f.write_str(")")
}

impl Display for AlterItem {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        match self {
            AlterItem::AddColumn { def, position } => {
                write!(f, "ADD COLUMN {def}")?;
                write_position(f, position)
            }
            AlterItem::DropColumn(c) => write!(f, "DROP COLUMN {}", quoted(c)),
            AlterItem::ModifyColumn { def, position } => {
                write!(f, "MODIFY COLUMN {def}")?;
                write_position(f, position)
            }
            AlterItem::ChangeColumn { old, def, position } => {
                write!(f, "CHANGE COLUMN {} {def}", quoted(old))?;
                write_position(f, position)
            }
            AlterItem::RenameColumn { from, to } => {
                write!(f, "RENAME COLUMN {} TO {}", quoted(from), quoted(to))
            }
            AlterItem::SetDefault { column, default } => {
                write!(f, "ALTER COLUMN {} SET DEFAULT {default}", quoted(column))
            }
            AlterItem::DropDefault(c) => write!(f, "ALTER COLUMN {} DROP DEFAULT", quoted(c)),
            AlterItem::AddIndex {
                name,
                unique,
                columns,
            } => {
                f.write_str(if *unique {
                    "ADD UNIQUE INDEX "
                } else {
                    "ADD INDEX "
                })?;
                if let Some(n) = name {
                    write!(f, "{} ", quoted(n))?;
                }
                write_paren_idents(f, columns)
            }
            AlterItem::AddPrimaryKey(columns) => {
                f.write_str("ADD PRIMARY KEY ")?;
                write_paren_idents(f, columns)
            }
            AlterItem::DropIndex(n) => write!(f, "DROP INDEX {}", quoted(n)),
            AlterItem::DropPrimaryKey => f.write_str("DROP PRIMARY KEY"),
            AlterItem::RenameIndex { from, to } => {
                write!(f, "RENAME INDEX {} TO {}", quoted(from), quoted(to))
            }
            AlterItem::AddForeignKey(fk) => write!(f, "ADD {fk}"),
            AlterItem::DropForeignKey(n) => write!(f, "DROP FOREIGN KEY {}", quoted(n)),
            AlterItem::RenameTable(t) => write!(f, "RENAME TO {t}"),
            AlterItem::AutoIncrement(n) => write!(f, "AUTO_INCREMENT={n}"),
            AlterItem::Algorithm(a) => f.write_str(match a {
                AlterAlgorithm::Default => "ALGORITHM=DEFAULT",
                AlterAlgorithm::Instant => "ALGORITHM=INSTANT",
                AlterAlgorithm::Inplace => "ALGORITHM=INPLACE",
                AlterAlgorithm::Copy => "ALGORITHM=COPY",
            }),
            AlterItem::Lock(l) => f.write_str(match l {
                AlterLock::Default => "LOCK=DEFAULT",
                AlterLock::None => "LOCK=NONE",
                AlterLock::Shared => "LOCK=SHARED",
                AlterLock::Exclusive => "LOCK=EXCLUSIVE",
            }),
        }
    }
}

/// SQL text for `ALTER TABLE` and `RENAME TABLE`, which parses back to the same
/// statement. Other statements have no printer yet and fall back to `Debug`.
impl Display for Statement {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        match self {
            Statement::AlterTable { table, items } => {
                write!(f, "ALTER TABLE {table}")?;
                for (i, item) in items.iter().enumerate() {
                    f.write_str(if i == 0 { " " } else { ", " })?;
                    write!(f, "{item}")?;
                }
                Ok(())
            }
            Statement::RenameTable(pairs) => {
                f.write_str("RENAME TABLE ")?;
                for (i, (from, to)) in pairs.iter().enumerate() {
                    if i > 0 {
                        f.write_str(", ")?;
                    }
                    write!(f, "{from} TO {to}")?;
                }
                Ok(())
            }
            other => write!(f, "{other:?}"),
        }
    }
}

impl Display for RefAction {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            RefAction::Restrict => "RESTRICT",
            RefAction::Cascade => "CASCADE",
            RefAction::SetNull => "SET NULL",
            RefAction::NoAction => "NO ACTION",
            RefAction::SetDefault => "SET DEFAULT",
        })
    }
}

/// The clause as `ALTER TABLE ... ADD` parses it.
impl Display for ForeignKeyClause {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        if let Some(n) = &self.name {
            write!(f, "CONSTRAINT {} ", quoted(n))?;
        } else {
            f.write_str("CONSTRAINT ")?;
        }
        f.write_str("FOREIGN KEY ")?;
        if let Some(n) = &self.index_name {
            write!(f, "{} ", quoted(n))?;
        }
        write_paren_idents(f, &self.columns)?;
        write!(f, " REFERENCES {} ", self.parent)?;
        write_paren_idents(f, &self.parent_columns)?;
        if self.has_match {
            f.write_str(" MATCH SIMPLE")?;
        }
        write!(
            f,
            " ON DELETE {} ON UPDATE {}",
            self.on_delete, self.on_update
        )
    }
}

#[cfg(test)]
mod tests {
    use crate::{Expr, SelectItem, Statement, parse};

    fn printed(sql: &str) -> String {
        match parse(&format!("SELECT {sql}")).unwrap().remove(0) {
            Statement::Select(mut sel) => match sel.items.remove(0) {
                SelectItem::Expr { expr, .. } => Expr::to_string(&expr),
                other => panic!("not an expr item: {other:?}"),
            },
            other => panic!("not a select: {other:?}"),
        }
    }

    #[test]
    fn nested_binary_and_is_null() {
        assert_eq!(
            printed("a.x + 1 * 2 > 3 AND b IS NOT NULL"),
            "(((a.x + (1 * 2)) > 3) and (b is not null))"
        );
    }

    #[test]
    fn string_quotes_doubled() {
        assert_eq!(printed("'it''s'"), "'it''s'");
    }

    #[test]
    fn aggregates() {
        assert_eq!(printed("COUNT(*)"), "count(*)");
        assert_eq!(printed("SUM(DISTINCT t.x)"), "sum(distinct t.x)");
    }

    #[test]
    fn double_minus_is_not_a_comment() {
        use crate::{Literal, UnaryOp};
        assert_eq!(printed("- -a"), "-(-a)");
        assert_eq!(printed("-(-(-a))"), "-(-(-a))");
        assert_eq!(printed("-(1 - 2)"), "-(1 - 2)");
        let neg = |e: Expr| Expr::Unary {
            op: UnaryOp::Neg,
            expr: Box::new(e),
        };
        assert_eq!(neg(Expr::Literal(Literal::Int(-5))).to_string(), "-(-5)");
        assert_eq!(
            neg(Expr::Literal(Literal::Double(-0.5))).to_string(),
            "-(-0.5)"
        );
        assert_eq!(neg(Expr::Literal(Literal::Int(5))).to_string(), "-5");
        // The printed text parses back to the same expression.
        let e = neg(neg(Expr::Column {
            db: None,
            table: None,
            name: "a".into(),
        }));
        assert_eq!(printed(&e.to_string()), e.to_string());
    }

    #[test]
    fn not_in_and_misc() {
        assert_eq!(printed("x NOT IN (1,2)"), "(x not in (1,2))");
        assert_eq!(printed("NOT a"), "(not a)");
        assert_eq!(printed("-a"), "-a");
        assert_eq!(printed("x NOT BETWEEN 1 AND 2"), "(x not between 1 and 2)");
        assert_eq!(printed("x IS TRUE"), "(x is true)");
        assert_eq!(printed("x NOT LIKE 'a%'"), "(x not like 'a%')");
        assert_eq!(printed("foo(1, b)"), "foo(1,b)");
        assert_eq!(printed("NULL"), "NULL");
        assert_eq!(printed("1.5 DIV 2"), "(1.5 DIV 2)");
    }
}
