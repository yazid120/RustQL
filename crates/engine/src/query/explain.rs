//! `EXPLAIN`: prints a plan as an indented tree, one line per node.

use rustql_sql::{Expr, JoinKind, Literal, Select};

use crate::catalog::TableDef;
use crate::database::QueryResult;
use crate::error::Result;
use crate::query::aggregate::map_expr;
use crate::query::cost::{Estimate, Estimator, PlanEstimates};
use crate::query::plan::{Bound1, IndexChoice, Plan, plan_select};
use crate::session::Exec;
use crate::value::Value;

impl Exec<'_> {
    /// Plans a `SELECT` without running it; one text row per line of the plan tree.
    /// A locking clause (`FOR UPDATE`, `FOR SHARE`, ...) is ignored: the plan
    /// is the plain SELECT's (a locking read scans the same access paths),
    /// and EXPLAIN locks nothing.
    pub(crate) fn explain(&self, sel: &Select) -> Result<QueryResult> {
        let sel = crate::sysvars::rewrite_session_exprs(sel, &self.session_ctx())?;
        // One estimator: the plan and its printed estimates read the same
        // statistics.
        let est = Estimator::new(self.shared);
        let planned = plan_select(&est, &sel)?;
        Ok(QueryResult::Rows {
            columns: vec!["EXPLAIN".to_string()],
            rows: explain_lines(&planned.plan, &est)
                .into_iter()
                .map(|l| vec![Value::Text(l)])
                .collect(),
        })
    }
}

/// The lines of the plan tree, four spaces of indent per depth, each node's
/// line ending in its estimate (`estimate_text`).
pub(crate) fn explain_lines(plan: &Plan, est: &Estimator) -> Vec<String> {
    let mut out = Vec::new();
    let w = Walk {
        est,
        nodes: est.estimate_tree(plan),
    };
    w.walk(plan, 0, &mut out);
    out
}

/// What the walk over one plan tree prints estimates from: each node's
/// estimate, computed once for the whole tree.
struct Walk<'e, 'p> {
    est: &'e Estimator<'e>,
    nodes: PlanEstimates<'p>,
}

/// The expressions of the `Project` that produces `plan`'s rows, if any.
fn find_project(plan: &Plan) -> Option<&[Expr]> {
    match plan {
        Plan::Project { exprs, .. } => Some(exprs),
        Plan::Filter { input, .. }
        | Plan::Distinct { input }
        | Plan::Sort { input, .. }
        | Plan::Limit { input, .. } => find_project(input),
        _ => None,
    }
}

/// The `(group keys, aggregates)` of the `Aggregate` below `plan`, if any.
fn find_agg(plan: &Plan) -> Option<(&[Expr], &[Expr])> {
    match plan {
        Plan::Aggregate { group, aggs, .. } => Some((group, aggs)),
        Plan::Project { input, .. }
        | Plan::Filter { input, .. }
        | Plan::Distinct { input }
        | Plan::Sort { input, .. }
        | Plan::Limit { input, .. } => find_agg(input),
        _ => None,
    }
}

/// Replaces each synthetic column `\0<prefix><i>` by `table[i]` (when it exists).
fn substitute(e: &Expr, prefix: char, table: &[Expr]) -> Expr {
    map_expr(e, &mut |x| {
        if let Expr::Column { table: None, name } = x
            && let Some(rest) = name
                .strip_prefix('\u{0}')
                .and_then(|r| r.strip_prefix(prefix))
            && let Ok(i) = rest.parse::<usize>()
        {
            return Ok(table.get(i).cloned());
        }
        Ok(None)
    })
    .unwrap_or_else(|_| e.clone())
}

/// Prints `e` as seen by `node`: synthetic names are replaced by what they stand for,
/// found by walking down to the `Project` and `Aggregate` that produce them.
fn show(e: &Expr, node: &Plan) -> String {
    let mut e = e.clone();
    if let Some(exprs) = find_project(node) {
        e = substitute(&e, 'c', exprs);
    }
    if let Some((group, aggs)) = find_agg(node) {
        e = substitute(&e, 'g', group);
        e = substitute(&e, 'a', aggs);
    }
    e.to_string()
}

/// `text` in one pair of parentheses; as is when it already is one parenthesized whole.
fn parenthesized(text: &str) -> String {
    let mut depth = 0usize;
    let mut quoted = false;
    let mut whole = text.starts_with('(');
    for (i, c) in text.char_indices() {
        // The printer doubles quotes and never escapes backslashes, so a doubled
        // `''` just leaves the string and enters it again.
        if quoted {
            if c == '\'' {
                quoted = false;
            }
            continue;
        }
        match c {
            '\'' => quoted = true,
            '(' => depth += 1,
            ')' => {
                depth = depth.saturating_sub(1);
                if depth == 0 && i + 1 != text.len() {
                    whole = false;
                }
            }
            _ => {}
        }
    }
    if whole && depth == 0 && !quoted {
        text.to_string()
    } else {
        format!("({text})")
    }
}

/// `v` as a SQL literal, printed like the expression printer prints literals;
/// temporal values print as quoted text.
fn sql_literal(v: &Value) -> String {
    let lit = match v {
        Value::Null => Literal::Null,
        Value::Int(i) => Literal::Int(*i),
        Value::Double(d) => Literal::Double(*d),
        Value::Text(s) => Literal::Str(s.clone()),
        Value::Date(_) | Value::DateTime(_) => Literal::Str(v.to_string()),
    };
    lit.to_string()
}

/// The `EXPLAIN` text of an `IndexScan` (without the `-> ` arrow).
pub(crate) fn index_scan_text(
    table: &TableDef,
    label: &str,
    index: IndexChoice,
    single_row: bool,
    eq: &[(String, Value)],
    lower: Option<&Bound1>,
    upper: Option<&Bound1>,
) -> String {
    let name = index.name(table).unwrap_or("?");
    let mut parts: Vec<String> = eq
        .iter()
        .map(|(col, v)| format!("{label}.{col} = {}", sql_literal(v)))
        .collect();
    if lower.is_none() && upper.is_none() {
        let what = if single_row {
            "Single-row index lookup"
        } else {
            "Index lookup"
        };
        return format!("{what} on {label} using {name} ({})", parts.join(", "));
    }
    let col = index
        .columns(table)
        .and_then(|cols| cols.get(eq.len()))
        .and_then(|&i| table.columns.get(i))
        .map_or_else(|| "?".to_string(), |c| format!("{label}.{}", c.name));
    let op = |b: &Bound1| if b.inclusive { "<=" } else { "<" };
    let mut range = String::new();
    if let Some(lo) = lower {
        range.push_str(&format!("{} {} ", sql_literal(&lo.value), op(lo)));
    }
    range.push_str(&col);
    if let Some(hi) = upper {
        range.push_str(&format!(" {} {}", op(hi), sql_literal(&hi.value)));
    }
    parts.push(range);
    format!(
        "Index range scan on {label} using {name} over ({})",
        parts.join(" AND ")
    )
}

/// The `EXPLAIN` text of an index nested-loop join's lookup (without the arrow):
/// `<label>.<col> = <left expr>` per key, a single-row lookup when the keys cover
/// a whole primary key or unique index.
pub(crate) fn index_join_text(
    table: &TableDef,
    label: &str,
    index: IndexChoice,
    keys: &[Expr],
) -> String {
    let name = index.name(table).unwrap_or("?");
    let cols = index.columns(table).unwrap_or_default();
    let parts: Vec<String> = keys
        .iter()
        .enumerate()
        .map(|(i, k)| {
            let col = cols
                .get(i)
                .and_then(|&c| table.columns.get(c))
                .map_or("?", |c| c.name.as_str());
            format!("{label}.{col} = {k}")
        })
        .collect();
    let what = if keys.len() == cols.len() && index.unique(table) {
        "Single-row index lookup"
    } else {
        "Index lookup"
    };
    format!("{what} on {label} using {name} ({})", parts.join(", "))
}

fn kind_text(kind: JoinKind) -> &'static str {
    match kind {
        JoinKind::Left => "left",
        JoinKind::Inner | JoinKind::Cross => "inner",
    }
}

/// `Nested loop <kind> join`, then ` (<cond>)` in one pair of parentheses.
fn nested_loop_text(kind: JoinKind, cond: Option<&Expr>, node: &Plan) -> String {
    let cond = cond
        .map(|c| format!(" {}", parenthesized(&show(c, node))))
        .unwrap_or_default();
    format!("Nested loop {} join{cond}", kind_text(kind))
}

/// `  (cost=<cost> rows=<rows>)`, as MySQL prints estimates: rows whole
/// from 1 up, else with two decimals.
fn estimate_text(e: Estimate) -> String {
    let rows = if e.rows >= 1.0 {
        format!("{:.0}", e.rows)
    } else {
        format!("{:.2}", e.rows)
    };
    format!("  (cost={:.2} rows={rows})", e.cost)
}

impl Walk<'_, '_> {
    fn walk(&self, plan: &Plan, depth: usize, out: &mut Vec<String>) {
        let est = self.est;
        let pad = "    ".repeat(depth);
        let estimate = self.nodes.get(plan).unwrap_or_else(|| est.estimate(plan));
        // The line of the node `plan`, with its estimate.
        let line = |text: String| format!("{pad}-> {text}{}", estimate_text(estimate));
        match plan {
            Plan::Project { input, .. } => self.walk(input, depth, out),
            Plan::SingleRow => out.push(format!("{pad}-> Rows fetched before execution")),
            Plan::TableScan { label, .. } => out.push(line(format!("Table scan on {label}"))),
            Plan::IndexScan {
                table,
                label,
                index,
                single_row,
                eq,
                lower,
                upper,
            } => out.push(line(index_scan_text(
                table,
                label,
                *index,
                *single_row,
                eq,
                lower.as_ref(),
                upper.as_ref(),
            ))),
            Plan::Filter { input, cond } => {
                out.push(line(format!("Filter: {}", show(cond, input))));
                self.walk(input, depth + 1, out);
            }
            Plan::NestedLoopJoin {
                left,
                right,
                kind,
                cond,
            } => {
                out.push(line(nested_loop_text(*kind, cond.as_ref(), plan)));
                self.walk(left, depth + 1, out);
                self.walk(right, depth + 1, out);
            }
            Plan::IndexNestedLoopJoin {
                left,
                table,
                label,
                index,
                keys,
                right_filter,
                kind,
                cond,
            } => {
                out.push(line(nested_loop_text(*kind, cond.as_ref(), plan)));
                self.walk(left, depth + 1, out);
                // The inner lines carry the estimate of one lookup.
                let lookup = est.index_lookup(table, *index, keys.len());
                let mut inner = format!("{pad}    ");
                if let Some(f) = right_filter {
                    let filtered = Estimate {
                        rows: lookup.rows * est.selectivity(f, &[(label, table)]),
                        cost: lookup.cost,
                    };
                    out.push(format!("{inner}-> Filter: {f}{}", estimate_text(filtered)));
                    inner.push_str("    ");
                }
                out.push(format!(
                    "{inner}-> {}{}",
                    index_join_text(table, label, *index, keys),
                    estimate_text(lookup)
                ));
            }
            Plan::HashJoin {
                left,
                right,
                kind,
                keys,
                residual,
            } => {
                let mut conds: Vec<String> =
                    keys.iter().map(|(l, r)| format!("({l} = {r})")).collect();
                if let Some(r) = residual {
                    conds.push(format!("extra conditions: {r}"));
                }
                let kind = match kind {
                    JoinKind::Left => "Left",
                    JoinKind::Inner | JoinKind::Cross => "Inner",
                };
                out.push(line(format!("{kind} hash join {}", conds.join(", "))));
                self.walk(left, depth + 1, out);
                out.push(format!("{pad}    -> Hash"));
                self.walk(right, depth + 2, out);
            }
            Plan::Aggregate { input, group, aggs } => {
                let list = aggs
                    .iter()
                    .map(|a| a.to_string())
                    .collect::<Vec<_>>()
                    .join(", ");
                let name = if group.is_empty() {
                    "Aggregate"
                } else {
                    "Group aggregate"
                };
                if list.is_empty() {
                    out.push(line("Group (no aggregates)".to_string()));
                } else {
                    out.push(line(format!("{name}: {list}")));
                }
                self.walk(input, depth + 1, out);
            }
            Plan::Distinct { input } => {
                out.push(line("Remove duplicates".to_string()));
                self.walk(input, depth + 1, out);
            }
            Plan::Sort { input, keys } => {
                let list = keys
                    .iter()
                    .map(|(e, desc)| {
                        let text = show(e, input);
                        if *desc { format!("{text} DESC") } else { text }
                    })
                    .collect::<Vec<_>>()
                    .join(", ");
                out.push(line(format!("Sort: {list}")));
                self.walk(input, depth + 1, out);
            }
            Plan::Limit {
                input,
                count,
                offset,
            } => {
                if *offset == 0 {
                    out.push(line(format!("Limit: {count} row(s)")));
                } else {
                    out.push(line(format!("Limit/Offset: {count}/{offset} row(s)")));
                }
                self.walk(input, depth + 1, out);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::database::Database;
    use crate::test_util::tmp;
    use rustql_sql::{Statement, parse};

    fn lines(db: &Database, sql: &str) -> Vec<String> {
        let Some(Statement::Select(sel)) = parse(sql).unwrap().pop() else {
            panic!("expected select");
        };
        let est = Estimator::new(&db.shared);
        explain_lines(&plan_select(&est, &sel).unwrap().plan, &est)
    }

    #[test]
    fn parenthesized_wraps_once() {
        assert_eq!(parenthesized("(a < b)"), "(a < b)");
        assert_eq!(parenthesized("a.x"), "(a.x)");
        assert_eq!(parenthesized("1"), "(1)");
        assert_eq!(parenthesized("(a < b) and (c)"), "((a < b) and (c))");
        assert_eq!(parenthesized("(a = ')')"), "(a = ')')");
        // A literal ending in a backslash closes at its quote.
        assert_eq!(parenthesized(r"(a = '\')"), r"(a = '\')");
        assert_eq!(parenthesized(r"(a = 'x\') or (b)"), r"((a = 'x\') or (b))");
        // Parentheses and doubled quotes inside literals are ignored.
        assert_eq!(parenthesized("(a = '(')"), "(a = '(')");
        assert_eq!(parenthesized("(a = ')') or (b)"), "((a = ')') or (b))");
        assert_eq!(parenthesized("(a = 'it''s (')"), "(a = 'it''s (')");
    }

    #[test]
    fn explain_spec_example() {
        let (_g, p) = tmp();
        let mut db = Database::open(&p).unwrap();
        db.execute("CREATE TABLE u (id INT PRIMARY KEY, name VARCHAR(10))")
            .unwrap();
        db.execute("CREATE TABLE o (id INT PRIMARY KEY, uid INT, total INT)")
            .unwrap();
        let got = lines(
            &db,
            "SELECT u.name, o.total FROM o JOIN u ON o.uid = u.id WHERE o.total > 100 \
             ORDER BY u.name, o.total DESC LIMIT 10",
        );
        // `u.id` is the primary key: an index nested-loop join (MySQL's eq_ref).
        assert_eq!(
            got.join("\n"),
            "-> Limit: 10 row(s)  (cost=1283.01 rows=10)\n\
             \x20   -> Sort: u.name, o.total DESC  (cost=1283.01 rows=333)\n\
             \x20       -> Nested loop inner join  (cost=1143.33 rows=333)\n\
             \x20           -> Filter: (o.total > 100)  (cost=110.00 rows=333)\n\
             \x20               -> Table scan on o  (cost=110.00 rows=1000)\n\
             \x20           -> Single-row index lookup on u using PRIMARY (u.id = o.uid)  (cost=3.10 rows=1)"
        );
        // Joined on `o.uid`, which has no index: a hash join.
        let got = lines(
            &db,
            "SELECT u.name, o.total FROM u JOIN o ON o.uid = u.id WHERE o.total > 100 \
             ORDER BY u.name, o.total DESC LIMIT 10",
        );
        assert_eq!(
            got.join("\n"),
            "-> Limit: 10 row(s)  (cost=543.01 rows=10)\n\
             \x20   -> Sort: u.name, o.total DESC  (cost=543.01 rows=333)\n\
             \x20       -> Inner hash join (u.id = o.uid)  (cost=403.33 rows=333)\n\
             \x20           -> Table scan on u  (cost=110.00 rows=1000)\n\
             \x20           -> Hash\n\
             \x20               -> Filter: (o.total > 100)  (cost=110.00 rows=333)\n\
             \x20                   -> Table scan on o  (cost=110.00 rows=1000)"
        );
    }

    #[test]
    fn explain_index_nested_loop() {
        let (_g, p) = tmp();
        let mut db = Database::open(&p).unwrap();
        db.execute("CREATE TABLE u (id INT PRIMARY KEY, name VARCHAR(10))")
            .unwrap();
        db.execute("CREATE TABLE o (id INT PRIMARY KEY, uid INT, total INT, INDEX iu (uid))")
            .unwrap();
        let one = |sql: &str| lines(&db, sql).join("\n");
        assert_eq!(
            one("SELECT 1 FROM u LEFT JOIN o ON o.uid = u.id AND o.total > 5 AND u.id < o.total"),
            "-> Nested loop left join (u.id < o.total)  (cost=14110.00 rows=1111)\n\
             \x20   -> Table scan on u  (cost=110.00 rows=1000)\n\
             \x20   -> Filter: (o.total > 5)  (cost=14.00 rows=3)\n\
             \x20       -> Index lookup on o using iu (o.uid = u.id)  (cost=14.00 rows=10)"
        );
        // A key that is not a plain column is no lookup key; the outer join's
        // key is, with the left input's column.
        assert_eq!(
            one("SELECT 1 FROM u JOIN o ON o.uid = u.id + 0 JOIN u v ON v.id = o.uid"),
            "-> Nested loop inner join  (cost=420110.00 rows=100000)\n\
             \x20   -> Nested loop inner join (o.uid = (u.id + 0))  (cost=110110.00 rows=100000)\n\
             \x20       -> Table scan on u  (cost=110.00 rows=1000)\n\
             \x20       -> Table scan on o  (cost=110.00 rows=1000)\n\
             \x20   -> Single-row index lookup on v using PRIMARY (v.id = o.uid)  (cost=3.10 rows=1)"
        );
    }

    #[test]
    fn explain_index_scans() {
        let (_g, p) = tmp();
        let mut db = Database::open(&p).unwrap();
        db.execute(
            "CREATE TABLE t (id INT PRIMARY KEY, a INT, b VARCHAR(10), d DATE, x DOUBLE, INDEX ia (a), UNIQUE INDEX ub (b), INDEX iad (a, d), INDEX ix (x))",
        )
        .unwrap();
        let one = |sql: &str| {
            lines(&db, sql).join(
                "
",
            )
        };
        assert_eq!(
            one("SELECT id FROM t WHERE id = 5"),
            "-> Single-row index lookup on t using PRIMARY (t.id = 5)  (cost=2.10 rows=1)"
        );
        assert_eq!(
            one("SELECT id FROM t WHERE b = 'it''s'"),
            "-> Single-row index lookup on t using ub (t.b = 'it''s')  (cost=3.10 rows=1)"
        );
        assert_eq!(
            one("SELECT id FROM t WHERE b IS NULL"),
            "-> Index lookup on t using ub (t.b = NULL)  (cost=4.10 rows=1)"
        );
        assert_eq!(
            one("SELECT id FROM t q WHERE q.d = '2024-01-01' AND q.a = -1"),
            "-> Index lookup on q using iad (q.a = -1, q.d = '2024-01-01')  (cost=43.00 rows=100)"
        );
        assert_eq!(
            one("SELECT id FROM t WHERE id > 3"),
            "-> Index range scan on t using PRIMARY over (3 < t.id)  (cost=39.33 rows=333)"
        );
        assert_eq!(
            one("SELECT id FROM t WHERE x <= 2.5"),
            "-> Index range scan on t using ix over (t.x <= 2.5)  (cost=69.33 rows=333)"
        );
        assert_eq!(
            one("SELECT id FROM t WHERE a BETWEEN 1 AND 4 AND b > 'k'"),
            "-> Filter: (t.b > 'k')  (cost=69.33 rows=111)\n    -> Index range scan on t using ia over (1 <= t.a <= 4)  (cost=69.33 rows=333)"
        );
        assert_eq!(
            one("SELECT id FROM t WHERE id >= 2 AND id < 9"),
            "-> Index range scan on t using PRIMARY over (2 <= t.id < 9)  (cost=39.33 rows=333)"
        );
    }
}
