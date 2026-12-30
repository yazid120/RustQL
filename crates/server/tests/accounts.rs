//! Logins against stored accounts, over real TCP.

mod support;

use support::*;

fn ok(c: &mut Client, sql: &str) {
    let r = c.query(sql.as_bytes());
    assert!(
        matches!(r[0], Reply::Ok { .. } | Reply::Rows { .. }),
        "{sql}: {r:?}"
    );
}

fn denied(r: Result<Client, ServerErr>) -> ServerErr {
    match r {
        Err(e) => e,
        Ok(_) => panic!("login should have failed"),
    }
}

fn try_login(
    addr: std::net::SocketAddr,
    user: &str,
    pw: &str,
    db: Option<&str>,
) -> Result<Client, ServerErr> {
    Client::connect(addr, user, pw, db, ClientOpts::default())
}

#[test]
fn login_as_other_accounts() {
    let (addr, _s) = start_accounts_server();
    let mut root = login(addr, "root", "pw", None);
    ok(&mut root, "CREATE USER ana@'%' IDENTIFIED BY 'a1'");
    ok(&mut root, "CREATE USER bo@localhost IDENTIFIED BY 'b1'");

    let mut ana = login(addr, "ana", "a1", None);
    assert_eq!(
        cell(&ana.query(b"SELECT CURRENT_USER()")).as_deref(),
        Some("ana@%")
    );
    assert_eq!(
        cell(&ana.query(b"SELECT USER()")).as_deref(),
        Some("ana@localhost")
    );

    let e = denied(try_login(addr, "ana", "wrong", None));
    assert_eq!(e.code, 1045);
    assert_eq!(
        e.msg,
        "Access denied for user 'ana'@'localhost' (using password: YES)"
    );

    let mut bo = login(addr, "bo", "b1", None);
    assert_eq!(
        cell(&bo.query(b"SELECT CURRENT_USER()")).as_deref(),
        Some("bo@localhost")
    );

    assert_eq!(denied(try_login(addr, "nobody", "x", None)).code, 1045);
}

#[test]
fn login_database_needs_privilege() {
    let (addr, _s) = start_accounts_server();
    let mut root = login(addr, "root", "pw", None);
    ok(&mut root, "CREATE DATABASE shop");
    ok(&mut root, "CREATE USER ana IDENTIFIED BY 'a1'");

    let e = denied(try_login(addr, "ana", "a1", Some("shop")));
    assert_eq!(e.code, 1044);
    assert_eq!(
        e.msg,
        "Access denied for user 'ana'@'localhost' to database 'shop'"
    );

    ok(&mut root, "GRANT SELECT ON shop.* TO ana");
    let mut ana = login(addr, "ana", "a1", Some("shop"));
    assert_eq!(
        cell(&ana.query(b"SELECT DATABASE()")).as_deref(),
        Some("shop")
    );
}

#[test]
fn starting_database_without_privilege_lands_nowhere() {
    let s = AccountsServer::new();
    {
        let db = rustql_engine::Database::open(&s.path().join("it.db")).unwrap();
        db.close().unwrap();
    }
    let addr = s.serve(Some("it"), Some("pw"));
    let mut root = login(addr, "root", "pw", None);
    assert_eq!(
        cell(&root.query(b"SELECT DATABASE()")).as_deref(),
        Some("it")
    );
    ok(&mut root, "CREATE USER ana IDENTIFIED BY 'a1'");

    let mut ana = login(addr, "ana", "a1", None);
    assert_eq!(cell(&ana.query(b"SELECT DATABASE()")), None);
    assert_eq!(cell(&ana.query(b"SELECT 1")).as_deref(), Some("1"));
    match &ana.query(b"SHOW TABLES")[0] {
        Reply::Err { code, .. } => assert_eq!(*code, 1046),
        other => panic!("{other:?}"),
    }
}

#[test]
fn grant_reaches_live_connection() {
    let (addr, _s) = start_accounts_server();
    let mut root = login(addr, "root", "pw", None);
    ok(&mut root, "CREATE DATABASE shop");
    ok(&mut root, "USE shop");
    ok(&mut root, "CREATE TABLE t (a INT)");
    ok(&mut root, "CREATE TABLE u (a INT)");
    ok(&mut root, "INSERT INTO t VALUES (7)");
    ok(&mut root, "CREATE USER ana IDENTIFIED BY 'a1'");
    ok(&mut root, "GRANT SELECT ON shop.u TO ana");
    let mut ana = login(addr, "ana", "a1", Some("shop"));
    match &ana.query(b"SELECT a FROM t")[0] {
        Reply::Err { code, .. } => assert_eq!(*code, 1142),
        other => panic!("{other:?}"),
    }
    ok(&mut root, "GRANT SELECT ON shop.t TO ana");
    assert_eq!(cell(&ana.query(b"SELECT a FROM t")).as_deref(), Some("7"));
}

#[test]
fn restart_keeps_accounts_and_recovery() {
    let s = AccountsServer::new();
    {
        let addr = s.serve(None, Some("pw"));
        let mut root = login(addr, "root", "pw", None);
        ok(&mut root, "CREATE USER ana IDENTIFIED BY 'a1'");
    }
    s.stop();

    // A restart without --password: the stored accounts stand.
    let addr = s.serve(None, None);
    {
        login(addr, "ana", "a1", None);
        login(addr, "root", "pw", None);
    }
    s.stop();

    // A restart with --password: root gets the new password, others stay.
    let addr = s.serve(None, Some("new"));
    login(addr, "root", "new", None);
    assert_eq!(denied(try_login(addr, "root", "pw", None)).code, 1045);
    login(addr, "ana", "a1", None);
    s.stop();
}

#[test]
fn restart_keeps_database_and_table_grants() {
    let s = AccountsServer::new();
    {
        let addr = s.serve(None, Some("pw"));
        let mut root = login(addr, "root", "pw", None);
        ok(&mut root, "CREATE DATABASE shop");
        ok(&mut root, "USE shop");
        ok(&mut root, "CREATE TABLE t (a INT)");
        ok(&mut root, "INSERT INTO t VALUES (7)");
        ok(&mut root, "CREATE USER ana IDENTIFIED BY 'a1'");
        ok(&mut root, "GRANT SELECT ON shop.* TO ana");
        ok(&mut root, "GRANT INSERT ON shop.t TO ana");
    }
    s.stop();

    let addr = s.serve(None, None);
    let mut ana = login(addr, "ana", "a1", Some("shop"));
    let grants: Vec<String> = match &ana.query(b"SHOW GRANTS FOR ana")[0] {
        Reply::Rows { rows, .. } => rows.iter().map(|r| r[0].clone().unwrap()).collect(),
        other => panic!("{other:?}"),
    };
    assert!(
        grants
            .iter()
            .any(|g| g == "GRANT SELECT ON `shop`.* TO `ana`@`%`"),
        "{grants:?}"
    );
    assert!(
        grants
            .iter()
            .any(|g| g == "GRANT INSERT ON `shop`.`t` TO `ana`@`%`"),
        "{grants:?}"
    );
    assert_eq!(cell(&ana.query(b"SELECT a FROM t")).as_deref(), Some("7"));
    ok(&mut ana, "INSERT INTO t VALUES (8)");
    match &ana.query(b"DELETE FROM t")[0] {
        Reply::Err { code, .. } => assert_eq!(*code, 1142),
        other => panic!("{other:?}"),
    }
    drop(ana);
    s.stop();
}

#[test]
fn login_naming_a_missing_database_without_privilege() {
    let (addr, _s) = start_accounts_server();
    let mut root = login(addr, "root", "pw", None);
    ok(&mut root, "CREATE USER ana IDENTIFIED BY 'a1'");
    let e = denied(try_login(addr, "ana", "a1", Some("nope")));
    assert_eq!(e.code, 1044);
    assert_eq!(
        e.msg,
        "Access denied for user 'ana'@'localhost' to database 'nope'"
    );
}
