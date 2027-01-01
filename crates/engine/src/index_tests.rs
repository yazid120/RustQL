//! End-to-end index tests: with/without-index equivalence, persistence across
//! reopen, and opening a version-1 catalog.

use std::path::Path;

use crate::database::{Database, QueryResult};
use crate::index::check_indexes;
use crate::test_util::{Lcg, tmp};
use crate::value::Value;

fn rows(mut r: Vec<QueryResult>) -> Vec<Vec<Value>> {
    match r.pop() {
        Some(QueryResult::Rows { rows, .. }) => rows,
        other => panic!("expected rows, got {other:?}"),
    }
}

fn q(db: &mut Database, sql: &str) -> Vec<Vec<Value>> {
    match db.execute(sql) {
        Ok(r) => rows(r),
        Err(e) => panic!("{sql}: {e}"),
    }
}

fn run(db: &mut Database, sql: &str) {
    if let Err(e) = db.execute(sql) {
        panic!("{sql}: {e}");
    }
}

fn sorted(mut r: Vec<Vec<Value>>) -> Vec<String> {
    let mut v: Vec<String> = r.drain(..).map(|row| format!("{row:?}")).collect();
    v.sort();
    v
}

fn explain(db: &mut Database, sql: &str) -> String {
    q(db, &format!("EXPLAIN {sql}"))
        .iter()
        .filter_map(|r| match r.first() {
            Some(Value::Text(s)) => Some(s.clone()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("\n")
}

const SCHEMA: &str = "id INT PRIMARY KEY, a INT, b VARCHAR(8), d DATE";

fn date(rng: &mut Lcg) -> String {
    format!("'2024-{:02}-{:02}'", 1 + rng.next(3), 1 + rng.next(28))
}

fn insert_row(rng: &mut Lcg, id: u64) -> String {
    let a = if rng.next(10) == 0 {
        "NULL".to_string()
    } else {
        (rng.next(41) as i64 - 20).to_string()
    };
    let b = if rng.next(5) == 0 {
        "NULL".to_string()
    } else {
        format!("'b{id}'")
    };
    let d = if rng.next(10) == 0 {
        "NULL".to_string()
    } else {
        date(rng)
    };
    format!("({id}, {a}, {b}, {d})")
}

const QUERIES: &[&str] = &[
    "SELECT * FROM {t} WHERE a = 5",
    "SELECT * FROM {t} WHERE a = -7",
    "SELECT * FROM {t} WHERE a = 100",
    "SELECT * FROM {t} WHERE a > 10",
    "SELECT * FROM {t} WHERE a >= -3 AND a < 4",
    "SELECT * FROM {t} WHERE a < -15",
    "SELECT * FROM {t} WHERE a BETWEEN -5 AND 5",
    "SELECT * FROM {t} WHERE a IS NULL",
    "SELECT * FROM {t} WHERE a IS NOT NULL AND d IS NULL",
    "SELECT * FROM {t} WHERE b = 'b17'",
    "SELECT * FROM {t} WHERE b >= 'b2' AND b < 'b3'",
    "SELECT * FROM {t} WHERE b IS NULL",
    "SELECT * FROM {t} WHERE d = '2024-02-10'",
    "SELECT * FROM {t} WHERE d >= '2024-02-01' AND d < '2024-03-01'",
    "SELECT * FROM {t} WHERE a = 3 AND d >= '2024-02-01'",
    "SELECT * FROM {t} WHERE a = 3 AND d = '2024-01-15'",
    "SELECT * FROM {t} WHERE a = -2 AND d BETWEEN '2024-01-05' AND '2024-02-20'",
    "SELECT * FROM {t} WHERE a = 3 OR a = 4",
    "SELECT * FROM {t} WHERE a > 0 AND b IS NOT NULL",
    "SELECT * FROM {t} WHERE id = 42",
    "SELECT * FROM {t} WHERE id > 250",
    "SELECT * FROM {t} WHERE id BETWEEN 10 AND 20 AND a < 0",
    "SELECT * FROM {t} WHERE a = 2.5",
    "SELECT * FROM {t} WHERE a = -(4)",
    "SELECT COUNT(*), MIN(a), MAX(a) FROM {t} WHERE a >= 0",
    "SELECT t.id, g.a FROM {t} t JOIN g ON t.a = g.a",
    "SELECT g.a, t.id FROM g JOIN {t} t ON g.a = t.a",
    "SELECT t.id, g.a FROM {t} t LEFT JOIN g ON t.a = g.a WHERE t.id < 60",
    "SELECT g.a, t.id FROM g LEFT JOIN {t} t ON t.a = g.a",
    "SELECT t.id, g.a FROM {t} t JOIN g ON t.id = g.a",
    "SELECT t.id, g.a FROM {t} t JOIN g ON t.a = g.a WHERE t.d >= '2024-02-01'",
];

fn compare(db: &mut Database) {
    for sql in QUERIES {
        let plain = sorted(q(db, &sql.replace("{t}", "t_plain")));
        let idx = sorted(q(db, &sql.replace("{t}", "t_idx")));
        assert_eq!(plain, idx, "{sql}");
    }
}

#[test]
fn same_results_with_and_without_indexes() {
    let (_g, path) = tmp();
    let mut db = Database::open(&path).unwrap();
    run(&mut db, &format!("CREATE TABLE t_plain ({SCHEMA})"));
    run(
        &mut db,
        &format!("CREATE TABLE t_idx ({SCHEMA}, INDEX ia (a), UNIQUE ub (b), INDEX iad (a, d))"),
    );
    run(&mut db, "CREATE TABLE g (a INT PRIMARY KEY)");
    let g: Vec<String> = (-20..=20).step_by(3).map(|v| format!("({v})")).collect();
    run(&mut db, &format!("INSERT INTO g VALUES {}", g.join(", ")));

    let mut rng = Lcg(0x5eed);
    let values: Vec<String> = (1..=300).map(|id| insert_row(&mut rng, id)).collect();
    for t in ["t_plain", "t_idx"] {
        run(
            &mut db,
            &format!("INSERT INTO {t} VALUES {}", values.join(", ")),
        );
    }
    compare(&mut db);
    check_indexes(&db, "t_idx").unwrap();

    // Representative queries really run through an index on t_idx.
    for (sql, expect) in [
        (
            "SELECT * FROM t_idx WHERE a = 5",
            "Index lookup on t_idx using ia",
        ),
        (
            "SELECT * FROM t_idx WHERE a BETWEEN -5 AND 5",
            "Index range scan on t_idx using ia",
        ),
        (
            "SELECT * FROM t_idx WHERE a = 3 AND d >= '2024-02-01'",
            "Index range scan on t_idx using iad",
        ),
        (
            "SELECT * FROM t_idx WHERE b = 'b17'",
            "Single-row index lookup on t_idx using ub",
        ),
        (
            "SELECT * FROM t_idx WHERE id = 42",
            "Single-row index lookup on t_idx using PRIMARY",
        ),
        (
            "SELECT * FROM t_idx WHERE id > 250",
            "Index range scan on t_idx using PRIMARY",
        ),
        (
            "SELECT t.id, g.a FROM g JOIN t_idx t ON g.a = t.a",
            "Index lookup on t using ia",
        ),
    ] {
        let plan = explain(&mut db, sql);
        assert!(plan.contains(expect), "{sql}\n{plan}");
    }
    let join = explain(&mut db, "SELECT t.id, g.a FROM g JOIN t_idx t ON g.a = t.a");
    assert!(join.contains("Nested loop"), "{join}");

    // A batch of random modifications applied identically to both tables.
    let mut next_id = 301;
    let mut counter = 0;
    for _ in 0..120 {
        let sql = match rng.next(8) {
            0 => format!(
                "UPDATE {{t}} SET a = {} WHERE id = {}",
                rng.next(41) as i64 - 20,
                1 + rng.next(320)
            ),
            1 => format!("DELETE FROM {{t}} WHERE id = {}", 1 + rng.next(320)),
            2 => format!("DELETE FROM {{t}} WHERE a = {}", rng.next(41) as i64 - 20),
            3 => {
                counter += 1;
                format!(
                    "UPDATE {{t}} SET b = 'n{counter}' WHERE id = {}",
                    1 + rng.next(320)
                )
            }
            4 => format!(
                "UPDATE {{t}} SET d = {} WHERE a = {}",
                date(&mut rng),
                rng.next(41) as i64 - 20
            ),
            5 => format!(
                "UPDATE {{t}} SET a = a + 1 WHERE a BETWEEN {} AND {}",
                -20 + rng.next(10) as i64,
                rng.next(10)
            ),
            6 => format!("UPDATE {{t}} SET b = NULL WHERE id = {}", 1 + rng.next(320)),
            _ => {
                next_id += 1;
                format!("INSERT INTO {{t}} VALUES {}", insert_row(&mut rng, next_id))
            }
        };
        for t in ["t_plain", "t_idx"] {
            run(&mut db, &sql.replace("{t}", t));
        }
    }
    check_indexes(&db, "t_idx").unwrap();
    compare(&mut db);
    db.close().unwrap();
}

#[test]
fn pk_shift_and_non_indexed_update_keep_indexes_consistent() {
    let (_g, path) = tmp();
    let mut db = Database::open(&path).unwrap();
    run(
        &mut db,
        "CREATE TABLE p (id INT PRIMARY KEY, k INT, u INT, n INT, KEY ik (k), UNIQUE iu (u))",
    );
    run(
        &mut db,
        "INSERT INTO p VALUES (1, 10, 100, 0), (2, 20, 200, 0), (3, 30, 300, 0)",
    );
    // One row's new primary key equals another row's old one.
    run(&mut db, "UPDATE p SET id = id + 1");
    check_indexes(&db, "p").unwrap();
    assert_eq!(
        sorted(q(&mut db, "SELECT id, k, u FROM p WHERE k = 10")),
        sorted(vec![vec![Value::Int(2), Value::Int(10), Value::Int(100)]])
    );
    assert_eq!(
        q(&mut db, "SELECT id FROM p WHERE u = 300"),
        vec![vec![Value::Int(4)]]
    );
    // Only a non-indexed column changes.
    run(&mut db, "UPDATE p SET n = n + 5");
    check_indexes(&db, "p").unwrap();
    assert_eq!(
        q(&mut db, "SELECT n FROM p WHERE u = 200"),
        vec![vec![Value::Int(5)]]
    );
    assert!(db.execute("UPDATE p SET u = 100 WHERE id = 3").is_err());
    check_indexes(&db, "p").unwrap();
    db.close().unwrap();
}

fn reopen(path: &Path, db: Database) -> Database {
    db.close().unwrap();
    Database::open(path).unwrap()
}

#[test]
fn drop_recreate_reopen_with_indexes() {
    let (_g, path) = tmp();
    let mut db = Database::open(&path).unwrap();
    run(
        &mut db,
        "CREATE TABLE t (id INT PRIMARY KEY, a INT, b VARCHAR(5), INDEX ia (a), UNIQUE ub (b))",
    );
    run(
        &mut db,
        "INSERT INTO t VALUES (1, 1, 'x'), (2, 2, 'y'), (3, 2, 'z')",
    );
    run(&mut db, "DROP TABLE t");
    run(
        &mut db,
        "CREATE TABLE t (id INT PRIMARY KEY, a INT, b VARCHAR(5), INDEX ia (a), UNIQUE ub (b))",
    );
    // Old entries must not leak into the new table, and 'x' is free again.
    assert!(q(&mut db, "SELECT * FROM t WHERE a = 2").is_empty());
    run(&mut db, "INSERT INTO t VALUES (7, 2, 'x'), (8, 3, 'y')");
    let mut db = reopen(&path, db);
    check_indexes(&db, "t").unwrap();
    assert_eq!(
        q(&mut db, "SELECT id FROM t WHERE a = 2"),
        vec![vec![Value::Int(7)]]
    );
    assert_eq!(
        q(&mut db, "SELECT id FROM t WHERE b = 'y'"),
        vec![vec![Value::Int(8)]]
    );
    assert!(q(&mut db, "SELECT * FROM t WHERE a = 1").is_empty());
    assert!(db.execute("INSERT INTO t VALUES (9, 9, 'x')").is_err());
    check_indexes(&db, "t").unwrap();
    db.close().unwrap();
}

#[test]
fn reopen_uses_indexes() {
    let (_g, path) = tmp();
    let mut db = Database::open(&path).unwrap();
    run(
        &mut db,
        "CREATE TABLE t (id INT PRIMARY KEY, a INT, b VARCHAR(5))",
    );
    run(
        &mut db,
        "INSERT INTO t VALUES (1, 5, 'p'), (2, 6, 'q'), (3, 5, 'r'), (4, NULL, NULL)",
    );
    run(&mut db, "CREATE INDEX ia ON t (a)");
    run(&mut db, "CREATE UNIQUE INDEX ub ON t (b)");
    let mut db = reopen(&path, db);
    let plan = explain(&mut db, "SELECT * FROM t WHERE a = 5");
    assert!(plan.contains("Index lookup on t using ia"), "{plan}");
    assert_eq!(
        sorted(q(&mut db, "SELECT id FROM t WHERE a = 5")),
        sorted(vec![vec![Value::Int(1)], vec![Value::Int(3)]])
    );
    assert_eq!(
        q(&mut db, "SELECT id FROM t WHERE b = 'q'"),
        vec![vec![Value::Int(2)]]
    );
    assert_eq!(q(&mut db, "SHOW INDEX FROM t").len(), 3);
    check_indexes(&db, "t").unwrap();
    run(&mut db, "INSERT INTO t VALUES (5, 5, 's')");
    assert_eq!(q(&mut db, "SELECT id FROM t WHERE a = 5").len(), 3);
    check_indexes(&db, "t").unwrap();
    db.close().unwrap();
}

#[test]
fn opens_v1_catalog() {
    let (_g, path) = tmp();
    let mut db = Database::open(&path).unwrap();
    run(
        &mut db,
        "CREATE TABLE t (id INT PRIMARY KEY, name VARCHAR(5))",
    );
    run(&mut db, "INSERT INTO t VALUES (1, 'a'), (2, 'b')");
    let mut def = db.shared.catalog().get("t").unwrap().unwrap();
    // Rewrite the entry as a version 1 definition: version byte 1 and no
    // trailing index count.
    def.indexes.clear();
    let mut bytes = def.encode_v2();
    bytes[0] = 1;
    bytes.truncate(bytes.len() - 2);
    db.shared.catalog().put_raw(None, "t", &bytes).unwrap();
    let mut db = reopen(&path, db);
    assert_eq!(
        q(&mut db, "SELECT name FROM t WHERE id = 2"),
        vec![vec![Value::Text("b".into())]]
    );
    let show = q(&mut db, "SHOW INDEX FROM t");
    assert_eq!(show.len(), 1);
    assert_eq!(show[0].get(2), Some(&Value::Text("PRIMARY".into())));
    // The table is fully usable: add an index and use it.
    run(&mut db, "CREATE INDEX iname ON t (name)");
    assert_eq!(
        q(&mut db, "SELECT id FROM t WHERE name = 'a'"),
        vec![vec![Value::Int(1)]]
    );
    check_indexes(&db, "t").unwrap();
    db.close().unwrap();
}

/// Review Focus 1: an `UPDATE` through a secondary index of a row stored
/// before an instant column add reads the short row with the instant
/// default, rewrites it full, and keeps the index consistent.
#[test]
fn update_short_row_through_index() {
    use crate::catalog::Column;
    use crate::test_util::add_instant_column_for_test;
    use rustql_sql::DataType;

    let (_g, path) = tmp();
    let mut db = Database::open(&path).unwrap();
    run(
        &mut db,
        "CREATE TABLE t (id INT PRIMARY KEY, k INT, KEY (k))",
    );
    run(&mut db, "INSERT INTO t VALUES (1, 1), (2, 2), (3, 3)");
    add_instant_column_for_test(
        &mut db,
        "t",
        Column {
            name: "c".to_string(),
            ty: DataType::Int,
            nullable: true,
            default: None,
            auto_increment: false,
            instant: Some(Value::Int(5)),
        },
    );
    let want: Vec<Vec<Value>> = (1..=3)
        .map(|i| vec![Value::Int(i), Value::Int(i), Value::Int(5)])
        .collect();
    for vectorized in ["ON", "OFF"] {
        run(&mut db, &format!("SET rustql_vectorized = {vectorized}"));
        assert_eq!(
            q(&mut db, "SELECT id, k, c FROM t ORDER BY id"),
            want,
            "vectorized {vectorized}"
        );
    }
    // The UPDATE finds its row through index k (it plans its access as
    // this SELECT does).
    let plan = explain(&mut db, "SELECT * FROM t WHERE k = 2");
    assert!(plan.contains("Index lookup on t using k"), "{plan}");
    match db.execute("UPDATE t SET c = 9 WHERE k = 2").unwrap().pop() {
        Some(QueryResult::Affected { rows }) => assert_eq!(rows, 1),
        other => panic!("expected affected rows, got {other:?}"),
    }
    let want: Vec<Vec<Value>> = [5, 9, 5]
        .into_iter()
        .zip(1..)
        .map(|(c, i)| vec![Value::Int(i), Value::Int(i), Value::Int(c)])
        .collect();
    for vectorized in ["ON", "OFF"] {
        run(&mut db, &format!("SET rustql_vectorized = {vectorized}"));
        assert_eq!(
            q(&mut db, "SELECT id, k, c FROM t ORDER BY id"),
            want,
            "vectorized {vectorized}"
        );
        assert_eq!(
            q(&mut db, "SELECT c FROM t WHERE k = 2"),
            vec![vec![Value::Int(9)]],
            "vectorized {vectorized}"
        );
    }
    check_indexes(&db, "t").unwrap();
    db.close().unwrap();
}
