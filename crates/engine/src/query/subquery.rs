//! Subqueries: planning each as a query of its own, and running the
//! uncorrelated ones once per statement, on first use.
//!
//! **Planning.** `number_subqueries` gives each subquery of a statement its
//! number (`#2`, `#3`, ... in text order, as MySQL's EXPLAIN numbers them)
//! and puts a placeholder carrying that number where it was, so a bound
//! expression names its subquery by number. Each query level then plans the
//! subqueries its own expressions use (`plan_subqueries`), against their own
//! scope, with the enclosing levels' scopes kept to recognise a correlated
//! reference (refused until correlated subqueries run).
//!
//! **Running.** `SubqueryRun` holds a statement's subquery plans and what
//! each run has kept: a scalar's value, an `EXISTS`'s answer, or the column
//! an `IN`/`ANY`/`ALL` compares with, kept in the shape its comparison is
//! decided from (a hash set, or the smallest and largest value).

use std::cell::RefCell;
use std::collections::{HashMap, HashSet};

use rustql_sql::{BinaryOp, Expr, Literal, Quantifier, Select, SelectItem, UnaryOp};

use crate::error::{Error, Result};
use crate::eval::{EvalCtx, Lookup, Scope, binary_values, is_true, unary_value};
use crate::query::aggregate::map_expr;
use crate::query::cost::Estimator;
use crate::query::exec::{ExecOptions, build};
use crate::query::keys::hash_key;
use crate::query::plan::{Plan, Planned, plan_level};
use crate::session::unsupported;
use crate::value::Value;

/// The number of a statement's first subquery (the statement itself is #1).
const FIRST_ID: usize = 2;

/// The alias that marks a placeholder's one select item. It starts with
/// NUL, so no SQL can spell it.
const MARK: &str = "\u{0}subquery";

/// How a subquery's result is used.
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum SubqueryKind {
    /// `(SELECT ...)`: one value.
    Scalar,
    /// `[NOT] EXISTS (SELECT ...)`.
    Exists,
    /// `x [NOT] IN (SELECT ...)`.
    In,
    /// `x op {ANY | SOME | ALL} (SELECT ...)`.
    Quantified {
        op: BinaryOp,
        quantifier: Quantifier,
    },
}

/// A column of an enclosing query a correlated subquery reads: `depth`
/// levels out, at row position `index` there. Filled once correlated
/// subqueries run.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct OuterRef {
    pub depth: usize,
    pub index: usize,
}

/// One planned subquery.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct SubqueryPlan {
    /// Its number, `#2`, `#3`, ... in the statement's text order.
    pub id: usize,
    pub kind: SubqueryKind,
    /// Its plan, with the plans of the subqueries it uses itself.
    pub planned: Planned,
    /// Whether it reads columns of an enclosing query (never yet).
    pub correlated: bool,
    /// The outer columns it reads, for a correlated one.
    pub params: Vec<OuterRef>,
}

/// The placeholder `SELECT` standing for subquery `id` in a bound
/// expression: one item, the number, under the `MARK` alias.
fn placeholder(id: usize) -> Box<Select> {
    Box::new(Select {
        distinct: false,
        items: vec![SelectItem::Expr {
            expr: Expr::Literal(Literal::Int(i64::try_from(id).unwrap_or(i64::MAX))),
            alias: Some(MARK.to_string()),
            text: format!("#{id}"),
        }],
        from: Vec::new(),
        selection: None,
        group_by: Vec::new(),
        having: None,
        order_by: Vec::new(),
        limit: None,
        offset: None,
        lock: None,
    })
}

/// The number of the subquery `sel` stands for, if it is a placeholder.
pub(crate) fn placeholder_id(sel: &Select) -> Option<usize> {
    match sel.items.as_slice() {
        [
            SelectItem::Expr {
                expr: Expr::Literal(Literal::Int(n)),
                alias: Some(a),
                ..
            },
        ] if a == MARK && sel.from.is_empty() => usize::try_from(*n).ok(),
        _ => None,
    }
}

/// `sel` with each subquery its expressions use replaced by a placeholder,
/// and the subqueries by number (`numbered[id - 2]`), each with its own
/// subqueries replaced the same way. Numbers follow the text order, an
/// enclosing subquery before those inside it. Derived tables are left as
/// they are.
pub(crate) fn number_subqueries(sel: &Select) -> Result<(Select, Vec<Select>)> {
    let mut slots: Vec<Option<Select>> = Vec::new();
    let top = number_select(sel, &mut slots)?;
    let numbered = slots
        .into_iter()
        .collect::<Option<Vec<_>>>()
        .ok_or_else(|| invariant("a subquery number has no subquery"))?;
    Ok((top, numbered))
}

fn number_select(sel: &Select, slots: &mut Vec<Option<Select>>) -> Result<Select> {
    let mut s = sel.clone();
    for item in &mut s.items {
        if let SelectItem::Expr { expr, .. } = item {
            *expr = number_expr(expr, slots)?;
        }
    }
    for join in s.from.iter_mut().flat_map(|c| c.joins.iter_mut()) {
        if let Some(on) = &mut join.on {
            *on = number_expr(on, slots)?;
        }
    }
    if let Some(e) = &mut s.selection {
        *e = number_expr(e, slots)?;
    }
    for e in &mut s.group_by {
        *e = number_expr(e, slots)?;
    }
    if let Some(e) = &mut s.having {
        *e = number_expr(e, slots)?;
    }
    for o in &mut s.order_by {
        o.expr = number_expr(&o.expr, slots)?;
    }
    Ok(s)
}

/// Takes the next number for `sel`, then numbers what is inside it.
fn reserve(sel: &Select, slots: &mut Vec<Option<Select>>) -> Result<Box<Select>> {
    let id = slots.len() + FIRST_ID;
    slots.push(None);
    let inner = number_select(sel, slots)?;
    let slot = slots
        .get_mut(id - FIRST_ID)
        .ok_or_else(|| invariant("lost a subquery slot"))?;
    *slot = Some(inner);
    Ok(placeholder(id))
}

fn number_expr(e: &Expr, slots: &mut Vec<Option<Select>>) -> Result<Expr> {
    map_expr(e, &mut |x| {
        Ok(match x {
            Expr::Subquery(s) => Some(Expr::Subquery(reserve(s, slots)?)),
            Expr::Exists { select, negated } => Some(Expr::Exists {
                select: reserve(select, slots)?,
                negated: *negated,
            }),
            Expr::InSubquery {
                expr,
                select,
                negated,
            } => {
                // The left operand comes first in the text.
                let expr = Box::new(number_expr(expr, slots)?);
                Some(Expr::InSubquery {
                    expr,
                    select: reserve(select, slots)?,
                    negated: *negated,
                })
            }
            Expr::Quantified {
                op,
                quantifier,
                expr,
                select,
            } => {
                let expr = Box::new(number_expr(expr, slots)?);
                Some(Expr::Quantified {
                    op: op.clone(),
                    quantifier: *quantifier,
                    expr,
                    select: reserve(select, slots)?,
                })
            }
            _ => None,
        })
    })
}

/// Calls `f` on `e` and each node below it, top-down, left to right. A
/// subquery's `SELECT` is not entered (only the left operand of
/// `IN`/`ANY`/`ALL`).
pub(crate) fn walk(e: &Expr, f: &mut dyn FnMut(&Expr)) {
    f(e);
    match e {
        Expr::Literal(_)
        | Expr::Column { .. }
        | Expr::SysVar { .. }
        | Expr::Subquery(_)
        | Expr::Exists { .. } => {}
        Expr::Unary { expr, .. }
        | Expr::IsNull { expr, .. }
        | Expr::IsBool { expr, .. }
        | Expr::InSubquery { expr, .. }
        | Expr::Quantified { expr, .. } => walk(expr, f),
        Expr::Binary { left, right, .. } => {
            walk(left, f);
            walk(right, f);
        }
        Expr::Like { expr, pattern, .. } => {
            walk(expr, f);
            walk(pattern, f);
        }
        Expr::InList { expr, list, .. } => {
            walk(expr, f);
            list.iter().for_each(|x| walk(x, f));
        }
        Expr::Between {
            expr, low, high, ..
        } => {
            walk(expr, f);
            walk(low, f);
            walk(high, f);
        }
        Expr::Aggregate { arg, .. } => {
            if let Some(a) = arg {
                walk(a, f);
            }
        }
        Expr::Function { args, .. } => args.iter().for_each(|x| walk(x, f)),
    }
}

/// Whether `e` uses a subquery.
pub(crate) fn has_subquery(e: &Expr) -> bool {
    let mut found = false;
    walk(e, &mut |x| {
        found |= matches!(
            x,
            Expr::Subquery(_)
                | Expr::Exists { .. }
                | Expr::InSubquery { .. }
                | Expr::Quantified { .. }
        );
    });
    found
}

/// The number and kind of the subquery node `e`, if it is one.
fn subquery_of(e: &Expr) -> Option<(usize, SubqueryKind)> {
    let (sel, kind) = match e {
        Expr::Subquery(s) => (s, SubqueryKind::Scalar),
        Expr::Exists { select, .. } => (select, SubqueryKind::Exists),
        Expr::InSubquery { select, .. } => (select, SubqueryKind::In),
        Expr::Quantified {
            op,
            quantifier,
            select,
            ..
        } => (
            select,
            SubqueryKind::Quantified {
                op: op.clone(),
                quantifier: *quantifier,
            },
        ),
        _ => return None,
    };
    Some((placeholder_id(sel)?, kind))
}

/// The expressions of one query level, in text order (not its subqueries').
fn level_exprs(sel: &Select) -> impl Iterator<Item = &Expr> {
    let items = sel.items.iter().filter_map(|i| match i {
        SelectItem::Expr { expr, .. } => Some(expr),
        SelectItem::Wildcard { .. } => None,
    });
    let ons = sel
        .from
        .iter()
        .flat_map(|c| c.joins.iter().filter_map(|j| j.on.as_ref()));
    items
        .chain(ons)
        .chain(&sel.selection)
        .chain(&sel.group_by)
        .chain(&sel.having)
        .chain(sel.order_by.iter().map(|o| &o.expr))
}

/// Plans the subqueries one query level uses directly (`sel`, whose FROM
/// scope is `scope`, inside the levels `outer`), each once, in text order:
/// - each is planned by `plan_level` over its own FROM;
/// - a reference that resolves only in an enclosing level is ERROR 1235
///   `correlated subqueries` (not run yet);
/// - `LIMIT` in an `IN`/`ANY`/`ALL` subquery is 1235, as in MySQL;
/// - a scalar, `IN`, `ANY` or `ALL` subquery of more than one column is 1241.
pub(crate) fn plan_subqueries(
    est: &Estimator,
    sel: &Select,
    scope: &Scope,
    outer: &[&Scope],
    numbered: &[Select],
) -> Result<Vec<SubqueryPlan>> {
    let mut found = Vec::new();
    for e in level_exprs(sel) {
        walk(e, &mut |x| {
            if let Some(s) = subquery_of(x) {
                found.push(s);
            }
        });
    }
    if found.is_empty() {
        return Ok(Vec::new());
    }
    let chain: Vec<&Scope> = std::iter::once(scope)
        .chain(outer.iter().copied())
        .collect();
    let mut out: Vec<SubqueryPlan> = Vec::new();
    for (id, kind) in found {
        if out.iter().any(|p| p.id == id) {
            continue;
        }
        let inner = id
            .checked_sub(FIRST_ID)
            .and_then(|i| numbered.get(i))
            .ok_or_else(|| invariant("a placeholder has no subquery"))?;
        let one_column = kind != SubqueryKind::Exists;
        if one_column
            && kind != SubqueryKind::Scalar
            && (inner.limit.is_some() || inner.offset.is_some())
        {
            return Err(unsupported("LIMIT & IN/ALL/ANY/SOME subquery"));
        }
        let planned = match plan_level(est, inner, &chain, numbered) {
            Err(e) if e.code() == 1054 && refers_outward(est, inner, &chain) => {
                return Err(unsupported("correlated subqueries"));
            }
            r => r?,
        };
        if one_column && planned.visible != 1 {
            return Err(Error::sql(1241, "Operand should contain 1 column(s)"));
        }
        out.push(SubqueryPlan {
            id,
            kind,
            planned,
            correlated: false,
            params: Vec::new(),
        });
    }
    Ok(out)
}

/// Whether some column `sel`'s own expressions name is missing from its
/// FROM but found in one of the enclosing scopes `outer` (a bare name in
/// `GROUP BY`, `HAVING` or `ORDER BY` that is a select alias names that).
fn refers_outward(est: &Estimator, sel: &Select, outer: &[&Scope]) -> bool {
    let Ok(scope) = est.databases().tables_scope(&sel.from) else {
        return false;
    };
    let aliases: Vec<&str> = sel
        .items
        .iter()
        .filter_map(|i| match i {
            SelectItem::Expr { alias, .. } => alias.as_deref(),
            SelectItem::Wildcard { .. } => None,
        })
        .collect();
    let mut outward = false;
    let mut check = |e: &Expr, aliases_too: bool| {
        walk(e, &mut |x| {
            let Expr::Column { db, table, name } = x else {
                return;
            };
            let (db, table) = (db.as_deref(), table.as_deref());
            if scope.lookup_in(db, table, name) != Lookup::Missing {
                return;
            }
            if aliases_too
                && table.is_none()
                && aliases.iter().any(|a| a.eq_ignore_ascii_case(name))
            {
                return;
            }
            outward |= outer
                .iter()
                .any(|s| s.lookup_in(db, table, name) != Lookup::Missing);
        });
    };
    let items = sel.items.iter().filter_map(|i| match i {
        SelectItem::Expr { expr, .. } => Some(expr),
        SelectItem::Wildcard { .. } => None,
    });
    let ons = sel
        .from
        .iter()
        .flat_map(|c| c.joins.iter().filter_map(|j| j.on.as_ref()));
    for e in items.chain(ons).chain(&sel.selection) {
        check(e, false);
    }
    let late = sel
        .group_by
        .iter()
        .chain(&sel.having)
        .chain(sel.order_by.iter().map(|o| &o.expr));
    for e in late {
        check(e, true);
    }
    outward
}

/// An internal error for a broken subquery invariant.
fn invariant(what: &str) -> Error {
    Error::sql(
        1105,
        format!("Unknown error: subquery invariant broken: {what}"),
    )
}

/// The type classes within which `compare` is a total order that agrees
/// with `hash_key`, so a kept column can be searched by hash or by its
/// smallest and largest value.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Class {
    Int,
    Double,
    Text,
    Temporal,
}

fn class_of(v: &Value) -> Option<Class> {
    match v {
        Value::Null => None,
        Value::Int(_) => Some(Class::Int),
        Value::Double(_) => Some(Class::Double),
        Value::Text(_) => Some(Class::Text),
        Value::Date(_) | Value::DateTime(_) => Some(Class::Temporal),
    }
}

/// The column an `IN`/`ANY`/`ALL` subquery returned, as its comparisons
/// need it.
struct Column {
    /// Its non-NULL values, in the order read.
    values: Vec<Value>,
    has_null: bool,
    /// The class every non-NULL value has, if they share one.
    class: Option<Class>,
    /// For `IN`, `= ANY` and `<> ALL` over a shared class: the hash keys of
    /// the values.
    keys: Option<HashSet<Vec<u8>>>,
    /// For the other comparisons over a shared class: the smallest and the
    /// largest value.
    range: Option<(Value, Value)>,
}

impl Column {
    /// The column of `rows`' first values, kept for comparisons by `set`
    /// (hash lookups) or else by range.
    fn new(rows: Vec<Value>, set: bool) -> Column {
        let mut values = Vec::with_capacity(rows.len());
        let mut has_null = false;
        for v in rows {
            if v == Value::Null {
                has_null = true;
            } else {
                values.push(v);
            }
        }
        let first = values.first().and_then(class_of);
        let class = first.filter(|c| values.iter().all(|v| class_of(v) == Some(*c)));
        let keys = (set && class.is_some()).then(|| {
            values
                .iter()
                .map(|v| hash_key(std::slice::from_ref(v)))
                .collect()
        });
        let range = if !set && class.is_some() {
            let pick = |want: std::cmp::Ordering| {
                values.iter().skip(1).fold(values.first(), |m, v| match m {
                    Some(m) if crate::eval::compare(v, m) == Some(want) => Some(v),
                    m => m,
                })
            };
            pick(std::cmp::Ordering::Less)
                .cloned()
                .zip(pick(std::cmp::Ordering::Greater).cloned())
        } else {
            None
        };
        Column {
            values,
            has_null,
            class,
            keys,
            range,
        }
    }

    /// `x op ANY` (or with `all`, `op ALL`) over this column, three-valued
    /// as the spec's truth tables say:
    /// - ANY: TRUE if some `x op s` is TRUE; else NULL if some is NULL;
    ///   else FALSE (FALSE for no rows);
    /// - ALL: FALSE if some `x op s` is FALSE; else NULL if some is NULL;
    ///   else TRUE (TRUE for no rows).
    fn quantified(&self, x: &Value, op: &BinaryOp, all: bool) -> Result<Value> {
        if self.values.is_empty() && !self.has_null {
            return Ok(truth(all));
        }
        if *x == Value::Null {
            return Ok(Value::Null);
        }
        // Whether the decisive case (ANY: a TRUE; ALL: a FALSE) is among
        // the non-NULL values; `None` when the kept shape cannot say.
        let decided = if self.class.is_some() && class_of(x) == self.class {
            self.fast(x, op, all)?
        } else {
            None
        };
        let decided = match decided {
            Some(d) => d,
            None => {
                let mut hit = false;
                let mut saw_null = false;
                for s in &self.values {
                    let r = binary_values(op, x, s)?;
                    if r == Value::Null {
                        saw_null = true;
                    } else if is_true(&r) != all {
                        hit = true;
                        break;
                    }
                }
                if !hit && saw_null {
                    return Ok(Value::Null);
                }
                hit
            }
        };
        Ok(if decided {
            truth(!all)
        } else if self.has_null {
            Value::Null
        } else {
            truth(all)
        })
    }

    /// `quantified`'s decisive case through the hash set or the range,
    /// for `x` of the column's class (every comparison is then TRUE or
    /// FALSE); `None` when neither fits `op`.
    fn fast(&self, x: &Value, op: &BinaryOp, all: bool) -> Result<Option<bool>> {
        let holds = |op: &BinaryOp, s: &Value| binary_values(op, x, s).map(|r| is_true(&r));
        if let Some(keys) = &self.keys {
            let found = keys.contains(&hash_key(std::slice::from_ref(x)));
            return Ok(match (op, all) {
                // = ANY: some s = x. <> ALL: some s = x falsifies it.
                (BinaryOp::Eq, false) | (BinaryOp::NotEq, true) => Some(found),
                _ => None,
            });
        }
        let Some((min, max)) = &self.range else {
            return Ok(None);
        };
        Ok(match (op, all) {
            // Some s with x > s: x > min. Some s with NOT (x > s): NOT (x > max).
            (BinaryOp::Gt | BinaryOp::GtEq, false) => Some(holds(op, min)?),
            (BinaryOp::Lt | BinaryOp::LtEq, false) => Some(holds(op, max)?),
            (BinaryOp::Gt | BinaryOp::GtEq, true) => Some(!holds(op, max)?),
            (BinaryOp::Lt | BinaryOp::LtEq, true) => Some(!holds(op, min)?),
            // Some s <> x, or for = ALL some s <> x falsifies it: x differs
            // from the smallest or the largest.
            (BinaryOp::NotEq, false) | (BinaryOp::Eq, true) => {
                Some(!holds(&BinaryOp::Eq, min)? || !holds(&BinaryOp::Eq, max)?)
            }
            _ => None,
        })
    }
}

fn truth(b: bool) -> Value {
    Value::Int(i64::from(b))
}

/// What a run of an uncorrelated subquery keeps for the statement.
enum Kept {
    Scalar(Value),
    Exists(bool),
    Column(Column),
}

/// Runs the subquery plans of one statement, each uncorrelated one at most
/// once, on first use, keeping its result (`Kept`) for the rest of the
/// statement.
pub(crate) struct SubqueryRun<'a> {
    plans: HashMap<usize, &'a SubqueryPlan>,
    kept: RefCell<HashMap<usize, Kept>>,
}

impl<'a> SubqueryRun<'a> {
    /// The run of `subqueries` (a statement's, as planned: nested ones
    /// inside their parents).
    pub(crate) fn new(subqueries: &'a [SubqueryPlan]) -> SubqueryRun<'a> {
        fn add<'p>(plans: &mut HashMap<usize, &'p SubqueryPlan>, list: &'p [SubqueryPlan]) {
            for p in list {
                plans.insert(p.id, p);
                add(plans, &p.planned.subqueries);
            }
        }
        let mut plans = HashMap::new();
        add(&mut plans, subqueries);
        SubqueryRun {
            plans,
            kept: RefCell::new(HashMap::new()),
        }
    }

    /// Runs subquery `id` unless it has run, keeping what its kind needs.
    /// Its plan is built with row operators, reading through `ctx`'s
    /// sources (with `ctx` for its own subqueries).
    fn ensure(&self, id: usize, ctx: &EvalCtx<'_>) -> Result<()> {
        if self.kept.borrow().contains_key(&id) {
            return Ok(());
        }
        let plan = self
            .plans
            .get(&id)
            .ok_or_else(|| invariant("a subquery has no plan"))?;
        let unprojected;
        let to_run = match &plan.kind {
            SubqueryKind::Exists => {
                unprojected = unprojected_rows(&plan.planned.plan);
                unprojected.as_ref().unwrap_or(&plan.planned.plan)
            }
            _ => &plan.planned.plan,
        };
        let mut top = build(to_run, ctx.src, None, ExecOptions::ROW, Some(ctx))?;
        let kept = match &plan.kind {
            SubqueryKind::Scalar => {
                let first = top.next()?;
                if first.is_some() && top.next()?.is_some() {
                    return Err(Error::sql(1242, "Subquery returns more than 1 row"));
                }
                Kept::Scalar(
                    first
                        .and_then(|r| r.into_iter().next())
                        .unwrap_or(Value::Null),
                )
            }
            SubqueryKind::Exists => Kept::Exists(top.next()?.is_some()),
            SubqueryKind::In => Kept::Column(Column::new(first_column(top)?, true)),
            SubqueryKind::Quantified { op, quantifier } => {
                let set = matches!(
                    (op, quantifier),
                    (BinaryOp::Eq, Quantifier::Any) | (BinaryOp::NotEq, Quantifier::All)
                );
                Kept::Column(Column::new(first_column(top)?, set))
            }
        };
        self.kept.borrow_mut().insert(id, kept);
        Ok(())
    }
}

/// `plan` without its select list, when its rows are one-for-one those of
/// the input of its `Project` (a `Project`, under at most a `Limit`): what
/// `EXISTS` runs, as its select list is not evaluated.
fn unprojected_rows(plan: &Plan) -> Option<Plan> {
    match plan {
        Plan::Project { input, .. } => Some((**input).clone()),
        Plan::Limit {
            input,
            count,
            offset,
        } => Some(Plan::Limit {
            input: Box::new(unprojected_rows(input)?),
            count: *count,
            offset: *offset,
        }),
        _ => None,
    }
}

/// The first value of every row `top` gives.
fn first_column(mut top: crate::query::exec::Op<'_>) -> Result<Vec<Value>> {
    let mut out = Vec::new();
    while let Some(row) = top.next()? {
        out.push(row.into_iter().next().unwrap_or(Value::Null));
    }
    Ok(out)
}

impl EvalCtx<'_> {
    /// The value of subquery node `e` (a placeholder, see
    /// `number_subqueries`), running its subquery on first use; `left` is
    /// the value of the left operand of `IN`/`ANY`/`ALL`.
    pub(crate) fn subquery(&self, e: &Expr, left: Option<Value>) -> Result<Value> {
        let (id, _) = subquery_of(e).ok_or_else(|| invariant("a subquery is no placeholder"))?;
        self.run.ensure(id, self)?;
        let kept = self.run.kept.borrow();
        let kept = kept
            .get(&id)
            .ok_or_else(|| invariant("a subquery kept nothing"))?;
        let left = left.unwrap_or(Value::Null);
        match (e, kept) {
            (Expr::Subquery(_), Kept::Scalar(v)) => Ok(v.clone()),
            (Expr::Exists { negated, .. }, Kept::Exists(b)) => Ok(truth(b != negated)),
            (Expr::InSubquery { negated, .. }, Kept::Column(c)) => {
                let r = c.quantified(&left, &BinaryOp::Eq, false)?;
                if *negated {
                    unary_value(&UnaryOp::Not, r)
                } else {
                    Ok(r)
                }
            }
            (Expr::Quantified { op, quantifier, .. }, Kept::Column(c)) => {
                c.quantified(&left, op, *quantifier == Quantifier::All)
            }
            _ => Err(invariant("a subquery kept the wrong result")),
        }
    }
}

#[cfg(test)]
mod tests {
    use crate::database::{Database, QueryResult};
    use crate::test_util::tmp;
    use crate::value::Value;

    fn rows(db: &mut Database, sql: &str) -> Vec<Vec<Value>> {
        match db.execute(sql).unwrap().pop() {
            Some(QueryResult::Rows { rows, .. }) => rows,
            other => panic!("{sql}: expected rows, got {other:?}"),
        }
    }

    /// Review Focus 2: subqueries run on first use only, so a scalar
    /// subquery that would return two rows never runs over an empty outer
    /// table, and there is no 1242.
    #[test]
    fn unused_subquery_never_runs() {
        let (_g, p) = tmp();
        let mut db = Database::open(&p).unwrap();
        db.execute(
            "CREATE TABLE two_rows (a INT); INSERT INTO two_rows VALUES (1), (2); \
             CREATE TABLE empty_t (a INT)",
        )
        .unwrap();
        assert!(rows(&mut db, "SELECT (SELECT a FROM two_rows) FROM empty_t").is_empty());
        assert_eq!(
            db.execute("SELECT (SELECT a FROM two_rows)")
                .unwrap_err()
                .to_string(),
            "ERROR 1242: Subquery returns more than 1 row"
        );
    }
}
