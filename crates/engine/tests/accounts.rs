//! The `mysql` database: grant tables, root bootstrap, recovery, protection.

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use rustql_engine::grants::AccountKey;
use rustql_engine::password::hash_password;
use rustql_engine::{Connection, Database, Instance, QueryResult, StorageOptions, Value};

static COUNTER: AtomicU64 = AtomicU64::new(0);

/// A fresh, empty temp folder, removed on drop.
struct TempDir(PathBuf);

impl TempDir {
    fn new() -> TempDir {
        let n = COUNTER.fetch_add(1, Ordering::SeqCst);
        let p =
            std::env::temp_dir().join(format!("rustql-accounts-test-{}-{n}", std::process::id()));
        let _ = fs::remove_dir_all(&p);
        TempDir(p)
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn open(dir: &TempDir) -> Arc<Instance> {
    Instance::open(dir.path(), None, StorageOptions::default()).unwrap()
}

fn key(user: &str, host: &str) -> AccountKey {
    AccountKey {
        user: user.to_string(),
        host: host.to_string(),
    }
}

fn root_auth(inst: &Instance, host_loopback: bool) -> String {
    inst.grants()
        .unwrap()
        .login("root", host_loopback)
        .unwrap()
        .auth
        .clone()
}

fn exec(inst: &Instance, sql: &str) {
    inst.with_accounts(|s| s.execute(sql).map(drop)).unwrap();
}

fn all_n(user: &str) -> String {
    format!(
        "INSERT INTO user VALUES ('%','{user}','','N','N','N','N','N','N','N','N','N','N','N','N')"
    )
}

fn err(c: &mut Connection, sql: &str) -> String {
    c.execute_batch(sql)
        .error
        .expect("expected an error")
        .to_string()
}

const DENIED: &str = "ERROR 3552: Access to system schema 'mysql' is rejected.";

#[test]
fn enable_creates_mysql_and_root() {
    let dir = TempDir::new();
    let inst = open(&dir);
    inst.enable_accounts(Some("pw")).unwrap();
    assert!(dir.path().join("mysql.db").exists());
    let mut c = Connection::new(Arc::clone(&inst));
    let out = c.execute_batch("SHOW DATABASES");
    match &out.results[0].result {
        QueryResult::Rows { rows, .. } => {
            assert!(
                rows.contains(&vec![Value::Text("mysql".into())]),
                "{rows:?}"
            )
        }
        other => panic!("{other:?}"),
    }
    assert_eq!(root_auth(&inst, false), hash_password("pw"));
    assert_eq!(
        inst.grants()
            .unwrap()
            .show_grants(&key("root", "%"))
            .unwrap(),
        vec!["GRANT ALL PRIVILEGES ON *.* TO `root`@`%` WITH GRANT OPTION".to_string()]
    );
    // The held lease never blocks `USE mysql`.
    assert!(c.execute_batch("USE mysql").error.is_none());
}

#[test]
fn enable_without_password_gives_empty_root() {
    let dir = TempDir::new();
    let inst = open(&dir);
    inst.enable_accounts(None).unwrap();
    assert_eq!(root_auth(&inst, false), "");
}

#[test]
fn restart_keeps_accounts_and_password_recovers() {
    let dir = TempDir::new();
    {
        let inst = open(&dir);
        inst.enable_accounts(Some("pw")).unwrap();
        exec(&inst, &all_n("ana"));
        assert!(inst.grants().unwrap().exists(&key("ana", "%")));
    }
    {
        let inst = open(&dir);
        inst.enable_accounts(None).unwrap();
        assert_eq!(root_auth(&inst, false), hash_password("pw"));
        assert!(inst.grants().unwrap().exists(&key("ana", "%")));
    }
    {
        let inst = open(&dir);
        inst.enable_accounts(Some("new")).unwrap();
        assert_eq!(root_auth(&inst, false), hash_password("new"));
        assert!(inst.grants().unwrap().exists(&key("ana", "%")));
    }
}

#[test]
fn recovery_resets_root_localhost_too() {
    let dir = TempDir::new();
    let inst = open(&dir);
    inst.enable_accounts(Some("pw")).unwrap();
    exec(
        &inst,
        "INSERT INTO user VALUES ('localhost','root','*OTHER','N','N','N','N','N','N','N','N','N','N','N','N')",
    );
    drop(inst);
    let inst = open(&dir);
    inst.enable_accounts(Some("x")).unwrap();
    let g = inst.grants().unwrap();
    for loopback in [false, true] {
        let r = g.login("root", loopback).unwrap();
        assert_eq!(r.auth, hash_password("x"));
        assert!(r.global_grant);
    }
    for host in ["%", "localhost"] {
        assert_eq!(
            g.show_grants(&key("root", host)).unwrap(),
            vec![format!(
                "GRANT ALL PRIVILEGES ON *.* TO `root`@`{host}` WITH GRANT OPTION"
            )]
        );
    }
}

#[test]
fn bad_rows_are_skipped_with_warning() {
    let dir = TempDir::new();
    let inst = open(&dir);
    inst.enable_accounts(None).unwrap();
    exec(
        &inst,
        "INSERT INTO user VALUES ('10.0.0.%','far','','N','N','N','N','N','N','N','N','N','N','N','N')",
    );
    exec(
        &inst,
        "INSERT INTO user VALUES ('%','odd','','X','N','N','N','N','N','N','N','N','N','N','N')",
    );
    inst.reload_grants().unwrap();
    let g = inst.grants().unwrap();
    assert!(!g.exists(&key("far", "10.0.0.%")));
    assert!(!g.exists(&key("odd", "%")));
    let w: Vec<String> = inst
        .warnings()
        .into_iter()
        .filter(|l| l.contains("mysql.user"))
        .collect();
    assert_eq!(w.len(), 2, "{w:?}");
    assert!(w.iter().any(|l| l.contains("far")));
    assert!(w.iter().any(|l| l.contains("odd")));
}

#[test]
fn unexpected_columns_refuse_to_start() {
    let dir = TempDir::new();
    fs::create_dir_all(dir.path()).unwrap();
    let mut db = Database::open(&dir.path().join("mysql.db")).unwrap();
    db.execute("CREATE TABLE user (a INT)").unwrap();
    db.close().unwrap();
    let inst = open(&dir);
    let e = inst.enable_accounts(None).unwrap_err().to_string();
    assert!(e.contains("mysql.user has unexpected columns"), "{e}");
    assert!(inst.grants().is_none());
}

#[test]
fn mysql_is_protected() {
    let dir = TempDir::new();
    let inst = open(&dir);
    inst.enable_accounts(None).unwrap();
    let mut c = Connection::new(Arc::clone(&inst));
    assert!(c.execute_batch("CREATE DATABASE shop").error.is_none());
    assert_eq!(err(&mut c, "DROP DATABASE mysql"), DENIED);
    assert_eq!(err(&mut c, "DROP DATABASE IF EXISTS MySQL"), DENIED);
    assert_eq!(err(&mut c, "RENAME DATABASE mysql TO m2"), DENIED);
    assert_eq!(err(&mut c, "RENAME DATABASE shop TO MYSQL"), DENIED);
    assert!(c.execute_batch("USE mysql").error.is_none());
    assert_eq!(err(&mut c, "DROP TABLE user"), DENIED);
    assert_eq!(err(&mut c, "CREATE INDEX i ON db (User)"), DENIED);
    assert_eq!(err(&mut c, "DROP INDEX PRIMARY ON tables_priv"), DENIED);
    assert_eq!(err(&mut c, "RENAME DATABASE mysql TO m2"), DENIED);
    assert!(
        c.execute_batch("CREATE TABLE extra (a INT)")
            .error
            .is_none()
    );
    assert!(c.execute_batch("DROP TABLE extra").error.is_none());
}

#[test]
fn without_accounts_nothing_changes() {
    let dir = TempDir::new();
    let inst = open(&dir);
    assert!(inst.grants().is_none());
    let mut c = Connection::new(Arc::clone(&inst));
    assert!(c.execute_batch("CREATE DATABASE mysql").error.is_none());
    assert!(c.execute_batch("USE mysql").error.is_none());
    assert!(c.execute_batch("CREATE TABLE user (a INT)").error.is_none());
    assert!(c.execute_batch("DROP TABLE user").error.is_none());
    assert!(c.execute_batch("DROP DATABASE mysql").error.is_none());
    assert!(!dir.path().join("mysql.db").exists());
    assert!(inst.grants().is_none());
}
