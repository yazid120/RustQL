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
    let mut c = crate::session::Session::new(&shared);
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
