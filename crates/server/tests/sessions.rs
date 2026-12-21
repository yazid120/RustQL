mod support;

use std::time::{Duration, Instant};

use rustql_server::Config;
use support::{Client, ClientOpts, Reply, start_server, start_server_with};

fn s(v: &str) -> Option<String> {
    Some(v.to_string())
}

fn ok(c: &mut Client, sql: &str) {
    let r = c.query(sql.as_bytes());
    assert!(matches!(r.as_slice(), [Reply::Ok { .. }]), "{sql}: {r:?}");
}

fn rows(c: &mut Client, sql: &str) -> Vec<Vec<Option<String>>> {
    match c.query(sql.as_bytes()).as_slice() {
        [Reply::Rows { rows, .. }] => rows.clone(),
        r => panic!("{sql}: {r:?}"),
    }
}

fn ids(c: &mut Client) -> Vec<Vec<Option<String>>> {
    rows(c, "SELECT id FROM t ORDER BY id")
}

#[test]
fn two_connections_isolated() {
    let (addr, db) = start_server(Config::default());
    let open =
        || Client::connect(addr, "root", "", Some(db.name()), ClientOpts::default()).unwrap();
    let (mut a, mut b) = (open(), open());
    ok(&mut a, "CREATE TABLE t (id INT PRIMARY KEY)");

    ok(&mut a, "BEGIN");
    ok(&mut a, "INSERT INTO t VALUES (1)");
    assert!(ids(&mut b).is_empty());
    ok(&mut a, "COMMIT");
    assert_eq!(ids(&mut b), [vec![s("1")]]);

    // B's repeatable-read snapshot is taken by its first read.
    ok(&mut b, "BEGIN");
    assert_eq!(ids(&mut b), [vec![s("1")]]);
    ok(&mut a, "INSERT INTO t VALUES (2)");
    assert_eq!(ids(&mut b), [vec![s("1")]]);
    ok(&mut b, "COMMIT");
    assert_eq!(ids(&mut b), [vec![s("1")], vec![s("2")]]);
}

#[test]
fn dropped_connection_rolls_back() {
    let (addr, db) = start_server_with(Config::default(), |db| {
        db.set_lock_wait_timeout(Duration::from_millis(200));
    });
    let open =
        || Client::connect(addr, "root", "", Some(db.name()), ClientOpts::default()).unwrap();
    let mut a = open();
    ok(&mut a, "CREATE TABLE t (id INT PRIMARY KEY)");
    ok(&mut a, "BEGIN");
    ok(&mut a, "INSERT INTO t VALUES (1)");
    drop(a); // no COM_QUIT

    let mut b = open();
    let deadline = Instant::now() + Duration::from_secs(2);
    loop {
        match b.query(b"INSERT INTO t VALUES (2)").as_slice() {
            [Reply::Ok { .. }] => break,
            [Reply::Err { code: 1205, .. }] if Instant::now() < deadline => {}
            r => panic!("{r:?}"),
        }
    }
    assert_eq!(ids(&mut b), [vec![s("2")]]);
}

#[test]
fn writer_times_out_1205() {
    let (addr, db) = start_server_with(Config::default(), |db| {
        db.set_lock_wait_timeout(Duration::from_millis(300));
    });
    let open =
        || Client::connect(addr, "root", "", Some(db.name()), ClientOpts::default()).unwrap();
    let (mut a, mut b) = (open(), open());
    ok(&mut a, "CREATE TABLE t (id INT PRIMARY KEY)");
    ok(&mut a, "BEGIN");
    ok(&mut a, "INSERT INTO t VALUES (1)");
    // The same row: B's duplicate check waits for A's uncommitted insert.
    match b.query(b"INSERT INTO t VALUES (1)").as_slice() {
        [Reply::Err { code, state, msg }] => {
            assert_eq!((*code, state.as_str()), (1205, "HY000"));
            assert!(msg.starts_with("Lock wait timeout exceeded"), "{msg}");
        }
        r => panic!("{r:?}"),
    }
    ok(&mut a, "COMMIT");
    ok(&mut b, "INSERT INTO t VALUES (2)");
    assert_eq!(ids(&mut b), [vec![s("1")], vec![s("2")]]);
}
