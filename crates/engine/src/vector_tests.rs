//! Vectorized execution against the row executor: the differential harness
//! (`assert_same`) and its fixture, `EXPLAIN ANALYZE`'s `batches=`, and the
//! read rules batch scans must keep (snapshots, stale secondary entries).

use std::collections::HashSet;

use crate::database::{Database, QueryResult};
use crate::test_util::{query, run, tmp};
use crate::value::Value;

/// The batch sizes `assert_same` runs the vectorized path with.
const SIZES: [usize; 4] = [1, 3, 7, 1024];

/// `sql`'s results, or its error's text.
fn outcome(db: &mut Database, sql: &str) -> Result<Vec<QueryResult>, String> {
    db.execute(sql).map_err(|e| e.to_string())
}

/// Runs `sql` with `rustql_vectorized = OFF`, then ON at each batch size in
/// `SIZES`; every vectorized run must give the row run's results, or the
/// same error. Leaves the session at ON with a batch size of 1024.
pub(crate) fn assert_same(db: &mut Database, sql: &str) {
    db.execute("SET rustql_vectorized = OFF").unwrap();
    let want = outcome(db, sql);
    db.execute("SET rustql_vectorized = ON").unwrap();
    for size in SIZES {
        db.execute(&format!("SET rustql_batch_size = {size}"))
            .unwrap();
        let got = outcome(db, sql);
        assert_eq!(got, want, "{sql} (batch size {size})");
    }
    db.execute("SET rustql_batch_size = 1024").unwrap();
}

/// A SQL literal for `v`, `NULL` when absent.
fn lit<T: std::fmt::Display>(v: Option<T>) -> String {
    v.map_or_else(|| "NULL".to_string(), |v| v.to_string())
}

/// A quoted SQL literal for `v`, `NULL` when absent.
fn quoted(v: Option<String>) -> String {
    v.map_or_else(|| "NULL".to_string(), |v| format!("'{v}'"))
}

/// The tables the harness runs over, all deterministic:
/// - `t(id, i, b, d, s, dt, ts)`: 50 rows, NULLs in every non-key column,
///   numeric-looking strings in `s`, and `b`'s extremes at ids 41 and 45
///   (never among the first rows, so an overflow can sit behind a LIMIT);
///   index `ti` on `t(i)`;
/// - `u(id, tid, v)`: 30 rows, some `tid` NULL or matching no `t.id`;
/// - `e(id, x)`: empty.
pub(crate) fn fixture(db: &mut Database) {
    db.execute(
        "CREATE TABLE t (id INT PRIMARY KEY, i INT, b BIGINT, d DOUBLE, s VARCHAR(20), \
         dt DATE, ts DATETIME, INDEX ti (i)); \
         CREATE TABLE u (id INT PRIMARY KEY, tid INT, v INT); \
         CREATE TABLE e (id INT PRIMARY KEY, x INT)",
    )
    .unwrap();
    const STRINGS: [&str; 8] = ["10", "1e2", "abc", "", "x", "Zed", "007", "-3.5"];
    let t_rows: Vec<String> = (1..=50i64)
        .map(|id| {
            let i = (id % 11 != 0).then_some((id * 7) % 13);
            let b = match id {
                41 => Some(i64::MAX),
                45 => Some(i64::MIN),
                _ => (id % 9 != 0).then_some(id * 1_000_003 - 25_000_000),
            };
            let d = (id % 8 != 0).then_some(id as f64 * 1.25 - 20.0);
            let s = (id % 7 != 0).then(|| STRINGS[id as usize % STRINGS.len()].to_string());
            let dt = (id % 10 != 0).then(|| format!("2024-{:02}-{:02}", id % 12 + 1, id % 28 + 1));
            let ts = (id % 6 != 0).then(|| {
                format!(
                    "2024-01-{:02} {:02}:{:02}:{:02}",
                    id % 28 + 1,
                    id % 24,
                    (id * 7) % 60,
                    (id * 13) % 60
                )
            });
            format!(
                "({id}, {}, {}, {}, {}, {}, {})",
                lit(i),
                lit(b),
                lit(d),
                quoted(s),
                quoted(dt),
                quoted(ts)
            )
        })
        .collect();
    db.execute(&format!("INSERT INTO t VALUES {}", t_rows.join(", ")))
        .unwrap();
    let u_rows: Vec<String> = (1..=30i64)
        .map(|id| {
            // Up to 60: ids past 50 match no row of t.
            let tid = (id % 5 != 0).then_some(id * 2);
            format!("({id}, {}, {})", lit(tid), (id * 3) % 17)
        })
        .collect();
    db.execute(&format!("INSERT INTO u VALUES {}", u_rows.join(", ")))
        .unwrap();
}

fn open() -> (crate::test_util::TempPath, Database) {
    let (g, p) = tmp();
    let mut db = Database::open(&p).unwrap();
    fixture(&mut db);
    (g, db)
}

/// The text lines of `sql`'s last result.
fn lines(db: &mut Database, sql: &str) -> Vec<String> {
    match db.execute(sql).unwrap().pop() {
        Some(QueryResult::Rows { rows, .. }) => {
            rows.into_iter().flatten().map(|v| v.to_string()).collect()
        }
        other => panic!("{sql}: expected rows, got {other:?}"),
    }
}

/// `line` with its `actual time=<a>..<b>` masked to `actual time=T..T`.
fn mask_times(line: &str) -> String {
    const KEY: &str = "actual time=";
    let Some(at) = line.find(KEY) else {
        return line.to_string();
    };
    let (head, rest) = line.split_at(at + KEY.len());
    let tail = &rest[rest.find(' ').unwrap_or(rest.len())..];
    format!("{head}T..T{tail}")
}

/// The rows of `sql`'s last result.
fn rows(db: &mut Database, sql: &str) -> Vec<Vec<Value>> {
    match db.execute(sql).unwrap().pop() {
        Some(QueryResult::Rows { rows, .. }) => rows,
        other => panic!("{sql}: expected rows, got {other:?}"),
    }
}

#[test]
fn scans_same() {
    let (_g, mut db) = open();
    // The access paths the plans below are meant to exercise.
    let plan = |db: &mut Database, sql: &str| lines(db, &format!("EXPLAIN {sql}")).join("\n");
    assert!(
        plan(&mut db, "SELECT * FROM t WHERE id BETWEEN 5 AND 9").contains("Index range scan on t"),
        "{}",
        plan(&mut db, "SELECT * FROM t WHERE id BETWEEN 5 AND 9")
    );
    assert!(
        plan(&mut db, "SELECT * FROM t WHERE i = 3").contains("using ti"),
        "{}",
        plan(&mut db, "SELECT * FROM t WHERE i = 3")
    );
    assert_eq!(rows(&mut db, "SELECT * FROM t").len(), 50);
    for sql in [
        "SELECT * FROM t",
        "SELECT * FROM t WHERE id BETWEEN 5 AND 9",
        "SELECT * FROM t WHERE i = 3",
        "SELECT * FROM e",
        "SELECT * FROM t ORDER BY s LIMIT 4",
        "SELECT * FROM t LIMIT 3",
        "SELECT * FROM u",
    ] {
        assert_same(&mut db, sql);
    }
}

#[test]
fn explain_analyze_marks_batch_scans() {
    let (_g, mut db) = open();
    let scan = |db: &mut Database| {
        let got = lines(db, "EXPLAIN ANALYZE SELECT * FROM t");
        assert_eq!(got.len(), 1, "{got:#?}");
        mask_times(&got[0])
    };
    let line = scan(&mut db);
    assert!(
        line.ends_with(" (actual time=T..T rows=50 loops=1 batches=1)"),
        "{line}"
    );
    db.execute("SET rustql_batch_size = 3").unwrap();
    let line = scan(&mut db);
    assert!(
        line.ends_with(" (actual time=T..T rows=50 loops=1 batches=17)"),
        "{line}"
    );
    db.execute("SET rustql_vectorized = OFF").unwrap();
    let line = scan(&mut db);
    assert!(
        line.ends_with(" (actual time=T..T rows=50 loops=1)") && !line.contains("batches="),
        "{line}"
    );
}

#[test]
fn snapshot_respected() {
    let (_g, db) = open();
    let mut a = db.session();
    let mut b = db.session();
    run(&mut a, "SET rustql_batch_size = 7");
    run(&mut a, "BEGIN");
    assert_eq!(query(&mut a, "SELECT * FROM t").len(), 50);
    run(
        &mut b,
        "INSERT INTO t VALUES (51, 1, 1, 1.0, 'new', NULL, NULL)",
    );
    // Autocommit: b's insert is committed; a's read view predates it.
    assert_eq!(query(&mut a, "SELECT * FROM t").len(), 50);
    assert_eq!(query(&mut a, "SELECT * FROM t WHERE i = 1").len(), {
        let mut c = db.session();
        run(&mut c, "SET rustql_vectorized = OFF");
        query(&mut c, "SELECT * FROM t WHERE i = 1").len() - 1
    });
    run(&mut a, "COMMIT");
    assert_eq!(query(&mut a, "SELECT * FROM t").len(), 51);
}

#[test]
fn stale_secondary_once() {
    let (_g, mut db) = open();
    assert_eq!(ti_entries(&db), 50);
    // A second session's read view, open across the UPDATE, keeps purge
    // from removing the old `ti` entries. The session borrows its own
    // handle on the shared state, so `db` stays free for `assert_same`.
    let shared = std::sync::Arc::clone(&db.shared);
    let mut c = crate::session::Session::new(std::sync::Arc::clone(&shared));
    run(&mut c, "BEGIN");
    assert_eq!(query(&mut c, "SELECT * FROM t").len(), 50);
    db.execute("UPDATE t SET i = i + 1000 WHERE id <= 5")
        .unwrap();
    // The five rows' old entries are still there, now stale.
    assert_eq!(ti_entries(&db), 55);
    let sql = "SELECT id, i FROM t WHERE i >= 0";
    assert_same(&mut db, sql);
    let got = rows(&mut db, sql);
    let ids: HashSet<String> = got.iter().map(|r| r[0].to_string()).collect();
    // Every row with a non-NULL `i`, each exactly once.
    let want = rows(&mut db, "SELECT COUNT(*) FROM t WHERE i IS NOT NULL");
    assert_eq!(ids.len(), got.len(), "{got:?}");
    assert_eq!(Value::Int(got.len() as i64), want[0][0]);
    // ids 11, 22, 33 and 44 have a NULL `i`.
    assert_eq!(got.len(), 46);
    assert_eq!(ti_entries(&db), 55, "the stale entries outlived the reads");
    run(&mut c, "COMMIT");
}

/// Physical entries of index `ti` on `t`, stale ones included.
fn ti_entries(db: &Database) -> usize {
    let def = db.shared.lookup("t").unwrap();
    let idx = def.indexes.iter().find(|i| i.name == "ti").unwrap();
    crate::index::open_tree(&db.shared, idx)
        .unwrap()
        .iter()
        .unwrap()
        .count()
}

#[test]
fn filters_and_projects_same() {
    let (_g, mut db) = open();
    for sql in [
        // Mixed-type comparisons.
        "SELECT id FROM t WHERE i > d",
        "SELECT id FROM t WHERE s = 10",
        "SELECT id FROM t WHERE dt > '2024-01-01'",
        "SELECT id FROM t WHERE ts < dt",
        "SELECT id, i > d, s = 10, dt > '2024-01-01', ts < dt FROM t",
        // Predicates.
        "SELECT id FROM t WHERE s LIKE '%e%'",
        "SELECT id FROM t WHERE s NOT LIKE '1%'",
        "SELECT id FROM t WHERE i IN (1, 3, NULL)",
        "SELECT id FROM t WHERE d NOT IN (1.25, -15)",
        "SELECT id FROM t WHERE b BETWEEN 0 AND 20000000",
        "SELECT id FROM t WHERE dt NOT BETWEEN '2024-03-01' AND '2024-09-01'",
        "SELECT id FROM t WHERE s IS NULL",
        "SELECT id FROM t WHERE ts IS NOT NULL",
        "SELECT s LIKE 'x%', i IN (1, 2), d BETWEEN 0 AND 10, dt IS NULL FROM t",
        // Numeric strings in arithmetic.
        "SELECT id, s + 1 FROM t",
        "SELECT id FROM t WHERE s + 1 > 5",
        "SELECT id FROM t WHERE NOT (i > 3)",
        "SELECT NOT (i > 3), -d, b - 1, i * 2 FROM t",
        // Over an index scan and an empty table.
        "SELECT id, i + 1 FROM t WHERE i = 3 AND d > 0",
        "SELECT x + 1 FROM e WHERE x > 0",
        // A filter that keeps nothing, and one that keeps everything.
        "SELECT id FROM t WHERE i + 0 < -1",
        "SELECT id FROM t WHERE id + 0 > 0",
        // A row operator above: sort, limit, join.
        "SELECT id, s FROM t WHERE d > 0 ORDER BY s, id LIMIT 5",
        "SELECT t.id, u.v FROM t JOIN u ON u.tid = t.id WHERE t.d > 0",
    ] {
        assert_same(&mut db, sql);
    }
}

#[test]
fn errors_same() {
    let (_g, mut db) = open();
    for sql in [
        "SELECT b + 1 FROM t",
        "SELECT id FROM t WHERE b + 1 > 0",
        "SELECT id, i + 1, b + 1 FROM t",
        "SELECT b - 1, b + 1 FROM t",
        "SELECT id FROM t WHERE i = -999 AND b + 1 > 0",
        "SELECT zz FROM t",
        "SELECT id FROM t WHERE zz = 1",
    ] {
        assert_same(&mut db, sql);
    }
    // The overflow at id 41 is behind the limit, and is never raised.
    let sql = "SELECT b + 1 FROM t LIMIT 2";
    assert_same(&mut db, sql);
    assert_eq!(rows(&mut db, sql).len(), 2);
    assert!(outcome(&mut db, "SELECT b + 1 FROM t").is_err());
    assert!(outcome(&mut db, "SELECT id FROM t WHERE b + 1 > 0").is_err());
    let sql = "SELECT id FROM t WHERE i = -999 AND b + 1 > 0";
    assert_eq!(rows(&mut db, sql).len(), 0);
}

#[test]
fn divide_by_zero_same() {
    let (_g, mut db) = open();
    for sql in [
        "SELECT id, i / 0, d / 0, i DIV 0, i % 0, i MOD 0, b DIV 0, d % 0 FROM t",
        "SELECT id, i / (i - i), d DIV (i - i), b % (i - i) FROM t",
        "SELECT id FROM t WHERE i / 0 IS NULL AND b DIV 0 IS NULL",
    ] {
        assert_same(&mut db, sql);
        assert!(outcome(&mut db, sql).is_ok(), "{sql}");
    }
    let sql = "SELECT i / 0, i DIV 0, i % 0, d / 0 FROM t WHERE id = 1";
    assert_eq!(rows(&mut db, sql), vec![vec![Value::Null; 4]]);
}

#[test]
fn filter_error_behind_limit_same() {
    let (_g, mut db) = open();
    // In id order the first rows with `b + 1 > 0` are ids 25 and 26; the
    // overflow at id 41 lies behind the limit, and is never raised.
    let sql = "SELECT id FROM t WHERE b + 1 > 0 LIMIT 2";
    assert_same(&mut db, sql);
    assert_eq!(
        rows(&mut db, sql),
        vec![vec![Value::Int(25)], vec![Value::Int(26)]]
    );
    // Only id 41 passes, after the overflow: an error both ways.
    let sql = "SELECT id FROM t WHERE b + 1 > 1000000000000 LIMIT 2";
    assert_same(&mut db, sql);
    assert!(outcome(&mut db, sql).is_err());
}

#[test]
fn or_short_circuit_same() {
    let (_g, mut db) = open();
    // At id 41 (`b` = BIGINT max) `i` is 1, so the left side decides the OR
    // and `b + 1` is never evaluated there.
    for sql in [
        "SELECT id FROM t WHERE i IS NOT NULL OR b + 1 > 0",
        "SELECT id, i IS NOT NULL OR b + 1 > 0 FROM t",
    ] {
        assert_same(&mut db, sql);
        assert!(outcome(&mut db, sql).is_ok(), "{sql}");
    }
    // The left side is FALSE at id 41: the right side runs and overflows.
    for sql in [
        "SELECT id FROM t WHERE i IS NULL OR b + 1 > 0",
        "SELECT id, i IS NULL OR b + 1 > 0 FROM t",
    ] {
        assert_same(&mut db, sql);
        let err = outcome(&mut db, sql).unwrap_err();
        assert!(
            err.starts_with("ERROR 1690: BIGINT value is out of range"),
            "{sql}: {err}"
        );
    }
}

#[test]
fn batch_boundaries() {
    let (_g, mut db) = open();
    db.execute("CREATE TABLE w (id INT PRIMARY KEY)").unwrap();
    let vals: Vec<String> = (1..=1024).map(|i| format!("({i})")).collect();
    db.execute(&format!("INSERT INTO w VALUES {}", vals.join(", ")))
        .unwrap();
    // `id + 0` keeps the filter over a table scan: `id` alone would become
    // a range scan of PRIMARY, with no Filter line.
    let explain = "EXPLAIN ANALYZE SELECT id FROM w WHERE id + 0 BETWEEN 1021 AND 1024";
    for (n, scan_batches) in [(1024, 1), (1025, 2)] {
        if n == 1025 {
            db.execute("INSERT INTO w VALUES (1025)").unwrap();
        }
        for sql in [
            "SELECT id FROM w WHERE id > 0",
            "SELECT id FROM w WHERE id > 1020",
            "SELECT id FROM w WHERE id < 0",
            "SELECT id FROM w WHERE id + 0 > 0",
            "SELECT id FROM w WHERE id + 0 > 1020",
            "SELECT id FROM w WHERE id + 0 < 0",
            "SELECT id + 1 FROM w",
        ] {
            assert_same(&mut db, sql);
        }
        db.execute("SET rustql_batch_size = 1024").unwrap();
        let got: Vec<String> = lines(&mut db, explain)
            .iter()
            .map(|l| mask_times(l))
            .collect();
        assert_eq!(got.len(), 2, "{got:#?}");
        // The second batch of 1025 rows keeps nothing and is skipped.
        assert!(
            got[0].contains("Filter:")
                && got[0].ends_with(" (actual time=T..T rows=4 loops=1 batches=1)"),
            "{n} rows: {got:#?}"
        );
        assert!(
            got[1].contains("Table scan on w")
                && got[1].ends_with(&format!(
                    " (actual time=T..T rows={n} loops=1 batches={scan_batches})"
                )),
            "{n} rows: {got:#?}"
        );
    }
}

#[test]
fn explain_filter_is_batch() {
    let (_g, mut db) = open();
    // `i + 0` keeps the filter: `i > 3` alone would become a range scan
    // of `ti`, with no Filter line.
    let sql = "EXPLAIN ANALYZE SELECT i + 1 FROM t WHERE i + 0 > 3";
    let got: Vec<String> = lines(&mut db, sql).iter().map(|l| mask_times(l)).collect();
    assert_eq!(got.len(), 2, "{got:#?}");
    assert!(
        got[0].contains("Filter:") && got[0].contains(" batches=1)"),
        "{got:#?}"
    );
    assert!(got[1].contains("Table scan on t"), "{got:#?}");
    db.execute("SET rustql_vectorized = OFF").unwrap();
    let got = lines(&mut db, sql);
    assert!(got.iter().all(|l| !l.contains("batches=")), "{got:#?}");
}

#[test]
fn aggregates_same() {
    let (_g, mut db) = open();
    for sql in [
        "SELECT COUNT(*), COUNT(i), SUM(i), MIN(s), MAX(dt), AVG(d) FROM t",
        "SELECT i % 3, COUNT(*) FROM t GROUP BY i % 3",
        "SELECT s, SUM(d) FROM t GROUP BY s",
        "SELECT COUNT(*) FROM e",
        "SELECT i, COUNT(*) FROM e GROUP BY i",
        "SELECT SUM(d) FROM t",
        "SELECT i, COUNT(*) FROM t GROUP BY i HAVING COUNT(*) > 1 ORDER BY i",
    ] {
        assert_same(&mut db, sql);
    }
    // AVG over integer columns (below id 40, away from `b`'s extremes).
    for sql in [
        "SELECT AVG(i), AVG(b) FROM t WHERE id + 0 < 40",
        "SELECT i % 3, AVG(i), AVG(b), COUNT(b) FROM t WHERE id + 0 < 40 GROUP BY i % 3",
        "SELECT AVG(id) FROM t",
    ] {
        assert_same(&mut db, sql);
        assert!(outcome(&mut db, sql).is_ok(), "{sql}");
    }
}

#[test]
fn aggregate_overflow_and_distinct_same() {
    let (_g, mut db) = open();
    // The whole of `b` happens to sum within range; from id 41 (BIGINT max)
    // on, the next positive value overflows.
    let err = outcome(&mut db, "SELECT SUM(b) FROM t WHERE id + 0 > 40").unwrap_err();
    assert!(
        err.starts_with("ERROR 1690: BIGINT value is out of range"),
        "{err}"
    );
    // At id 42 `sum(b)` overflows before the second argument fails.
    let tie = "SELECT SUM(b), SUM((id - 40) * 5000000000000000000) FROM t WHERE id + 0 > 40";
    let err = outcome(&mut db, tie).unwrap_err();
    assert_eq!(
        err, "ERROR 1690: BIGINT value is out of range in 'sum(t.b)'",
        "{tie}"
    );
    for sql in [
        "SELECT SUM(b) FROM t",
        "SELECT SUM(b) FROM t WHERE id + 0 > 40",
        "SELECT SUM(b) FROM t WHERE id > 40",
        "SELECT i, SUM(b) FROM t WHERE id + 0 > 40 GROUP BY i",
        "SELECT COUNT(*), SUM(b), COUNT(*) FROM t WHERE id + 0 > 40",
        // Argument and group evaluation errors, and at id 42 an accumulator
        // overflow in an earlier aggregate than an evaluation error.
        "SELECT SUM(b + 1) FROM t",
        "SELECT SUM(b), SUM(b + 1) FROM t WHERE id + 0 > 40",
        "SELECT SUM(b), SUM((id - 40) * 5000000000000000000) FROM t WHERE id + 0 > 40",
        "SELECT SUM((id - 40) * 5000000000000000000), SUM(b) FROM t WHERE id + 0 > 40",
        "SELECT b + 1, COUNT(*) FROM t GROUP BY b + 1",
        "SELECT COUNT(DISTINCT i), SUM(DISTINCT i), COUNT(DISTINCT s) FROM t",
        "SELECT MIN(b), MAX(b) FROM t",
    ] {
        assert_same(&mut db, sql);
    }
}

#[test]
fn explain_aggregate_is_batch() {
    let (_g, mut db) = open();
    let sql = "EXPLAIN ANALYZE SELECT i, COUNT(*) FROM t GROUP BY i";
    let got: Vec<String> = lines(&mut db, sql).iter().map(|l| mask_times(l)).collect();
    let agg = got.iter().find(|l| l.contains("Group aggregate"));
    assert!(agg.is_some_and(|l| l.contains(" batches=")), "{got:#?}");
    db.execute("SET rustql_vectorized = OFF").unwrap();
    let got = lines(&mut db, sql);
    assert!(got.iter().all(|l| !l.contains("batches=")), "{got:#?}");
}

/// Hash joins: no index serves `u.tid`, `u.v` or `w.k`, and the planner
/// builds on the side `hash_join_same` checks with `EXPLAIN`.
const HASH_JOINS: [&str; 11] = [
    "SELECT t.id, u.v FROM t JOIN u ON u.tid = t.id",
    "SELECT u.id, w.id FROM u JOIN w ON w.k = u.v",
    "SELECT u.id, w.id FROM w JOIN u ON w.k = u.v",
    "SELECT t.id, u.v FROM t LEFT JOIN u ON u.tid = t.id",
    // NULL probe keys and many matches per probe row.
    "SELECT t.id, u.id FROM t LEFT JOIN u ON u.tid = t.i",
    "SELECT t.id, u.id FROM t LEFT JOIN u ON u.tid = t.i AND u.v = t.i",
    // A residual: unmatched rows are NULL-extended.
    "SELECT t.id, u.v FROM t LEFT JOIN u ON u.tid = t.id AND u.v > 5",
    // A residual overflow (at u.v >= 10, from t.id = 8).
    "SELECT t.id, u.v FROM t JOIN u ON u.tid = t.id AND t.id + u.v * 1000000000000000000 > 0",
    "SELECT t.id, u.v FROM t LEFT JOIN u ON u.tid = t.id AND t.id + u.v * 1000000000000000000 > 0",
    "SELECT t.id, e.x FROM t LEFT JOIN e ON e.x = t.id",
    "SELECT t.i, COUNT(*) FROM t JOIN u ON u.tid = t.id GROUP BY t.i",
];

/// Adds `w(id, k)`: 40 rows, `k` cycling through 0..6 with some NULLs.
fn add_w(db: &mut Database) {
    db.execute("CREATE TABLE w (id INT PRIMARY KEY, k INT)")
        .unwrap();
    let vals: Vec<String> = (1..=40i64)
        .map(|id| format!("({id}, {})", lit((id % 9 != 0).then_some(id % 7))))
        .collect();
    db.execute(&format!("INSERT INTO w VALUES {}", vals.join(", ")))
        .unwrap();
}

#[test]
fn hash_join_same() {
    let (_g, mut db) = open();
    add_w(&mut db);
    for sql in HASH_JOINS {
        let plan = lines(&mut db, &format!("EXPLAIN {sql}")).join("\n");
        assert!(plan.contains("hash join"), "{sql}:\n{plan}");
        assert_same(&mut db, sql);
    }
    // The overflowing joins fail on both paths.
    assert!(outcome(&mut db, HASH_JOINS[7]).is_err());
    assert!(outcome(&mut db, HASH_JOINS[8]).is_err());
    for sql in [
        "SELECT t.id, e.x FROM t JOIN e ON e.x = t.id",
        "SELECT t.id, u.v FROM t LEFT JOIN u ON u.tid = t.id AND u.v > 5 LIMIT 7",
        // The rows before the overflow, and never the overflow itself.
        "SELECT t.id, u.v FROM t JOIN u ON u.tid = t.id AND t.id + u.v * 1000000000000000000 > 0 LIMIT 3",
    ] {
        assert_same(&mut db, sql);
    }
    let sql = "SELECT t.id, u.v FROM t JOIN u ON u.tid = t.id AND t.id + u.v * 1000000000000000000 > 0 LIMIT 3";
    assert_eq!(rows(&mut db, sql).len(), 3);
    // Every column type through the join output, the probe side filtered
    // (so the slots of one output batch come from several left batches),
    // and a residual over text that NULL-extends.
    for sql in [
        "SELECT t.*, u.* FROM t JOIN u ON u.tid = t.id WHERE t.id % 3 <> 0",
        "SELECT t.s, t.d, t.dt, t.ts, u.v FROM t LEFT JOIN u ON u.tid = t.id AND t.s > 'a' \
         WHERE t.id % 4 <> 1",
        "SELECT t.s, COUNT(*), SUM(u.v) FROM t LEFT JOIN u ON u.tid = t.id AND u.v > 5 GROUP BY t.s",
    ] {
        let plan = lines(&mut db, &format!("EXPLAIN {sql}")).join("\n");
        assert!(plan.contains("hash join"), "{sql}:\n{plan}");
        assert_same(&mut db, sql);
    }
}

#[test]
fn explain_hash_join_is_batch() {
    let (_g, mut db) = open();
    let sql = format!("EXPLAIN ANALYZE {}", HASH_JOINS[3]);
    let got: Vec<String> = lines(&mut db, &sql).iter().map(|l| mask_times(l)).collect();
    let join = got.iter().find(|l| l.contains("hash join"));
    assert!(join.is_some_and(|l| l.contains(" batches=")), "{got:#?}");
    db.execute("SET rustql_vectorized = OFF").unwrap();
    let got = lines(&mut db, &sql);
    assert!(got.iter().all(|l| !l.contains("batches=")), "{got:#?}");
}

/// Queries with subqueries run on the row path whatever
/// `rustql_vectorized` says (`batchable` refuses them), with the results
/// the row executor gives.
#[test]
fn subquery_parity() {
    let (_g, mut db) = open();
    for sql in [
        "SELECT id, (SELECT MAX(v) FROM u) FROM t WHERE i > 5",
        "SELECT id FROM t WHERE i IN (SELECT v FROM u)",
        "SELECT id, i NOT IN (SELECT tid FROM u) FROM t",
        "SELECT COUNT(*) FROM t WHERE EXISTS (SELECT 1 FROM u WHERE v > 3) AND d > 0",
        "SELECT s, COUNT(*) FROM t WHERE b > ANY (SELECT v FROM u) GROUP BY s \
         HAVING COUNT(*) >= ALL (SELECT x FROM e)",
        "SELECT t.id, u.v FROM t JOIN u ON u.tid = t.id WHERE u.v < (SELECT AVG(v) FROM u)",
    ] {
        assert!(
            outcome(&mut db, sql).is_ok(),
            "{sql}: {:?}",
            outcome(&mut db, sql)
        );
        assert_same(&mut db, sql);
    }
}

/// Whether running `sql` with `rustql_vectorized` on takes the batch path
/// (built here, on this thread, where `exec::batch_paths` counts).
fn takes_batch_path(db: &Database, sql: &str) -> bool {
    use crate::query::Sources;
    use crate::query::cost::Estimator;
    use crate::query::exec::{ExecOptions, batch_paths, build};
    use crate::query::plan::plan_select;
    use rustql_sql::{Statement, parse};
    use rustql_storage::ReadMode;

    let Some(Statement::Select(sel)) = parse(sql).unwrap().pop() else {
        panic!("{sql}: not a select");
    };
    let plan = plan_select(&Estimator::new(&db.shared), &sel).unwrap().plan;
    let opts = ExecOptions {
        vectorized: true,
        batch_size: 1024,
    };
    let paths = batch_paths(|| {
        let src = Sources::local(&db.shared, ReadMode::Latest);
        let mut op = build(&plan, &src, None, opts, None).unwrap();
        while op.next().unwrap().is_some() {}
    });
    paths > 0
}

/// Control-flow functions give the row path's values and errors on the
/// batch path, which they keep; a branch is evaluated only on the rows that
/// take it.
#[test]
fn control_flow_parity() {
    let (_g, mut db) = open();
    db.execute("CREATE TABLE big (id INT PRIMARY KEY, i INT, s VARCHAR(10))")
        .unwrap();
    let vals: Vec<String> = (1..=3000i64)
        .map(|id| {
            let i = (id % 13 != 0).then_some(id % 11);
            let s = (id % 7 != 0).then(|| format!("s{}", id % 5));
            format!("({id}, {}, {})", lit(i), quoted(s))
        })
        .collect();
    db.execute(&format!("INSERT INTO big VALUES {}", vals.join(", ")))
        .unwrap();
    let queries = [
        "SELECT id, IF(i > 5, i, 'x') FROM big",
        "SELECT IFNULL(i, -1), COALESCE(s, i, 0), NULLIF(i, 3), ISNULL(s) FROM big",
        "SELECT CASE WHEN i < 3 THEN 'lo' WHEN i < 8 THEN 'mid' ELSE 'hi' END FROM big",
        "SELECT CASE i WHEN 1 THEN 'one' WHEN NULL THEN 'null' WHEN 2 THEN i ELSE s END FROM big",
        "SELECT id FROM big WHERE IF(i IS NULL, 0, i) > 6 AND COALESCE(s, 's0') <> 's1'",
        // The overflowing branch is never taken.
        "SELECT IF(id > 0, id, id + 9223372036854775807), \
         COALESCE(i, id + 9223372036854775807 * 0, id + 9223372036854775807) FROM big",
        "SELECT ISNULL(i), COUNT(*), SUM(IF(i > 5, 1, 0)), IFNULL(MAX(s), 'none') \
         FROM big GROUP BY ISNULL(i)",
        "SELECT DISTINCT CASE WHEN i > 8 THEN i ELSE 'small' END FROM big",
    ];
    for sql in queries {
        assert!(
            outcome(&mut db, sql).is_ok(),
            "{sql}: {:?}",
            outcome(&mut db, sql)
        );
        assert_same(&mut db, sql);
        assert!(takes_batch_path(&db, sql), "{sql}: not on the batch path");
    }
    // A branch error at a row that takes it: the same first error.
    for sql in [
        "SELECT IF(id > 2990, id + 9223372036854775807, id) FROM big",
        "SELECT CASE WHEN id < 5 THEN 0 WHEN i = 3 THEN i + 9223372036854775807 END FROM big",
        "SELECT COALESCE(s, i + 9223372036854775807) FROM big",
    ] {
        assert!(outcome(&mut db, sql).is_err(), "{sql}");
        assert_same(&mut db, sql);
    }
}

/// `CAST` gives the row engine's values and errors on the batch path.
#[test]
fn cast_parity() {
    let (_g, mut db) = open();
    db.execute("CREATE TABLE big (id INT PRIMARY KEY, i INT, s VARCHAR(20), d DATE)")
        .unwrap();
    let vals: Vec<String> = (1..=3000i64)
        .map(|id| {
            let i = (id % 13 != 0).then_some(id % 11);
            let s =
                (id % 7 != 0).then(|| format!("{}-0{}-1{}x", 2000 + id % 20, id % 9 + 1, id % 9));
            let d = (id % 5 != 0).then(|| format!("'2024-0{}-1{}'", id % 9 + 1, id % 9));
            format!(
                "({id}, {}, {}, {})",
                lit(i),
                quoted(s),
                d.unwrap_or("NULL".into())
            )
        })
        .collect();
    db.execute(&format!("INSERT INTO big VALUES {}", vals.join(", ")))
        .unwrap();
    let queries = [
        "SELECT CAST(i AS SIGNED), CAST(s AS SIGNED), CAST(d AS SIGNED), CAST(i AS DOUBLE) FROM big",
        "SELECT CAST(i AS CHAR), CAST(s AS CHAR(4)), CAST(d AS CHAR), CONVERT(id, CHAR(2)) FROM big",
        "SELECT CAST(s AS DATE), CAST(s AS DATETIME), CAST(d AS DATETIME), CAST(i AS DATE) FROM big",
        "SELECT id FROM big WHERE CAST(s AS DATE) > '2010-01-01' AND CAST(i AS SIGNED) < 5",
        "SELECT CAST(i AS SIGNED) + 1, CAST(IF(i > 5, i, 'x') AS DOUBLE) FROM big",
        "SELECT CAST(i AS CHAR), COUNT(*) FROM big GROUP BY CAST(i AS CHAR)",
    ];
    for sql in queries {
        assert!(
            outcome(&mut db, sql).is_ok(),
            "{sql}: {:?}",
            outcome(&mut db, sql)
        );
        assert_same(&mut db, sql);
        assert!(takes_batch_path(&db, sql), "{sql}: not on the batch path");
    }
    // An overflow at one row: the same first error.
    let sql = "SELECT CAST(IF(id > 2990, 9.3e18, id) AS SIGNED) FROM big";
    assert!(outcome(&mut db, sql).is_err(), "{sql}");
    assert_same(&mut db, sql);
}

#[test]
fn string_parity() {
    let (_g, mut db) = open();
    db.execute("CREATE TABLE big (id INT PRIMARY KEY, i INT, s VARCHAR(30), t VARCHAR(10))")
        .unwrap();
    let vals: Vec<String> = (1..=3000i64)
        .map(|id| {
            let i = (id % 13 != 0).then_some(id % 11 - 3);
            let s = (id % 7 != 0).then(|| format!("  Héllo{} wörld{}x ", id % 9, id % 4));
            let t =
                (id % 5 != 0).then(|| ["x", "xy", "", "é", "lo"][(id % 5) as usize].to_string());
            format!("({id}, {}, {}, {})", lit(i), quoted(s), quoted(t))
        })
        .collect();
    db.execute(&format!("INSERT INTO big VALUES {}", vals.join(", ")))
        .unwrap();
    let queries = [
        "SELECT CONCAT(s, t), CONCAT_WS('-', s, NULL, t), CONCAT(id, i) FROM big",
        "SELECT LENGTH(s), CHAR_LENGTH(s), UPPER(s), LOWER(s), REVERSE(s) FROM big",
        "SELECT SUBSTRING(s, i), SUBSTRING(s, i, 4), LEFT(s, i), RIGHT(s, i), MID(s, -3, 2) FROM big",
        "SELECT TRIM(s), LTRIM(s), RTRIM(s), TRIM(LEADING t FROM s), TRIM(BOTH ' x' FROM s), TRIM(TRAILING FROM s) FROM big",
        "SELECT LPAD(t, i + 4, '?!'), RPAD(t, i + 4, 'é'), REPLACE(s, 'l', 'LL'), REPLACE(s, t, '_') FROM big",
        "SELECT REPEAT(t, i), SPACE(i), LOCATE('l', s), LOCATE(t, s, i), INSTR(s, t), POSITION(t IN s) FROM big",
        "SELECT STRCMP(s, t), ASCII(s), ASCII(t), FORMAT(i * 1234.5678, i + 3), FORMAT(id, 0) FROM big",
        "SELECT id FROM big WHERE LOCATE('l', s) > 4 AND CHAR_LENGTH(TRIM(s)) < 20",
        "SELECT UPPER(t), COUNT(*) FROM big GROUP BY UPPER(t)",
    ];
    for sql in queries {
        assert!(
            outcome(&mut db, sql).is_ok(),
            "{sql}: {:?}",
            outcome(&mut db, sql)
        );
        assert_same(&mut db, sql);
        assert!(takes_batch_path(&db, sql), "{sql}: not on the batch path");
    }
}

#[test]
fn numeric_parity() {
    let (_g, mut db) = open();
    db.execute("CREATE TABLE nums (id INT PRIMARY KEY, i INT, d DOUBLE, s VARCHAR(10))")
        .unwrap();
    let vals: Vec<String> = (1..=3000i64)
        .map(|id| {
            let i = (id % 13 != 0).then_some(id % 11 - 5);
            let d = (id % 7 != 0).then(|| (id % 23 - 11) as f64 * 1.37 + 0.005);
            let s = (id % 5 != 0)
                .then(|| ["x", "12", "-3.5", "7abc", ""][(id % 5) as usize].to_string());
            format!("({id}, {}, {}, {})", lit(i), lit(d), quoted(s))
        })
        .collect();
    db.execute(&format!("INSERT INTO nums VALUES {}", vals.join(", ")))
        .unwrap();
    let queries = [
        "SELECT ABS(i), ABS(d), ABS(s), SIGN(i), SIGN(d), SIGN(s) FROM nums",
        "SELECT ROUND(d), ROUND(d, 1), ROUND(d, i), ROUND(i, -1), ROUND(s, 1) FROM nums",
        "SELECT TRUNCATE(d, 1), TRUNCATE(d, i), TRUNCATE(i, -1), TRUNCATE(s, 0) FROM nums",
        "SELECT FLOOR(d), CEIL(d), CEILING(i), FLOOR(s) FROM nums",
        "SELECT MOD(i, 3), MOD(i, i - 2), MOD(d, 2), MOD(i, d), MOD(s, 4) FROM nums",
        "SELECT POW(i, 2), POWER(d, 2), SQRT(i), SQRT(d), EXP(i / 10), LN(i), LN(d) FROM nums",
        "SELECT LOG(i), LOG(2, i), LOG2(d), LOG10(i), LOG(d, d), PI() FROM nums",
        "SELECT GREATEST(i, d), LEAST(i, d, 1), GREATEST(i, s), LEAST(s, 'm') FROM nums",
        "SELECT id FROM nums WHERE ABS(i) > 2 AND MOD(id, 4) = 1",
        "SELECT ROUND(d), COUNT(*) FROM nums GROUP BY ROUND(d)",
    ];
    for sql in queries {
        assert!(
            outcome(&mut db, sql).is_ok(),
            "{sql}: {:?}",
            outcome(&mut db, sql)
        );
        assert_same(&mut db, sql);
        assert!(takes_batch_path(&db, sql), "{sql}: not on the batch path");
    }
}

#[test]
fn seeded_rand_parity() {
    let (_g, mut db) = open();
    db.execute("CREATE TABLE rs (id INT PRIMARY KEY)").unwrap();
    let vals: Vec<String> = (1..=3036).map(|i| format!("({i})")).collect();
    db.execute(&format!("INSERT INTO rs VALUES {}", vals.join(", ")))
        .unwrap();
    for sql in [
        "SELECT RAND(1), RAND(2) FROM rs",
        "SELECT RAND(id DIV 3), RAND(7) FROM rs",
        "SELECT COUNT(DISTINCT RAND(1) + RAND(2)) FROM rs",
        "SELECT id FROM rs WHERE RAND(5) < 0.5",
    ] {
        assert_same(&mut db, sql);
        assert!(takes_batch_path(&db, sql), "{sql}: not on the batch path");
    }
}

#[test]
fn date_parity() {
    let (_g, mut db) = open();
    db.execute("CREATE TABLE dates (id INT PRIMARY KEY, i INT, d DATE, e DATETIME, s VARCHAR(30))")
        .unwrap();
    let vals: Vec<String> = (1..=3000i64)
        .map(|id| {
            let i = (id % 13 != 0).then_some(id % 11 - 5);
            let d = (id % 7 != 0)
                .then(|| format!("{}-{:02}-{:02}", 1990 + id % 40, id % 12 + 1, id % 28 + 1));
            let e = (id % 5 != 0).then(|| {
                format!(
                    "{}-{:02}-{:02} {:02}:{:02}:{:02}",
                    2000 + id % 30,
                    id % 12 + 1,
                    id % 31 % 28 + 1,
                    id % 24,
                    (id * 7) % 60,
                    (id * 13) % 60
                )
            });
            let s = (id % 3 != 0).then(|| {
                [
                    "2024-01-31",
                    "nope",
                    "2024/2/29 1:2:3",
                    "20240315",
                    "",
                    "9999-12-31",
                ][(id % 6) as usize]
                    .to_string()
            });
            format!(
                "({id}, {}, {}, {}, {})",
                lit(i),
                quoted(d),
                quoted(e),
                quoted(s)
            )
        })
        .collect();
    db.execute(&format!("INSERT INTO dates VALUES {}", vals.join(", ")))
        .unwrap();
    let queries = [
        "SELECT d + INTERVAL i MONTH, e - INTERVAL i HOUR, s + INTERVAL 1 DAY, INTERVAL i WEEK + d FROM dates",
        "SELECT DATE_ADD(d, INTERVAL i QUARTER), DATE_SUB(e, INTERVAL i SECOND), ADDDATE(s, i), SUBDATE(d, INTERVAL i YEAR) FROM dates",
        "SELECT DATEDIFF(e, d), TIMESTAMPDIFF(MONTH, d, e), TIMESTAMPDIFF(MINUTE, s, e), TIMESTAMPDIFF(YEAR, e, d) FROM dates",
        "SELECT YEAR(d), MONTH(e), DAY(s), HOUR(e), MINUTE(s), SECOND(e), DATE(e), LAST_DAY(s) FROM dates",
        "SELECT DAYOFWEEK(d), WEEKDAY(e), DAYOFYEAR(s), DAYNAME(d), MONTHNAME(e) FROM dates",
        "SELECT EXTRACT(WEEK FROM d), EXTRACT(QUARTER FROM e), EXTRACT(SECOND FROM s) FROM dates",
        "SELECT DATE_FORMAT(e, '%W %M %e %Y %r %j'), DATE_FORMAT(s, '%y%m%d'), STR_TO_DATE(s, '%Y-%m-%d') FROM dates",
        "SELECT UNIX_TIMESTAMP(e), FROM_UNIXTIME(id * 86400), FROM_UNIXTIME(i * 1000, '%T') FROM dates",
        "SELECT id FROM dates WHERE d + INTERVAL 1 YEAR > e AND MONTH(d) > 3",
        "SELECT YEAR(d), COUNT(*) FROM dates GROUP BY YEAR(d)",
        "SELECT COUNT(DISTINCT NOW()), MIN(CURDATE() = DATE(NOW())), MAX(NOW() > d) FROM dates",
    ];
    for sql in queries {
        assert!(
            outcome(&mut db, sql).is_ok(),
            "{sql}: {:?}",
            outcome(&mut db, sql)
        );
        assert_same(&mut db, sql);
        assert!(takes_batch_path(&db, sql), "{sql}: not on the batch path");
    }
    // A date times a number, past the interval sum: the same first error.
    let sql = "SELECT d + INTERVAL 1 DAY * 2 FROM dates";
    assert!(outcome(&mut db, sql).is_err(), "{sql}");
    assert_same(&mut db, sql);
}

/// `NOW()` is one instant in a statement: on every row, in a subquery, on
/// both engines.
#[test]
fn now_is_one_instant_per_statement() {
    let (_g, mut db) = open();
    db.execute("CREATE TABLE big (id INT PRIMARY KEY)").unwrap();
    let vals: Vec<String> = (1..=5000).map(|i| format!("({i})")).collect();
    db.execute(&format!("INSERT INTO big VALUES {}", vals.join(", ")))
        .unwrap();
    for on in [1, 0] {
        db.execute(&format!("SET rustql_vectorized = {on}"))
            .unwrap();
        assert_eq!(
            lines(
                &mut db,
                "SELECT COUNT(DISTINCT NOW()), MIN(NOW() = (SELECT NOW())) FROM big"
            ),
            ["1", "1"],
            "rustql_vectorized = {on}"
        );
        assert_eq!(
            lines(
                &mut db,
                "SELECT COUNT(*) FROM (SELECT NOW() AS n FROM big) AS x \
                 WHERE n = (SELECT MAX(NOW()) FROM big)"
            ),
            ["5000"],
            "rustql_vectorized = {on}"
        );
    }
    assert_eq!(lines(&mut db, "SELECT NOW() = UTC_TIMESTAMP()"), ["1"]);
}

/// Each statement of an explicit transaction reads the clock afresh.
#[test]
fn statements_in_a_transaction_read_their_own_instant() {
    let (_g, mut db) = open();
    db.execute("BEGIN").unwrap();
    let first = rows(&mut db, "SELECT UNIX_TIMESTAMP()");
    std::thread::sleep(std::time::Duration::from_millis(1100));
    let second = rows(&mut db, "SELECT UNIX_TIMESTAMP()");
    db.execute("COMMIT").unwrap();
    let n = |r: &[Vec<Value>]| match r {
        [row] => match row.as_slice() {
            [Value::Int(n)] => *n,
            other => panic!("{other:?}"),
        },
        other => panic!("{other:?}"),
    };
    assert!(n(&second) > n(&first), "{first:?} then {second:?}");
}

/// With a clock that moves on every read, a statement still sees the one
/// instant read as it started: no row, batch or subquery reads the clock.
#[test]
fn now_is_read_once_per_statement() {
    let (_g, mut db) = open();
    db.execute("CREATE TABLE ticks (id INT PRIMARY KEY)")
        .unwrap();
    let vals: Vec<String> = (1..=3000).map(|i| format!("({i})")).collect();
    db.execute(&format!("INSERT INTO ticks VALUES {}", vals.join(", ")))
        .unwrap();
    let _clock = crate::functions::advancing_clock(1_000_000_000);
    for on in [1, 0] {
        db.execute(&format!("SET rustql_vectorized = {on}"))
            .unwrap();
        let start = crate::functions::peek_clock();
        assert_eq!(
            lines(
                &mut db,
                "SELECT COUNT(DISTINCT NOW()), COUNT(DISTINCT UNIX_TIMESTAMP()), \
                 MIN(UNIX_TIMESTAMP()), MAX(UNIX_TIMESTAMP() = (SELECT UNIX_TIMESTAMP())), \
                 MIN(CURDATE() = DATE(NOW())) FROM ticks"
            ),
            ["1", "1", start.to_string().as_str(), "1", "1"],
            "rustql_vectorized = {on}"
        );
        // That statement read the clock exactly once.
        assert_eq!(
            crate::functions::peek_clock(),
            start + 1,
            "rustql_vectorized = {on}"
        );
    }
}

/// A call's name is canonicalised for comparison only: result headers and the
/// 1305 / 1582 messages keep the spelling the user wrote.
#[test]
fn function_headers_keep_the_written_spelling() {
    let (_g, mut db) = open();
    let sql = "SELECT Upper(s), substr(s, 1), NoW() FROM t WHERE id = 1";
    match db.execute(sql).unwrap().pop() {
        Some(QueryResult::Rows { columns, .. }) => {
            assert_eq!(columns, ["Upper(s)", "substr(s, 1)", "NoW()"]);
        }
        other => panic!("{other:?}"),
    }
    let e = db.execute("SELECT subSTR('a')").unwrap_err().to_string();
    assert!(e.contains("'SUBSTR'"), "{e}");
    let e = db.execute("SELECT NoSuch(1)").unwrap_err().to_string();
    assert!(e.contains("FUNCTION NoSuch does not"), "{e}");
}

/// Tables altered each way scan the same in both executors: `p` by two
/// instant adds with rows between (rows of three shapes), `q` by a COPY
/// that adds a first column and widens another, `r` by an in-place index
/// add.
#[test]
fn altered_tables_scan_same() {
    /// Inserts one row per id, each `row(id)`.
    fn insert(
        db: &mut Database,
        table: &str,
        ids: std::ops::RangeInclusive<i64>,
        row: impl Fn(i64) -> String,
    ) {
        let values: Vec<String> = ids.map(row).collect();
        db.execute(&format!("INSERT INTO {table} VALUES {}", values.join(", ")))
            .unwrap();
    }
    let (_g, mut db) = open();
    db.execute("CREATE TABLE p (id INT PRIMARY KEY, a INT)")
        .unwrap();
    insert(&mut db, "p", 1..=20, |i| format!("({i}, {})", i % 4));
    db.execute("ALTER TABLE p ADD b INT DEFAULT 5, ALGORITHM=INSTANT")
        .unwrap();
    insert(&mut db, "p", 21..=40, |i| {
        format!("({i}, {}, {})", i % 4, i % 3)
    });
    db.execute("ALTER TABLE p ADD c VARCHAR(10) DEFAULT 'z', ALGORITHM=INSTANT")
        .unwrap();
    insert(&mut db, "p", 41..=60, |i| {
        format!("({i}, {}, NULL, 'c{}')", i % 4, i % 5)
    });

    db.execute("CREATE TABLE q (id INT PRIMARY KEY, pid INT, x VARCHAR(5))")
        .unwrap();
    insert(&mut db, "q", 1..=30, |i| {
        format!("({i}, {}, 'x{}')", i * 2, i % 6)
    });
    db.execute("ALTER TABLE q ADD y INT DEFAULT 2 FIRST, MODIFY pid BIGINT, ALGORITHM=COPY")
        .unwrap();

    db.execute("CREATE TABLE r (id INT PRIMARY KEY, k INT, m INT)")
        .unwrap();
    insert(&mut db, "r", 1..=40, |i| format!("({i}, {}, {i})", i % 7));
    db.execute("ALTER TABLE r ADD INDEX rk (k), ALGORITHM=INPLACE")
        .unwrap();

    // The rows before each add read its default.
    assert_eq!(
        rows(&mut db, "SELECT b, c FROM p WHERE id IN (1, 21, 41)"),
        [
            vec![Value::Int(5), Value::Text("z".into())],
            vec![Value::Int(0), Value::Text("z".into())],
            vec![Value::Null, Value::Text("c1".into())],
        ]
    );
    for sql in [
        "SELECT * FROM p",
        "SELECT * FROM q",
        "SELECT * FROM r",
        "SELECT id, c FROM p WHERE b = 5 OR c <> 'z'",
        "SELECT id, y, pid FROM q WHERE pid > 20",
        "SELECT id, m FROM r WHERE k = 3",
        "SELECT b, COUNT(*), SUM(a) FROM p GROUP BY b",
        "SELECT y, COUNT(*), MAX(pid) FROM q GROUP BY y",
        "SELECT k, COUNT(*) FROM r GROUP BY k",
        "SELECT p.id, p.c, q.y, q.x FROM p JOIN q ON q.pid = p.id",
        "SELECT r.id, r.k, p.b FROM r JOIN p ON p.id = r.m WHERE r.k > 2",
        "SELECT id, c FROM p ORDER BY c, id",
        "SELECT id, y FROM q ORDER BY y DESC, id",
    ] {
        assert!(!rows(&mut db, sql).is_empty(), "{sql}");
        assert_same(&mut db, sql);
    }
}

/// Tables changed by cascades scan, join and aggregate the same on both
/// paths: `fp` parents, `fc` children (ON DELETE CASCADE, ON UPDATE
/// CASCADE), `fg` grandchildren of `fc` (ON DELETE SET NULL), after parent
/// deletes and key updates that cascade two levels down, some rolled back.
#[test]
fn foreign_key_cascades_same() {
    let (_g, mut db) = open();
    db.execute(
        "CREATE TABLE fp (id INT PRIMARY KEY, name VARCHAR(10)); \
         CREATE TABLE fc (id INT PRIMARY KEY, pid INT, amount INT, \
         CONSTRAINT fc_p FOREIGN KEY (pid) REFERENCES fp (id) ON DELETE CASCADE ON UPDATE CASCADE); \
         CREATE TABLE fg (id INT PRIMARY KEY, cid INT, w INT, \
         CONSTRAINT fg_c FOREIGN KEY (cid) REFERENCES fc (id) ON DELETE SET NULL)",
    )
    .unwrap();
    let fp: Vec<String> = (1..=20i64)
        .map(|i| format!("({i}, 'p{}')", i % 4))
        .collect();
    let fc: Vec<String> = (1..=120i64)
        .map(|i| {
            format!(
                "({i}, {}, {})",
                lit((i % 17 != 0).then_some(i % 20 + 1)),
                i * 3 % 50
            )
        })
        .collect();
    let fg: Vec<String> = (1..=200i64)
        .map(|i| {
            format!(
                "({i}, {}, {})",
                lit((i % 13 != 0).then_some(i % 120 + 1)),
                i % 9
            )
        })
        .collect();
    for (table, rows) in [("fp", fp), ("fc", fc), ("fg", fg)] {
        db.execute(&format!("INSERT INTO {table} VALUES {}", rows.join(", ")))
            .unwrap();
    }
    for sql in [
        // Cascades two levels: fc rows deleted, their fg rows set to NULL.
        "DELETE FROM fp WHERE id IN (3, 7, 11)",
        // Key updates cascade into fc.pid.
        "UPDATE fp SET id = id + 100 WHERE id % 5 = 0",
        // Rolled back: nothing of it may show.
        "BEGIN; DELETE FROM fp WHERE id < 6; UPDATE fp SET id = id + 1000 WHERE id > 100; ROLLBACK",
        "DELETE FROM fp WHERE name = 'p1' AND id > 12",
    ] {
        db.execute(sql).unwrap();
    }
    // The cascades did run.
    assert_eq!(
        rows(&mut db, "SELECT COUNT(*) FROM fc WHERE pid > 100"),
        [vec![Value::Int(16)]]
    );
    assert!(
        !rows(
            &mut db,
            "SELECT id FROM fg WHERE cid IS NULL AND id % 13 <> 0"
        )
        .is_empty()
    );
    assert!(rows(&mut db, "SELECT fc.id FROM fc LEFT JOIN fp ON fp.id = fc.pid WHERE fc.pid IS NOT NULL AND fp.id IS NULL").is_empty());
    let joins = [
        "SELECT fp.id, fp.name, fc.id, fc.amount FROM fp JOIN fc ON fc.pid = fp.id",
        "SELECT fc.id, fg.id, fg.w FROM fc JOIN fg ON fg.cid = fc.id WHERE fg.w > 2",
        "SELECT fg.id, fc.pid FROM fg LEFT JOIN fc ON fc.id = fg.cid",
        "SELECT fp.name, COUNT(*), SUM(fc.amount) FROM fp JOIN fc ON fc.pid = fp.id GROUP BY fp.name",
    ];
    // The foreign-key indexes serve the joins on the keys; a join on
    // other columns hashes.
    let hashed = "SELECT fc.id, fg.id FROM fc JOIN fg ON fg.w = fc.amount WHERE fc.pid > 100";
    let plan = lines(&mut db, &format!("EXPLAIN {hashed}")).join("\n");
    assert!(plan.contains("hash join"), "{hashed}:\n{plan}");
    let grouped =
        "SELECT pid, COUNT(*), SUM(amount), MIN(amount), MAX(amount) FROM fc GROUP BY pid";
    assert!(takes_batch_path(&db, grouped));
    for sql in joins.iter().copied().chain([
        hashed,
        grouped,
        "SELECT * FROM fc",
        "SELECT * FROM fg WHERE cid IS NULL",
        "SELECT cid IS NULL, COUNT(*), AVG(w) FROM fg GROUP BY cid IS NULL",
        "SELECT fp.id, COUNT(fg.id) FROM fp LEFT JOIN fc ON fc.pid = fp.id \
         LEFT JOIN fg ON fg.cid = fc.id GROUP BY fp.id",
        "SELECT fc.pid, fp.name FROM fc JOIN fp ON fp.id = fc.pid WHERE fc.pid > 100 ORDER BY fc.id",
    ]) {
        assert!(!rows(&mut db, sql).is_empty(), "{sql}");
        assert_same(&mut db, sql);
    }
}
