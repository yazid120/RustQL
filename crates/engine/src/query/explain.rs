//! `EXPLAIN`: prints a plan as an indented tree, one line per node; `EXPLAIN
//! ANALYZE` runs it and adds what each line measured.

use std::cell::{Cell, RefCell};
use std::collections::{HashMap, HashSet};

use rustql_sql::{Expr, JoinKind, Literal, Quantifier, Select};

use crate::catalog::TableDef;
use crate::database::QueryResult;
use crate::error::{Error, Result};
use crate::eval::param_of;
use crate::functions::typed_parts;
use crate::query::aggregate::map_expr;
use crate::query::cost::{Estimate, Estimator, PlanEstimates};
use crate::query::exec::{Actual, Line, NodeCounts, node_exprs};
use crate::query::plan::{Bound1, IndexChoice, Plan, Planned, plan_select};
use crate::query::subquery::{SubqueryPlan, placeholder_id, subquery_ids};
use crate::session::Exec;
use crate::value::Value;

impl Exec<'_> {
    /// Plans a `SELECT` without running it; one text row per line of the plan tree.
    /// A locking clause (`FOR UPDATE`, `FOR SHARE`, ...) is ignored: the plan
    /// is the plain SELECT's (a locking read scans the same access paths),
    /// and EXPLAIN locks nothing.
    ///
    /// The derived tables the outer query reads are materialized as it is
    /// planned, as for the `SELECT`, so their rows are known exactly: they
    /// read as the `SELECT` would read (`select_reads`), lock clauses
    /// aside.
    pub(crate) fn explain(&mut self, sel: &Select) -> Result<QueryResult> {
        let sel = crate::sysvars::rewrite_session_exprs(sel, &self.session_ctx())?;
        self.hold_others(&sel)?;
        // One estimator: the plan and its printed estimates read the same
        // statistics.
        let lines = if crate::names::scan_select(&sel).derived {
            let mode = self.select_reads(&sel)?;
            let mut src = self.sources(mode, None)?;
            src.unlock();
            let est = Estimator::reading(&src);
            let planned = plan_select(&est, &sel)?;
            lines_of(&planned, &est, None)?
        } else {
            let est = Estimator::over(self.databases());
            let planned = plan_select(&est, &sel)?;
            lines_of(&planned, &est, None)?
        };
        Ok(QueryResult::Rows {
            columns: vec!["EXPLAIN".to_string()],
            rows: text_rows(lines),
        })
    }

    /// `EXPLAIN ANALYZE`: runs the `SELECT` to the end under its read rules
    /// (as `select` does; its rows are discarded), measuring each plan line,
    /// then prints the `EXPLAIN` lines each followed by what was measured
    /// (`actual_text`).
    ///
    /// As for the `SELECT` (`read_select`), it is planned before its reads
    /// are prepared, unless it has derived tables: then the planner
    /// materializes them through the statement's sources, measured, and
    /// the run reads them from the same sources.
    pub(crate) fn explain_analyze(&mut self, sel: &Select) -> Result<QueryResult> {
        let sel = crate::sysvars::rewrite_session_exprs(sel, &self.session_ctx())?;
        // Refused before planning, as `select` does.
        self.refuse_other_locking(&sel)?;
        self.hold_others(&sel)?;
        let counts = NodeCounts::new();
        let over = Estimator::over(self.databases());
        let early = if crate::names::scan_select(&sel).derived {
            None
        } else {
            Some(plan_select(&over, &sel)?)
        };
        let mode = self.select_reads(&sel)?;
        let mut src = self.sources(mode, None)?;
        src.measure(&counts);
        let lines = match early {
            Some(planned) => {
                self.run_with(&sel, &planned, &src, Some(&counts), |_| {})?;
                lines_of(&planned, &over, Some(&counts))?
            }
            None => {
                let est = Estimator::reading(&src);
                let planned = plan_select(&est, &sel)?;
                self.run_with(&sel, &planned, &src, Some(&counts), |_| {})?;
                lines_of(&planned, &est, Some(&counts))?
            }
        };
        Ok(QueryResult::Rows {
            columns: vec!["EXPLAIN".to_string()],
            rows: text_rows(lines),
        })
    }
}

/// One text row per line.
fn text_rows(lines: Vec<String>) -> Vec<Vec<Value>> {
    lines.into_iter().map(|l| vec![Value::Text(l)]).collect()
}

/// The lines of the plan tree, four spaces of indent per depth, each node's
/// line ending in its estimate (`estimate_text`).
#[cfg(test)]
pub(crate) fn explain_lines(plan: &Plan, est: &Estimator) -> Vec<String> {
    let mut out = Vec::new();
    Walk::new(plan, est, None).walk(plan, 0, &mut out, &[], false);
    out
}

/// `explain_lines`, each line with an estimate followed by what `counts`
/// measured on it (`actual_text`). The walk takes the slots in its print
/// order and checks each is its own line's; a mismatch is an error, never a
/// measurement printed on the wrong line.
#[cfg(test)]
pub(crate) fn explain_analyze_lines(
    plan: &Plan,
    est: &Estimator,
    counts: &NodeCounts,
) -> Result<Vec<String>> {
    walk_measured(plan, &[], est, Some(counts))
}

/// The lines of a planned statement, its subqueries' plans under the nodes
/// that evaluate them (see `Walk::subqueries`); with `counts`, measured as
/// `explain_analyze_lines`.
fn lines_of(
    planned: &Planned,
    est: &Estimator,
    counts: Option<&NodeCounts>,
) -> Result<Vec<String>> {
    walk_measured(&planned.plan, &planned.subqueries, est, counts)
}

/// `plan` (with `subqueries`, its level's) walked from depth 0.
fn walk_measured(
    plan: &Plan,
    subqueries: &[SubqueryPlan],
    est: &Estimator,
    counts: Option<&NodeCounts>,
) -> Result<Vec<String>> {
    let mut out = Vec::new();
    let w = Walk::new(
        plan,
        est,
        counts.map(|counts| Measured {
            counts,
            next: Cell::new(0),
            in_step: Cell::new(true),
        }),
    );
    w.level(plan, subqueries, 0, &mut out, false);
    match &w.measured {
        None => Ok(out),
        Some(m) if m.in_step.get() && m.next.get() == m.counts.len() => Ok(out),
        _ => Err(Error::sql(
            1105,
            "Unknown error: EXPLAIN ANALYZE measurements out of step with the plan",
        )),
    }
}

/// What the walk over one plan tree prints estimates from: each node's
/// estimate, computed once for the whole tree (a subquery's or derived
/// table's node is estimated as it is printed); for `EXPLAIN ANALYZE`, also
/// what was measured.
struct Walk<'e, 'p> {
    est: &'e Estimator<'e>,
    nodes: PlanEstimates<'p>,
    measured: Option<Measured<'e>>,
    /// What each parameter marker of a correlated subquery prints as, by
    /// `(subquery, parameter)`: the outer expression it reads.
    params: RefCell<HashMap<(usize, usize), String>>,
    /// The subqueries printed so far.
    printed: RefCell<HashSet<usize>>,
}

/// `EXPLAIN ANALYZE`'s measurements, taken slot by slot as the walk prints.
struct Measured<'c> {
    counts: &'c NodeCounts,
    /// The next slot to take.
    next: Cell<usize>,
    /// Every slot taken so far measured the line it was taken for.
    in_step: Cell<bool>,
}

/// ` (actual time=<first>..<last> rows=<rows> loops=<loops>)`, as MySQL
/// prints measurements: times in milliseconds with three decimals, rows per
/// loop rounded; ` (never executed)` for a line that never started. A batch
/// operator's line ends in ` batches=<batches>`, per loop rounded too.
fn actual_text(a: Actual) -> String {
    if a.loops == 0 {
        return " (never executed)".to_string();
    }
    let ms = |d: std::time::Duration| d.as_secs_f64() * 1000.0;
    let per_loop = |n: u64| n as f64 / a.loops as f64;
    let batches = a
        .batches
        .map(|b| format!(" batches={:.0}", per_loop(b)))
        .unwrap_or_default();
    format!(
        " (actual time={:.3}..{:.3} rows={:.0} loops={}{batches})",
        ms(a.first),
        ms(a.last),
        per_loop(a.rows),
        a.loops
    )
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
        if let Expr::Column {
            table: None, name, ..
        } = x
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

/// `e` as seen by `node`: synthetic names are replaced by what they stand for,
/// found by walking down to the `Project` and `Aggregate` that produce them.
fn shown(e: &Expr, node: &Plan) -> Expr {
    let mut e = e.clone();
    if let Some(exprs) = find_project(node) {
        e = substitute(&e, 'c', exprs);
    }
    if let Some((group, aggs)) = find_agg(node) {
        e = substitute(&e, 'g', group);
        e = substitute(&e, 'a', aggs);
    }
    e
}

/// A column that prints as `text`.
fn text_column(text: String) -> Expr {
    Expr::Column {
        db: None,
        table: None,
        name: text,
    }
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

/// `Nested loop <kind> join`, then ` (<cond>)` (the condition's text) in one
/// pair of parentheses.
fn nested_loop_text(kind: JoinKind, cond: Option<String>) -> String {
    let cond = cond
        .map(|c| format!(" {}", parenthesized(&c)))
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

impl<'e, 'p> Walk<'e, 'p> {
    fn new(plan: &'p Plan, est: &'e Estimator<'e>, measured: Option<Measured<'e>>) -> Self {
        Walk {
            est,
            nodes: est.estimate_tree(plan),
            measured,
            params: RefCell::new(HashMap::new()),
            printed: RefCell::new(HashSet::new()),
        }
    }

    /// For `EXPLAIN ANALYZE`, the measurement suffix of `line` of `node`:
    /// takes the next slot, which must be that line's; for a line of a
    /// subquery's or derived table's plan (`inner`), its keyed slot (see
    /// `NodeCounts`), none when it never ran. Empty for `EXPLAIN`.
    fn actual(&self, node: &Plan, line: Line, inner: bool) -> String {
        let Some(m) = &self.measured else {
            return String::new();
        };
        if inner {
            return match m.counts.keyed_actual(node, line) {
                Some(a) => actual_text(a),
                None => " (never executed)".to_string(),
            };
        }
        let i = m.next.get();
        m.next.set(i + 1);
        match m.counts.actual(i, node, line) {
            Some(a) => actual_text(a),
            None => {
                m.in_step.set(false);
                String::new()
            }
        }
    }

    /// `e` as printed: each subquery as `(select #N)` (`exists(select #N)`,
    /// `x in (select #N)`, `x > any (select #N)`), each parameter marker as
    /// the outer expression it reads, each function call as `name(arg,arg)`
    /// with its name in lowercase (and without the typed node that converts
    /// its values, see `functions`).
    fn render(&self, e: &Expr) -> Expr {
        let select = |id: usize| format!("select #{id}");
        map_expr(e, &mut |x| {
            Ok(match x {
                Expr::Function { name, args } => Some(match typed_parts(x) {
                    Some((inner, _)) => self.render(inner),
                    None => Expr::Function {
                        name: name.to_ascii_lowercase(),
                        args: args.iter().map(|a| self.render(a)).collect(),
                    },
                }),
                Expr::Column {
                    table: None, name, ..
                } => param_of(name)
                    .and_then(|k| self.params.borrow().get(&k).cloned())
                    .map(text_column),
                Expr::Subquery(s) => {
                    placeholder_id(s).map(|id| text_column(format!("({})", select(id))))
                }
                Expr::Exists { select: s, negated } => placeholder_id(s).map(|id| {
                    let text = format!("exists({})", select(id));
                    text_column(if *negated {
                        format!("(not {text})")
                    } else {
                        text
                    })
                }),
                Expr::InSubquery {
                    expr,
                    select: s,
                    negated,
                } => placeholder_id(s).map(|id| Expr::InList {
                    expr: Box::new(self.render(expr)),
                    list: vec![text_column(select(id))],
                    negated: *negated,
                }),
                Expr::Quantified {
                    op,
                    quantifier,
                    expr,
                    select: s,
                } => placeholder_id(s).map(|id| {
                    let q = match quantifier {
                        Quantifier::Any => "any",
                        Quantifier::All => "all",
                    };
                    Expr::Binary {
                        op: op.clone(),
                        left: Box::new(self.render(expr)),
                        right: Box::new(text_column(format!("{q} ({})", select(id)))),
                    }
                }),
                _ => None,
            })
        })
        .unwrap_or_else(|_| e.clone())
    }

    /// The text of `e` as seen by `node` (`shown`), rendered (`render`).
    fn show(&self, e: &Expr, node: &Plan) -> String {
        self.render(&shown(e, node)).to_string()
    }

    /// One query level: `plan` and, under the nodes that evaluate them,
    /// `subqueries` (the level's own). One no node prints (should a node
    /// that used it have been planned away) prints after the level's lines.
    fn level(
        &self,
        plan: &Plan,
        subqueries: &[SubqueryPlan],
        depth: usize,
        out: &mut Vec<String>,
        inner: bool,
    ) {
        self.walk(plan, depth, out, subqueries, inner);
        for sp in subqueries {
            if !self.printed.borrow().contains(&sp.id) {
                self.subquery(sp, depth, out);
            }
        }
    }

    /// The subqueries the node `plan` evaluates itself (not its inputs),
    /// in the order its expressions use them, each at `depth`.
    fn subqueries(
        &self,
        plan: &Plan,
        subqueries: &[SubqueryPlan],
        depth: usize,
        out: &mut Vec<String>,
    ) {
        if subqueries.is_empty() {
            return;
        }
        for e in node_exprs(plan) {
            for id in subquery_ids(e) {
                let printed = self.printed.borrow().contains(&id);
                if let Some(sp) = subqueries.iter().find(|p| p.id == id && !printed) {
                    self.subquery(sp, depth, out);
                }
            }
        }
    }

    /// The heading `Select #N (<where>; <how>)` of subquery `sp` at
    /// `depth`, its plan under it. Its parameters print as the outer
    /// expressions they read.
    fn subquery(&self, sp: &SubqueryPlan, depth: usize, out: &mut Vec<String>) {
        self.printed.borrow_mut().insert(sp.id);
        for (j, r) in sp.params.iter().enumerate() {
            let text = self.render(&r.source).to_string();
            self.params.borrow_mut().insert((sp.id, j), text);
        }
        let how = if sp.correlated {
            "dependent"
        } else {
            "run only once"
        };
        out.push(format!(
            "{}-> Select #{} ({}; {how}){}",
            "    ".repeat(depth),
            sp.id,
            sp.place.text(),
            self.actual(&sp.planned.plan, Line::Subquery, true)
        ));
        let p = &sp.planned;
        self.level(&p.plan, &p.subqueries, depth + 1, out, true);
    }

    /// The lines of `plan` at `depth`, then those of the subqueries its
    /// node evaluates (from `subqueries`, its level's), one level deeper
    /// (a `Project`, which has no line, at its own depth). `inner`: `plan`
    /// is part of a subquery's or derived table's plan.
    fn walk(
        &self,
        plan: &Plan,
        depth: usize,
        out: &mut Vec<String>,
        subqueries: &[SubqueryPlan],
        inner: bool,
    ) {
        self.node(plan, depth, out, subqueries, inner);
        let at = match plan {
            Plan::Project { .. } => depth,
            _ => depth + 1,
        };
        self.subqueries(plan, subqueries, at, out);
    }

    /// `walk`'s lines of `plan` itself and of its inputs.
    fn node(
        &self,
        plan: &Plan,
        depth: usize,
        out: &mut Vec<String>,
        subs: &[SubqueryPlan],
        inner: bool,
    ) {
        let est = self.est;
        let pad = "    ".repeat(depth);
        let estimate = self.nodes.get(plan).unwrap_or_else(|| est.estimate(plan));
        // The line of the node `plan`, with its estimate (and measurement).
        let line = |text: String| {
            format!(
                "{pad}-> {text}{}{}",
                estimate_text(estimate),
                self.actual(plan, Line::Node, inner)
            )
        };
        match plan {
            Plan::Project { input, .. } => self.walk(input, depth, out, subs, inner),
            Plan::SingleRow => out.push(format!("{pad}-> Rows fetched before execution")),
            Plan::TableScan { label, .. } => out.push(line(format!("Table scan on {label}"))),
            // Its scan over `Materialize`, its query's plan under it.
            Plan::Derived { label, planned, .. } => {
                out.push(line(format!("Table scan on {label}")));
                let materialize = Estimate {
                    rows: estimate.rows,
                    cost: est.estimate(&planned.plan).cost,
                };
                out.push(format!(
                    "{pad}    -> Materialize{}{}",
                    estimate_text(materialize),
                    self.actual(&planned.plan, Line::Materialize, true)
                ));
                self.level(&planned.plan, &planned.subqueries, depth + 2, out, true);
            }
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
                out.push(line(format!("Filter: {}", self.show(cond, input))));
                self.walk(input, depth + 1, out, subs, inner);
            }
            Plan::NestedLoopJoin {
                left,
                right,
                kind,
                cond,
            } => {
                let cond = cond.as_ref().map(|c| self.show(c, plan));
                out.push(line(nested_loop_text(*kind, cond)));
                self.walk(left, depth + 1, out, subs, inner);
                self.walk(right, depth + 1, out, subs, inner);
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
                let cond = cond.as_ref().map(|c| self.show(c, plan));
                out.push(line(nested_loop_text(*kind, cond)));
                self.walk(left, depth + 1, out, subs, inner);
                // The inner lines carry the estimate of one lookup.
                let lookup = est.index_lookup(table, *index, keys.len());
                let mut lookup_pad = format!("{pad}    ");
                if let Some(f) = right_filter {
                    let filtered = Estimate {
                        rows: lookup.rows * est.selectivity(f, &[(label, table)]),
                        cost: lookup.cost,
                    };
                    out.push(format!(
                        "{lookup_pad}-> Filter: {}{}{}",
                        self.render(f),
                        estimate_text(filtered),
                        self.actual(plan, Line::LookupFilter, inner)
                    ));
                    lookup_pad.push_str("    ");
                }
                let keys: Vec<Expr> = keys.iter().map(|k| self.render(k)).collect();
                out.push(format!(
                    "{lookup_pad}-> {}{}{}",
                    index_join_text(table, label, *index, &keys),
                    estimate_text(lookup),
                    self.actual(plan, Line::Lookup, inner)
                ));
            }
            Plan::HashJoin {
                left,
                right,
                kind,
                keys,
                residual,
            } => {
                let mut conds: Vec<String> = keys
                    .iter()
                    .map(|(l, r)| format!("({} = {})", self.render(l), self.render(r)))
                    .collect();
                if let Some(r) = residual {
                    conds.push(format!("extra conditions: {}", self.render(r)));
                }
                let kind = match kind {
                    JoinKind::Left => "Left",
                    JoinKind::Inner | JoinKind::Cross => "Inner",
                };
                out.push(line(format!("{kind} hash join {}", conds.join(", "))));
                self.walk(left, depth + 1, out, subs, inner);
                out.push(format!("{pad}    -> Hash"));
                self.walk(right, depth + 2, out, subs, inner);
            }
            Plan::Aggregate { input, group, aggs } => {
                let list = aggs
                    .iter()
                    .map(|a| self.render(a).to_string())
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
                self.walk(input, depth + 1, out, subs, inner);
            }
            Plan::Distinct { input } => {
                out.push(line("Remove duplicates".to_string()));
                self.walk(input, depth + 1, out, subs, inner);
            }
            Plan::Sort { input, keys } => {
                let list = keys
                    .iter()
                    .map(|(e, desc)| {
                        let text = self.show(e, input);
                        if *desc { format!("{text} DESC") } else { text }
                    })
                    .collect::<Vec<_>>()
                    .join(", ");
                out.push(line(format!("Sort: {list}")));
                self.walk(input, depth + 1, out, subs, inner);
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
                self.walk(input, depth + 1, out, subs, inner);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::database::Database;
    use crate::query::exec::build_counted;
    use crate::test_util::tmp;
    use rustql_sql::{Statement, parse};
    use rustql_storage::ReadMode;

    fn lines(db: &Database, sql: &str) -> Vec<String> {
        let Some(Statement::Select(sel)) = parse(sql).unwrap().pop() else {
            panic!("expected select");
        };
        let est = Estimator::new(&db.shared);
        explain_lines(&plan_select(&est, &sel).unwrap().plan, &est)
    }

    /// The text lines of `sql`'s result (an EXPLAIN's).
    fn text_rows(db: &mut Database, sql: &str) -> Vec<String> {
        match db.execute(sql).unwrap().pop() {
            Some(QueryResult::Rows { columns, rows }) => {
                assert_eq!(columns, ["EXPLAIN"], "{sql}");
                rows.into_iter().flatten().map(|v| v.to_string()).collect()
            }
            other => panic!("{sql}: expected rows, got {other:?}"),
        }
    }

    /// `line` with each `actual time=<a>..<b>` masked to `actual time=T..T`,
    /// checking both times are milliseconds with three decimals.
    fn mask_times(line: &str) -> String {
        const KEY: &str = "actual time=";
        let Some(at) = line.find(KEY) else {
            return line.to_string();
        };
        let (head, rest) = line.split_at(at + KEY.len());
        let end = rest.find(' ').unwrap_or(rest.len());
        let (times, tail) = rest.split_at(end);
        let parts: Vec<&str> = times.split("..").collect();
        assert_eq!(parts.len(), 2, "{line}");
        for t in parts {
            let (whole, frac) = t.split_once('.').unwrap_or_else(|| panic!("{line}"));
            assert!(
                !whole.is_empty()
                    && whole.bytes().all(|b| b.is_ascii_digit())
                    && frac.len() == 3
                    && frac.bytes().all(|b| b.is_ascii_digit()),
                "{line}"
            );
        }
        format!("{head}T..T{tail}")
    }

    /// `EXPLAIN ANALYZE <sql>`'s lines, times masked; each must be the
    /// `EXPLAIN <sql>` line it measures followed by the suffix in `actual`.
    fn analyze(db: &mut Database, sql: &str, actual: &[&str]) {
        let plain = text_rows(db, &format!("EXPLAIN {sql}"));
        let got: Vec<String> = text_rows(db, &format!("EXPLAIN ANALYZE {sql}"))
            .iter()
            .map(|l| mask_times(l))
            .collect();
        let want: Vec<String> = plain
            .iter()
            .zip(actual)
            .map(|(l, a)| format!("{l}{a}"))
            .collect();
        assert_eq!(plain.len(), actual.len(), "{sql}: {plain:#?}");
        assert_eq!(got, want, "{sql}");
    }

    /// A table of three rows, read through `EXPLAIN ANALYZE` below.
    fn three_rows() -> (crate::test_util::TempPath, Database) {
        let (g, p) = tmp();
        let mut db = Database::open(&p).unwrap();
        db.execute(
            "CREATE TABLE t (id INT PRIMARY KEY, a INT); \
             INSERT INTO t VALUES (1, 1), (2, 2), (3, 3)",
        )
        .unwrap();
        (g, db)
    }

    #[test]
    fn explain_analyze_counts() {
        let (_g, mut db) = three_rows();
        assert_eq!(
            text_rows(&mut db, "EXPLAIN SELECT * FROM t WHERE a > 1"),
            [
                "-> Filter: (t.a > 1)  (cost=110.00 rows=333)",
                "    -> Table scan on t  (cost=110.00 rows=1000)",
            ]
        );
        analyze(
            &mut db,
            "SELECT * FROM t WHERE a > 1",
            &[
                // A batch filter over a batch scan: each returned one batch.
                " (actual time=T..T rows=2 loops=1 batches=1)",
                " (actual time=T..T rows=3 loops=1 batches=1)",
            ],
        );
        // A node never pulled from was never executed.
        analyze(
            &mut db,
            "SELECT * FROM t LIMIT 0",
            &[" (actual time=T..T rows=0 loops=1)", " (never executed)"],
        );
        // Sort and aggregate count what they return.
        analyze(
            &mut db,
            "SELECT a FROM t ORDER BY a DESC LIMIT 2",
            &[
                " (actual time=T..T rows=2 loops=1)",
                " (actual time=T..T rows=2 loops=1)",
                " (actual time=T..T rows=3 loops=1 batches=1)",
            ],
        );
        analyze(
            &mut db,
            "SELECT COUNT(*) FROM t",
            &[
                // A batch aggregate over a batch scan.
                " (actual time=T..T rows=1 loops=1 batches=1)",
                " (actual time=T..T rows=3 loops=1 batches=1)",
            ],
        );
        // No row source: the line has no measurement.
        assert_eq!(
            text_rows(&mut db, "EXPLAIN ANALYZE SELECT 1"),
            ["-> Rows fetched before execution"]
        );
    }

    #[test]
    fn explain_analyze_row_path_format_unchanged() {
        let (_g, mut db) = three_rows();
        db.execute("SET rustql_vectorized = OFF").unwrap();
        // Byte for byte the format before batch operators: no `batches=`.
        let got: Vec<String> = text_rows(&mut db, "EXPLAIN ANALYZE SELECT * FROM t WHERE a > 1")
            .iter()
            .map(|l| mask_times(l))
            .collect();
        assert_eq!(
            got,
            [
                "-> Filter: (t.a > 1)  (cost=110.00 rows=333) (actual time=T..T rows=2 loops=1)",
                "    -> Table scan on t  (cost=110.00 rows=1000) (actual time=T..T rows=3 loops=1)",
            ]
        );
        analyze(
            &mut db,
            "SELECT a FROM t ORDER BY a DESC LIMIT 2",
            &[
                " (actual time=T..T rows=2 loops=1)",
                " (actual time=T..T rows=2 loops=1)",
                " (actual time=T..T rows=3 loops=1)",
            ],
        );
        analyze(
            &mut db,
            "SELECT * FROM t LIMIT 0",
            &[" (actual time=T..T rows=0 loops=1)", " (never executed)"],
        );
    }

    #[test]
    fn explain_analyze_index_join_loops() {
        let (_g, p) = tmp();
        let mut db = Database::open(&p).unwrap();
        db.execute(
            "CREATE TABLE u (id INT PRIMARY KEY, k INT); \
             CREATE TABLE o (id INT PRIMARY KEY, uid INT, total INT, INDEX iu (uid))",
        )
        .unwrap();
        let sql = "SELECT u.id, o.id FROM u LEFT JOIN o ON o.uid = u.id AND o.total > 3";
        assert_eq!(
            text_rows(&mut db, &format!("EXPLAIN {sql}")),
            [
                "-> Nested loop left join  (cost=14110.00 rows=3333)",
                "    -> Table scan on u  (cost=110.00 rows=1000)",
                "    -> Filter: (o.total > 3)  (cost=14.00 rows=3)",
                "        -> Index lookup on o using iu (o.uid = u.id)  (cost=14.00 rows=10)",
            ]
        );
        // An empty left input: the lookups never run.
        analyze(
            &mut db,
            sql,
            &[
                " (actual time=T..T rows=0 loops=1)",
                " (actual time=T..T rows=0 loops=1 batches=0)",
                " (never executed)",
                " (never executed)",
            ],
        );
        db.execute(
            "INSERT INTO u VALUES (1, 0), (2, 0), (3, 0); \
             INSERT INTO o VALUES (10, 1, 7), (11, 1, 2), (12, 1, 9), (13, 2, 8), \
             (14, 2, 1), (15, 3, 1)",
        )
        .unwrap();
        // One lookup per left row (loops=3), rows per lookup: 6 found / 3,
        // 3 kept / 3. The join returns 10, 12, 13 and u 3 NULL-extended.
        analyze(
            &mut db,
            sql,
            &[
                " (actual time=T..T rows=4 loops=1)",
                " (actual time=T..T rows=3 loops=1 batches=1)",
                " (actual time=T..T rows=1 loops=3)",
                " (actual time=T..T rows=2 loops=3)",
            ],
        );
    }

    #[test]
    fn explain_analyze_out_of_step_is_an_error() {
        let (_g, p) = tmp();
        let mut db = Database::open(&p).unwrap();
        db.execute("CREATE TABLE t (id INT PRIMARY KEY, a INT)")
            .unwrap();
        let plan = |sql: &str| {
            let Some(Statement::Select(sel)) = parse(sql).unwrap().pop() else {
                panic!("expected select");
            };
            plan_select(&Estimator::new(&db.shared), &sel).unwrap().plan
        };
        let (filtered, scan) = (plan("SELECT * FROM t WHERE a > 1"), plan("SELECT * FROM t"));
        let est = Estimator::new(&db.shared);
        let out_of_step = "ERROR 1105: Unknown error: EXPLAIN ANALYZE measurements out of step \
                           with the plan";
        // Slots registered (never run) by building `plans` into one counts.
        let counted = |plans: &[&Plan]| {
            let counts = NodeCounts::new();
            for p in plans {
                build_counted(
                    p,
                    &crate::query::Sources::local(&db.shared, ReadMode::Latest),
                    None,
                    &counts,
                    crate::query::exec::ExecOptions::ROW,
                    None,
                )
                .unwrap();
            }
            counts
        };
        // No slots, another plan's slots, and slots left over.
        for (plan, counts) in [
            (&scan, NodeCounts::new()),
            (&scan, counted(&[&filtered])),
            (&filtered, counted(&[&filtered, &filtered])),
        ] {
            assert_eq!(
                explain_analyze_lines(plan, &est, &counts)
                    .unwrap_err()
                    .to_string(),
                out_of_step
            );
        }
        // Its own slots: lines never started were never executed.
        assert_eq!(
            explain_analyze_lines(&filtered, &est, &counted(&[&filtered])).unwrap(),
            [
                "-> Filter: (t.a > 1)  (cost=110.00 rows=333) (never executed)",
                "    -> Table scan on t  (cost=110.00 rows=1000) (never executed)",
            ]
        );
    }

    #[test]
    fn explain_analyze_hash_line_unmeasured() {
        let (_g, p) = tmp();
        let mut db = Database::open(&p).unwrap();
        db.execute(
            "CREATE TABLE u (id INT PRIMARY KEY, k INT); \
             CREATE TABLE o (id INT PRIMARY KEY, total INT); \
             INSERT INTO u VALUES (1, 5), (2, 6); \
             INSERT INTO o VALUES (1, 5), (2, 5), (3, 7)",
        )
        .unwrap();
        let lines = text_rows(
            &mut db,
            "EXPLAIN ANALYZE SELECT * FROM u JOIN o ON o.total = u.k",
        );
        assert!(lines[0].contains("hash join"), "{lines:#?}");
        // A batch hash join (vectorized is the default) counts its batches.
        assert!(
            lines[0].ends_with(" rows=2 loops=1 batches=1)"),
            "{lines:#?}"
        );
        for l in &lines {
            assert_eq!(
                l.trim_start() == "-> Hash",
                !l.contains(" (actual time="),
                "{lines:#?}"
            );
        }
    }

    /// Review Focus 4: an uncorrelated `IN` subquery runs once for the
    /// statement, whatever the number of outer rows.
    #[test]
    fn in_subquery_runs_once() {
        let (_g, p) = tmp();
        let mut db = Database::open(&p).unwrap();
        let values: Vec<String> = (1..=20_000).map(|i| format!("({i})")).collect();
        db.execute(&format!(
            "CREATE TABLE big (a INT); INSERT INTO big VALUES {}; \
             CREATE TABLE t (a INT); INSERT INTO t VALUES (1), (2), (3), (20001)",
            values.join(", ")
        ))
        .unwrap();
        let sql = "SELECT COUNT(*) FROM t WHERE a IN (SELECT a FROM big)";
        let plain = text_rows(&mut db, &format!("EXPLAIN {sql}"));
        assert_eq!(
            plain[3], "        -> Select #2 (subquery in condition; run only once)",
            "{plain:#?}"
        );
        // Subqueries run on the row path: no `batches=`.
        analyze(
            &mut db,
            sql,
            &[
                " (actual time=T..T rows=1 loops=1)",
                " (actual time=T..T rows=3 loops=1)",
                " (actual time=T..T rows=4 loops=1)",
                " (actual time=T..T rows=20000 loops=1)",
                " (actual time=T..T rows=20000 loops=1)",
            ],
        );
    }

    /// A correlated subquery runs once per distinct outer value (its cache
    /// answers the repeats): `loops` counts the runs, rows are per run.
    #[test]
    fn correlated_loops_are_distinct_outer_values() {
        let (_g, p) = tmp();
        let mut db = Database::open(&p).unwrap();
        db.execute(
            "CREATE TABLE t (a INT); INSERT INTO t VALUES (1), (1), (2), (3), (3), (3), (4); \
             CREATE TABLE u (a INT); INSERT INTO u VALUES (1), (2), (3)",
        )
        .unwrap();
        let sql = "SELECT a FROM t WHERE EXISTS (SELECT 1 FROM u WHERE u.a = t.a)";
        assert_eq!(
            text_rows(&mut db, &format!("EXPLAIN {sql}")),
            [
                "-> Filter: exists(select #2)  (cost=110.00 rows=500)",
                "    -> Table scan on t  (cost=110.00 rows=1000)",
                "    -> Select #2 (subquery in condition; dependent)",
                "        -> Filter: (u.a = t.a)  (cost=110.00 rows=100)",
                "            -> Table scan on u  (cost=110.00 rows=1000)",
            ]
        );
        // Four distinct values, four runs. EXISTS stops at the first row:
        // three runs find one (3 / 4 rows per run), after reading 1, 2, 3
        // and 3 rows of `u` (9 / 4).
        analyze(
            &mut db,
            sql,
            &[
                " (actual time=T..T rows=6 loops=1)",
                " (actual time=T..T rows=7 loops=1)",
                " (actual time=T..T rows=1 loops=4)",
                " (actual time=T..T rows=1 loops=4)",
                " (actual time=T..T rows=2 loops=4)",
            ],
        );
    }

    /// A derived table is measured as it is materialized (when planned); a
    /// subquery that never runs was never executed.
    #[test]
    fn explain_analyze_derived_and_unused_subquery() {
        let (_g, p) = tmp();
        let mut db = Database::open(&p).unwrap();
        db.execute(
            "CREATE TABLE u (a INT); INSERT INTO u VALUES (1), (2), (3); \
             CREATE TABLE empty_t (a INT)",
        )
        .unwrap();
        let sql = "SELECT d.a FROM (SELECT a FROM u WHERE a > 1) d";
        assert_eq!(
            text_rows(&mut db, &format!("EXPLAIN {sql}")),
            [
                "-> Table scan on d  (cost=0.20 rows=2)",
                "    -> Materialize  (cost=110.00 rows=2)",
                "        -> Filter: (u.a > 1)  (cost=110.00 rows=333)",
                "            -> Table scan on u  (cost=110.00 rows=1000)",
            ]
        );
        analyze(
            &mut db,
            sql,
            &[
                " (actual time=T..T rows=2 loops=1)",
                " (actual time=T..T rows=2 loops=1)",
                " (actual time=T..T rows=2 loops=1)",
                " (actual time=T..T rows=3 loops=1)",
            ],
        );
        analyze(
            &mut db,
            "SELECT (SELECT a FROM u) FROM empty_t",
            &[
                " (actual time=T..T rows=0 loops=1)",
                " (never executed)",
                " (never executed)",
            ],
        );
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
