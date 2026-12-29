//! Many databases over the wire: a data folder, USE, COM_INIT_DB, reset.

mod support;

use rustql_server::Config;
use rustql_server::proto::SERVER_STATUS_IN_TRANS;
use support::{Client, ClientOpts, Reply, start_datadir_server, start_server};

fn connect(addr: std::net::SocketAddr, db: Option<&str>) -> Client {
    Client::connect(addr, "root", "", db, ClientOpts::default()).unwrap()
}

fn rows(c: &mut Client, sql: &str) -> Vec<Vec<Option<String>>> {
    match &c.query(sql.as_bytes())[..] {
        [Reply::Rows { rows, .. }] => rows.clone(),
        r => panic!("{sql}: {r:?}"),
    }
}

fn ok(c: &mut Client, sql: &str) {
    match &c.query(sql.as_bytes())[..] {
        [Reply::Ok { .. }] => {}
        r => panic!("{sql}: {r:?}"),
    }
}

fn one(c: &mut Client, sql: &str) -> Option<String> {
    rows(c, sql).remove(0).remove(0)
}

#[test]
fn datadir_without_database_selects_nothing() {
    let (addr, _dir) = start_datadir_server(Config::default());
    let mut c = connect(addr, None);
    assert_eq!(one(&mut c, "SELECT 1"), Some("1".into()));
    match &c.query(b"SHOW TABLES")[..] {
        [Reply::Err { code, state, msg }] => {
            assert_eq!(*code, 1046);
            assert_eq!(state, "3D000");
            assert!(msg.contains("No database selected"), "{msg}");
        }
        r => panic!("{r:?}"),
    }
}

#[test]
fn create_use_and_query_over_the_wire() {
    let (addr, _dir) = start_datadir_server(Config::default());
    let mut c = connect(addr, None);
    ok(&mut c, "CREATE DATABASE x");
    ok(&mut c, "USE x");
    ok(&mut c, "CREATE TABLE t (a INT)");
    ok(&mut c, "INSERT INTO t VALUES (1), (2)");
    assert_eq!(
        rows(&mut c, "SELECT a FROM t ORDER BY a"),
        vec![vec![Some("1".to_string())], vec![Some("2".to_string())]]
    );
    let dbs = rows(&mut c, "SHOW DATABASES");
    assert!(dbs.iter().any(|r| r[0].as_deref() == Some("x")), "{dbs:?}");
}

#[test]
fn login_with_database_and_init_db() {
    let (addr, _dir) = start_datadir_server(Config::default());
    let mut a = connect(addr, None);
    ok(&mut a, "CREATE DATABASE x");
    ok(&mut a, "CREATE DATABASE y");
    let mut c = connect(addr, Some("x"));
    assert_eq!(one(&mut c, "SELECT DATABASE()"), Some("x".into()));
    assert!(matches!(c.init_db("y"), Reply::Ok { .. }));
    assert_eq!(one(&mut c, "SELECT DATABASE()"), Some("y".into()));
    match c.init_db("nope") {
        Reply::Err { code, .. } => assert_eq!(code, 1049),
        r => panic!("{r:?}"),
    }
}

#[test]
fn drop_refused_while_another_client_is_in_it() {
    let (addr, _dir) = start_datadir_server(Config::default());
    let mut a = connect(addr, None);
    ok(&mut a, "CREATE DATABASE x");
    ok(&mut a, "USE x");
    let mut b = connect(addr, None);
    match &b.query(b"DROP DATABASE x")[..] {
        [Reply::Err { code, msg, .. }] => {
            assert_eq!(*code, 1105);
            assert!(
                msg.contains("Database 'x' is in use by another connection"),
                "{msg}"
            );
        }
        r => panic!("{r:?}"),
    }
    a.quit();
    // The server drops A's connection asynchronously; retry briefly.
    for _ in 0..100 {
        if let [Reply::Ok { .. }] = &b.query(b"DROP DATABASE x")[..] {
            return;
        }
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
    panic!("DROP DATABASE x never succeeded after A quit");
}

#[test]
fn file_target_starts_in_its_database() {
    let (addr, _db) = start_server(Config::default());
    let mut c = connect(addr, None);
    assert_eq!(one(&mut c, "SELECT DATABASE()"), Some("shop".into()));
    rows(&mut c, "SHOW TABLES");
}

#[test]
fn connection_id_in_handshake_matches_connection_id() {
    let (addr, _dir) = start_datadir_server(Config::default());
    let mut c = connect(addr, None);
    ok(&mut c, "CREATE DATABASE x");
    let id = c.thread_id;
    assert_eq!(one(&mut c, "SELECT CONNECTION_ID()"), Some(id.to_string()));
    ok(&mut c, "USE x");
    assert_eq!(one(&mut c, "SELECT CONNECTION_ID()"), Some(id.to_string()));
}

#[test]
fn reset_connection_keeps_database() {
    let (addr, _dir) = start_datadir_server(Config::default());
    let mut c = connect(addr, None);
    ok(&mut c, "CREATE DATABASE x");
    ok(&mut c, "USE x");
    assert!(matches!(c.reset(), Reply::Ok { .. }));
    assert_eq!(one(&mut c, "SELECT DATABASE()"), Some("x".into()));
}

#[test]
fn status_flags_follow_the_connection() {
    let (addr, _dir) = start_datadir_server(Config::default());
    let mut c = connect(addr, None);
    ok(&mut c, "CREATE DATABASE x");
    ok(&mut c, "CREATE DATABASE y");
    ok(&mut c, "USE x");
    match &c.query(b"BEGIN")[..] {
        [Reply::Ok { status, .. }] => assert_ne!(status & SERVER_STATUS_IN_TRANS, 0),
        r => panic!("{r:?}"),
    }
    match &c.query(b"USE y")[..] {
        [Reply::Err { code, .. }] => assert_eq!(*code, 1105),
        r => panic!("{r:?}"),
    }
}
