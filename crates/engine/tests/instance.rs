//! `Instance`: the registry of the databases in one data folder.

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::thread;

use rustql_engine::{Database, Instance, QueryResult, StorageOptions, Value};

static COUNTER: AtomicU64 = AtomicU64::new(0);

/// A fresh, empty temp folder, removed on drop.
struct TempDir(PathBuf);

impl TempDir {
    fn new() -> TempDir {
        let n = COUNTER.fetch_add(1, Ordering::SeqCst);
        let p =
            std::env::temp_dir().join(format!("rustql-instance-test-{}-{n}", std::process::id()));
        let _ = fs::remove_dir_all(&p);
        TempDir(p)
    }

    fn path(&self) -> &Path {
        &self.0
    }

    fn file(&self, name: &str) -> PathBuf {
        self.0.join(name)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn open(dir: &TempDir, starting: Option<&str>) -> Arc<Instance> {
    Instance::open(dir.path(), starting, StorageOptions::default()).unwrap()
}

fn err<T: std::fmt::Debug>(r: rustql_engine::Result<T>) -> String {
    r.unwrap_err().to_string()
}

fn scalar(db: &Database, sql: &str) -> Value {
    match db.session().execute(sql).unwrap().pop().unwrap() {
        QueryResult::Rows { mut rows, .. } => rows.pop().unwrap().pop().unwrap(),
        other => panic!("{other:?}"),
    }
}

fn run(db: &Database, sql: &str) {
    db.session().execute(sql).unwrap();
}

/// Makes `<dir>/<name>.db` with a closed database holding `sql`'s effects.
fn make_db(dir: &TempDir, name: &str, sql: &str) {
    fs::create_dir_all(dir.path()).unwrap();
    let mut db = Database::open(&dir.file(&format!("{name}.db"))).unwrap();
    if !sql.is_empty() {
        db.execute(sql).unwrap();
    }
    db.close().unwrap();
}

#[test]
fn starting_database_is_created_and_listed() {
    let dir = TempDir::new();
    let inst = open(&dir, Some("shop"));
    assert_eq!(inst.names(), vec!["shop".to_string()]);
    assert_eq!(inst.starting(), Some("shop".to_string()));
    assert!(dir.file("shop.db").exists());
}

#[test]
fn other_db_files_are_opened_sorted_case_insensitively() {
    let dir = TempDir::new();
    make_db(&dir, "b", "");
    make_db(&dir, "A", "");
    let inst = open(&dir, Some("shop"));
    assert_eq!(inst.names(), vec!["A", "b", "shop"]);
    assert!(inst.warnings().is_empty(), "{:?}", inst.warnings());
}

#[test]
fn create_then_lease() {
    let dir = TempDir::new();
    let inst = open(&dir, None);
    assert_eq!(inst.create("Orders", false).unwrap(), 1);
    let l = inst.lease("ORDERS").unwrap();
    assert_eq!(l.name(), "Orders");
    assert_eq!(scalar(l.database(), "SELECT 1"), Value::Int(1));
    assert!(dir.file("Orders.db").exists());
}

#[test]
fn create_existing_any_case_is_1007() {
    let dir = TempDir::new();
    let inst = open(&dir, Some("shop"));
    assert_eq!(
        err(inst.create("SHOP", false)),
        "ERROR 1007: Can't create database 'SHOP'; database exists"
    );
    assert_eq!(inst.create("SHOP", true).unwrap(), 0);
    assert_eq!(inst.names(), vec!["shop"]);
}

#[test]
fn invalid_names_are_1102() {
    let dir = TempDir::new();
    let inst = open(&dir, None);
    let long = "a".repeat(65);
    for n in ["", "a-b", long.as_str(), "x.y"] {
        assert_eq!(
            err(inst.create(n, false)),
            format!("ERROR 1102: Incorrect database name '{n}'")
        );
        assert!(!rustql_engine::valid_database_name(n));
    }
    let ok = "a".repeat(64);
    assert_eq!(inst.create(&ok, false).unwrap(), 1);
    assert_eq!(inst.create("a$_9", false).unwrap(), 1);
    assert!(rustql_engine::valid_database_name("a$_9"));
}

#[test]
fn drop_returns_table_count_and_deletes_files() {
    let dir = TempDir::new();
    let inst = open(&dir, None);
    inst.create("d", false).unwrap();
    {
        let l = inst.lease("d").unwrap();
        run(l.database(), "CREATE TABLE t1 (a INT)");
        run(l.database(), "CREATE TABLE t2 (a INT)");
    }
    assert_eq!(
        inst.drop_database("d", false, None)
            .map_err(|e| e.0.to_string()),
        Ok(2)
    );
    assert!(!dir.file("d.db").exists());
    assert!(!dir.file("d.db.wal").exists());
    assert_eq!(err(inst.lease("d")), "ERROR 1049: Unknown database 'd'");
    assert!(inst.names().is_empty());
}

#[test]
fn drop_unknown_is_1008() {
    let dir = TempDir::new();
    let inst = open(&dir, None);
    let (e, back) = inst.drop_database("nope", false, None).unwrap_err();
    assert_eq!(
        e.to_string(),
        "ERROR 1008: Can't drop database 'nope'; database doesn't exist"
    );
    assert!(back.is_none());
    assert_eq!(
        inst.drop_database("nope", true, None)
            .map_err(|e| e.0.to_string()),
        Ok(0)
    );
}

#[test]
fn drop_in_use_by_another_lease_is_refused() {
    let dir = TempDir::new();
    let inst = open(&dir, None);
    inst.create("d", false).unwrap();
    let held = inst.lease("d").unwrap();
    let (e, back) = inst.drop_database("d", false, None).unwrap_err();
    assert_eq!(
        e.to_string(),
        "ERROR 1105: Database 'd' is in use by another connection"
    );
    assert!(back.is_none());
    // With its own lease too, the other one still blocks; the lease comes back.
    let mine = inst.lease("d").unwrap();
    let (e, back) = inst.drop_database("d", false, Some(mine)).unwrap_err();
    assert_eq!(e.code(), 1105);
    assert_eq!(back.unwrap().name(), "d");
    assert_eq!(scalar(held.database(), "SELECT 1"), Value::Int(1));
    assert!(dir.file("d.db").exists());
}

#[test]
fn drop_with_own_lease_succeeds() {
    let dir = TempDir::new();
    let inst = open(&dir, None);
    inst.create("d", false).unwrap();
    let l = inst.lease("d").unwrap();
    assert_eq!(
        inst.drop_database("d", false, Some(l))
            .map_err(|e| e.0.to_string()),
        Ok(0)
    );
    assert!(!dir.file("d.db").exists());
}

#[test]
fn drop_starting_database_clears_starting() {
    let dir = TempDir::new();
    let inst = open(&dir, Some("shop"));
    inst.drop_database("SHOP", false, None)
        .map_err(|e| e.0.to_string())
        .unwrap();
    assert_eq!(inst.starting(), None);
    assert!(inst.names().is_empty());
}

#[test]
fn rename_moves_files_and_keeps_data() {
    let dir = TempDir::new();
    let inst = open(&dir, None);
    inst.create("a", false).unwrap();
    {
        let l = inst.lease("a").unwrap();
        run(l.database(), "CREATE TABLE t (x INT)");
        run(l.database(), "INSERT INTO t VALUES (42)");
    }
    let r = inst
        .rename("a", "b", None)
        .map_err(|e| e.0.to_string())
        .unwrap();
    assert!(r.is_none());
    assert!(dir.file("b.db").exists());
    assert!(dir.file("b.db.wal").exists());
    assert!(!dir.file("a.db").exists());
    assert!(!dir.file("a.db.wal").exists());
    assert_eq!(inst.names(), vec!["b"]);
    let l = inst.lease("b").unwrap();
    assert_eq!(scalar(l.database(), "SELECT x FROM t"), Value::Int(42));
    assert_eq!(err(inst.lease("a")), "ERROR 1049: Unknown database 'a'");
}

#[test]
fn rename_errors() {
    let dir = TempDir::new();
    let inst = open(&dir, None);
    inst.create("a", false).unwrap();
    inst.create("c", false).unwrap();
    let e = |r: Result<
        Option<rustql_engine::Lease>,
        (rustql_engine::Error, Option<rustql_engine::Lease>),
    >| { r.unwrap_err().0.to_string() };
    assert_eq!(
        e(inst.rename("nope", "x", None)),
        "ERROR 1049: Unknown database 'nope'"
    );
    assert_eq!(
        e(inst.rename("a", "C", None)),
        "ERROR 1007: Can't create database 'C'; database exists"
    );
    assert_eq!(
        e(inst.rename("a", "b-c", None)),
        "ERROR 1102: Incorrect database name 'b-c'"
    );
    let held = inst.lease("a").unwrap();
    assert_eq!(
        e(inst.rename("a", "b", None)),
        "ERROR 1105: Database 'a' is in use by another connection"
    );
    drop(held);
    assert_eq!(inst.names(), vec!["a", "c"]);
}

#[test]
fn rename_case_only_changes_spelling() {
    let dir = TempDir::new();
    let inst = open(&dir, Some("shop"));
    inst.rename("shop", "Shop", None)
        .map_err(|e| e.0.to_string())
        .unwrap();
    assert_eq!(inst.names(), vec!["Shop"]);
    assert_eq!(inst.starting(), Some("Shop".to_string()));
    assert_eq!(inst.lease("SHOP").unwrap().name(), "Shop");
    assert!(dir.file("Shop.db").exists());
}

#[test]
fn rename_with_own_lease_returns_new_lease() {
    let dir = TempDir::new();
    let inst = open(&dir, None);
    inst.create("a", false).unwrap();
    let own = inst.lease("a").unwrap();
    let l = inst
        .rename("a", "b", Some(own))
        .map_err(|e| e.0.to_string())
        .unwrap()
        .unwrap();
    assert_eq!(l.name(), "b");
    assert_eq!(scalar(l.database(), "SELECT 1"), Value::Int(1));
    // The new lease counts: dropping b by someone else is refused.
    assert_eq!(
        inst.drop_database("b", false, None).unwrap_err().0.code(),
        1105
    );
}

#[test]
fn bad_file_is_skipped_with_warning_and_protected() {
    let dir = TempDir::new();
    fs::create_dir_all(dir.path()).unwrap();
    fs::write(dir.file("old.db"), b"garbage").unwrap();
    let inst = open(&dir, None);
    assert!(!inst.names().iter().any(|n| n == "old"));
    let w = inst.warnings();
    assert!(w.iter().any(|l| l.contains("old.db")), "{w:?}");
    assert_eq!(
        err(inst.create("old", false)),
        "ERROR 1007: Can't create database 'old'; database exists"
    );
    assert_eq!(
        err(inst.create("OLD", false)).split(':').next(),
        Some("ERROR 1007")
    );
    inst.create("x", false).unwrap();
    assert_eq!(
        inst.rename("x", "old", None).unwrap_err().0.to_string(),
        "ERROR 1007: Can't create database 'old'; database exists"
    );
    assert_eq!(fs::read(dir.file("old.db")).unwrap(), b"garbage");
}

#[test]
fn invalid_file_stem_is_ignored_with_warning() {
    let dir = TempDir::new();
    make_db(&dir, "my-data", "");
    let inst = open(&dir, None);
    assert!(inst.names().is_empty());
    let w = inst.warnings();
    assert!(w.iter().any(|l| l.contains("my-data.db")), "{w:?}");
}

#[test]
fn orphan_log_is_deleted_at_start() {
    let dir = TempDir::new();
    make_db(
        &dir,
        "b",
        "CREATE TABLE t (x INT); INSERT INTO t VALUES (7)",
    );
    make_db(&dir, "a", "");
    // A rename that crashed between its two file renames: `b.db` was closed
    // cleanly, and its log is still named after `a`.
    fs::remove_file(dir.file("b.db.wal")).unwrap();
    fs::remove_file(dir.file("a.db")).unwrap();
    assert!(dir.file("a.db.wal").exists());
    let inst = open(&dir, None);
    assert_eq!(inst.names(), vec!["b"]);
    assert!(!dir.file("a.db.wal").exists());
    let w = inst.warnings();
    assert!(w.iter().any(|l| l.contains("a.db.wal")), "{w:?}");
    let l = inst.lease("b").unwrap();
    assert_eq!(scalar(l.database(), "SELECT x FROM t"), Value::Int(7));
}

#[test]
fn crash_between_drop_deletes_leaves_orphan_log() {
    let dir = TempDir::new();
    make_db(
        &dir,
        "d",
        "CREATE TABLE t (x INT); INSERT INTO t VALUES (5)",
    );
    // A drop that crashed after deleting the data file, before the log.
    fs::remove_file(dir.file("d.db")).unwrap();
    assert!(dir.file("d.db.wal").exists());
    let inst = open(&dir, None);
    assert!(inst.names().is_empty());
    assert!(!dir.file("d.db.wal").exists());
    let w = inst.warnings();
    assert!(w.iter().any(|l| l.contains("d.db.wal")), "{w:?}");
    assert_eq!(inst.create("d", false).unwrap(), 1);
    assert_eq!(
        inst.lease("d").unwrap().database().table_count().unwrap(),
        0
    );
}

#[test]
fn undeletable_orphan_log_is_a_warning() {
    let dir = TempDir::new();
    fs::create_dir_all(dir.file("x.db.wal")).unwrap();
    let inst = open(&dir, Some("shop"));
    assert_eq!(inst.names(), vec!["shop"]);
    let w = inst.warnings();
    assert!(w.iter().any(|l| l.contains("x.db.wal")), "{w:?}");
}

#[test]
fn case_only_rename_never_moves_over_a_skipped_file() {
    let dir = TempDir::new();
    make_db(&dir, "Shop", "");
    make_db(&dir, "shop", "");
    let before = fs::read(dir.file("shop.db")).unwrap();
    if !dir.file("Shop.db").exists() || fs::read_dir(dir.path()).unwrap().count() < 4 {
        return; // a case-insensitive file system: one file, nothing to test
    }
    let inst = open(&dir, None);
    // Sorted listing: `Shop.db` opens, `shop.db` is skipped.
    assert_eq!(inst.names(), vec!["Shop"]);
    assert_eq!(
        inst.rename("Shop", "shop", None).unwrap_err().0.to_string(),
        "ERROR 1007: Can't create database 'shop'; database exists"
    );
    assert_eq!(fs::read(dir.file("shop.db")).unwrap(), before);
    assert_eq!(inst.names(), vec!["Shop"]);
}

/// A failed rename reopens the database; that must not unprotect a skipped
/// file that differs from it only in case.
#[test]
fn failed_rename_keeps_a_skipped_case_variant_protected() {
    let dir = TempDir::new();
    make_db(&dir, "Shop", "");
    make_db(&dir, "shop", "");
    if !dir.file("Shop.db").exists() || fs::read_dir(dir.path()).unwrap().count() < 4 {
        return; // a case-insensitive file system: one file, nothing to test
    }
    let inst = open(&dir, None);
    assert_eq!(inst.names(), vec!["Shop"]);
    // A directory where the stray log under the new name would be removed:
    // the rename fails after the close and reopens `Shop`.
    fs::create_dir(dir.file("z.db.wal")).unwrap();
    assert!(inst.rename("Shop", "z", None).is_err());
    assert_eq!(inst.names(), vec!["Shop"]);
    inst.drop_database("Shop", false, None).unwrap();
    assert_eq!(
        err(inst.create("SHOP", false)),
        "ERROR 1007: Can't create database 'SHOP'; database exists"
    );
}

#[test]
fn stray_log_is_not_replayed_on_create() {
    let dir = TempDir::new();
    let src = TempDir::new();
    fs::create_dir_all(src.path()).unwrap();
    // A non-empty log: the database is dropped without closing.
    {
        let mut db = Database::open(&src.file("s.db")).unwrap();
        db.execute("CREATE TABLE t (x INT); INSERT INTO t VALUES (1)")
            .unwrap();
        drop(db);
    }
    let log = fs::read(src.file("s.db.wal")).unwrap();
    assert!(!log.is_empty());
    let inst = open(&dir, None);
    fs::write(dir.file("x.db.wal"), &log).unwrap();
    assert_eq!(inst.create("x", false).unwrap(), 1);
    let l = inst.lease("x").unwrap();
    assert_eq!(l.database().table_count().unwrap(), 0);
}

#[test]
fn globals_are_shared_across_the_instance() {
    let dir = TempDir::new();
    let inst = open(&dir, None);
    inst.create("a", false).unwrap();
    inst.create("b", false).unwrap();
    let q = "SELECT @@global.innodb_stats_auto_recalc";
    let a = inst.lease("a").unwrap();
    let b = inst.lease("b").unwrap();
    assert_eq!(scalar(b.database(), q), Value::Int(1));
    run(a.database(), "SET GLOBAL innodb_stats_auto_recalc = OFF");
    assert_eq!(scalar(b.database(), q), Value::Int(0));
    inst.create("c", false).unwrap();
    assert_eq!(
        scalar(inst.lease("c").unwrap().database(), q),
        Value::Int(0)
    );
    let mut scratch = inst.scratch_session();
    match scratch.execute(q).unwrap().pop().unwrap() {
        QueryResult::Rows { rows, .. } => assert_eq!(rows[0][0], Value::Int(0)),
        other => panic!("{other:?}"),
    }
}

#[test]
fn status_reports_sizes_tables_format() {
    let dir = TempDir::new();
    let inst = open(&dir, Some("shop"));
    inst.create("other", false).unwrap();
    run(
        inst.lease("shop").unwrap().database(),
        "CREATE TABLE t (x INT)",
    );
    let all = inst.status(None).unwrap();
    assert_eq!(
        all.iter().map(|s| s.name.as_str()).collect::<Vec<_>>(),
        vec!["other", "shop"]
    );
    let shop = inst.status(Some("sh%")).unwrap();
    assert_eq!(shop.len(), 1);
    let s = &shop[0];
    assert_eq!(s.name, "shop");
    assert_eq!(s.tables, 1);
    assert_eq!(
        s.data_length,
        fs::metadata(dir.file("shop.db")).unwrap().len()
    );
    assert_eq!(
        s.log_length,
        fs::metadata(dir.file("shop.db.wal")).unwrap().len()
    );
    assert_eq!(s.format, 5);
    assert_eq!(
        s.created,
        fs::metadata(dir.file("shop.db")).unwrap().created().ok()
    );
    assert_eq!(inst.status(Some("SH%")).unwrap().len(), 1);
}

#[test]
fn connection_ids_count_up() {
    let dir = TempDir::new();
    let inst = open(&dir, None);
    assert_eq!(inst.next_connection_id(), 1);
    assert_eq!(inst.next_connection_id(), 2);
    assert_eq!(inst.next_connection_id(), 3);
}

#[test]
fn concurrent_lease_and_drop_never_lease_a_closed_database() {
    let dir = TempDir::new();
    let inst = open(&dir, None);
    thread::scope(|s| {
        let i = &inst;
        s.spawn(move || {
            for _ in 0..200 {
                let _ = i.create("d", true).unwrap();
                match i.drop_database("d", true, None) {
                    Ok(_) => {}
                    Err((e, _)) => assert_eq!(e.code(), 1105, "{e}"),
                }
            }
        });
        s.spawn(move || {
            for _ in 0..200 {
                match i.lease("d") {
                    Ok(l) => {
                        let r = l.database().session().execute("SELECT 1").unwrap();
                        assert_eq!(r.len(), 1);
                    }
                    Err(e) => assert_eq!(e.code(), 1049, "{e}"),
                }
            }
        });
    });
}

#[test]
fn own_lease_on_another_database_is_refused_and_comes_back() {
    let dir = TempDir::new();
    let inst = open(&dir, None);
    inst.create("a", false).unwrap();
    inst.create("b", false).unwrap();
    let (e, back) = inst
        .drop_database("a", false, Some(inst.lease("b").unwrap()))
        .unwrap_err();
    assert_eq!(e.code(), 1105);
    assert_eq!(back.unwrap().name(), "b");
    let (e, back) = inst
        .rename("a", "c", Some(inst.lease("b").unwrap()))
        .unwrap_err();
    assert_eq!(e.code(), 1105);
    assert_eq!(back.unwrap().name(), "b");
    assert_eq!(inst.names(), vec!["a", "b"]);
}

#[test]
fn owned_session_outliving_its_lease_blocks_drop() {
    let dir = TempDir::new();
    let inst = open(&dir, None);
    inst.create("d", false).unwrap();
    let s = inst.lease("d").unwrap().database().owned_session();
    let (e, _) = inst.drop_database("d", false, None).unwrap_err();
    assert_eq!(
        e.to_string(),
        "ERROR 1105: Database 'd' is in use by another connection"
    );
    drop(s);
    assert_eq!(
        inst.drop_database("d", false, None)
            .map_err(|e| e.0.to_string()),
        Ok(0)
    );
}

#[test]
fn show_tables_from_without_accounts() {
    let dir = TempDir::new();
    let inst = open(&dir, None);
    inst.create("shop", false).unwrap();
    inst.create("blog", false).unwrap();
    let mut c = rustql_engine::Connection::new(Arc::clone(&inst));
    let rows = |c: &mut rustql_engine::Connection, sql: &str| match c
        .execute_batch(sql)
        .results
        .pop()
        .unwrap()
        .result
    {
        QueryResult::Rows { columns, rows } => (
            columns,
            rows.iter().map(|r| r[0].to_string()).collect::<Vec<_>>(),
        ),
        other => panic!("{other:?}"),
    };
    assert_eq!(
        c.execute_batch("SHOW TABLES").error.unwrap().to_string(),
        "ERROR 1046: No database selected"
    );
    assert!(
        c.execute_batch(
            "USE shop; CREATE TABLE orders (a INT); CREATE TABLE items (a INT); USE blog"
        )
        .error
        .is_none()
    );
    let (cols, names) = rows(&mut c, "SHOW TABLES FROM SHOP");
    assert_eq!(cols, vec!["Tables_in_shop"]);
    assert_eq!(names, vec!["items", "orders"]);
    assert_eq!(c.database(), Some("blog"));
    assert_eq!(
        c.execute_batch("SHOW TABLES IN nope")
            .error
            .unwrap()
            .to_string(),
        "ERROR 1049: Unknown database 'nope'"
    );
}

// ---- reads of other databases (milestone 10, task 3) ----

use rustql_engine::Connection;
use rustql_engine::grants::AccountKey;

fn conn_ok(c: &mut Connection, sql: &str) {
    let out = c.execute_batch(sql);
    assert!(out.error.is_none(), "{sql}: {:?}", out.error);
}

fn conn_err(c: &mut Connection, sql: &str) -> String {
    match c.execute_batch(sql).error {
        Some(e) => e.to_string(),
        None => panic!("{sql}: expected an error"),
    }
}

/// The rows of `sql`'s last result, each joined with `|`.
fn conn_rows(c: &mut Connection, sql: &str) -> Vec<String> {
    let out = c.execute_batch(sql);
    assert!(out.error.is_none(), "{sql}: {:?}", out.error);
    match &out.results.last().unwrap().result {
        QueryResult::Rows { rows, .. } => rows
            .iter()
            .map(|r| {
                r.iter()
                    .map(|v| v.to_string())
                    .collect::<Vec<_>>()
                    .join("|")
            })
            .collect(),
        other => panic!("{other:?}"),
    }
}

/// An instance starting in `main`, with `other.t` holding the row 1, and a
/// first connection (in `main`).
fn two_dbs(dir: &TempDir) -> (Arc<Instance>, Connection) {
    let inst = open(dir, Some("main"));
    let mut c = Connection::new(Arc::clone(&inst));
    conn_ok(
        &mut c,
        "CREATE TABLE t (a INT); INSERT INTO t VALUES (1); \
         CREATE DATABASE other; USE other; CREATE TABLE t (a INT); \
         INSERT INTO t VALUES (1); USE main",
    );
    (inst, c)
}

/// A connection in database `db`.
fn conn_in(inst: &Arc<Instance>, db: &str) -> Connection {
    let mut c = Connection::new(Arc::clone(inst));
    conn_ok(&mut c, &format!("USE {db}"));
    c
}

#[test]
fn other_db_snapshot_stable_in_rr() {
    let dir = TempDir::new();
    let (inst, mut a) = two_dbs(&dir);
    let mut b = conn_in(&inst, "other");
    conn_ok(
        &mut a,
        "SET SESSION TRANSACTION ISOLATION LEVEL REPEATABLE READ; BEGIN",
    );
    assert_eq!(conn_rows(&mut a, "SELECT a FROM other.t"), ["1"]);
    conn_ok(&mut b, "INSERT INTO t VALUES (2)");
    assert_eq!(conn_rows(&mut a, "SELECT a FROM other.t ORDER BY a"), ["1"]);
    conn_ok(&mut a, "COMMIT");
    assert_eq!(
        conn_rows(&mut a, "SELECT a FROM other.t ORDER BY a"),
        ["1", "2"]
    );
}

#[test]
fn other_db_snapshot_per_statement_in_rc() {
    let dir = TempDir::new();
    let (inst, mut a) = two_dbs(&dir);
    let mut b = conn_in(&inst, "other");
    conn_ok(
        &mut a,
        "SET SESSION TRANSACTION ISOLATION LEVEL READ COMMITTED; BEGIN",
    );
    assert_eq!(conn_rows(&mut a, "SELECT a FROM other.t"), ["1"]);
    conn_ok(&mut b, "INSERT INTO t VALUES (2)");
    assert_eq!(
        conn_rows(&mut a, "SELECT a FROM other.t ORDER BY a"),
        ["1", "2"]
    );
    conn_ok(&mut a, "COMMIT");
}

#[test]
fn ddl_waits_for_reader_of_other_db() {
    let dir = TempDir::new();
    let (inst, mut a) = two_dbs(&dir);
    // The current-database case, for the error to match.
    let mut b_main = conn_in(&inst, "main");
    conn_ok(&mut b_main, "SET SESSION innodb_lock_wait_timeout = 1");
    conn_ok(&mut a, "BEGIN");
    assert_eq!(conn_rows(&mut a, "SELECT a FROM t"), ["1"]);
    let local = conn_err(&mut b_main, "CREATE INDEX ix ON t (a)");
    assert_eq!(
        local,
        "ERROR 1205: Lock wait timeout exceeded; try restarting transaction"
    );
    conn_ok(&mut a, "COMMIT");

    let mut b = conn_in(&inst, "other");
    conn_ok(&mut b, "SET SESSION innodb_lock_wait_timeout = 1");
    conn_ok(
        &mut a,
        "SET SESSION TRANSACTION ISOLATION LEVEL REPEATABLE READ; BEGIN",
    );
    assert_eq!(conn_rows(&mut a, "SELECT a FROM other.t"), ["1"]);
    assert_eq!(conn_err(&mut b, "CREATE INDEX ix ON t (a)"), local);
    assert_eq!(conn_err(&mut b, "CREATE TABLE u (a INT)"), local);
    conn_ok(&mut a, "COMMIT");
    conn_ok(&mut b, "CREATE INDEX ix ON t (a)");
    // An autocommit read holds nothing once it has run.
    assert_eq!(conn_rows(&mut a, "SELECT a FROM other.t"), ["1"]);
    conn_ok(&mut b, "DROP INDEX ix ON t");
}

#[test]
fn drop_waits_for_reader_of_other_db() {
    let dir = TempDir::new();
    let (inst, mut a) = two_dbs(&dir);
    let mut b = conn_in(&inst, "main");
    conn_ok(&mut a, "BEGIN");
    assert_eq!(conn_rows(&mut a, "SELECT a FROM other.t"), ["1"]);
    // As against a database another connection holds a lease on.
    let in_use = "ERROR 1105: Database 'other' is in use by another connection";
    assert_eq!(conn_err(&mut b, "DROP DATABASE other"), in_use);
    assert_eq!(conn_err(&mut b, "RENAME DATABASE other TO renamed"), in_use);
    conn_ok(&mut a, "COMMIT");
    // An autocommit read releases it at its end.
    assert_eq!(conn_rows(&mut a, "SELECT a FROM other.t"), ["1"]);
    conn_ok(&mut b, "DROP DATABASE other");
    assert_eq!(
        conn_err(&mut a, "SELECT a FROM other.t"),
        "ERROR 1049: Unknown database 'other'"
    );
}

fn login(inst: &Arc<Instance>, user: &str) -> Connection {
    let mut c = Connection::new(Arc::clone(inst));
    c.login(
        AccountKey {
            user: user.to_string(),
            host: "%".to_string(),
        },
        "localhost",
    );
    c
}

#[test]
fn cross_db_privilege() {
    let dir = TempDir::new();
    let inst = open(&dir, None);
    inst.enable_accounts(Some("pw")).unwrap();
    let mut root = login(&inst, "root");
    conn_ok(
        &mut root,
        "CREATE DATABASE shop; USE shop; CREATE TABLE t (a INT); \
         CREATE DATABASE other; USE other; CREATE TABLE t (a INT); INSERT INTO t VALUES (7); \
         CREATE USER ana; GRANT SELECT ON shop.* TO ana",
    );
    let mut ana = login(&inst, "ana");
    conn_ok(&mut ana, "USE shop");
    assert_eq!(
        conn_err(&mut ana, "SELECT * FROM other.t"),
        "ERROR 1142: SELECT command denied to user 'ana'@'localhost' for table 't'"
    );
    conn_ok(&mut root, "GRANT SELECT ON other.t TO ana");
    assert_eq!(conn_rows(&mut ana, "SELECT * FROM other.t"), ["7"]);
}

#[test]
fn mysql_grant_tables_readable() {
    let dir = TempDir::new();
    let inst = open(&dir, None);
    inst.enable_accounts(Some("pw")).unwrap();
    let mut root = login(&inst, "root");
    conn_ok(
        &mut root,
        "CREATE DATABASE qualified_names; USE qualified_names",
    );
    assert_eq!(
        conn_rows(&mut root, "SELECT User, Host FROM mysql.user"),
        ["root|%"]
    );
}
