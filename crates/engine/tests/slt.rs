//! End-to-end SQL tests: runs every `tests/slt/*.slt` file against a fresh database,
//! named after the file (`server_sql` for `server_sql.slt`).
//!
//! A file is a list of records separated by blank lines. Lines starting with `#`
//! outside a record are comments. Records:
//!
//! ```text
//! statement ok
//! <sql>
//!
//! statement error <substring of the error's Display>
//! <sql>
//!
//! query
//! <sql>
//! ----
//! <one line per row, values joined with `|`>
//!
//! query rowsort
//! <sql>
//! ----
//! <rows as for `query`, in any order>
//! ```
//!
//! A line `connection <name>` between records switches the following records to
//! the session of that name, created at its first use; records before any such
//! line run on `default`. Sessions share the database, so a record that would
//! wait for another session's lock fails after the lock-wait timeout.
//!
//! A file whose first line is `# mode: instance` runs on an `Instance` over a
//! temp folder instead, with a starting database named after the file; its
//! connections are `Connection`s, and each record runs through
//! `Connection::execute_batch`.
//!
//! NULL prints as `NULL` and the empty string as `(empty)`; every other value uses its
//! `Display`. Rows are compared in the order the engine returns them, except under
//! `query rowsort`: there the actual and the expected lines are both sorted (as
//! formatted text) before comparing, for results whose order SQL does not define. A
//! query with no expected lines expects an empty result.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use rustql_engine::{
    Connection, Database, FlushPolicy, Instance, QueryResult, Session, StorageOptions, Value,
};

static COUNTER: AtomicU64 = AtomicU64::new(0);

/// A temp database file `<stem>.rql` in a unique directory, both removed on
/// drop (also when a test panics). The database is named `<stem>`, so an
/// `.slt` file's database is named after the file (`server_sql` for
/// `server_sql.slt`).
struct TempDb(PathBuf);

impl TempDb {
    fn new(stem: &str) -> TempDb {
        let n = COUNTER.fetch_add(1, Ordering::SeqCst);
        let dir = std::env::temp_dir().join(format!("rustql-slt-{}-{n}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        TempDb(dir.join(format!("{stem}.rql")))
    }

    /// The temp folder the file is in.
    fn dir(&self) -> &Path {
        self.0.parent().expect("a temp file has a folder")
    }
}

impl Drop for TempDb {
    fn drop(&mut self) {
        if let Some(dir) = self.0.parent() {
            let _ = std::fs::remove_dir_all(dir);
        }
    }
}

/// The suite's storage options: no log sync at each commit.
fn nosync() -> StorageOptions {
    StorageOptions {
        flush: FlushPolicy::NoSync,
        ..StorageOptions::default()
    }
}

/// Opens `path` without syncing the log at each commit (the suite would
/// otherwise fsync after every statement) and with automatic statistics
/// recalculation off, so plans change only through `ANALYZE TABLE`.
fn open_nosync(path: &Path) -> rustql_engine::Result<Database> {
    let db = Database::open_with(path, nosync())?;
    db.set_stats_auto_recalc(false);
    Ok(db)
}

#[derive(Debug)]
enum Kind {
    StatementOk,
    StatementError(String),
    /// `true` for `query rowsort`.
    Query(bool),
}

#[derive(Debug)]
struct Record {
    /// 1-based line of the record's header.
    line: usize,
    /// The connection it runs on.
    conn: String,
    kind: Kind,
    sql: String,
    expected: Vec<String>,
}

fn parse_records(text: &str) -> Result<Vec<Record>, String> {
    let lines: Vec<&str> = text.lines().map(|l| l.trim_end_matches('\r')).collect();
    let mut records = Vec::new();
    let mut i = 0;
    let mut conn = "default".to_string();
    while i < lines.len() {
        let header = lines[i];
        if header.trim().is_empty() || header.starts_with('#') {
            i += 1;
            continue;
        }
        if let Some(name) = header.strip_prefix("connection ") {
            let name = name.trim();
            if name.is_empty() || name.contains(char::is_whitespace) {
                return Err(format!("line {}: bad connection name `{name}`", i + 1));
            }
            conn = name.to_string();
            i += 1;
            continue;
        }
        let line = i + 1;
        let kind = if header.trim_end() == "statement ok" {
            Kind::StatementOk
        } else if let Some(rest) = header.strip_prefix("statement error") {
            Kind::StatementError(rest.trim().to_string())
        } else if header.trim_end() == "query" {
            Kind::Query(false)
        } else if header.trim_end() == "query rowsort" {
            Kind::Query(true)
        } else {
            return Err(format!("line {line}: unknown record header `{header}`"));
        };
        i += 1;
        let mut sql_lines = Vec::new();
        while i < lines.len() && !lines[i].trim().is_empty() && lines[i] != "----" {
            sql_lines.push(lines[i]);
            i += 1;
        }
        if sql_lines.is_empty() {
            return Err(format!("line {line}: record has no SQL"));
        }
        let mut expected = Vec::new();
        if i < lines.len() && lines[i] == "----" {
            if !matches!(kind, Kind::Query(_)) {
                return Err(format!("line {}: `----` after a statement", i + 1));
            }
            i += 1;
            while i < lines.len() && !lines[i].trim().is_empty() {
                expected.push(lines[i].to_string());
                i += 1;
            }
        } else if matches!(kind, Kind::Query(_)) {
            return Err(format!("line {line}: query without `----`"));
        }
        records.push(Record {
            line,
            conn: conn.clone(),
            kind,
            sql: sql_lines.join("\n"),
            expected,
        });
    }
    Ok(records)
}

fn format_value(v: &Value) -> String {
    match v {
        Value::Null => "NULL".to_string(),
        Value::Text(s) if s.is_empty() => "(empty)".to_string(),
        other => other.to_string(),
    }
}

/// One line per row; a value with line breaks (`SHOW CREATE TABLE`) makes one
/// line per line of text, so an expected block can spell it out.
fn format_rows(rows: &[Vec<Value>]) -> Vec<String> {
    rows.iter()
        .flat_map(|row| {
            let line = row.iter().map(format_value).collect::<Vec<_>>().join("|");
            line.split('\n').map(str::to_string).collect::<Vec<_>>()
        })
        .collect()
}

/// Runs one record; `Err` carries the expected-versus-actual description.
fn run_record(session: &mut Session<'_>, rec: &Record) -> Result<(), String> {
    check_record(rec, session.execute(&rec.sql))
}

/// Runs one record on a `Connection`, as one batch.
fn run_conn_record(conn: &mut Connection, rec: &Record) -> Result<(), String> {
    let outcome = conn.execute_batch(&rec.sql);
    let outcome = match outcome.error {
        Some(e) => Err(e),
        None => Ok(outcome.results.into_iter().map(|r| r.result).collect()),
    };
    check_record(rec, outcome)
}

/// Checks a record's outcome against what the record expects.
fn check_record(
    rec: &Record,
    outcome: rustql_engine::Result<Vec<QueryResult>>,
) -> Result<(), String> {
    match &rec.kind {
        Kind::StatementOk => match outcome {
            Ok(_) => Ok(()),
            Err(e) => Err(format!("expected success\n    actual: {e}")),
        },
        Kind::StatementError(sub) => match outcome {
            Ok(_) => Err(format!(
                "expected an error containing `{sub}`\n    actual: success"
            )),
            Err(e) => {
                let text = e.to_string();
                if text.contains(sub.as_str()) {
                    Ok(())
                } else {
                    Err(format!(
                        "expected an error containing `{sub}`\n    actual: {text}"
                    ))
                }
            }
        },
        Kind::Query(rowsort) => match outcome {
            Err(e) => Err(format!("expected rows\n    actual: {e}")),
            Ok(mut results) => match results.pop() {
                Some(QueryResult::Rows { rows, .. }) => {
                    let mut actual = format_rows(&rows);
                    let mut expected = rec.expected.clone();
                    if *rowsort {
                        actual.sort();
                        expected.sort();
                    }
                    if actual == expected {
                        Ok(())
                    } else {
                        Err(format!(
                            "rows differ\n    expected: {expected:?}\n    actual:   {actual:?}"
                        ))
                    }
                }
                Some(QueryResult::Affected { rows }) => Err(format!(
                    "expected rows\n    actual: {rows} rows affected (not a result set)"
                )),
                None => Err("expected rows\n    actual: no result".to_string()),
            },
        },
    }
}

/// Runs a whole file against a fresh database; returns one message per failure.
fn run_file(path: &Path) -> Vec<String> {
    let name = path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    let text = match std::fs::read_to_string(path) {
        Ok(t) => t,
        Err(e) => return vec![format!("{name}: cannot read: {e}")],
    };
    let records = match parse_records(&text) {
        Ok(r) => r,
        Err(e) => return vec![format!("{name}: {e}")],
    };
    // Declared first, so it is dropped last: the database closes before the file goes.
    let stem = path
        .file_stem()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    let temp = TempDb::new(&stem);
    if text.lines().next().map(str::trim_end) == Some("# mode: instance") {
        return run_instance_file(&name, &stem, &temp, &records);
    }
    let db = match open_nosync(&temp.0) {
        Ok(db) => db,
        Err(e) => return vec![format!("{name}: cannot open database: {e}")],
    };
    // Wait at most 5 s for a lock, so a record that blocks fails the file.
    db.set_lock_wait_timeout(Duration::from_secs(5));
    let mut failures = Vec::new();
    // Declared after `db`, so the sessions are dropped first.
    let mut sessions: BTreeMap<String, Session<'_>> = BTreeMap::new();
    for rec in &records {
        let session = sessions
            .entry(rec.conn.clone())
            .or_insert_with(|| db.session());
        if let Err(why) = run_record(session, rec) {
            failures.push(format!(
                "{name}:{}: {}\n    sql: {}",
                rec.line,
                why,
                rec.sql.replace('\n', "\n         ")
            ));
        }
    }
    failures
}

/// Runs a `# mode: instance` file: an `Instance` over `temp`'s folder with
/// the starting database `stem`, one `Connection` per connection name.
fn run_instance_file(name: &str, stem: &str, temp: &TempDb, records: &[Record]) -> Vec<String> {
    let instance = match Instance::open(temp.dir(), Some(stem), nosync()) {
        Ok(i) => i,
        Err(e) => return vec![format!("{name}: cannot open instance: {e}")],
    };
    // As for a single database: statistics change only through ANALYZE
    // TABLE, and a record that blocks waits at most 5 s (sessions made from
    // now on start with that timeout).
    let setup = Connection::new(Arc::clone(&instance)).execute_batch(
        "SET GLOBAL innodb_stats_auto_recalc = 0; SET GLOBAL innodb_lock_wait_timeout = 5",
    );
    if let Some(e) = setup.error {
        return vec![format!("{name}: cannot set up instance: {e}")];
    }
    let mut failures = Vec::new();
    let mut conns: BTreeMap<String, Connection> = BTreeMap::new();
    for rec in records {
        let conn = conns
            .entry(rec.conn.clone())
            .or_insert_with(|| Connection::new(Arc::clone(&instance)));
        if let Err(why) = run_conn_record(conn, rec) {
            failures.push(format!(
                "{name}:{}: {}\n    sql: {}",
                rec.line,
                why,
                rec.sql.replace('\n', "\n         ")
            ));
        }
    }
    failures
}

#[test]
fn slt_files() {
    let dir = Path::new(concat!(env!("CARGO_MANIFEST_DIR"), "/tests/slt"));
    let mut files: Vec<PathBuf> = std::fs::read_dir(dir)
        .unwrap()
        .map(|e| e.unwrap().path())
        .filter(|p| p.extension().is_some_and(|x| x == "slt"))
        .collect();
    files.sort();
    assert!(!files.is_empty(), "no .slt files in {}", dir.display());

    let mut failures = Vec::new();
    for file in &files {
        failures.extend(run_file(file));
    }
    assert!(
        failures.is_empty(),
        "{} slt failure(s):\n\n{}",
        failures.len(),
        failures.join("\n\n")
    );
}

fn rows_of(db: &mut Database, sql: &str) -> Vec<Vec<Value>> {
    match db.execute(sql).unwrap().pop() {
        Some(QueryResult::Rows { rows, .. }) => rows,
        other => panic!("expected rows, got {other:?}"),
    }
}

#[test]
fn persistence_across_reopen() {
    let temp = TempDb::new("persistence");
    let t = |s: &str| Value::Text(s.to_string());

    let mut db = Database::open(&temp.0).unwrap();
    db.execute(
        "CREATE TABLE p (id INT AUTO_INCREMENT PRIMARY KEY, name VARCHAR(10), score DOUBLE)",
    )
    .unwrap();
    db.execute("INSERT INTO p (name, score) VALUES ('a', 1.5), ('b', NULL), ('c', 3)")
        .unwrap();
    db.execute("UPDATE p SET name = 'bb' WHERE id = 2").unwrap();
    db.execute("DELETE FROM p WHERE id = 3").unwrap();
    db.execute("CREATE TABLE gone (x INT)").unwrap();
    db.execute("DROP TABLE gone").unwrap();
    db.close().unwrap();

    let mut db = Database::open(&temp.0).unwrap();
    assert_eq!(
        rows_of(&mut db, "SELECT * FROM p"),
        vec![
            vec![Value::Int(1), t("a"), Value::Double(1.5)],
            vec![Value::Int(2), t("bb"), Value::Null],
        ]
    );
    assert_eq!(rows_of(&mut db, "SHOW TABLES"), vec![vec![t("p")]]);
    // The AUTO_INCREMENT counter survives the reopen (3 was used, then deleted).
    db.execute("INSERT INTO p (name) VALUES ('d')").unwrap();
    assert_eq!(
        rows_of(&mut db, "SELECT id, name FROM p WHERE id > 2"),
        vec![vec![Value::Int(4), t("d")]]
    );
    db.close().unwrap();

    // A second reopen sees the row written after the first one.
    let mut db = Database::open(&temp.0).unwrap();
    assert_eq!(rows_of(&mut db, "SELECT id FROM p").len(), 3);
    db.close().unwrap();
}
