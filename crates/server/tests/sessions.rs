mod support;

use std::time::{Duration, Instant};

use rustql_server::Config;
use support::{Client, ClientOpts, Reply, start_server};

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

/// Sets the global lock wait timeout (the connections opened after it get it).
fn set_lock_wait_secs(addr: std::net::SocketAddr, secs: u64) {
    let mut c = Client::connect(addr, "root", "", None, ClientOpts::default()).unwrap();
    ok(
        &mut c,
        &format!("SET GLOBAL innodb_lock_wait_timeout = {secs}"),
    );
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
    let (addr, db) = start_server(Config::default());
    set_lock_wait_secs(addr, 1);
    let open =
        || Client::connect(addr, "root", "", Some(db.name()), ClientOpts::default()).unwrap();
    let mut a = open();
    ok(&mut a, "CREATE TABLE t (id INT PRIMARY KEY)");
    ok(&mut a, "BEGIN");
    ok(&mut a, "INSERT INTO t VALUES (1)");
    drop(a); // no COM_QUIT

    let mut b = open();
    let deadline = Instant::now() + Duration::from_secs(10);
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
    let (addr, db) = start_server(Config::default());
    set_lock_wait_secs(addr, 1);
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

/// Joins `h`, failing if it has not finished within 10 s (a guard: every
/// lock wait here is at most 2 s).
fn join_in_time<T>(h: std::thread::ScopedJoinHandle<'_, T>) -> T {
    let deadline = Instant::now() + Duration::from_secs(10);
    while !h.is_finished() {
        assert!(Instant::now() < deadline, "a connection never answered");
        std::thread::sleep(Duration::from_millis(5));
    }
    h.join().unwrap()
}

#[test]
fn two_connections_deadlock_one_gets_1213_40001() {
    let (addr, db) = start_server(Config::default());
    set_lock_wait_secs(addr, 2);
    let open =
        || Client::connect(addr, "root", "", Some(db.name()), ClientOpts::default()).unwrap();
    let (mut a, mut b) = (open(), open());
    ok(&mut a, "CREATE TABLE t (id INT PRIMARY KEY, v INT)");
    ok(&mut a, "INSERT INTO t VALUES (1, 0), (2, 0)");
    ok(&mut a, "BEGIN");
    ok(&mut a, "UPDATE t SET v = 10 WHERE id = 1");
    ok(&mut b, "BEGIN");
    ok(&mut b, "UPDATE t SET v = 20 WHERE id = 2");
    // A row 1 then 2, B row 2 then 1, on two threads: whichever request
    // closes the cycle is refused.
    let (ra, rb) = std::thread::scope(|s| {
        let ha = s.spawn(|| a.query(b"UPDATE t SET v = 11 WHERE id = 2"));
        let hb = s.spawn(|| b.query(b"UPDATE t SET v = 21 WHERE id = 1"));
        (join_in_time(ha), join_in_time(hb))
    });
    let is_deadlock = |r: &[Reply]| match r {
        [Reply::Err { code, state, msg }] => {
            assert_eq!((*code, state.as_str()), (1213, "40001"));
            assert_eq!(
                msg,
                "Deadlock found when trying to get lock; try restarting transaction"
            );
            true
        }
        [Reply::Ok { .. }] => false,
        r => panic!("{r:?}"),
    };
    let (winner, want) = match (is_deadlock(&ra), is_deadlock(&rb)) {
        (false, true) => (&mut a, [vec![s("10")], vec![s("11")]]),
        (true, false) => (&mut b, [vec![s("21")], vec![s("20")]]),
        _ => panic!("expected exactly one 1213: A {ra:?}, B {rb:?}"),
    };
    ok(winner, "COMMIT");
    // The victim's whole transaction was rolled back: its first update is
    // gone too, and its connection works on in autocommit.
    assert_eq!(rows(&mut a, "SELECT v FROM t ORDER BY id"), want);
    assert_eq!(rows(&mut b, "SELECT v FROM t ORDER BY id"), want);
}

/// A connection that disappears while its worker waits for a row lock: the
/// wait is not cancelled, as in MySQL; the worker waits on until
/// `innodb_lock_wait_timeout`, then its session rolls back and releases the
/// locks it held.
#[test]
fn dropped_connection_releases_locks() {
    let (addr, db) = start_server(Config::default());
    set_lock_wait_secs(addr, 2);
    let open =
        || Client::connect(addr, "root", "", Some(db.name()), ClientOpts::default()).unwrap();
    let (mut a, mut b) = (open(), open());
    ok(&mut a, "CREATE TABLE t (id INT PRIMARY KEY, v INT)");
    ok(&mut a, "INSERT INTO t VALUES (1, 0), (2, 0)");
    ok(&mut a, "BEGIN");
    ok(&mut a, "UPDATE t SET v = 10 WHERE id = 1");
    ok(&mut b, "BEGIN");
    ok(&mut b, "UPDATE t SET v = 20 WHERE id = 2");
    // B waits for A's row 1, and its client dies meanwhile.
    b.send_query(b"UPDATE t SET v = 21 WHERE id = 1");
    drop(b);
    // Time for B's statement to queue (not asserted: the wire shows no
    // lock table; if it hasn't queued yet, it runs at once instead).
    std::thread::sleep(Duration::from_millis(200));
    ok(&mut a, "COMMIT");

    // B's row 2 is freed once its session ends.
    let mut c = open();
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        match c.query(b"UPDATE t SET v = 30 WHERE id = 2").as_slice() {
            [Reply::Ok { .. }] => break,
            [Reply::Err { code: 1205, .. }] if Instant::now() < deadline => {}
            r => panic!("{r:?}"),
        }
    }
    assert_eq!(
        rows(&mut c, "SELECT v FROM t ORDER BY id"),
        [vec![s("10")], vec![s("30")]]
    );
}
