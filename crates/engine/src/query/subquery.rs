//! Subqueries: planning each as a query of its own, and running the
//! uncorrelated ones once per statement, on first use.
//!
//! **Planning.** `number_subqueries` gives each subquery of a statement its
//! number (`#2`, `#3`, ... in text order, as MySQL's EXPLAIN numbers them)
//! and puts a placeholder carrying that number where it was, so a bound
//! expression names its subquery by number. Each query level then plans the
//! subqueries its own expressions use (`plan_subqueries`), against their own
//! scope, inside the chain of the enclosing levels' scopes (`ScopeChain`).
//!
//! **Correlation.** A column a subquery's own FROM lacks resolves in the
//! nearest enclosing level that has it, and becomes a parameter of the
//! subquery: inside it, a marker (`eval::param_marker`); outside it, the
//! expression giving the parameter's value, carried by the placeholder after
//! the number (`attach`, `sources`). The expression is the outer column, or
//! for a column two or more levels out the enclosing subquery's own
//! parameter for it, so every subquery in between is correlated too. As the
//! sources sit in the outer expression, grouping rewrites them like any other
//! column: an outer column a grouped query does not group by is 1055, and
//! one it groups by is read from the group's values.
//!
//! **Running.** `SubqueryRun` holds a statement's subquery plans and what
//! each run has kept. An uncorrelated subquery runs once, keeping a scalar's
//! value, an `EXISTS`'s answer, or the column an `IN`/`ANY`/`ALL` compares
//! with, in the shape its comparison is decided from (a hash set, or the
//! smallest and largest value). A correlated one runs with its parameters
//! set from the outer row, stopping as soon as its answer is known, and its
//! answers are cached by parameter values (and left operand), at most
//! `CORRELATED_CACHE` per subquery, the oldest evicted first.

use std::cell::RefCell;
use std::collections::{HashMap, HashSet, VecDeque};

use rustql_sql::{
    BinaryOp, Expr, Literal, Quantifier, Select, SelectItem, TableRef, TableSource, UnaryOp,
};

use crate::encoding::encode_key;
use crate::error::{Error, Result};
use crate::eval::{
    EvalCtx, Frame, Scope, ScopeChain, binary_values, is_true, param_of, unary_value,
};
use crate::query::aggregate::{Rewriter, map_expr};
use crate::query::bind::qualify_in;
use crate::query::cost::Estimator;
use crate::query::exec::{Line, Op, build_inner};
use crate::query::keys::hash_key;
use crate::query::plan::{Planned, plan_level};
use crate::session::unsupported;
use crate::value::Value;

/// The number of a statement's first subquery (the statement itself is #1).
pub(crate) const FIRST_ID: usize = 2;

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

/// Where a subquery is used, as `EXPLAIN` names it (`Select #N (subquery
/// in ...)`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Place {
    /// `WHERE`, `HAVING` or `ON`.
    Condition,
    /// The select list.
    Projection,
    OrderBy,
    GroupBy,
    /// `INSERT ... VALUES`.
    Values,
    /// `UPDATE ... SET`.
    Update,
}

impl Place {
    /// `EXPLAIN`'s words for it.
    pub(crate) fn text(self) -> &'static str {
        match self {
            Place::Condition => "subquery in condition",
            Place::Projection => "subquery in projection",
            Place::OrderBy => "subquery in order by",
            Place::GroupBy => "subquery in group by",
            Place::Values => "subquery in values",
            Place::Update => "subquery in update",
        }
    }
}

/// The most answers kept per correlated subquery per statement.
pub(crate) const CORRELATED_CACHE: usize = 1024;

/// A column of an enclosing query a correlated subquery reads: `depth`
/// levels out, at position `index` of that level's FROM scope. `source` is
/// the expression of the level just outside the subquery that gives its
/// value: the column itself (`depth` 1), else that level's own parameter
/// for it.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct OuterRef {
    pub depth: usize,
    pub index: usize,
    pub source: Expr,
}

/// One planned subquery.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct SubqueryPlan {
    /// Its number, `#2`, `#3`, ... in the statement's text order.
    pub id: usize,
    pub kind: SubqueryKind,
    /// Where it is used.
    pub place: Place,
    /// Its plan, with the plans of the subqueries it uses itself.
    pub planned: Planned,
    /// Whether it reads columns of an enclosing query.
    pub correlated: bool,
    /// The outer columns it reads, for a correlated one.
    pub params: Vec<OuterRef>,
    /// Whether it, or a subquery inside it, calls `RAND`: it runs again at
    /// every evaluation, keeping and caching nothing.
    pub volatile: bool,
}

/// Whether `sel` (a numbered subquery's `SELECT`) calls `RAND` in its own
/// expressions, or in a subquery or derived table inside it, however deep
/// (`numbered` holds each by its number).
fn calls_rand(sel: &Select, numbered: &[Select]) -> bool {
    let inside = |id: usize| {
        id.checked_sub(FIRST_ID)
            .and_then(|i| numbered.get(i))
            .is_some_and(|s| calls_rand(s, numbered))
    };
    let mut found = false;
    for (e, _) in placed_exprs(sel) {
        walk(e, &mut |x| {
            found |= matches!(x, Expr::Function { name, .. } if name.eq_ignore_ascii_case("RAND"));
            found |= subquery_of(x).is_some_and(|(id, _)| inside(id));
        });
    }
    let tables = sel
        .from
        .iter()
        .flat_map(|c| std::iter::once(&c.base).chain(c.joins.iter().map(|j| &j.table)));
    for t in tables {
        if let TableSource::Derived(d) = &t.source {
            found |= placeholder_id(d).is_some_and(inside);
        }
    }
    found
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
    match sel.items.first() {
        Some(SelectItem::Expr {
            expr: Expr::Literal(Literal::Int(n)),
            alias: Some(a),
            ..
        }) if a == MARK && sel.from.is_empty() => usize::try_from(*n).ok(),
        _ => None,
    }
}

/// The expressions giving the parameters of the correlated subquery the
/// placeholder `sel` stands for, in parameter order (none for another
/// `SELECT`). They belong to the query that uses the subquery.
pub(crate) fn sources(sel: &Select) -> impl Iterator<Item = &Expr> {
    let items = match placeholder_id(sel) {
        Some(_) => sel.items.get(1..).unwrap_or_default(),
        None => &[],
    };
    items.iter().filter_map(|i| match i {
        SelectItem::Expr { expr, .. } => Some(expr),
        SelectItem::Wildcard { .. } => None,
    })
}

/// `sel` with each parameter source rebuilt by `map_expr` with `f`.
pub(crate) fn map_sources(sel: &Select, f: &mut Rewriter<'_>) -> Result<Box<Select>> {
    let mut out = Box::new(sel.clone());
    if placeholder_id(sel).is_some() {
        for item in out.items.iter_mut().skip(1) {
            if let SelectItem::Expr { expr, .. } = item {
                *expr = map_expr(expr, f)?;
            }
        }
    }
    Ok(out)
}

/// `e` with the placeholder of each correlated subquery of `plans` carrying
/// the sources of its parameters (see `sources`).
pub(crate) fn attach(e: &Expr, plans: &[SubqueryPlan]) -> Result<Expr> {
    let with = |sel: &Select| -> Box<Select> {
        let plan = placeholder_id(sel).and_then(|id| plans.iter().find(|p| p.id == id));
        let mut out = Box::new(sel.clone());
        if let Some(p) = plan {
            out.items.truncate(1);
            out.items.extend(p.params.iter().map(|r| SelectItem::Expr {
                expr: r.source.clone(),
                alias: Some(MARK.to_string()),
                text: String::new(),
            }));
        }
        out
    };
    map_expr(e, &mut |x| {
        Ok(match x {
            Expr::Subquery(s) => Some(Expr::Subquery(with(s))),
            Expr::Exists { select, negated } => Some(Expr::Exists {
                select: with(select),
                negated: *negated,
            }),
            Expr::InSubquery {
                expr,
                select,
                negated,
            } => Some(Expr::InSubquery {
                expr: Box::new(attach(expr, plans)?),
                select: with(select),
                negated: *negated,
            }),
            Expr::Quantified {
                op,
                quantifier,
                expr,
                select,
            } => Some(Expr::Quantified {
                op: op.clone(),
                quantifier: *quantifier,
                expr: Box::new(attach(expr, plans)?),
                select: with(select),
            }),
            _ => None,
        })
    })
}

/// 1235 if an aggregate in `exprs` (a subquery level's) has only outer
/// columns as arguments: MySQL would aggregate it in the outer query.
pub(crate) fn check_outer_aggregates<'e>(exprs: impl Iterator<Item = &'e Expr>) -> Result<()> {
    let mut outer_only = false;
    for e in exprs {
        walk(e, &mut |x| {
            let Expr::Aggregate { arg: Some(a), .. } = x else {
                return;
            };
            let (mut columns, mut outer) = (0, 0);
            walk(a, &mut |y| {
                if let Expr::Column { table, name, .. } = y {
                    columns += 1;
                    if table.is_none() && param_of(name).is_some() {
                        outer += 1;
                    }
                }
            });
            outer_only |= columns > 0 && columns == outer;
        });
    }
    if outer_only {
        return Err(unsupported("aggregate of outer columns in a subquery"));
    }
    Ok(())
}

/// `sel` with each subquery its expressions use replaced by a placeholder,
/// and the subqueries by number (`numbered[id - 2]`), each with its own
/// subqueries replaced the same way. Numbers follow the text order, an
/// enclosing subquery before those inside it. Derived tables are numbered
/// the same way, in their place in the text, and their `SELECT` becomes a
/// placeholder too (see `plan::plan_in`).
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
    // FROM in text order: each derived table, then its join's `ON`.
    for chain in &mut s.from {
        number_table(&mut chain.base, slots)?;
        for join in &mut chain.joins {
            number_table(&mut join.table, slots)?;
            if let Some(on) = &mut join.on {
                *on = number_expr(on, slots)?;
            }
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

/// Numbers a derived table: its `SELECT` becomes a placeholder.
fn number_table(t: &mut TableRef, slots: &mut Vec<Option<Select>>) -> Result<()> {
    if let TableSource::Derived(sel) = &t.source {
        t.source = TableSource::Derived(reserve(sel, slots)?);
    }
    Ok(())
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
pub(crate) fn walk<'e>(e: &'e Expr, f: &mut dyn FnMut(&'e Expr)) {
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
        Expr::Case {
            operand,
            whens,
            else_,
        } => {
            if let Some(o) = operand {
                walk(o, f);
            }
            for (w, t) in whens {
                walk(w, f);
                walk(t, f);
            }
            if let Some(e) = else_ {
                walk(e, f);
            }
        }
        Expr::Cast { expr, .. }
        | Expr::Interval { value: expr, .. }
        | Expr::Extract { expr, .. } => walk(expr, f),
        Expr::Trim { remove, expr, .. } => {
            if let Some(r) = remove {
                walk(r, f);
            }
            walk(expr, f);
        }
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

/// The numbers of the subqueries `e` uses directly, in text order.
pub(crate) fn subquery_ids(e: &Expr) -> Vec<usize> {
    let mut out = Vec::new();
    walk(e, &mut |x| {
        if let Some((id, _)) = subquery_of(x) {
            out.push(id);
        }
    });
    out
}

/// The `SELECT`s of the subqueries `e` uses directly (not those inside
/// them), in text order.
pub(crate) fn subquery_selects(e: &Expr) -> Vec<&Select> {
    let mut out = Vec::new();
    walk(e, &mut |x| match x {
        Expr::Subquery(s)
        | Expr::Exists { select: s, .. }
        | Expr::InSubquery { select: s, .. }
        | Expr::Quantified { select: s, .. } => out.push(&**s),
        _ => {}
    });
    out
}

/// The expressions of one query level, in text order (not its subqueries').
pub(crate) fn level_exprs(sel: &Select) -> impl Iterator<Item = &Expr> {
    placed_exprs(sel).map(|(e, _)| e)
}

/// `level_exprs`, each with the place its subqueries are used in.
fn placed_exprs(sel: &Select) -> impl Iterator<Item = (&Expr, Place)> {
    let items = sel.items.iter().filter_map(|i| match i {
        SelectItem::Expr { expr, .. } => Some((expr, Place::Projection)),
        SelectItem::Wildcard { .. } => None,
    });
    let ons = sel
        .from
        .iter()
        .flat_map(|c| c.joins.iter().filter_map(|j| j.on.as_ref()));
    let at = |place: Place| move |e| (e, place);
    items
        .chain(ons.map(at(Place::Condition)))
        .chain(sel.selection.iter().map(at(Place::Condition)))
        .chain(sel.group_by.iter().map(at(Place::GroupBy)))
        .chain(sel.having.iter().map(at(Place::Condition)))
        .chain(sel.order_by.iter().map(|o| (&o.expr, Place::OrderBy)))
}

/// Plans the subqueries one query level uses directly (`sel`, the first
/// level of `chain`, whose FROM scope is set), each once, in text order:
/// - each is planned by `plan_level` over its own FROM, inside `chain`, so
///   a column it lacks resolves outward and makes it correlated; a subquery
///   `narrowed` lists sees only the scope given there of `sel`'s columns
///   (an `ON`'s);
/// - `LIMIT` in an `IN`/`ANY`/`ALL` subquery is 1235, as in MySQL;
/// - a scalar, `IN`, `ANY` or `ALL` subquery of more than one column is 1241.
pub(crate) fn plan_subqueries(
    est: &Estimator,
    sel: &Select,
    chain: &[&Frame],
    numbered: &[Select],
    narrowed: &[(usize, &Scope)],
) -> Result<Vec<SubqueryPlan>> {
    let mut found = Vec::new();
    for (e, place) in placed_exprs(sel) {
        walk(e, &mut |x| {
            if let Some((id, kind)) = subquery_of(x) {
                found.push((id, kind, place));
            }
        });
    }
    let mut out: Vec<SubqueryPlan> = Vec::new();
    for (id, kind, place) in found {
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
        let narrow = narrowed.iter().find(|(n, _)| *n == id);
        let own = chain
            .first()
            .ok_or_else(|| invariant("a level has no frame"))?;
        let full = narrow.map(|(_, s)| own.scope.replace(Some((*s).clone())));
        let planned = est.within_subquery(|| plan_level(est, inner, Some(id), chain, numbered));
        if let Some(full) = full {
            own.scope.replace(full);
        }
        let (planned, params) = planned?;
        if one_column && planned.visible != 1 {
            return Err(Error::sql(1241, "Operand should contain 1 column(s)"));
        }
        let volatile = calls_rand(inner, numbered);
        out.push(SubqueryPlan {
            id,
            kind,
            place,
            planned,
            correlated: !params.is_empty(),
            params,
            volatile,
        });
    }
    Ok(out)
}

/// Binds the expressions of a write statement (`UPDATE ... SET`, its or a
/// `DELETE`'s `WHERE`, `INSERT ... VALUES`), each with the clause its
/// errors name, against `scope`, the columns of the row they are evaluated
/// on (the target's, or none), and plans the subqueries they use, numbered
/// `#2`, `#3`, ... in text order. The write's row is the subqueries' outer
/// query: a column a subquery's FROM lacks resolves in `scope` and makes it
/// correlated. `rewrite` is applied to each subquery's `SELECT` first (the
/// session's system variables and functions).
///
/// Returns the bound expressions (columns qualified, each subquery a
/// placeholder carrying its parameters' sources) and the subquery plans,
/// for `eval_ctx` with an `EvalCtx` over them.
pub(crate) fn plan_exprs(
    est: &Estimator,
    scope: &Scope,
    exprs: &[(&Expr, &str)],
    rewrite: &dyn Fn(&Select) -> Result<Select>,
) -> Result<(Vec<Expr>, Vec<SubqueryPlan>)> {
    let holder = Select {
        distinct: false,
        items: exprs
            .iter()
            .map(|(e, _)| SelectItem::Expr {
                expr: (*e).clone(),
                alias: None,
                text: String::new(),
            })
            .collect(),
        from: Vec::new(),
        selection: None,
        group_by: Vec::new(),
        having: None,
        order_by: Vec::new(),
        limit: None,
        offset: None,
        lock: None,
    };
    let (top, numbered) = number_subqueries(&holder)?;
    let numbered = numbered.iter().map(rewrite).collect::<Result<Vec<_>>>()?;
    let frame = Frame::new(None);
    frame.scope.replace(Some(scope.clone()));
    let levels = [&frame];
    let names = ScopeChain::new(&levels);
    let bound = top
        .items
        .iter()
        .zip(exprs)
        .map(|(item, (_, clause))| match item {
            SelectItem::Expr { expr, .. } => qualify_in(expr, scope, names, clause),
            SelectItem::Wildcard { .. } => Err(invariant("a write expression is a wildcard")),
        })
        .collect::<Result<Vec<_>>>()?;
    let mut plans = plan_subqueries(est, &top, &levels, &numbered, &[])?;
    // A write's places: its `WHERE`, else what it writes (no target row:
    // the values of an `INSERT`).
    for p in &mut plans {
        let clause = top
            .items
            .iter()
            .zip(exprs)
            .find(|(item, _)| match item {
                SelectItem::Expr { expr, .. } => subquery_ids(expr).contains(&p.id),
                SelectItem::Wildcard { .. } => false,
            })
            .map(|(_, (_, clause))| *clause);
        p.place = if clause == Some(crate::eval::WHERE_CLAUSE) {
            Place::Condition
        } else if scope.columns.is_empty() {
            Place::Values
        } else {
            Place::Update
        };
    }
    let bound = bound
        .iter()
        .map(|e| attach(e, &plans))
        .collect::<Result<Vec<_>>>()?;
    Ok((bound, plans))
}

/// The error for a derived table reached where none can be materialized
/// (planning without a statement's `Sources`): 1235 `subqueries`.
pub(crate) fn subqueries_unsupported() -> Error {
    unsupported("subqueries")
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

/// A correlated subquery's answers by key (its parameter values, then the
/// left operand of `IN`/`ANY`/`ALL`; NULL is a key value like any other):
/// at most `CORRELATED_CACHE`, the oldest evicted first.
#[derive(Default)]
pub(crate) struct Cache {
    answers: HashMap<Vec<u8>, Value>,
    /// The keys, oldest first.
    order: VecDeque<Vec<u8>>,
}

impl Cache {
    pub(crate) fn get(&self, key: &[u8]) -> Option<&Value> {
        self.answers.get(key)
    }

    pub(crate) fn insert(&mut self, key: Vec<u8>, answer: Value) {
        if let Some(a) = self.answers.get_mut(&key) {
            *a = answer;
            return;
        }
        while self.answers.len() >= CORRELATED_CACHE {
            let Some(old) = self.order.pop_front() else {
                break;
            };
            self.answers.remove(&old);
        }
        self.order.push_back(key.clone());
        self.answers.insert(key, answer);
    }

    #[cfg(test)]
    pub(crate) fn len(&self) -> usize {
        self.answers.len()
    }
}

/// Runs the subquery plans of one statement: each uncorrelated one at most
/// once, on first use, keeping its result (`Kept`) for the rest of the
/// statement; each correlated one per set of parameter values, caching its
/// answers (`Cache`).
pub(crate) struct SubqueryRun<'a> {
    plans: HashMap<usize, &'a SubqueryPlan>,
    kept: RefCell<HashMap<usize, Kept>>,
    cache: RefCell<HashMap<usize, Cache>>,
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
            cache: RefCell::new(HashMap::new()),
        }
    }

    fn plan(&self, id: usize) -> Result<&'a SubqueryPlan> {
        self.plans
            .get(&id)
            .copied()
            .ok_or_else(|| invariant("a subquery has no plan"))
    }

    /// The rows of subquery `plan`, built with row operators reading
    /// through `ctx`'s sources (with `ctx` for its own subqueries), locking
    /// as its own lock clause (or the statement's default) says
    /// (`Sources::locking`); for `EXISTS`, without its select list when it
    /// can be skipped. Each run is one loop of its `EXPLAIN ANALYZE`
    /// heading (`build_inner`).
    fn open<'r>(&'r self, plan: &'r SubqueryPlan, ctx: &'r EvalCtx<'_>) -> Result<Op<'r>> {
        if plan.volatile {
            ctx.src.forget_inner_derived();
        }
        let lock = ctx.src.locking(plan.planned.lock.as_ref())?;
        let exists = plan.kind == SubqueryKind::Exists;
        build_inner(
            &plan.planned.plan,
            ctx.src,
            lock,
            Some(ctx),
            Line::Subquery,
            exists,
        )
    }

    /// Runs uncorrelated subquery `plan` unless it has run, keeping what its
    /// kind needs.
    fn ensure(&self, plan: &SubqueryPlan, ctx: &EvalCtx<'_>) -> Result<()> {
        if self.kept.borrow().contains_key(&plan.id) {
            return Ok(());
        }
        let mut top = self.open(plan, ctx)?;
        let kept = match &plan.kind {
            SubqueryKind::Scalar => Kept::Scalar(scalar(&mut top)?),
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
        self.kept.borrow_mut().insert(plan.id, kept);
        Ok(())
    }

    /// The answer of correlated subquery `plan` (before `NOT` of `NOT IN`
    /// and `NOT EXISTS`) for parameter values `params` and left operand
    /// `left`: from the cache, else from a run that stops as soon as the
    /// answer is known (`EXISTS` at the first row, `IN`/`ANY`/`ALL` at the
    /// first deciding row, a scalar at the second row).
    fn correlated(
        &self,
        plan: &SubqueryPlan,
        ctx: &EvalCtx<'_>,
        left: &Value,
        mut params: Vec<Value>,
    ) -> Result<Value> {
        let has_left = !matches!(plan.kind, SubqueryKind::Scalar | SubqueryKind::Exists);
        if has_left {
            params.push(left.clone());
        }
        let key = encode_key(&params);
        let cached = self
            .cache
            .borrow()
            .get(&plan.id)
            .and_then(|c| c.get(&key))
            .cloned();
        if let Some(answer) = cached.filter(|_| !plan.volatile) {
            return Ok(answer);
        }
        if has_left {
            params.pop();
        }
        ctx.params.borrow_mut().insert(plan.id, params);
        let mut top = self.open(plan, ctx)?;
        let answer = match &plan.kind {
            SubqueryKind::Scalar => scalar(&mut top)?,
            SubqueryKind::Exists => truth(top.next()?.is_some()),
            SubqueryKind::In => stream_quantified(top, left, &BinaryOp::Eq, false)?,
            SubqueryKind::Quantified { op, quantifier } => {
                stream_quantified(top, left, op, *quantifier == Quantifier::All)?
            }
        };
        if !plan.volatile {
            self.cache
                .borrow_mut()
                .entry(plan.id)
                .or_default()
                .insert(key, answer.clone());
        }
        Ok(answer)
    }
}

/// The one value of a scalar subquery's rows (NULL for none), reading at
/// most two rows: a second is 1242.
fn scalar(top: &mut Op<'_>) -> Result<Value> {
    let first = top.next()?;
    if first.is_some() && top.next()?.is_some() {
        return Err(Error::sql(1242, "Subquery returns more than 1 row"));
    }
    Ok(first
        .and_then(|r| r.into_iter().next())
        .unwrap_or(Value::Null))
}

/// `x op ANY` (with `all`, `op ALL`) over the first values of `top`'s rows,
/// three-valued as `Column::quantified`, reading only until the answer is
/// known: the first row when `x` is NULL, else the first deciding row.
fn stream_quantified(mut top: Op<'_>, x: &Value, op: &BinaryOp, all: bool) -> Result<Value> {
    let mut any_row = false;
    let mut saw_null = false;
    while let Some(row) = top.next()? {
        any_row = true;
        if *x == Value::Null {
            return Ok(Value::Null);
        }
        let s = row.into_iter().next().unwrap_or(Value::Null);
        let r = binary_values(op, x, &s)?;
        if r == Value::Null {
            saw_null = true;
        } else if is_true(&r) != all {
            return Ok(truth(!all));
        }
    }
    Ok(if any_row && saw_null {
        Value::Null
    } else {
        truth(all)
    })
}

/// The first value of every row `top` gives.
fn first_column(mut top: Op<'_>) -> Result<Vec<Value>> {
    let mut out = Vec::new();
    while let Some(row) = top.next()? {
        out.push(row.into_iter().next().unwrap_or(Value::Null));
    }
    Ok(out)
}

impl EvalCtx<'_> {
    /// The value of subquery node `e` (a placeholder, see
    /// `number_subqueries`); `left` is the value of the left operand of
    /// `IN`/`ANY`/`ALL`, `params` the values of the placeholder's parameter
    /// sources. An uncorrelated subquery runs on first use only.
    pub(crate) fn subquery(
        &self,
        e: &Expr,
        left: Option<Value>,
        params: Vec<Value>,
    ) -> Result<Value> {
        let (id, _) = subquery_of(e).ok_or_else(|| invariant("a subquery is no placeholder"))?;
        let plan = self.run.plan(id)?;
        let left = left.unwrap_or(Value::Null);
        let answer = if plan.correlated || plan.volatile {
            self.run.correlated(plan, self, &left, params)?
        } else {
            self.run.ensure(plan, self)?;
            let kept = self.run.kept.borrow();
            let kept = kept
                .get(&id)
                .ok_or_else(|| invariant("a subquery kept nothing"))?;
            match (&plan.kind, kept) {
                (SubqueryKind::Scalar, Kept::Scalar(v)) => v.clone(),
                (SubqueryKind::Exists, Kept::Exists(b)) => truth(*b),
                (SubqueryKind::In, Kept::Column(c)) => c.quantified(&left, &BinaryOp::Eq, false)?,
                (SubqueryKind::Quantified { op, quantifier }, Kept::Column(c)) => {
                    c.quantified(&left, op, *quantifier == Quantifier::All)?
                }
                _ => return Err(invariant("a subquery kept the wrong result")),
            }
        };
        match e {
            Expr::Exists { negated: true, .. } | Expr::InSubquery { negated: true, .. } => {
                unary_value(&UnaryOp::Not, answer)
            }
            _ => Ok(answer),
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

    fn sorted(mut r: Vec<Vec<Value>>) -> Vec<Vec<Value>> {
        r.sort_by(|a, b| format!("{a:?}").cmp(&format!("{b:?}")));
        r
    }

    /// Review Focus 3: a name the subquery's own FROM has is its own, even
    /// when the enclosing query has it too.
    #[test]
    fn inner_scope_shadows_outer() {
        let (_g, p) = tmp();
        let mut db = Database::open(&p).unwrap();
        db.execute("CREATE TABLE t (a INT); INSERT INTO t VALUES (1), (2), (3)")
            .unwrap();
        let got = sorted(rows(
            &mut db,
            "SELECT a FROM t WHERE a IN (SELECT a FROM t WHERE a > 1)",
        ));
        assert_eq!(got, vec![vec![Value::Int(2)], vec![Value::Int(3)]]);
    }

    /// Review Focus 1: a NULL outer value is a parameter like any other (a
    /// cache key of its own), and the comparisons using it are NULL.
    #[test]
    fn correlated_null_cache_hits() {
        let (_g, p) = tmp();
        let mut db = Database::open(&p).unwrap();
        db.execute(
            "CREATE TABLE t1 (a INT); \
             INSERT INTO t1 VALUES (1), (NULL), (2), (NULL), (1); \
             CREATE TABLE t2 (a INT); INSERT INTO t2 VALUES (1), (2)",
        )
        .unwrap();
        let i = Value::Int;
        let n = Value::Null;
        let got = rows(
            &mut db,
            "SELECT a, EXISTS (SELECT 1 FROM t2 WHERE t2.a = t1.a) FROM t1",
        );
        assert_eq!(
            got,
            vec![
                vec![i(1), i(1)],
                vec![n.clone(), i(0)],
                vec![i(2), i(1)],
                vec![n.clone(), i(0)],
                vec![i(1), i(1)],
            ]
        );
        // A non-empty set for the NULL rows: NULL IN (non-empty, no match)
        // is NULL, on both NULL rows.
        let got = rows(
            &mut db,
            "SELECT a, a IN (SELECT a FROM t2 WHERE t2.a >= t1.a OR t1.a IS NULL) FROM t1",
        );
        assert_eq!(
            got,
            vec![
                vec![i(1), i(1)],
                vec![n.clone(), n.clone()],
                vec![i(2), i(1)],
                vec![n.clone(), n],
                vec![i(1), i(1)],
            ]
        );
    }

    #[test]
    fn correlated_null_outer_value() {
        let (_g, p) = tmp();
        let mut db = Database::open(&p).unwrap();
        db.execute(
            "CREATE TABLE t1 (a INT); INSERT INTO t1 VALUES (1), (NULL), (2); \
             CREATE TABLE t2 (a INT); INSERT INTO t2 VALUES (1), (2)",
        )
        .unwrap();
        let got = sorted(rows(
            &mut db,
            "SELECT a FROM t1 WHERE EXISTS (SELECT 1 FROM t2 WHERE t2.a = t1.a)",
        ));
        assert_eq!(got, vec![vec![Value::Int(1)], vec![Value::Int(2)]]);
        // For the NULL row `t2.a >= t1.a` holds for no row, so the set is
        // empty and `NULL IN ()` is FALSE (the spec's truth table, as MySQL).
        let got = rows(
            &mut db,
            "SELECT a, a IN (SELECT a FROM t2 WHERE t2.a >= t1.a) FROM t1",
        );
        assert_eq!(
            got,
            vec![
                vec![Value::Int(1), Value::Int(1)],
                vec![Value::Null, Value::Int(0)],
                vec![Value::Int(2), Value::Int(1)],
            ]
        );
        // Over a set that is not empty, the NULL row's IN is NULL.
        let got = rows(
            &mut db,
            "SELECT a, a IN (SELECT a FROM t2 WHERE t2.a >= t1.a OR t1.a IS NULL) FROM t1",
        );
        assert_eq!(
            got,
            vec![
                vec![Value::Int(1), Value::Int(1)],
                vec![Value::Null, Value::Null],
                vec![Value::Int(2), Value::Int(1)],
            ]
        );
    }

    /// The correlated cache keeps at most `CORRELATED_CACHE` entries,
    /// evicting the oldest, and results stay correct past it.
    #[test]
    fn cache_is_bounded() {
        use super::{CORRELATED_CACHE, Cache};
        let key = |i: i64| crate::encoding::encode_key(&[Value::Int(i)]);
        let mut cache = Cache::default();
        for i in 0..2000 {
            cache.insert(key(i), Value::Int(i * 2));
            assert!(cache.len() <= CORRELATED_CACHE);
        }
        assert_eq!(cache.len(), CORRELATED_CACHE);
        assert_eq!(cache.get(&key(0)), None);
        assert_eq!(cache.get(&key(1999)), Some(&Value::Int(3998)));
        let first_kept = 2000 - i64::try_from(CORRELATED_CACHE).unwrap();
        assert_eq!(
            cache.get(&key(first_kept)),
            Some(&Value::Int(first_kept * 2))
        );
        assert_eq!(cache.get(&key(first_kept - 1)), None);

        // 2,000 distinct outer values, each read twice (once per row of
        // `two`): the second reads find their entries evicted and re-run.
        let (_g, p) = tmp();
        let mut db = Database::open(&p).unwrap();
        let values: Vec<String> = (1..=2000).map(|i| format!("({i})")).collect();
        db.execute(&format!(
            "CREATE TABLE big (a INT PRIMARY KEY); INSERT INTO big VALUES {}; \
             CREATE TABLE two (k INT); INSERT INTO two VALUES (1), (2)",
            values.join(", ")
        ))
        .unwrap();
        let got = rows(
            &mut db,
            "SELECT big.a, (SELECT COUNT(*) FROM two WHERE two.k <= big.a), \
             (SELECT big.a * 2) FROM two, big",
        );
        assert_eq!(got.len(), 4000);
        for r in &got {
            let Value::Int(a) = r[0] else {
                panic!("not an int: {r:?}")
            };
            assert_eq!(r[1], Value::Int(a.min(2)), "{r:?}");
            assert_eq!(r[2], Value::Int(a * 2), "{r:?}");
        }
    }
}
