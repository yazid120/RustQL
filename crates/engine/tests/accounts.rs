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
        "INSERT INTO user VALUES ('%','{user}','','N','N','N','N','N','N','N','N','N','N','N','N','N')"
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
        "INSERT INTO user VALUES ('localhost','root','*OTHER','N','N','N','N','N','N','N','N','N','N','N','N','N')",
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
        "INSERT INTO user VALUES ('10.0.0.%','far','','N','N','N','N','N','N','N','N','N','N','N','N','N')",
    );
    exec(
        &inst,
        "INSERT INTO user VALUES ('%','odd','','X','N','N','N','N','N','N','N','N','N','N','N','N')",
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

// ---- account and privilege statements (milestone 9, task 4) ----

fn setup() -> (TempDir, Arc<Instance>) {
    let dir = TempDir::new();
    let inst = open(&dir);
    inst.enable_accounts(Some("pw")).unwrap();
    (dir, inst)
}

fn as_user(inst: &Arc<Instance>, user: &str, host: &str) -> Connection {
    let mut c = Connection::new(Arc::clone(inst));
    c.login(key(user, host), "localhost");
    c
}

fn root(inst: &Arc<Instance>) -> Connection {
    as_user(inst, "root", "%")
}

fn ok(c: &mut Connection, sql: &str) {
    let out = c.execute_batch(sql);
    assert!(out.error.is_none(), "{sql}: {:?}", out.error);
}

fn lines(c: &mut Connection, sql: &str) -> Vec<String> {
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

fn shop(c: &mut Connection) {
    ok(c, "CREATE DATABASE shop");
    ok(c, "USE shop");
    ok(c, "CREATE TABLE orders (a INT)");
    ok(c, "CREATE TABLE t (a INT)");
}

#[test]
fn create_grant_show_revoke_drop() {
    let (_d, inst) = setup();
    let mut r = root(&inst);
    shop(&mut r);
    ok(&mut r, "CREATE USER ana IDENTIFIED BY 'pw'");
    ok(
        &mut r,
        "GRANT SELECT, INSERT ON shop.* TO ana WITH GRANT OPTION",
    );
    ok(&mut r, "GRANT ALL ON shop.orders TO ana");
    assert_eq!(
        lines(&mut r, "SHOW GRANTS FOR ana"),
        vec![
            "GRANT USAGE ON *.* TO `ana`@`%`",
            "GRANT SELECT, INSERT ON `shop`.* TO `ana`@`%` WITH GRANT OPTION",
            "GRANT ALL PRIVILEGES ON `shop`.`orders` TO `ana`@`%`",
        ]
    );
    ok(&mut r, "REVOKE INSERT ON shop.* FROM ana");
    assert_eq!(
        lines(&mut r, "SHOW GRANTS FOR ana")[1],
        "GRANT SELECT ON `shop`.* TO `ana`@`%` WITH GRANT OPTION"
    );
    ok(&mut r, "DROP USER ana");
    assert_eq!(
        err(&mut r, "SHOW GRANTS FOR ana"),
        "ERROR 1141: There is no such grant defined for user 'ana' on host '%'"
    );
}

#[test]
fn account_errors() {
    let (_d, inst) = setup();
    let mut r = root(&inst);
    shop(&mut r);
    ok(&mut r, "CREATE USER ana");
    assert_eq!(
        err(&mut r, "CREATE USER ana"),
        "ERROR 1396: Operation CREATE USER failed for 'ana'@'%'"
    );
    assert_eq!(
        err(&mut r, "DROP USER bo"),
        "ERROR 1396: Operation DROP USER failed for 'bo'@'%'"
    );
    ok(&mut r, "CREATE USER IF NOT EXISTS ana");
    ok(&mut r, "DROP USER IF EXISTS bo");
    assert_eq!(
        err(&mut r, "CREATE USER 'x'@'10.0.0.1'"),
        "ERROR 1105: Only '%' and 'localhost' hosts are supported"
    );
    assert_eq!(
        err(&mut r, "GRANT SELECT ON *.* TO nobody"),
        "ERROR 1410: You are not allowed to create a user with GRANT"
    );
    assert_eq!(
        err(&mut r, "GRANT RELOAD ON shop.* TO ana"),
        "ERROR 1221: Incorrect usage of DB GRANT and GLOBAL PRIVILEGES"
    );
    assert_eq!(
        err(&mut r, "GRANT SELECT ON shop.nope TO ana"),
        "ERROR 1146: Table 'shop.nope' doesn't exist"
    );
    assert_eq!(
        err(&mut r, "REVOKE DELETE ON shop.* FROM ana"),
        "ERROR 1141: There is no such grant defined for user 'ana' on host '%'"
    );
    assert_eq!(
        err(&mut r, "REVOKE DELETE ON shop.t FROM ana"),
        "ERROR 1147: There is no such grant defined for user 'ana' on host '%' on table 't'"
    );
}

#[test]
fn privilege_on_account_statements() {
    let (_d, inst) = setup();
    let mut r = root(&inst);
    ok(&mut r, "CREATE USER ana");
    let mut a = as_user(&inst, "ana", "%");
    assert_eq!(
        err(&mut a, "CREATE USER bo"),
        "ERROR 1227: Access denied; you need (at least one of) the CREATE USER privilege(s) for this operation"
    );
    ok(&mut a, "SET PASSWORD = 'new'");
    let g = inst.grants().unwrap();
    assert_eq!(g.login("ana", false).unwrap().auth, hash_password("new"));
    assert!(err(&mut a, "ALTER USER root IDENTIFIED BY 'x'").starts_with("ERROR 1227:"));
    assert_eq!(
        err(&mut a, "FLUSH PRIVILEGES"),
        "ERROR 1227: Access denied; you need (at least one of) the RELOAD privilege(s) for this operation"
    );
    assert_eq!(
        err(&mut a, "SHOW GRANTS FOR root"),
        "ERROR 1044: Access denied for user 'ana'@'localhost' to database 'mysql'"
    );
    assert_eq!(
        lines(&mut a, "SHOW GRANTS"),
        vec!["GRANT USAGE ON *.* TO `ana`@`%`"]
    );
}

#[test]
fn grant_needs_grant_option() {
    let (_d, inst) = setup();
    let mut r = root(&inst);
    shop(&mut r);
    ok(&mut r, "CREATE USER ana");
    ok(&mut r, "CREATE USER bo");
    ok(&mut r, "GRANT SELECT ON shop.* TO ana");
    let mut a = as_user(&inst, "ana", "%");
    let denied = "ERROR 1044: Access denied for user 'ana'@'localhost' to database 'shop'";
    assert_eq!(err(&mut a, "GRANT SELECT ON shop.* TO bo"), denied);
    ok(&mut r, "GRANT SELECT ON shop.* TO ana WITH GRANT OPTION");
    ok(&mut a, "GRANT SELECT ON shop.* TO bo");
    assert_eq!(err(&mut a, "GRANT DELETE ON shop.* TO bo"), denied);
}

#[test]
fn rename_moves_grants_and_live_connection_loses_them() {
    let (_d, inst) = setup();
    let mut r = root(&inst);
    shop(&mut r);
    ok(&mut r, "CREATE USER ana");
    ok(&mut r, "GRANT SELECT ON shop.* TO ana");
    let mut a = as_user(&inst, "ana", "%");
    ok(&mut a, "USE shop");
    ok(&mut r, "RENAME USER ana TO anna");
    assert!(
        lines(&mut r, "SHOW GRANTS FOR anna")
            .contains(&"GRANT SELECT ON `shop`.* TO `anna`@`%`".to_string())
    );
    assert!(!inst.grants().unwrap().exists(&key("ana", "%")));
    assert_eq!(
        err(&mut a, "SHOW GRANTS"),
        "ERROR 1141: There is no such grant defined for user 'ana' on host '%'"
    );
    assert_eq!(
        err(&mut a, "SELECT * FROM t"),
        "ERROR 1142: SELECT command denied to user 'ana'@'localhost' for table 't'"
    );
}

#[test]
fn user_functions() {
    let (_d, inst) = setup();
    let mut r = root(&inst);
    shop(&mut r);
    ok(&mut r, "CREATE USER ana");
    let mut a = as_user(&inst, "ana", "%");
    assert_eq!(
        lines(&mut a, "SELECT USER(), CURRENT_USER()"),
        vec!["ana@localhost|ana@%"]
    );
    ok(&mut r, "GRANT SELECT ON shop.* TO ana");
    ok(&mut a, "USE shop");
    assert_eq!(
        lines(&mut a, "SELECT USER(), CURRENT_USER()"),
        vec!["ana@localhost|ana@%"]
    );
    let mut plain = Connection::new(Arc::clone(&inst));
    assert_eq!(lines(&mut plain, "SELECT USER()"), vec!["root@localhost"]);
}

#[test]
fn account_statement_commits_transaction() {
    let (_d, inst) = setup();
    let mut r = root(&inst);
    shop(&mut r);
    ok(&mut r, "BEGIN; INSERT INTO t VALUES (1); CREATE USER bo");
    assert!(!r.in_transaction());
    let mut other = root(&inst);
    ok(&mut other, "USE shop");
    assert_eq!(lines(&mut other, "SELECT a FROM t"), vec!["1"]);
}

#[test]
fn flush_reads_direct_edits() {
    let (_d, inst) = setup();
    let mut r = root(&inst);
    ok(&mut r, "USE mysql");
    ok(
        &mut r,
        "INSERT INTO user VALUES ('%','cy','','Y','N','N','N','N','N','N','N','N','N','N','N','N')",
    );
    ok(
        &mut r,
        "INSERT INTO user VALUES ('10.0.0.%','dz','','N','N','N','N','N','N','N','N','N','N','N','N','N')",
    );
    assert!(inst.grants().unwrap().login("cy", false).is_none());
    ok(&mut r, "FLUSH PRIVILEGES");
    let g = inst.grants().unwrap();
    assert!(g.exists(&key("cy", "%")));
    assert!(g.allows(
        &key("cy", "%"),
        rustql_engine::grants::Priv::Select,
        None,
        None
    ));
    assert!(inst.warnings().iter().any(|w| w.contains("dz")));
}

#[test]
fn names_lowercased() {
    let (_d, inst) = setup();
    let mut r = root(&inst);
    shop(&mut r);
    ok(&mut r, "CREATE USER ana");
    ok(&mut r, "GRANT SELECT ON Shop.Orders TO ana");
    assert_eq!(
        lines(&mut r, "SHOW GRANTS FOR ana")[1],
        "GRANT SELECT ON `shop`.`orders` TO `ana`@`%`"
    );
}

// ---- final review fixes ----

#[test]
fn grant_keys_fold_ascii_only_like_the_catalog() {
    let (_d, inst) = setup();
    let mut r = root(&inst);
    ok(&mut r, "CREATE DATABASE shop");
    ok(&mut r, "USE shop");
    ok(&mut r, "CREATE TABLE `Café` (a INT)");
    ok(&mut r, "CREATE TABLE `CAFÉ` (a INT)");
    ok(&mut r, "INSERT INTO `Café` VALUES (1)");
    ok(&mut r, "INSERT INTO `CAFÉ` VALUES (2)");
    ok(&mut r, "CREATE USER ana");
    ok(&mut r, "GRANT SELECT ON shop.`Café` TO ana");
    let mut a = as_user(&inst, "ana", "%");
    ok(&mut a, "USE shop");
    assert_eq!(lines(&mut a, "SELECT a FROM `Café`"), vec!["1"]);
    assert!(err(&mut a, "SELECT a FROM `CAFÉ`").contains("1142"));
}

#[test]
fn reload_returns_each_new_skipped_row_warning_once() {
    let (_d, inst) = setup();
    let mut r = root(&inst);
    ok(&mut r, "USE mysql");
    ok(
        &mut r,
        "INSERT INTO user VALUES ('10.0.0.%','far','','N','N','N','N','N','N','N','N','N','N','N','N','N')",
    );
    let first = inst.reload_grants().unwrap();
    assert_eq!(first.len(), 1, "{first:?}");
    assert!(first[0].contains("far"));
    assert!(inst.reload_grants().unwrap().is_empty());
}

// ---- review fix round 1 ----

#[test]
fn revoke_all_needs_every_privilege_of_the_level() {
    let (_d, inst) = setup();
    let mut r = root(&inst);
    shop(&mut r);
    ok(&mut r, "CREATE USER ana");
    ok(&mut r, "CREATE USER bo");
    ok(&mut r, "GRANT USAGE ON shop.* TO ana WITH GRANT OPTION");
    ok(&mut r, "GRANT SELECT, DELETE ON shop.* TO bo");
    let mut a = as_user(&inst, "ana", "%");
    assert_eq!(
        err(&mut a, "REVOKE ALL ON shop.* FROM bo"),
        "ERROR 1044: Access denied for user 'ana'@'localhost' to database 'shop'"
    );
    assert_eq!(
        lines(&mut r, "SHOW GRANTS FOR bo")[1],
        "GRANT SELECT, DELETE ON `shop`.* TO `bo`@`%`"
    );
}

#[test]
fn revoke_all_of_nothing_held_is_an_error() {
    let (_d, inst) = setup();
    let mut r = root(&inst);
    shop(&mut r);
    ok(&mut r, "CREATE USER ana");
    assert_eq!(
        err(&mut r, "REVOKE ALL ON shop.* FROM ana"),
        "ERROR 1141: There is no such grant defined for user 'ana' on host '%'"
    );
    assert_eq!(
        err(&mut r, "REVOKE ALL PRIVILEGES ON *.* FROM ana"),
        "ERROR 1141: There is no such grant defined for user 'ana' on host '%'"
    );
    assert_eq!(
        err(&mut r, "REVOKE ALL ON shop.t FROM ana"),
        "ERROR 1147: There is no such grant defined for user 'ana' on host '%' on table 't'"
    );
    ok(&mut r, "GRANT SELECT ON shop.* TO ana");
    ok(&mut r, "REVOKE ALL ON shop.* FROM ana");
    assert_eq!(lines(&mut r, "SHOW GRANTS FOR ana").len(), 1);
}

#[test]
fn access_control_denials() {
    let (_d, inst) = setup();
    let mut r = root(&inst);
    shop(&mut r);
    ok(&mut r, "CREATE USER ana");
    ok(&mut r, "CREATE USER bo");
    ok(&mut r, "GRANT SELECT ON shop.* TO bo");
    ok(&mut r, "GRANT SELECT ON shop.* TO ana");
    let mut a = as_user(&inst, "ana", "%");
    let create_user = "ERROR 1227: Access denied; you need (at least one of) the CREATE USER privilege(s) for this operation";
    assert_eq!(
        err(&mut a, "REVOKE SELECT ON shop.* FROM bo"),
        "ERROR 1044: Access denied for user 'ana'@'localhost' to database 'shop'"
    );
    assert_eq!(err(&mut a, "DROP USER bo"), create_user);
    assert_eq!(err(&mut a, "RENAME USER bo TO bob"), create_user);
    assert_eq!(err(&mut a, "SET PASSWORD FOR bo = 'x'"), create_user);
    assert_eq!(
        err(&mut a, "GRANT SELECT ON shop.t TO bo"),
        "ERROR 1142: GRANT command denied to user 'ana'@'localhost' for table 't'"
    );
    assert_eq!(
        err(&mut a, "GRANT SELECT ON *.* TO bo"),
        "ERROR 1227: Access denied; you need (at least one of) the GRANT OPTION privilege(s) for this operation"
    );
}

const D1142: &str = "command denied to user 'ana'@'localhost' for table";
const D1227: &str = "ERROR 1227: Access denied; you need (at least one of) the SUPER privilege(s) for this operation";

fn denied_db(db: &str) -> String {
    format!("ERROR 1044: Access denied for user 'ana'@'localhost' to database '{db}'")
}

/// ana with `grants` (plus `INSERT` on a table nothing below needs, so
/// that she may `USE shop`), already using `shop`.
fn ana_with(inst: &Arc<Instance>, grants: &[&str]) -> Connection {
    let mut r = root(inst);
    ok(&mut r, "CREATE USER ana");
    ok(&mut r, "GRANT INSERT ON shop.items TO ana");
    for g in grants {
        ok(&mut r, g);
    }
    let mut a = as_user(inst, "ana", "%");
    ok(&mut a, "USE shop");
    a
}

fn shop_instance() -> (TempDir, Arc<Instance>) {
    let (d, inst) = setup();
    let mut r = root(&inst);
    shop(&mut r);
    ok(&mut r, "CREATE TABLE u (a INT)");
    ok(&mut r, "CREATE TABLE items (a INT)");
    (d, inst)
}

#[test]
fn select_refused_then_granted() {
    let (_d, inst) = shop_instance();
    let mut a = ana_with(&inst, &["GRANT INSERT ON shop.t TO ana"]);
    assert_eq!(
        err(&mut a, "SELECT * FROM t"),
        format!("ERROR 1142: SELECT {D1142} 't'")
    );
    ok(&mut root(&inst), "GRANT SELECT ON shop.t TO ana");
    ok(&mut a, "SELECT * FROM t");
}

#[test]
fn join_names_the_missing_table() {
    let (_d, inst) = shop_instance();
    let mut a = ana_with(&inst, &["GRANT SELECT ON shop.orders TO ana"]);
    assert_eq!(
        err(
            &mut a,
            "SELECT * FROM orders JOIN items ON orders.a = items.a"
        ),
        format!("ERROR 1142: SELECT {D1142} 'items'")
    );
}

#[test]
fn subquery_needs_select() {
    let (_d, inst) = shop_instance();
    let mut a = ana_with(&inst, &["GRANT SELECT ON shop.t TO ana"]);
    ok(&mut a, "SELECT * FROM t WHERE a IN (SELECT a FROM t)");
    assert_eq!(
        err(&mut a, "SELECT * FROM t WHERE a IN (SELECT a FROM u)"),
        format!("ERROR 1142: SELECT {D1142} 'u'")
    );
    assert_eq!(
        err(&mut a, "SELECT (SELECT COUNT(*) FROM u) FROM t"),
        format!("ERROR 1142: SELECT {D1142} 'u'")
    );
    ok(&mut root(&inst), "GRANT SELECT ON shop.u TO ana");
    ok(&mut a, "SELECT * FROM t WHERE a IN (SELECT a FROM u)");
}

#[test]
fn insert_select_needs_select_on_source() {
    let (_d, inst) = shop_instance();
    let mut a = ana_with(&inst, &["GRANT INSERT ON shop.t TO ana"]);
    assert_eq!(
        err(&mut a, "INSERT INTO t SELECT a FROM u"),
        format!("ERROR 1142: SELECT {D1142} 'u'")
    );
    assert_eq!(
        err(&mut a, "INSERT INTO t VALUES ((SELECT MAX(a) FROM u))"),
        format!("ERROR 1142: SELECT {D1142} 'u'")
    );
    ok(&mut root(&inst), "GRANT SELECT ON shop.u TO ana");
    ok(&mut a, "INSERT INTO t SELECT a FROM u");
    ok(&mut a, "INSERT INTO t VALUES ((SELECT MAX(a) FROM u))");
    // The source may be the target itself: SELECT on it is needed then.
    assert_eq!(
        err(&mut a, "INSERT INTO t SELECT a FROM t"),
        format!("ERROR 1142: SELECT {D1142} 't'")
    );
}

#[test]
fn update_with_where_needs_select() {
    let (_d, inst) = shop_instance();
    let mut a = ana_with(&inst, &["GRANT UPDATE, DELETE ON shop.t TO ana"]);
    ok(&mut a, "UPDATE t SET a = 1");
    assert_eq!(
        err(&mut a, "UPDATE t SET a = 1 WHERE a = 2"),
        format!("ERROR 1142: SELECT {D1142} 't'")
    );
    ok(&mut a, "DELETE FROM t");
    assert_eq!(
        err(&mut a, "DELETE FROM t WHERE a = 1"),
        format!("ERROR 1142: SELECT {D1142} 't'")
    );
}

#[test]
fn ddl_needs_its_privilege() {
    let (_d, inst) = shop_instance();
    let mut a = ana_with(&inst, &[]);
    assert_eq!(
        err(&mut a, "CREATE TABLE x (a INT)"),
        format!("ERROR 1142: CREATE {D1142} 'x'")
    );
    ok(&mut root(&inst), "GRANT CREATE ON shop.* TO ana");
    ok(&mut a, "CREATE TABLE x (a INT)");
    assert_eq!(
        err(&mut a, "DROP TABLE x"),
        format!("ERROR 1142: DROP {D1142} 'x'")
    );
    assert_eq!(
        err(&mut a, "CREATE INDEX i ON t (a)"),
        format!("ERROR 1142: INDEX {D1142} 't'")
    );
}

#[test]
fn database_statements_need_privileges() {
    let (_d, inst) = shop_instance();
    let mut a = ana_with(&inst, &[]);
    let mut r = root(&inst);
    assert_eq!(err(&mut a, "CREATE DATABASE d"), denied_db("d"));
    ok(&mut r, "GRANT CREATE ON d.* TO ana");
    ok(&mut a, "CREATE DATABASE d");
    assert_eq!(err(&mut a, "DROP DATABASE d"), denied_db("d"));
    assert_eq!(err(&mut a, "RENAME DATABASE d TO e"), denied_db("d"));
    ok(&mut r, "GRANT ALTER ON d.* TO ana");
    assert_eq!(err(&mut a, "RENAME DATABASE d TO e"), denied_db("d"));
    ok(&mut r, "GRANT DROP ON d.* TO ana");
    assert_eq!(err(&mut a, "RENAME DATABASE d TO e"), denied_db("e"));
    ok(&mut r, "GRANT CREATE ON e.* TO ana");
    ok(&mut a, "RENAME DATABASE d TO e");
    assert_eq!(err(&mut a, "DROP DATABASE e"), denied_db("e"));
    ok(&mut r, "GRANT DROP ON e.* TO ana");
    ok(&mut a, "DROP DATABASE e");
}

#[test]
fn set_global_needs_super() {
    let (_d, inst) = shop_instance();
    let mut a = ana_with(&inst, &[]);
    assert_eq!(
        err(&mut a, "SET GLOBAL innodb_lock_wait_timeout = 5"),
        D1227
    );
    ok(&mut a, "SET SESSION innodb_lock_wait_timeout = 5");
}

#[test]
fn revoke_mid_transaction() {
    let (_d, inst) = shop_instance();
    let mut a = ana_with(&inst, &["GRANT SELECT ON shop.t TO ana"]);
    ok(&mut a, "BEGIN; SELECT * FROM t");
    ok(&mut root(&inst), "REVOKE SELECT ON shop.t FROM ana");
    assert_eq!(
        err(&mut a, "SELECT * FROM t"),
        format!("ERROR 1142: SELECT {D1142} 't'")
    );
    assert!(a.in_transaction());
    ok(&mut a, "COMMIT");
}

#[test]
fn rename_database_leaves_grants() {
    let (_d, inst) = shop_instance();
    let mut r = root(&inst);
    ok(&mut r, "CREATE USER ana");
    ok(&mut r, "GRANT SELECT ON shop.* TO ana");
    let mut a = as_user(&inst, "ana", "%");
    ok(&mut r, "RENAME DATABASE shop TO store");
    assert_eq!(err(&mut a, "USE store"), denied_db("store"));
    ok(&mut r, "CREATE DATABASE shop");
    ok(&mut a, "USE shop");
}

#[test]
fn batch_grant_then_use() {
    let (_d, inst) = shop_instance();
    let mut a = ana_with(&inst, &[]);
    ok(&mut root(&inst), "GRANT SELECT ON shop.* TO ana");
    ok(&mut a, "SELECT * FROM t; SELECT * FROM u");
}

fn two_dbs(inst: &Arc<Instance>) {
    let mut r = root(inst);
    ok(&mut r, "CREATE DATABASE shop");
    ok(&mut r, "CREATE DATABASE blog");
    ok(&mut r, "USE shop");
    ok(&mut r, "CREATE TABLE orders (a INT)");
    ok(&mut r, "CREATE TABLE items (a INT)");
}

#[test]
fn lists_follow_privileges() {
    let (_d, inst) = setup();
    two_dbs(&inst);
    let mut r = root(&inst);
    ok(&mut r, "CREATE USER ana");
    ok(&mut r, "GRANT SELECT ON shop.orders TO ana");
    let mut a = as_user(&inst, "ana", "%");
    assert_eq!(lines(&mut a, "SHOW DATABASES"), vec!["shop"]);
    let status = lines(&mut a, "SHOW DATABASE STATUS");
    assert_eq!(status.len(), 1);
    assert!(status[0].starts_with("shop|"));
    ok(&mut a, "USE shop");
    assert_eq!(lines(&mut a, "SHOW TABLES"), vec!["orders"]);
    assert_eq!(
        err(&mut a, "USE blog"),
        "ERROR 1044: Access denied for user 'ana'@'localhost' to database 'blog'"
    );
    assert_eq!(
        err(&mut a, "USE nope"),
        "ERROR 1044: Access denied for user 'ana'@'localhost' to database 'nope'"
    );
    assert_eq!(
        a.select_db("nope").unwrap_err().to_string(),
        "ERROR 1044: Access denied for user 'ana'@'localhost' to database 'nope'"
    );
}

#[test]
fn global_privilege_sees_everything() {
    let (_d, inst) = setup();
    two_dbs(&inst);
    let mut r = root(&inst);
    ok(&mut r, "CREATE USER ana");
    ok(&mut r, "GRANT SELECT ON *.* TO ana");
    let mut a = as_user(&inst, "ana", "%");
    assert_eq!(
        lines(&mut a, "SHOW DATABASES"),
        vec!["blog", "mysql", "shop"]
    );
    assert_eq!(lines(&mut a, "SHOW DATABASE STATUS").len(), 3);
    ok(&mut r, "CREATE USER bob");
    let mut b = as_user(&inst, "bob", "%");
    assert!(lines(&mut b, "SHOW DATABASES").is_empty());
}

#[test]
fn show_tables_from() {
    let (_d, inst) = setup();
    two_dbs(&inst);
    let mut r = root(&inst);
    ok(&mut r, "USE blog");
    assert_eq!(
        lines(&mut r, "SHOW TABLES FROM shop"),
        vec!["items", "orders"]
    );
    assert_eq!(r.database(), Some("blog"));
    assert_eq!(
        err(&mut r, "SHOW TABLES IN nope"),
        "ERROR 1049: Unknown database 'nope'"
    );
    ok(&mut r, "CREATE USER ana");
    ok(&mut r, "GRANT SELECT ON shop.orders TO ana");
    let mut a = as_user(&inst, "ana", "%");
    assert_eq!(
        err(&mut a, "SHOW TABLES FROM blog"),
        "ERROR 1044: Access denied for user 'ana'@'localhost' to database 'blog'"
    );
    assert_eq!(lines(&mut a, "SHOW TABLES FROM shop"), vec!["orders"]);
    assert_eq!(a.database(), None);
}

#[test]
fn qualified_name_checks_written_database() {
    let (_d, inst) = setup();
    let mut r = root(&inst);
    ok(&mut r, "CREATE DATABASE a");
    ok(&mut r, "CREATE DATABASE b");
    ok(&mut r, "USE b");
    ok(&mut r, "CREATE TABLE t (x INT)");
    ok(&mut r, "USE a");
    ok(&mut r, "CREATE USER ana");
    ok(&mut r, "GRANT SELECT ON a.* TO ana");
    let mut c = as_user(&inst, "ana", "%");
    ok(&mut c, "USE a");
    // The privilege check names the database written, and runs before the
    // statement (which a later task lets read across databases).
    assert_eq!(
        err(&mut c, "SELECT * FROM b.t"),
        "ERROR 1142: SELECT command denied to user 'ana'@'localhost' for table 't'"
    );
    assert_eq!(
        err(&mut c, "INSERT INTO b.t VALUES (1)"),
        "ERROR 1142: INSERT command denied to user 'ana'@'localhost' for table 't'"
    );
}

// ---- ALTER TABLE and RENAME TABLE privileges (milestone 12, task 6) ----

/// `shop` with tables `t` and `orders`, and `ana` holding `privs` on `shop.*`.
fn ana_on_shop(inst: &Arc<Instance>, privs: &str) -> Connection {
    let mut r = root(inst);
    shop(&mut r);
    ok(&mut r, "CREATE USER ana");
    ok(&mut r, &format!("GRANT {privs} ON shop.* TO ana"));
    let mut a = as_user(inst, "ana", "%");
    ok(&mut a, "USE shop");
    a
}

#[test]
fn alter_needs_alter() {
    let (_d, inst) = setup();
    let mut a = ana_on_shop(&inst, "SELECT");
    assert_eq!(
        err(&mut a, "ALTER TABLE shop.t ADD c INT"),
        "ERROR 1142: ALTER command denied to user 'ana'@'localhost' for table 't'"
    );
    ok(&mut root(&inst), "GRANT ALTER ON shop.* TO ana");
    ok(&mut a, "ALTER TABLE shop.t ADD c INT");
}

#[test]
fn index_only_alter_passes_with_index() {
    let (_d, inst) = setup();
    let mut a = ana_on_shop(&inst, "INDEX");
    ok(&mut a, "ALTER TABLE t ADD INDEX i (a)");
    ok(&mut a, "ALTER TABLE t DROP INDEX i");
    assert_eq!(
        err(&mut a, "ALTER TABLE t ADD c INT"),
        "ERROR 1142: ALTER command denied to user 'ana'@'localhost' for table 't'"
    );
    // Mixed with a column change it needs ALTER.
    assert!(
        a.execute_batch("ALTER TABLE t ADD INDEX j (a), ADD c INT")
            .error
            .is_some()
    );
}

#[test]
fn rename_needs_four_privileges() {
    let all = ["ALTER", "DROP", "CREATE", "INSERT"];
    for missing in all {
        let (_d, inst) = setup();
        let have: Vec<&str> = all.iter().copied().filter(|p| *p != missing).collect();
        let mut a = ana_on_shop(&inst, &have.join(", "));
        let want = format!(
            "ERROR 1142: {missing} command denied to user 'ana'@'localhost' for table '{}'",
            if missing == "ALTER" || missing == "DROP" {
                "t"
            } else {
                "u"
            }
        );
        assert_eq!(err(&mut a, "RENAME TABLE t TO u"), want, "{missing}");
        assert_eq!(err(&mut a, "ALTER TABLE t RENAME TO u"), want, "{missing}");
    }
    let (_d, inst) = setup();
    let mut a = ana_on_shop(&inst, "ALTER, DROP, CREATE, INSERT");
    ok(&mut a, "RENAME TABLE t TO u");
    ok(&mut a, "ALTER TABLE u RENAME TO v");
}

#[test]
fn grant_tables_refuse_alter() {
    let (_d, inst) = setup();
    let mut c = root(&inst);
    ok(&mut c, "USE mysql");
    for sql in [
        "ALTER TABLE user ADD c INT",
        "ALTER TABLE user RENAME INDEX a TO b",
        "RENAME TABLE user TO u",
        "RENAME TABLE t TO user",
        "ALTER TABLE t RENAME TO user",
    ] {
        assert_eq!(err(&mut c, sql), DENIED, "{sql}");
    }
}

// ---- the REFERENCES privilege (milestone 13, task 7) ----

#[test]
fn references_needed_for_foreign_key() {
    let (_d, inst) = setup();
    let mut r = root(&inst);
    ok(&mut r, "CREATE DATABASE shop");
    ok(&mut r, "USE shop");
    ok(&mut r, "CREATE TABLE p (id INT PRIMARY KEY)");
    ok(&mut r, "CREATE USER ana IDENTIFIED BY 'pw'");
    ok(&mut r, "GRANT CREATE ON shop.* TO ana");
    let mut a = as_user(&inst, "ana", "%");
    ok(&mut a, "USE shop");
    let fk = "CREATE TABLE c (id INT PRIMARY KEY, p INT, FOREIGN KEY (p) REFERENCES p (id))";
    let e = err(&mut a, fk);
    let denied = "ERROR 1142: REFERENCES command denied to user 'ana'@'localhost' for table 'p'";
    assert_eq!(e, denied);
    // a table without a foreign key needs only CREATE
    ok(&mut a, "CREATE TABLE plain (id INT PRIMARY KEY)");
    ok(&mut r, "GRANT REFERENCES ON shop.p TO ana");
    ok(&mut a, fk);

    // ADD FOREIGN KEY needs ALTER and REFERENCES; DROP needs only ALTER
    ok(&mut r, "GRANT ALTER ON shop.plain TO ana");
    ok(&mut r, "GRANT ALTER ON shop.c TO ana");
    ok(&mut r, "REVOKE REFERENCES ON shop.p FROM ana");
    let add = "ALTER TABLE plain ADD COLUMN q INT, ADD FOREIGN KEY (q) REFERENCES p (id)";
    assert_eq!(err(&mut a, add), denied);
    ok(&mut a, "ALTER TABLE c DROP FOREIGN KEY c_ibfk_1");
    ok(&mut r, "GRANT REFERENCES ON shop.p TO ana");
    ok(&mut a, add);
}

#[test]
fn show_grants_lists_references() {
    let (_d, inst) = setup();
    let mut r = root(&inst);
    ok(&mut r, "CREATE DATABASE shop");
    ok(&mut r, "USE shop");
    ok(&mut r, "CREATE TABLE t (a INT)");
    ok(&mut r, "CREATE USER ana IDENTIFIED BY 'pw'");
    ok(
        &mut r,
        "GRANT REFERENCES, SELECT, INDEX, DROP ON shop.* TO ana",
    );
    ok(&mut r, "GRANT REFERENCES, UPDATE ON shop.t TO ana");
    assert_eq!(
        lines(&mut r, "SHOW GRANTS FOR ana"),
        vec![
            "GRANT USAGE ON *.* TO `ana`@`%`",
            "GRANT SELECT, DROP, INDEX, REFERENCES ON `shop`.* TO `ana`@`%`",
            "GRANT UPDATE, REFERENCES ON `shop`.`t` TO `ana`@`%`",
        ]
    );
    ok(&mut r, "GRANT ALL ON *.* TO ana");
    assert!(lines(&mut r, "SHOW GRANTS FOR ana")[0].starts_with("GRANT ALL PRIVILEGES ON *.*"));
    ok(&mut r, "REVOKE REFERENCES ON shop.* FROM ana");
    assert_eq!(
        lines(&mut r, "SHOW GRANTS FOR ana")[1],
        "GRANT SELECT, DROP, INDEX ON `shop`.* TO `ana`@`%`"
    );
}

/// Writes `mysql.db` as milestone 12 made it: no `References_priv`. Users:
/// `boss` (all db privileges on shop), `reader` (SELECT on shop) and
/// `gadmin` (global CREATE).
fn old_grant_tables(dir: &TempDir) {
    fs::create_dir_all(dir.path()).unwrap();
    let priv_names = [
        "Select",
        "Insert",
        "Update",
        "Delete",
        "Create",
        "Drop",
        "Alter",
        "Index",
        "Create_user",
        "Reload",
        "Super",
    ];
    let priv_cols = |n: usize| {
        priv_names[..n]
            .iter()
            .map(|p| format!("{p}_priv VARCHAR(1)"))
            .collect::<Vec<_>>()
            .join(", ")
    };
    let mut db = Database::open(&dir.path().join("mysql.db")).unwrap();
    db.execute(&format!(
        "CREATE TABLE user (Host VARCHAR(64), User VARCHAR(32), authentication_string VARCHAR(41), {}, Grant_priv VARCHAR(1), PRIMARY KEY (Host, User))",
        priv_cols(11)
    ))
    .unwrap();
    db.execute(&format!(
        "CREATE TABLE db (Host VARCHAR(64), Db VARCHAR(64), User VARCHAR(32), {}, Grant_priv VARCHAR(1), PRIMARY KEY (Host, Db, User))",
        priv_cols(8)
    ))
    .unwrap();
    db.execute("CREATE TABLE tables_priv (Host VARCHAR(64), Db VARCHAR(64), User VARCHAR(32), Table_name VARCHAR(64), Table_priv VARCHAR(255), PRIMARY KEY (Host, Db, User, Table_name))").unwrap();
    let n = |k: usize| vec!["'N'"; k].join(",");
    let y = |k: usize| vec!["'Y'"; k].join(",");
    let user = |name: &str, flags: String| {
        format!("INSERT INTO user VALUES ('%','{name}','',{flags},'N')")
    };
    db.execute(&user("boss", n(11))).unwrap();
    db.execute(&user("reader", n(11))).unwrap();
    // global CREATE is the fifth privilege column
    db.execute(&user("gadmin", format!("{},'Y',{}", n(4), n(6))))
        .unwrap();
    db.execute(&format!(
        "INSERT INTO db VALUES ('%','shop','boss',{},'N')",
        y(8)
    ))
    .unwrap();
    db.execute(&format!(
        "INSERT INTO db VALUES ('%','shop','reader','Y',{},'N')",
        n(7)
    ))
    .unwrap();
    db.close().unwrap();
}

/// Opens the instance with accounts and reads what the upgrade left:
/// the SHOW GRANTS lines, `user.References_priv` by user, and the columns
/// of `user`.
fn upgraded_state(dir: &TempDir) -> (Vec<String>, Vec<String>, Vec<String>) {
    let inst = open(dir);
    inst.enable_accounts(Some("pw")).unwrap();
    let mut r = root(&inst);
    let grant_lines: Vec<String> = ["boss", "reader", "gadmin"]
        .iter()
        .flat_map(|u| lines(&mut r, &format!("SHOW GRANTS FOR {u}")))
        .collect();
    let mut c = Connection::new(Arc::clone(&inst));
    ok(&mut c, "USE mysql");
    let references = lines(
        &mut c,
        "SELECT User, References_priv FROM user ORDER BY User",
    );
    let columns = lines(&mut c, "DESCRIBE user");
    (grant_lines, references, columns)
}

fn check_upgraded(dir: &TempDir) {
    let (grant_lines, references, columns) = upgraded_state(dir);
    assert!(
        columns.last().unwrap().starts_with("References_priv"),
        "{columns:?}"
    );
    assert_eq!(
        references,
        vec!["boss|N", "gadmin|Y", "reader|N", "root|Y"],
        "user.References_priv"
    );
    assert_eq!(grant_lines[0], "GRANT USAGE ON *.* TO `boss`@`%`");
    assert_eq!(
        grant_lines[1],
        "GRANT ALL PRIVILEGES ON `shop`.* TO `boss`@`%`"
    );
    assert_eq!(grant_lines[2], "GRANT USAGE ON *.* TO `reader`@`%`");
    assert_eq!(grant_lines[3], "GRANT SELECT ON `shop`.* TO `reader`@`%`");
    assert_eq!(
        grant_lines[4],
        "GRANT CREATE, REFERENCES ON *.* TO `gadmin`@`%`"
    );
    // a second open changes nothing
    let (again, references_again, columns_again) = upgraded_state(dir);
    assert_eq!(grant_lines, again);
    assert_eq!(references, references_again);
    assert_eq!(columns, columns_again);
}

#[test]
fn grant_tables_upgraded_at_open() {
    let dir = TempDir::new();
    old_grant_tables(&dir);
    check_upgraded(&dir);
}

#[test]
fn interrupted_upgrade_completes_at_next_open() {
    let dir = TempDir::new();
    old_grant_tables(&dir);
    // A crash after the ALTER, before the rows were filled in.
    let mut db = Database::open(&dir.path().join("mysql.db")).unwrap();
    db.execute("ALTER TABLE user ADD COLUMN References_priv VARCHAR(1)")
        .unwrap();
    db.execute("ALTER TABLE db ADD COLUMN References_priv VARCHAR(1)")
        .unwrap();
    db.close().unwrap();
    check_upgraded(&dir);
}
