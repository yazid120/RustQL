//! Access-path choice: turns one table's pushed-down conjuncts into a primary-key
//! or secondary-index scan when the rules allow, else a full table scan.
//!
//! Only literals (optionally under unary minus) whose value converts exactly to the
//! column type drive an index, so byte order equals SQL order and an index never
//! changes results. Every conjunct the scan does not fully enforce stays a filter.

use std::ops::Bound;
use std::sync::Arc;

use rustql_sql::{BinaryOp, Expr, Literal, UnaryOp};

use crate::catalog::TableDef;
use crate::eval::{Scope, WHERE_CLAUSE, eval};
use crate::index::{exact, key_range};
use crate::query::bind::{BoundTable, qualify};
use crate::query::plan::{Bound1, IndexChoice, Plan, split_and, table_scope};
use crate::value::Value;

/// What one usable conjunct says about one column.
enum Pred {
    /// `col = c` or `col IS NULL` (`Value::Null`).
    Eq(Value),
    /// `col <op> c` or `col BETWEEN c1 AND c2`.
    Range {
        lower: Option<Bound1>,
        upper: Option<Bound1>,
    },
}

/// A usable conjunct: the column position it constrains and how.
struct Usable {
    col: usize,
    pred: Pred,
}

/// The value of a literal or of a numeric literal under unary minus. A NULL
/// literal is not usable (`col = NULL` is never true).
pub(crate) fn literal_value(e: &Expr) -> Option<Value> {
    let ok = match e {
        Expr::Literal(Literal::Null) => false,
        Expr::Literal(_) => true,
        Expr::Unary {
            op: UnaryOp::Neg,
            expr,
        } => matches!(**expr, Expr::Literal(Literal::Int(_) | Literal::Double(_))),
        _ => false,
    };
    if !ok {
        return None;
    }
    eval(e, &Scope::default(), &[]).ok()
}

/// The position of `e` if it is a column of `t` (qualified by its label).
fn column_of(e: &Expr, t: &BoundTable) -> Option<usize> {
    match e {
        Expr::Column {
            table: Some(label),
            name,
        } if *label == t.label => t.def.column_index(name),
        _ => None,
    }
}

/// `lit` converted exactly to the type of column `col` of `t`.
fn converted(lit: &Expr, col: usize, t: &BoundTable) -> Option<Value> {
    let ty = &t.def.columns.get(col)?.ty;
    exact(&literal_value(lit)?, ty)
}

fn bound(value: Value, inclusive: bool) -> Option<Bound1> {
    Some(Bound1 { value, inclusive })
}

/// `op` with its operands swapped (`c < col` is `col > c`).
fn mirrored(op: &BinaryOp) -> Option<BinaryOp> {
    Some(match op {
        BinaryOp::Eq => BinaryOp::Eq,
        BinaryOp::Lt => BinaryOp::Gt,
        BinaryOp::LtEq => BinaryOp::GtEq,
        BinaryOp::Gt => BinaryOp::Lt,
        BinaryOp::GtEq => BinaryOp::LtEq,
        _ => return None,
    })
}

/// What conjunct `c` can contribute to an index on `t`, if anything.
fn usable(c: &Expr, t: &BoundTable) -> Option<Usable> {
    match c {
        Expr::Binary { op, left, right } => {
            let (col, lit, op) = match (column_of(left, t), column_of(right, t)) {
                (Some(col), None) => (col, right, op.clone()),
                (None, Some(col)) => (col, left, mirrored(op)?),
                _ => return None,
            };
            let v = converted(lit, col, t)?;
            let pred = match op {
                BinaryOp::Eq => Pred::Eq(v),
                BinaryOp::Lt => Pred::Range {
                    lower: None,
                    upper: bound(v, false),
                },
                BinaryOp::LtEq => Pred::Range {
                    lower: None,
                    upper: bound(v, true),
                },
                BinaryOp::Gt => Pred::Range {
                    lower: bound(v, false),
                    upper: None,
                },
                BinaryOp::GtEq => Pred::Range {
                    lower: bound(v, true),
                    upper: None,
                },
                _ => return None,
            };
            Some(Usable { col, pred })
        }
        Expr::Between {
            expr,
            low,
            high,
            negated: false,
        } => {
            let col = column_of(expr, t)?;
            let lo = converted(low, col, t)?;
            let hi = converted(high, col, t)?;
            Some(Usable {
                col,
                pred: Pred::Range {
                    lower: bound(lo, true),
                    upper: bound(hi, true),
                },
            })
        }
        Expr::IsNull {
            expr,
            negated: false,
        } => Some(Usable {
            col: column_of(expr, t)?,
            pred: Pred::Eq(Value::Null),
        }),
        _ => None,
    }
}

/// An index the table can be read through.
struct Candidate<'a> {
    choice: IndexChoice,
    columns: &'a [usize],
    unique: bool,
}

/// The primary key (when the table has one), then each index in creation order.
fn candidates(def: &TableDef) -> Vec<Candidate<'_>> {
    let mut cands: Vec<Candidate> = Vec::new();
    if !def.primary_key.is_empty() {
        cands.push(Candidate {
            choice: IndexChoice::Primary,
            columns: &def.primary_key,
            unique: true,
        });
    }
    for (i, idx) in def.indexes.iter().enumerate() {
        cands.push(Candidate {
            choice: IndexChoice::Secondary(i),
            columns: &idx.columns,
            unique: idx.unique,
        });
    }
    cands
}

/// Preference among candidates: primary key, then unique, then the rest.
fn rank(c: &Candidate) -> u8 {
    match (c.choice, c.unique) {
        (IndexChoice::Primary, _) => 0,
        (_, true) => 1,
        (_, false) => 2,
    }
}

/// The index an index nested-loop join looks the right table up through.
pub(crate) struct JoinLookup {
    pub index: IndexChoice,
    /// Positions in the `rights` given to `join_lookup`, one per leading index
    /// column, in index-column order.
    pub keys: Vec<usize>,
}

/// The index of `t` that join keys can look rows up through: `rights[i]` is the
/// right-side expression of join key `i` (`None` for a conjunct that is no key).
/// Keys whose right side is a plain column of `t` covering a leading prefix of at
/// least one column qualify; the primary key is preferred, then a unique index,
/// then the longest prefix, then creation order. On a repeated column the first
/// key wins.
pub(crate) fn join_lookup(t: &BoundTable, rights: &[Option<&Expr>]) -> Option<JoinLookup> {
    let key_on = |col: usize| {
        rights
            .iter()
            .position(|r| r.and_then(|e| column_of(e, t)) == Some(col))
    };
    let mut best: Option<(&Candidate, Vec<usize>)> = None;
    let cands = candidates(&t.def);
    for c in &cands {
        let keys: Vec<usize> = c.columns.iter().map_while(|&col| key_on(col)).collect();
        if keys.is_empty() {
            continue;
        }
        let better = match &best {
            None => true,
            Some((b, bk)) => {
                (rank(c), std::cmp::Reverse(keys.len())) < (rank(b), std::cmp::Reverse(bk.len()))
            }
        };
        if better {
            best = Some((c, keys));
        }
    }
    best.map(|(c, keys)| JoinLookup {
        index: c.choice,
        keys,
    })
}

/// The analysed conjuncts of one table.
struct Conjuncts {
    preds: Vec<Option<Usable>>,
}

impl Conjuncts {
    /// The first conjunct (in source order) that is an equality on `col`.
    fn eq_on(&self, col: usize) -> Option<(usize, &Value)> {
        self.preds.iter().enumerate().find_map(|(i, p)| match p {
            Some(Usable {
                col: c,
                pred: Pred::Eq(v),
            }) if *c == col => Some((i, v)),
            _ => None,
        })
    }

    /// How many leading columns of `cols` have an equality.
    fn prefix(&self, cols: &[usize]) -> usize {
        cols.iter()
            .take_while(|&&c| self.eq_on(c).is_some())
            .count()
    }

    fn has_range_on(&self, col: usize) -> bool {
        self.preds
            .iter()
            .any(|p| matches!(p, Some(Usable { col: c, pred: Pred::Range { .. } }) if *c == col))
    }
}

/// Picks the access path for table `t` given the conjuncts pushed onto it. Returns
/// the scan and the conjuncts it does not enforce, in their original order.
pub(crate) fn choose_access(t: &BoundTable, conds: Vec<Expr>) -> (Plan, Vec<Expr>) {
    let cj = Conjuncts {
        preds: conds.iter().map(|c| usable(c, t)).collect(),
    };
    let def = &t.def;
    let cands = candidates(def);
    let full = |c: &Candidate| !c.columns.is_empty() && cj.prefix(c.columns) == c.columns.len();

    // Rule 1: equality on every primary-key column.
    // Rule 2: equality on every column of a unique index, no NULL constant.
    let single = cands.iter().find(|c| {
        full(c)
            && (c.choice == IndexChoice::Primary
                || (c.unique
                    && c.columns
                        .iter()
                        .all(|&col| cj.eq_on(col).is_some_and(|(_, v)| *v != Value::Null))))
    });
    if let Some(c) = single {
        return build(t, conds, &cj, c, c.columns.len(), true);
    }

    // Rule 3: longest equality prefix; ties: a usable range on the next column,
    // then primary key, unique, creation order.
    let ranged =
        |c: &Candidate, n: usize| c.columns.get(n).is_some_and(|&col| cj.has_range_on(col));
    let mut best: Option<(&Candidate, usize)> = None;
    for c in &cands {
        let n = cj.prefix(c.columns);
        let better = match best {
            None => n > 0,
            Some((b, bn)) => {
                n > bn
                    || (n == bn
                        // A range only `c` can use wins; else the lower rank.
                        && (ranged(c, n), rank(b)) > (ranged(b, bn), rank(c)))
            }
        };
        if better {
            best = Some((c, n));
        }
    }
    if let Some((c, n)) = best {
        return build(t, conds, &cj, c, n, false);
    }

    // Rule 4: a range on the first column of the primary key, then of each index.
    if let Some(c) = cands
        .iter()
        .find(|c| c.columns.first().is_some_and(|&col| cj.has_range_on(col)))
    {
        return build(t, conds, &cj, c, 0, false);
    }

    // Rule 5.
    (
        Plan::TableScan {
            table: def.clone(),
            label: t.label.clone(),
        },
        conds,
    )
}

/// How UPDATE, DELETE and locking reads find one table's rows: the key
/// range of the index they scan. `eq_unique` marks an equality lookup that
/// finds at most one live row (all primary-key columns, or all columns of a
/// unique index with no NULL), which locks differently (see
/// `locking_scan`).
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum Access {
    /// Every row of the table tree.
    Full,
    /// Table-tree keys within `lower..upper`.
    Primary {
        lower: Bound<Vec<u8>>,
        upper: Bound<Vec<u8>>,
        eq_unique: bool,
    },
    /// Entries of `TableDef::indexes[index]` within `lower..upper`.
    Secondary {
        index: usize,
        lower: Bound<Vec<u8>>,
        upper: Bound<Vec<u8>>,
        eq_unique: bool,
    },
}

/// The access path for `def`'s rows given a WHERE clause over `def`'s
/// columns, by the rules of `choose_access`. The caller still evaluates
/// the whole clause on each row the path yields. A clause that does not
/// resolve (the caller reports that) gives `Full`.
pub(crate) fn choose_table_access(def: &Arc<TableDef>, selection: Option<&Expr>) -> Access {
    let t = BoundTable {
        def: Arc::clone(def),
        label: def.name.to_ascii_lowercase(),
    };
    let conds = match selection.map(|e| qualify(e, &table_scope(def, &t.label), WHERE_CLAUSE)) {
        None => Vec::new(),
        Some(Ok(e)) => split_and(e),
        Some(Err(_)) => return Access::Full,
    };
    let (
        Plan::IndexScan {
            index,
            single_row,
            eq,
            lower,
            upper,
            ..
        },
        _,
    ) = choose_access(&t, conds)
    else {
        return Access::Full;
    };
    let values: Vec<Value> = eq.into_iter().map(|(_, v)| v).collect();
    index_access(index, single_row, &values, lower.as_ref(), upper.as_ref())
}

/// The `Access` of an `IndexScan` (or an index lookup) through `index`:
/// the leading index columns equal `eq`, the next one within the optional
/// bounds; `eq_unique` marks a lookup that finds at most one row.
pub(crate) fn index_access(
    index: IndexChoice,
    eq_unique: bool,
    eq: &[Value],
    lower: Option<&Bound1>,
    upper: Option<&Bound1>,
) -> Access {
    let range = key_range(
        eq,
        lower.map(|b| (&b.value, b.inclusive)),
        upper.map(|b| (&b.value, b.inclusive)),
    );
    match index {
        IndexChoice::Primary => Access::Primary {
            lower: range.lower,
            upper: range.upper,
            eq_unique,
        },
        IndexChoice::Secondary(index) => Access::Secondary {
            index,
            lower: range.lower,
            upper: range.upper,
            eq_unique,
        },
    }
}

/// The `IndexScan` over `c` with equalities on its first `n_eq` columns and, unless
/// `single_row`, a range on the next column when one is present.
fn build(
    t: &BoundTable,
    conds: Vec<Expr>,
    cj: &Conjuncts,
    c: &Candidate,
    n_eq: usize,
    single_row: bool,
) -> (Plan, Vec<Expr>) {
    let mut used = vec![false; conds.len()];
    let mut eq = Vec::with_capacity(n_eq);
    for &col in c.columns.iter().take(n_eq) {
        if let Some((i, v)) = cj.eq_on(col) {
            let name = t.def.columns.get(col).map(|x| x.name.clone());
            eq.push((name.unwrap_or_default(), v.clone()));
            if let Some(u) = used.get_mut(i) {
                *u = true;
            }
        }
    }
    let (mut lower, mut upper) = (None, None);
    if let (false, Some(&col)) = (single_row, c.columns.get(n_eq)) {
        for (i, p) in cj.preds.iter().enumerate() {
            let Some(Usable {
                col: pc,
                pred: Pred::Range { lower: l, upper: h },
            }) = p
            else {
                continue;
            };
            if *pc != col {
                continue;
            }
            // A conjunct is consumed only when every bound it states is used.
            let mut all = true;
            if let Some(b) = l {
                if lower.is_none() {
                    lower = Some(b.clone());
                } else {
                    all = false;
                }
            }
            if let Some(b) = h {
                if upper.is_none() {
                    upper = Some(b.clone());
                } else {
                    all = false;
                }
            }
            if all && let Some(u) = used.get_mut(i) {
                *u = true;
            }
        }
    }
    let rest = conds
        .into_iter()
        .zip(used)
        .filter_map(|(e, u)| (!u).then_some(e))
        .collect();
    (
        Plan::IndexScan {
            table: t.def.clone(),
            label: t.label.clone(),
            index: c.choice,
            single_row,
            eq,
            lower,
            upper,
        },
        rest,
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::database::Database;
    use crate::query::bind::qualify;
    use crate::query::plan::split_and;
    use crate::test_util::{TempPath, tmp};
    use crate::value::parse_date;
    use rustql_sql::{Statement, parse};

    fn setup() -> (TempPath, Database) {
        let (g, p) = tmp();
        let mut db = Database::open(&p).unwrap();
        db.execute(
            "CREATE TABLE t (id INT PRIMARY KEY, a INT, b VARCHAR(10), d DATE, \
             INDEX ia (a), UNIQUE INDEX ub (b), INDEX iad (a, d))",
        )
        .unwrap();
        db.execute("CREATE TABLE h (x INT, INDEX ix (x))").unwrap();
        db.execute("CREATE TABLE g (id INT PRIMARY KEY, a INT, d DATE, INDEX iad (a, d))")
            .unwrap();
        (g, db)
    }

    /// The access path of the single table in `sql` and the remaining conjuncts.
    fn choose(db: &Database, sql: &str) -> (Plan, Vec<String>) {
        let Some(Statement::Select(sel)) = parse(sql).unwrap().pop() else {
            panic!("expected select");
        };
        let mut from = db.shared.bind_from(&sel.from).unwrap();
        let conds = sel
            .selection
            .map(|e| split_and(qualify(&e, &from.scope, "where clause").unwrap()))
            .unwrap_or_default();
        let t = from.tables.remove(0);
        let (plan, rest) = choose_access(&t, conds);
        (plan, rest.iter().map(|e| e.to_string()).collect())
    }

    /// `(index, single_row, eq values, lower, upper)` of an `IndexScan`.
    type Scan = (
        IndexChoice,
        bool,
        Vec<Value>,
        Option<(Value, bool)>,
        Option<(Value, bool)>,
    );

    fn scan(p: &Plan) -> Scan {
        let Plan::IndexScan {
            index,
            single_row,
            eq,
            lower,
            upper,
            ..
        } = p
        else {
            panic!("expected an index scan, got {p:?}");
        };
        let b = |x: &Option<Bound1>| x.as_ref().map(|b| (b.value.clone(), b.inclusive));
        (
            *index,
            *single_row,
            eq.iter().map(|(_, v)| v.clone()).collect(),
            b(lower),
            b(upper),
        )
    }

    fn int(i: i64) -> Value {
        Value::Int(i)
    }

    fn date(s: &str) -> Value {
        Value::Date(parse_date(s).unwrap())
    }

    // Secondary positions: ia = 0, ub = 1, iad = 2.
    const IA: IndexChoice = IndexChoice::Secondary(0);
    const UB: IndexChoice = IndexChoice::Secondary(1);
    const IAD: IndexChoice = IndexChoice::Secondary(2);

    #[test]
    fn pk_eq_single_row() {
        let (_g, db) = setup();
        let (p, rest) = choose(&db, "SELECT 1 FROM t WHERE id = 5 AND a > 1");
        assert_eq!(
            scan(&p),
            (IndexChoice::Primary, true, vec![int(5)], None, None)
        );
        assert_eq!(rest, ["(t.a > 1)"]);
        // Literal on the left; the table's alias qualifies the column.
        let (p, rest) = choose(&db, "SELECT 1 FROM t x WHERE 5 = x.id");
        assert_eq!(
            scan(&p),
            (IndexChoice::Primary, true, vec![int(5)], None, None)
        );
        assert!(rest.is_empty());
    }

    #[test]
    fn unique_eq_single_row() {
        let (_g, db) = setup();
        let (p, rest) = choose(&db, "SELECT 1 FROM t WHERE b = 'x'");
        assert_eq!(
            scan(&p),
            (UB, true, vec![Value::Text("x".into())], None, None)
        );
        assert!(rest.is_empty());
    }

    #[test]
    fn unique_eq_null_not_single_row() {
        let (_g, db) = setup();
        let (p, rest) = choose(&db, "SELECT 1 FROM t WHERE b IS NULL");
        assert_eq!(scan(&p), (UB, false, vec![Value::Null], None, None));
        assert!(rest.is_empty());
        // `= NULL` is never true and drives nothing.
        let (p, rest) = choose(&db, "SELECT 1 FROM t WHERE b = NULL");
        assert!(matches!(p, Plan::TableScan { .. }), "{p:?}");
        assert_eq!(rest.len(), 1);
    }

    #[test]
    fn longest_prefix_wins() {
        let (_g, db) = setup();
        let (p, rest) = choose(&db, "SELECT 1 FROM t WHERE d = '2024-01-01' AND a = 1");
        assert_eq!(
            scan(&p),
            (IAD, false, vec![int(1), date("2024-01-01")], None, None)
        );
        assert!(rest.is_empty());
        // One equality on `a`: `ia` and `iad` tie, creation order picks `ia`.
        let (p, _) = choose(&db, "SELECT 1 FROM t WHERE a = 1");
        assert_eq!(scan(&p), (IA, false, vec![int(1)], None, None));
    }

    #[test]
    fn prefix_plus_range() {
        let (_g, db) = setup();
        let (p, rest) = choose(
            &db,
            "SELECT 1 FROM g WHERE a = 1 AND d > '2024-01-01' AND d <= '2024-02-01' AND d < '2025-01-01'",
        );
        assert_eq!(
            scan(&p),
            (
                IndexChoice::Secondary(0),
                false,
                vec![int(1)],
                Some((date("2024-01-01"), false)),
                Some((date("2024-02-01"), true))
            )
        );
        // The second upper bound stays a filter.
        assert_eq!(rest, ["(g.d < '2025-01-01')"]);
        // A BETWEEN whose lower end is not used supplies the upper bound and stays.
        let (p, rest) = choose(
            &db,
            "SELECT 1 FROM g WHERE a = 1 AND d >= '2024-01-01' AND d BETWEEN '2024-01-05' AND '2024-01-09'",
        );
        assert_eq!(
            scan(&p),
            (
                IndexChoice::Secondary(0),
                false,
                vec![int(1)],
                Some((date("2024-01-01"), true)),
                Some((date("2024-01-09"), true))
            )
        );
        assert_eq!(rest.len(), 1);
        // On `t`, `ia` and `iad` tie on one equality; `iad` can also use the range
        // on its next column, so it wins over the earlier `ia`.
        let (p, rest) = choose(&db, "SELECT 1 FROM t WHERE a = 1 AND d > '2024-01-01'");
        assert_eq!(
            scan(&p),
            (
                IAD,
                false,
                vec![int(1)],
                Some((date("2024-01-01"), false)),
                None
            )
        );
        assert!(rest.is_empty());
        // Without a range the tie goes to creation order.
        let (p, _) = choose(&db, "SELECT 1 FROM t WHERE a = 1 AND b > 'x'");
        assert_eq!(scan(&p), (IA, false, vec![int(1)], None, None));
    }

    #[test]
    fn range_on_pk_first() {
        let (_g, db) = setup();
        let (p, rest) = choose(&db, "SELECT 1 FROM t WHERE a > 1 AND id > 3");
        assert_eq!(
            scan(&p),
            (
                IndexChoice::Primary,
                false,
                vec![],
                Some((int(3), false)),
                None
            )
        );
        assert_eq!(rest, ["(t.a > 1)"]);
        // Without a primary-key range, the first index with one.
        let (p, rest) = choose(&db, "SELECT 1 FROM t WHERE a BETWEEN 2 AND 4");
        assert_eq!(
            scan(&p),
            (
                IA,
                false,
                vec![],
                Some((int(2), true)),
                Some((int(4), true))
            )
        );
        assert!(rest.is_empty());
        // Mirrored operators.
        let (p, _) = choose(&db, "SELECT 1 FROM t WHERE 3 >= id");
        assert_eq!(
            scan(&p),
            (
                IndexChoice::Primary,
                false,
                vec![],
                None,
                Some((int(3), true))
            )
        );
    }

    #[test]
    fn non_literal_stays_filter() {
        let (_g, db) = setup();
        let (p, rest) = choose(&db, "SELECT 1 FROM t WHERE a = 1 + 1");
        assert!(matches!(p, Plan::TableScan { .. }), "{p:?}");
        assert_eq!(rest, ["(t.a = (1 + 1))"]);
        let (p, _) = choose(&db, "SELECT 1 FROM t WHERE a = id");
        assert!(matches!(p, Plan::TableScan { .. }), "{p:?}");
        let (p, _) = choose(&db, "SELECT 1 FROM t WHERE a NOT BETWEEN 1 AND 2");
        assert!(matches!(p, Plan::TableScan { .. }), "{p:?}");
        let (p, _) = choose(&db, "SELECT 1 FROM t WHERE a IS NOT NULL");
        assert!(matches!(p, Plan::TableScan { .. }), "{p:?}");
    }

    #[test]
    fn inexact_stays_filter() {
        let (_g, db) = setup();
        let (p, rest) = choose(&db, "SELECT 1 FROM t WHERE a > 2.5");
        assert!(matches!(p, Plan::TableScan { .. }), "{p:?}");
        assert_eq!(rest.len(), 1);
        let (p, rest) = choose(&db, "SELECT 1 FROM t WHERE a = 3.0");
        assert_eq!(scan(&p), (IA, false, vec![int(3)], None, None));
        assert!(rest.is_empty());
        // Text that is not a date, a number for a text column, too long for VARCHAR(10).
        for w in ["d = 'x'", "b = 1", "b = 'abcdefghijk'", "id = 2.5"] {
            let (p, _) = choose(&db, &format!("SELECT 1 FROM t WHERE {w}"));
            assert!(matches!(p, Plan::TableScan { .. }), "{w}: {p:?}");
        }
    }

    #[test]
    fn negative_literal() {
        let (_g, db) = setup();
        let (p, rest) = choose(&db, "SELECT 1 FROM t WHERE a > -5");
        assert_eq!(scan(&p), (IA, false, vec![], Some((int(-5), false)), None));
        assert!(rest.is_empty());
    }

    #[test]
    fn table_access_for_writes() {
        let (_g, db) = setup();
        let t = db.shared.lookup("t").unwrap();
        let where_ = |w: &str| {
            let sql = format!("UPDATE t SET a = 1 WHERE {w}");
            let Some(Statement::Update(u)) = parse(&sql).unwrap().pop() else {
                panic!("expected update");
            };
            choose_table_access(&t, u.selection.as_ref())
        };
        let five = crate::encoding::encode_key(&[int(5)]);
        let Access::Primary {
            lower: std::ops::Bound::Included(lo),
            eq_unique: true,
            ..
        } = where_("id = 5 AND a > 1")
        else {
            panic!("expected a primary-key lookup");
        };
        assert_eq!(lo, five);
        assert!(matches!(
            where_("T.ID > 5"),
            Access::Primary {
                eq_unique: false,
                ..
            }
        ));
        assert!(matches!(
            where_("b = 'x'"),
            Access::Secondary {
                index: 1,
                eq_unique: true,
                ..
            }
        ));
        assert!(matches!(
            where_("a = 1"),
            Access::Secondary {
                index: 0,
                eq_unique: false,
                ..
            }
        ));
        assert_eq!(where_("a <> 1 OR id = 2"), Access::Full);
        assert_eq!(choose_table_access(&t, None), Access::Full);
        // A clause that does not resolve: the caller reports it.
        assert_eq!(where_("nope = 1"), Access::Full);
    }

    #[test]
    fn no_usable_is_scan() {
        let (_g, db) = setup();
        let (p, rest) = choose(&db, "SELECT 1 FROM t WHERE a <> 1 OR id = 2");
        assert!(matches!(p, Plan::TableScan { .. }), "{p:?}");
        assert_eq!(rest.len(), 1);
        let (p, rest) = choose(&db, "SELECT 1 FROM t");
        assert!(matches!(p, Plan::TableScan { .. }), "{p:?}");
        assert!(rest.is_empty());
        // A hidden row id gives no primary path, but the table's own index works.
        let (p, _) = choose(&db, "SELECT 1 FROM h WHERE x = 1");
        assert_eq!(
            scan(&p),
            (IndexChoice::Secondary(0), false, vec![int(1)], None, None)
        );
    }
}
