//! Canonical text of an expression, as printed by `EXPLAIN`.

use crate::ast::{
    AggFunc, Analyze, BinaryOp, Expr, HistogramOp, Literal, LockClause, LockStrength,
    LockWaitPolicy, Statement, UnaryOp, VarScope,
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
                table: Some(t),
                name,
            } => write!(f, "{t}.{name}"),
            Expr::Column { table: None, name } => f.write_str(name),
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
            Expr::Function { name, args } => {
                write!(f, "{name}(")?;
                write_list(f, args)?;
                f.write_str(")")
            }
        }
    }
}

fn write_idents(f: &mut Formatter<'_>, names: &[String]) -> fmt::Result {
    for (i, n) in names.iter().enumerate() {
        if i > 0 {
            f.write_str(", ")?;
        }
        write!(f, "`{}`", n.replace('`', "``"))?;
    }
    Ok(())
}

impl Display for Analyze {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        f.write_str("ANALYZE TABLE ")?;
        write_idents(f, &self.tables)?;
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

fn write_ident(f: &mut Formatter<'_>, name: &str) -> fmt::Result {
    write!(f, "`{}`", name.replace('`', "``"))
}

fn write_like(f: &mut Formatter<'_>, like: &Option<String>) -> fmt::Result {
    match like {
        Some(p) => write!(f, " LIKE '{}'", p.replace('\'', "''")),
        None => Ok(()),
    }
}

/// Canonical text of the database statements. Other statements have no
/// canonical text yet and print a placeholder.
impl Display for Statement {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        match self {
            Statement::ShowDatabases { like } => {
                f.write_str("SHOW DATABASES")?;
                write_like(f, like)
            }
            Statement::CreateDatabase {
                name,
                if_not_exists,
            } => {
                f.write_str("CREATE DATABASE ")?;
                if *if_not_exists {
                    f.write_str("IF NOT EXISTS ")?;
                }
                write_ident(f, name)
            }
            Statement::DropDatabase { name, if_exists } => {
                f.write_str("DROP DATABASE ")?;
                if *if_exists {
                    f.write_str("IF EXISTS ")?;
                }
                write_ident(f, name)
            }
            Statement::RenameDatabase { from, to } => {
                f.write_str("RENAME DATABASE ")?;
                write_ident(f, from)?;
                f.write_str(" TO ")?;
                write_ident(f, to)
            }
            Statement::ShowCreateDatabase {
                name,
                if_not_exists,
            } => {
                f.write_str("SHOW CREATE DATABASE ")?;
                if *if_not_exists {
                    f.write_str("IF NOT EXISTS ")?;
                }
                write_ident(f, name)
            }
            Statement::ShowDatabaseStatus { like } => {
                f.write_str("SHOW DATABASE STATUS")?;
                write_like(f, like)
            }
            _ => f.write_str("<statement>"),
        }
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
