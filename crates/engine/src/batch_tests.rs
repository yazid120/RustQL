//! `Session::execute_batch`: per-statement results, column types and insert
//! ids, and `is_single_statement`.

use rustql_sql::DataType;

use crate::coltype::ColumnType;
use crate::database::{Database, QueryResult};
use crate::is_single_statement;
use crate::test_util::tmp;
use crate::value::Value;

fn ids(db: &Database, table: &str) -> Vec<Vec<Value>> {
    let mut s = db.session();
    match s
        .execute(&format!("SELECT id FROM {table} ORDER BY id"))
        .unwrap()
        .pop()
    {
        Some(QueryResult::Rows { rows, .. }) => rows,
        other => panic!("{other:?}"),
    }
}

#[test]
fn batch_runs_until_first_error() {
    let (_g, p) = tmp();
    let db = Database::open(&p).unwrap();
    let mut s = db.session();
    s.execute("CREATE TABLE t (id INT PRIMARY KEY)").unwrap();
    let out = s.execute_batch("INSERT INTO t VALUES (1); SELCT 2; INSERT INTO t VALUES (3)");
    assert_eq!(out.results.len(), 1);
    assert_eq!(out.results[0].result, QueryResult::Affected { rows: 1 });
    assert_eq!(out.error.map(|e| e.code()), Some(1064));
    assert_eq!(ids(&db, "t"), vec![vec![Value::Int(1)]]);
}

#[test]
fn batch_runtime_error_stops_and_keeps_earlier() {
    let (_g, p) = tmp();
    let db = Database::open(&p).unwrap();
    let mut s = db.session();
    s.execute("CREATE TABLE t (id INT PRIMARY KEY)").unwrap();
    let out = s.execute_batch(
        "INSERT INTO t VALUES (1); INSERT INTO t VALUES (1); INSERT INTO t VALUES (2)",
    );
    assert_eq!(out.results.len(), 1);
    assert_eq!(out.error.map(|e| e.code()), Some(1062));
    assert_eq!(ids(&db, "t"), vec![vec![Value::Int(1)]]);
}

#[test]
fn batch_empty_is_1065() {
    let (_g, p) = tmp();
    let db = Database::open(&p).unwrap();
    let mut s = db.session();
    for sql in ["", " ; ", "-- x"] {
        let out = s.execute_batch(sql);
        assert!(out.results.is_empty(), "{sql:?}");
        let e = out.error.unwrap();
        assert_eq!(e.code(), 1065, "{sql:?}");
        assert_eq!(e.to_string(), "ERROR 1065: Query was empty");
    }
}

#[test]
fn batch_reports_last_insert_id() {
    let (_g, p) = tmp();
    let db = Database::open(&p).unwrap();
    let mut s = db.session();
    s.execute("CREATE TABLE t2 (id INT AUTO_INCREMENT PRIMARY KEY, v INT)")
        .unwrap();
    let out = s.execute_batch("INSERT INTO t2 (v) VALUES (7),(8)");
    assert!(out.error.is_none());
    assert_eq!(out.results[0].last_insert_id, 1);
    assert!(out.results[0].types.is_empty());
    let out = s.execute_batch("UPDATE t2 SET v = 0");
    assert!(out.error.is_none());
    assert_eq!(out.results[0].last_insert_id, 0);
    // Per statement within one batch.
    let out = s.execute_batch("INSERT INTO t2 (v) VALUES (9); SELECT LAST_INSERT_ID()");
    assert!(out.error.is_none());
    assert_eq!(out.results[0].last_insert_id, 3);
    assert_eq!(out.results[1].last_insert_id, 0);
}

fn col(ty: Option<DataType>) -> ColumnType {
    ColumnType {
        ty,
        not_null: false,
        primary_key: false,
        auto_increment: false,
    }
}

#[test]
fn batch_reports_column_types() {
    let (_g, p) = tmp();
    let db = Database::open(&p).unwrap();
    let mut s = db.session();
    s.execute(
        "CREATE TABLE t3 (id INT AUTO_INCREMENT PRIMARY KEY, name VARCHAR(20) NOT NULL, \
         d DATE, x DOUBLE)",
    )
    .unwrap();
    let sql = "SELECT id, name, d, x, id = 1, COUNT(*), NULL, 1 + 1.5 FROM t3 \
               GROUP BY id, name, d, x";
    let head = vec![
        ColumnType {
            ty: Some(DataType::Int),
            not_null: true,
            primary_key: true,
            auto_increment: true,
        },
        ColumnType {
            ty: Some(DataType::Varchar(20)),
            not_null: true,
            primary_key: false,
            auto_increment: false,
        },
        col(Some(DataType::Date)),
        col(Some(DataType::Double)),
        col(Some(DataType::BigInt)),
        col(Some(DataType::BigInt)),
        col(None),
    ];

    // Empty table: nothing to infer the last column from.
    let out = s.execute_batch(sql);
    assert!(out.error.is_none(), "{:?}", out.error);
    let mut want = head.clone();
    want.push(col(None));
    assert_eq!(out.results[0].types, want);

    s.execute("INSERT INTO t3 (name, d, x) VALUES ('a', '2024-01-02', 1.5)")
        .unwrap();
    let out = s.execute_batch(sql);
    assert!(out.error.is_none(), "{:?}", out.error);
    let mut want = head;
    want.push(col(Some(DataType::Double)));
    assert_eq!(out.results[0].types, want);

    // Literals, aggregates, and the value rule for SHOW output.
    let out = s.execute_batch("SELECT 'abc', 5, AVG(x), SUM(id), MAX(name) FROM t3; SHOW TABLES");
    assert!(out.error.is_none(), "{:?}", out.error);
    assert_eq!(
        out.results[0].types,
        vec![
            col(Some(DataType::Varchar(3))),
            col(Some(DataType::BigInt)),
            col(Some(DataType::Double)),
            col(Some(DataType::BigInt)),
            col(Some(DataType::Varchar(20))),
        ]
    );
    assert_eq!(out.results[1].types, vec![col(Some(DataType::Text))]);
}

#[test]
fn is_single_statement_cases() {
    assert!(is_single_statement("SELECT 1"));
    assert!(is_single_statement("SELECT 1;"));
    assert!(!is_single_statement("SELECT 1; SELECT 2"));
    assert!(is_single_statement("SELCT 1; SELECT 2"));
}

#[test]
fn execute_contract_unchanged() {
    let (_g, p) = tmp();
    let mut db = Database::open(&p).unwrap();
    db.execute("CREATE TABLE t (id INT PRIMARY KEY)").unwrap();
    let e = db.execute("INSERT INTO t VALUES (1); SELCT 2").unwrap_err();
    assert_eq!(e.code(), 1064);
    assert!(ids(&db, "t").is_empty());
}
