//! Cost-based join order: which order of the `FROM` tables a left-deep plan joins
//! them in.
//!
//! Each left join is a barrier: its right table keeps its place, and the tables
//! between two left joins (a segment) permute only among themselves, the tables
//! before them a fixed prefix. A segment of at most `EXHAUSTIVE_MAX` tables is
//! searched exhaustively, depth-first from `FROM` order, with branch and bound: a
//! prefix whose cost already reaches the best complete order's is abandoned (a
//! join never costs less than its left input). Larger segments are ordered greedily.
//! An order replaces the best only when strictly cheaper, so ties keep `FROM` order.

use crate::error::Result;
use crate::query::cost::Estimator;
use crate::query::plan::{JoinGraph, Plan, cheaper};

/// The largest segment searched exhaustively.
const EXHAUSTIVE_MAX: usize = 7;

/// The join order for `graph`'s tables: a permutation of their `FROM` positions.
/// `FROM` order when no table has statistics.
pub(crate) fn order_tables(est: &Estimator, graph: &JoinGraph) -> Result<Vec<usize>> {
    let n = graph.len();
    if n < 2 || !graph.has_stats(est) {
        return Ok((0..n).collect());
    }
    let search = Search { est, graph };
    let mut prefix = Prefix {
        order: Vec::with_capacity(n),
        in_prefix: vec![false; n],
        plan: None,
        cost: 0.0,
    };
    let mut start = 0;
    while start < n {
        if graph.is_left(start) {
            prefix = search.extend(&prefix, start)?;
            start += 1;
            continue;
        }
        let end = (start..n).find(|&i| graph.is_left(i)).unwrap_or(n);
        let segment: Vec<usize> = (start..end).collect();
        prefix = if segment.len() <= EXHAUSTIVE_MAX {
            search.exhaustive(prefix, &segment)?
        } else {
            search.greedy(prefix, &segment)?
        };
        start = end;
    }
    Ok(prefix.order)
}

/// The tables joined so far and their plan.
#[derive(Clone)]
struct Prefix {
    order: Vec<usize>,
    /// By `FROM` position.
    in_prefix: Vec<bool>,
    plan: Option<Plan>,
    /// The plan's estimated cost.
    cost: f64,
}

struct Search<'e, 'a> {
    est: &'e Estimator<'a>,
    graph: &'e JoinGraph,
}

impl Search<'_, '_> {
    /// `prefix` with table `t` joined on, costed.
    fn extend(&self, prefix: &Prefix, t: usize) -> Result<Prefix> {
        let plan = self
            .graph
            .extend(self.est, prefix.plan.clone(), &prefix.in_prefix, t)?;
        let cost = self.est.estimate(&plan).cost;
        let mut next = Prefix {
            order: prefix.order.clone(),
            in_prefix: prefix.in_prefix.clone(),
            plan: Some(plan),
            cost,
        };
        next.order.push(t);
        if let Some(seen) = next.in_prefix.get_mut(t) {
            *seen = true;
        }
        Ok(next)
    }

    /// `prefix` with the cheapest order of `segment` joined on, by exhaustive
    /// search.
    fn exhaustive(&self, prefix: Prefix, segment: &[usize]) -> Result<Prefix> {
        let mut best = None;
        self.branch(
            &prefix,
            segment,
            prefix.order.len() + segment.len(),
            &mut best,
        )?;
        // The first complete order (`FROM` order) is never pruned: `best` is set.
        Ok(best.unwrap_or(prefix))
    }

    /// Tries each table of `segment` not yet in `prefix` next, recursing until
    /// `len` tables are joined; keeps the cheapest complete prefix in `best`.
    fn branch(
        &self,
        prefix: &Prefix,
        segment: &[usize],
        len: usize,
        best: &mut Option<Prefix>,
    ) -> Result<()> {
        for &t in segment {
            if prefix.in_prefix.get(t) != Some(&false) {
                continue;
            }
            let next = self.extend(prefix, t)?;
            if best.as_ref().is_some_and(|b| !cheaper(next.cost, b.cost)) {
                continue;
            }
            if next.order.len() == len {
                *best = Some(next);
            } else {
                self.branch(&next, segment, len, best)?;
            }
        }
        Ok(())
    }

    /// `prefix` with `segment` joined on greedily: each step joins the table
    /// whose join is cheapest, ties to the earliest in `FROM` order.
    fn greedy(&self, mut prefix: Prefix, segment: &[usize]) -> Result<Prefix> {
        for _ in segment {
            let mut step: Option<Prefix> = None;
            for &t in segment {
                if prefix.in_prefix.get(t) != Some(&false) {
                    continue;
                }
                let next = self.extend(&prefix, t)?;
                if step.as_ref().is_none_or(|s| cheaper(next.cost, s.cost)) {
                    step = Some(next);
                }
            }
            if let Some(next) = step {
                prefix = next;
            }
        }
        Ok(prefix)
    }
}

#[cfg(test)]
mod tests {
    use crate::database::{Database, QueryResult};
    use crate::query::cost::Estimator;
    use crate::query::plan::{Plan, plan_select};
    use crate::test_util::{TempPath, tmp};
    use rustql_sql::{Statement, parse};

    fn plan_of(db: &Database, sql: &str) -> Plan {
        let Some(Statement::Select(sel)) = parse(sql).unwrap().pop() else {
            panic!("expected select");
        };
        plan_select(&Estimator::new(&db.shared), &sel).unwrap().plan
    }

    /// The join tree under the operators above it.
    fn join_tree(plan: Plan) -> Plan {
        let mut plan = plan;
        loop {
            plan = match plan {
                Plan::Project { input, .. }
                | Plan::Filter { input, .. }
                | Plan::Aggregate { input, .. }
                | Plan::Sort { input, .. }
                | Plan::Limit { input, .. }
                | Plan::Distinct { input } => *input,
                other => return other,
            };
        }
    }

    /// The table labels of a plan's leaves, left to right (join order).
    fn leaves(plan: &Plan) -> Vec<String> {
        fn walk(p: &Plan, out: &mut Vec<String>) {
            match p {
                Plan::SingleRow => {}
                Plan::TableScan { label, .. } | Plan::IndexScan { label, .. } => {
                    out.push(label.clone())
                }
                Plan::Filter { input, .. }
                | Plan::Distinct { input }
                | Plan::Sort { input, .. }
                | Plan::Limit { input, .. }
                | Plan::Project { input, .. }
                | Plan::Aggregate { input, .. } => walk(input, out),
                Plan::NestedLoopJoin { left, right, .. } | Plan::HashJoin { left, right, .. } => {
                    walk(left, out);
                    walk(right, out);
                }
                Plan::IndexNestedLoopJoin { left, label, .. } => {
                    walk(left, out);
                    out.push(label.clone());
                }
            }
        }
        let mut out = Vec::new();
        walk(plan, &mut out);
        out
    }

    /// Headers and the rows as a sorted multiset.
    fn result(db: &mut Database, sql: &str) -> (Vec<String>, Vec<Vec<String>>) {
        match db.execute(sql).unwrap().pop() {
            Some(QueryResult::Rows { columns, rows }) => {
                let mut rows: Vec<Vec<String>> = rows
                    .iter()
                    .map(|r| r.iter().map(|v| format!("{v:?}")).collect())
                    .collect();
                rows.sort();
                (columns, rows)
            }
            other => panic!("{sql}: {other:?}"),
        }
    }

    /// Inserts `rows(i)` for `i` in `1..=n` into `table`, 500 per statement.
    fn fill(db: &mut Database, table: &str, n: i64, row: impl Fn(i64) -> String) {
        let mut i = 1;
        while i <= n {
            let end = (i + 499).min(n);
            let values: Vec<String> = (i..=end).map(|k| format!("({})", row(k))).collect();
            db.execute(&format!("INSERT INTO {table} VALUES {}", values.join(", ")))
                .unwrap();
            i = end + 1;
        }
    }

    /// Two databases with the same schema and data (`build`); the first has
    /// statistics on every table in `tables`, the second none.
    fn pair(tables: &[&str], build: impl Fn(&mut Database)) -> [(TempPath, Database); 2] {
        let mk = |analyze: bool| {
            let (g, p) = tmp();
            let mut db = Database::open(&p).unwrap();
            build(&mut db);
            if analyze {
                db.execute(&format!("ANALYZE TABLE {}", tables.join(", ")))
                    .unwrap();
            }
            (g, db)
        };
        [mk(true), mk(false)]
    }

    fn big_small(db: &mut Database) {
        db.execute("CREATE TABLE big (id INT PRIMARY KEY, small_id INT)")
            .unwrap();
        db.execute("CREATE TABLE small (id INT PRIMARY KEY, tag INT)")
            .unwrap();
        fill(db, "big", 20_000, |k| format!("{k}, {}", k % 100 + 1));
        fill(db, "small", 100, |k| format!("{k}, {}", k % 10));
    }

    #[test]
    fn bad_from_order_fixed() {
        let [(_ga, mut analyzed), (_gu, mut plain)] = pair(&["big", "small"], big_small);
        let sql = "SELECT COUNT(*) FROM big JOIN small ON big.small_id = small.id \
                   WHERE small.tag = 1";
        // Without statistics: today's plan, FROM order and the primary-key lookup.
        let tree = join_tree(plan_of(&plain, sql));
        assert_eq!(leaves(&tree), ["big", "small"], "{tree:?}");
        assert!(matches!(tree, Plan::IndexNestedLoopJoin { .. }), "{tree:?}");
        // With statistics and no index on `big.small_id`, the cheapest plan
        // probes with `big` and builds the hash table from the few `small`
        // rows (the right input is the build side): 20 000 probes at
        // ROW_EVALUATE_COST beat building 20 000 rows at
        // MEMORY_BLOCK_READ_COST, and both beat 20 000 lookups.
        let tree = join_tree(plan_of(&analyzed, sql));
        assert_eq!(leaves(&tree), ["big", "small"], "{tree:?}");
        assert!(matches!(tree, Plan::HashJoin { .. }), "{tree:?}");
        assert_eq!(result(&mut analyzed, sql), result(&mut plain, sql));
        // With an index on it, driving from the filtered `small` and looking
        // up its `big` rows wins: the plan starts at `small`.
        for db in [&mut analyzed, &mut plain] {
            db.execute("CREATE INDEX isid ON big (small_id)").unwrap();
        }
        analyzed.execute("ANALYZE TABLE big").unwrap();
        let tree = join_tree(plan_of(&analyzed, sql));
        assert_eq!(leaves(&tree), ["small", "big"], "{tree:?}");
        assert!(
            matches!(
                tree,
                Plan::HashJoin { .. } | Plan::IndexNestedLoopJoin { .. }
            ),
            "{tree:?}"
        );
        let tree = join_tree(plan_of(&plain, sql));
        assert_eq!(leaves(&tree), ["big", "small"], "{tree:?}");
        assert_eq!(result(&mut analyzed, sql), result(&mut plain, sql));
        assert_eq!(result(&mut plain, sql).1, [["Int(2000)"]]);
    }

    fn three_tables(db: &mut Database) {
        db.execute("CREATE TABLE t1 (id INT PRIMARY KEY, a INT, b INT, INDEX ia (a))")
            .unwrap();
        db.execute("CREATE TABLE t2 (id INT PRIMARY KEY, x INT, y INT)")
            .unwrap();
        db.execute("CREATE TABLE t3 (id INT PRIMARY KEY, z INT, w INT)")
            .unwrap();
        fill(db, "t1", 3000, |k| {
            format!("{k}, {}, {}", k % 50 + 1, k % 400 + 1)
        });
        fill(db, "t2", 50, |k| {
            format!("{k}, {}, {}", k * 2, k * 7 % 350 + 1)
        });
        fill(db, "t3", 300, |k| format!("{k}, {}, {}", k % 10, k * 3));
    }

    #[test]
    fn reorder_keeps_results_and_columns() {
        let [(_ga, mut analyzed), (_gu, mut plain)] = pair(&["t1", "t2", "t3"], three_tables);
        // Each query with whether the statistics change its join order. Where
        // `t2` is filtered to one row it drives, `t1` reached through `ia`:
        // the `SELECT *` queries (comma, ON and LEFT JOIN) come out in another
        // order than their headers, which must still follow FROM order.
        let queries = [
            (
                "SELECT t1.id, t2.x, t3.w FROM t1 JOIN t2 ON t1.a = t2.id \
                 JOIN t3 ON t2.y = t3.id WHERE t3.z < 5",
                false,
            ),
            (
                "SELECT * FROM t1, t2, t3 WHERE t1.a = t2.id AND t3.id = t2.y AND t2.x = 4",
                true,
            ),
            (
                "SELECT * FROM t1 JOIN t2 ON t1.a = t2.id JOIN t3 ON t3.id = t1.b \
                 WHERE t2.x = 4",
                true,
            ),
            (
                "SELECT t3.z, COUNT(*), SUM(t1.b) FROM t1 JOIN t3 ON t1.b = t3.id \
                 JOIN t2 ON t2.id = t1.a GROUP BY t3.z",
                false,
            ),
            (
                "SELECT * FROM t1 JOIN t2 ON t1.a = t2.id \
                 LEFT JOIN t3 ON t3.id = t2.y AND t3.z = 1 WHERE t2.x = 4",
                true,
            ),
        ];
        for (sql, reorders) in queries {
            let (a, p) = (plan_of(&analyzed, sql), plan_of(&plain, sql));
            assert_eq!(leaves(&a) != leaves(&p), reorders, "{sql}: {a:?}");
            let want = result(&mut plain, sql);
            assert!(!want.1.is_empty(), "{sql}");
            if sql.starts_with("SELECT *") {
                assert_eq!(want.0, ["id", "a", "b", "id", "x", "y", "id", "z", "w"]);
            }
            assert_eq!(result(&mut analyzed, sql), want, "{sql}");
        }
    }

    #[test]
    fn left_join_is_a_barrier() {
        let build = |db: &mut Database| {
            db.execute("CREATE TABLE a (id INT PRIMARY KEY, v INT)")
                .unwrap();
            db.execute("CREATE TABLE b (id INT PRIMARY KEY, aid INT, y INT)")
                .unwrap();
            db.execute("CREATE TABLE c (id INT PRIMARY KEY, x INT, tag INT)")
                .unwrap();
            fill(db, "a", 2000, |k| format!("{k}, {}", k % 7));
            fill(db, "b", 1500, |k| format!("{k}, {}, {}", k + 300, k % 20));
            fill(db, "c", 10, |k| format!("{k}, {}, {}", k, k % 2));
        };
        let [(_ga, mut analyzed), (_gu, mut plain)] = pair(&["a", "b", "c"], build);
        let sql = "SELECT a.id, b.id, c.id FROM a LEFT JOIN b ON a.id = b.aid \
                   JOIN c ON c.x = b.y WHERE c.tag = 1";
        // A tiny, filtered `c` would go first, but it joins on `b`'s
        // null-extended rows: it stays after `b`.
        let tree = join_tree(plan_of(&analyzed, sql));
        assert_eq!(leaves(&tree), ["a", "b", "c"], "{tree:?}");
        let want = result(&mut plain, sql);
        assert!(!want.1.is_empty());
        assert_eq!(result(&mut analyzed, sql), want);
    }

    /// `n` tables `t1..=tn` of `(id PK, nxt INT, v INT)`, sizes varying.
    fn chain(n: usize) -> impl Fn(&mut Database) {
        move |db: &mut Database| {
            for i in 1..=n {
                db.execute(&format!(
                    "CREATE TABLE t{i} (id INT PRIMARY KEY, nxt INT, v INT)"
                ))
                .unwrap();
                let rows = [40i64, 300, 25, 120, 60, 500, 30, 80, 200][(i - 1) % 9];
                fill(db, &format!("t{i}"), rows, |k| {
                    format!("{k}, {}, {}", k * 7 % 29 + 1, k % 4)
                });
            }
        }
    }

    fn chain_query(n: usize) -> String {
        let mut sql = "SELECT * FROM t1".to_string();
        for i in 2..=n {
            sql.push_str(&format!(" JOIN t{i} ON t{}.nxt = t{i}.id", i - 1));
        }
        sql.push_str(&format!(" WHERE t{n}.v = 1"));
        sql
    }

    fn chain_same_rows(n: usize) {
        let names: Vec<String> = (1..=n).map(|i| format!("t{i}")).collect();
        let names: Vec<&str> = names.iter().map(String::as_str).collect();
        let [(_ga, mut analyzed), (_gu, mut plain)] = pair(&names, chain(n));
        let sql = chain_query(n);
        let tree = join_tree(plan_of(&analyzed, &sql));
        let mut seen = leaves(&tree);
        seen.sort();
        let mut all: Vec<String> = names.iter().map(|s| s.to_string()).collect();
        all.sort();
        assert_eq!(seen, all);
        let want = result(&mut plain, &sql);
        assert!(!want.1.is_empty());
        assert_eq!(result(&mut analyzed, &sql), want);
    }

    #[test]
    fn exhaustive_seven() {
        chain_same_rows(7);
    }

    #[test]
    fn greedy_beyond_seven() {
        chain_same_rows(9);
    }

    fn lookup_tables(db: &mut Database) {
        db.execute("CREATE TABLE a (id INT PRIMARY KEY, k INT)")
            .unwrap();
        db.execute("CREATE TABLE r (id INT PRIMARY KEY, k INT, INDEX ik (k))")
            .unwrap();
        fill(db, "a", 5000, |k| format!("{k}, {}", k % 1000));
        fill(db, "r", 5000, |k| format!("{k}, {}", k % 1000));
    }

    #[test]
    fn inlj_vs_hash_by_cost() {
        let [(_ga, mut analyzed), (_gu, mut plain)] = pair(&["a", "r"], lookup_tables);
        // One left row: a few lookups through `ik` beat building a hash table of `r`.
        let tiny = "SELECT COUNT(*) FROM a JOIN r ON r.k = a.k WHERE a.id = 1";
        let tree = join_tree(plan_of(&analyzed, tiny));
        assert!(
            matches!(tree, Plan::IndexNestedLoopJoin { ref label, .. } if label == "r"),
            "{tree:?}"
        );
        // Every row of `a`: 5 000 lookups lose to one hash join.
        let all = "SELECT COUNT(*) FROM a JOIN r ON r.k = a.k";
        let tree = join_tree(plan_of(&analyzed, all));
        assert!(matches!(tree, Plan::HashJoin { .. }), "{tree:?}");
        // Without statistics: the rule, the lookup.
        let tree = join_tree(plan_of(&plain, all));
        assert!(matches!(tree, Plan::IndexNestedLoopJoin { .. }), "{tree:?}");
        for sql in [tiny, all] {
            assert_eq!(result(&mut analyzed, sql), result(&mut plain, sql), "{sql}");
        }
    }
}
