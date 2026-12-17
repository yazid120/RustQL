//! Multi-session tests: session state, the schema lock and the write lock.
//! Reads still see the latest records here; consistent reads come later.

use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use crate::database::{Database, QueryResult};
use crate::session::Session;
use crate::test_util::{TempPath, open_sim, tmp};
use crate::value::Value;

const TIMEOUT_1205: &str = "ERROR 1205: Lock wait timeout exceeded; try restarting transaction";
const BROKEN: &str =
    "ERROR 1105: Unknown error: database must be reopened after a failed commit or rollback";

fn setup() -> (TempPath, Database) {
    let (g, p) = tmp();
    let mut db = Database::open(&p).unwrap();
    db.execute("CREATE TABLE t (id INT PRIMARY KEY, v INT)")
        .unwrap();
    // Generous: a test that wrongly blocks fails instead of hanging 50 s.
    db.set_lock_wait_timeout(Duration::from_secs(5));
    (g, db)
}

fn run(s: &mut Session<'_>, sql: &str) {
    if let Err(e) = s.execute(sql) {
        panic!("{sql}: {e}");
    }
}

fn err(s: &mut Session<'_>, sql: &str) -> String {
    s.execute(sql).unwrap_err().to_string()
}

fn ids(s: &mut Session<'_>) -> Vec<i64> {
    match s.execute("SELECT id FROM t ORDER BY id").unwrap().pop() {
        Some(QueryResult::Rows { rows, .. }) => rows
            .into_iter()
            .map(|r| match r[0] {
                Value::Int(i) => i,
                ref v => panic!("expected an int, got {v:?}"),
            })
            .collect(),
        other => panic!("expected rows, got {other:?}"),
    }
}

#[test]
fn sessions_have_own_state() {
    let (_g, db) = setup();
    let mut a = db.session();
    let mut b = db.session();
    run(&mut a, "SET autocommit = 0; INSERT INTO t VALUES (1, 1)");
    assert!(a.in_transaction());
    assert!(!b.in_transaction());
    run(&mut a, "ROLLBACK");
    // B's autocommit is still on: its write commits on its own.
    run(&mut b, "INSERT INTO t VALUES (2, 2)");
    assert!(!b.in_transaction());
    // A's is still off: its next write opens a transaction again.
    run(&mut a, "INSERT INTO t VALUES (3, 3)");
    assert!(a.in_transaction());
    run(&mut a, "ROLLBACK");
    assert_eq!(ids(&mut a), [2]);
    drop((a, b));
    assert_eq!(ids(&mut db.session()), [2]);
}

#[test]
fn second_writer_waits_then_proceeds() {
    let (_g, db) = setup();
    let mut a = db.session();
    run(&mut a, "BEGIN; INSERT INTO t VALUES (1, 1)");
    let done = AtomicBool::new(false);
    thread::scope(|s| {
        let b = s.spawn(|| {
            let mut b = db.session();
            let t0 = Instant::now();
            let r = b.execute("INSERT INTO t VALUES (2, 2)").map(|_| ());
            done.store(true, Ordering::SeqCst);
            (r.map_err(|e| e.to_string()), t0.elapsed())
        });
        thread::sleep(Duration::from_millis(300));
        assert!(
            !done.load(Ordering::SeqCst),
            "B's INSERT did not wait for A's write lock"
        );
        run(&mut a, "COMMIT");
        let (r, waited) = b.join().unwrap();
        r.unwrap();
        assert!(waited < Duration::from_secs(5), "{waited:?}");
    });
    assert_eq!(ids(&mut a), [1, 2]);
}

#[test]
fn second_writer_times_out_1205() {
    let (_g, db) = setup();
    db.set_lock_wait_timeout(Duration::from_millis(200));
    let mut a = db.session();
    let mut b = db.session();
    run(&mut a, "BEGIN; INSERT INTO t VALUES (1, 1)");
    let t0 = Instant::now();
    assert_eq!(
        err(
            &mut b,
            "BEGIN; SELECT * FROM t; INSERT INTO t VALUES (2, 2)"
        ),
        TIMEOUT_1205
    );
    let waited = t0.elapsed();
    assert!(waited >= Duration::from_millis(150), "{waited:?}");
    assert!(waited < Duration::from_secs(5), "{waited:?}");
    // Only the statement failed: B's transaction is still open.
    assert!(b.in_transaction());
    run(&mut a, "COMMIT");
    run(&mut b, "INSERT INTO t VALUES (2, 2)");
    assert!(b.in_transaction());
    run(&mut b, "COMMIT");
    assert_eq!(ids(&mut a), [1, 2]);
}

#[test]
fn second_writer_timeout_keeps_earlier_writes() {
    let (_g, db) = setup();
    db.set_lock_wait_timeout(Duration::from_millis(200));
    let mut a = db.session();
    let mut b = db.session();
    // B writes first and keeps its transaction open; A's write times out
    // without disturbing A's own transaction or B's.
    run(&mut a, "BEGIN; SELECT * FROM t");
    run(&mut b, "BEGIN; INSERT INTO t VALUES (1, 1)");
    assert_eq!(err(&mut a, "INSERT INTO t VALUES (2, 2)"), TIMEOUT_1205);
    assert!(a.in_transaction());
    run(&mut b, "INSERT INTO t VALUES (3, 3); COMMIT");
    run(&mut a, "INSERT INTO t VALUES (2, 2); COMMIT");
    assert_eq!(ids(&mut b), [1, 2, 3]);
}

#[test]
fn reader_never_blocks() {
    let (_g, db) = setup();
    let mut a = db.session();
    let mut b = db.session();
    run(&mut a, "BEGIN; INSERT INTO t VALUES (1, 1)");
    let t0 = Instant::now();
    b.execute("SELECT * FROM t").unwrap();
    b.execute("BEGIN; SELECT * FROM t; COMMIT").unwrap();
    let took = t0.elapsed();
    assert!(took < Duration::from_secs(1), "{took:?}");
    run(&mut a, "COMMIT");
}

fn index_count(s: &mut Session<'_>) -> usize {
    match s.execute("SHOW INDEX FROM t").unwrap().pop() {
        // The PRIMARY row plus one per secondary index column.
        Some(QueryResult::Rows { rows, .. }) => rows.len() - 1,
        other => panic!("expected rows, got {other:?}"),
    }
}

#[test]
fn ddl_waits_for_open_transactions() {
    let (_g, db) = setup();
    let mut a = db.session();
    run(&mut a, "BEGIN; SELECT * FROM t");
    let done = AtomicBool::new(false);
    thread::scope(|s| {
        let b = s.spawn(|| {
            let r = db.session().execute("CREATE INDEX ix ON t (v)").map(|_| ());
            done.store(true, Ordering::SeqCst);
            r.map_err(|e| e.to_string())
        });
        thread::sleep(Duration::from_millis(300));
        assert!(
            !done.load(Ordering::SeqCst),
            "CREATE INDEX did not wait for A's transaction"
        );
        run(&mut a, "COMMIT");
        b.join().unwrap().unwrap();
    });
    assert_eq!(index_count(&mut a), 1);

    // With a short timeout it fails instead, and creates nothing.
    db.set_lock_wait_timeout(Duration::from_millis(200));
    let mut b = db.session();
    run(&mut a, "BEGIN; SELECT * FROM t");
    assert_eq!(err(&mut b, "CREATE INDEX iy ON t (v)"), TIMEOUT_1205);
    assert!(a.in_transaction());
    run(&mut a, "COMMIT");
    assert_eq!(index_count(&mut b), 1);
    run(&mut b, "CREATE INDEX iy ON t (v)");
    assert_eq!(index_count(&mut b), 2);
}

/// Review Focus 4: a session dropped mid-transaction on a panicking thread
/// rolls back and releases its locks; the next writer doesn't wait.
#[test]
fn dropped_session_releases_everything() {
    let (_g, db) = setup();
    db.set_lock_wait_timeout(Duration::from_millis(200));
    let joined = thread::scope(|s| {
        s.spawn(|| {
            let mut b = db.session();
            run(&mut b, "BEGIN; INSERT INTO t VALUES (9, 9)");
            panic!("session B's thread panics mid-transaction");
        })
        .join()
    });
    assert!(joined.is_err());
    let mut a = db.session();
    run(&mut a, "INSERT INTO t VALUES (1, 1)");
    // DDL needs every schema lock released too.
    run(&mut a, "CREATE INDEX ix ON t (v)");
    assert_eq!(ids(&mut a), [1]);
}

#[test]
fn broken_database_breaks_every_session() {
    let mut tested = false;
    for n in 0..6 {
        let disk = rustql_storage::SimDisk::new(n);
        let db = open_sim(&disk, 1024);
        {
            let mut a = db.session();
            let mut b = db.session();
            run(&mut a, "CREATE TABLE t (id INT PRIMARY KEY, v INT)");
            run(&mut a, "BEGIN; INSERT INTO t VALUES (1, 1), (2, 2)");
            disk.set_fail_after(Some(n));
            if a.execute("COMMIT").is_ok() {
                disk.set_fail_after(None);
                continue;
            }
            assert_eq!(err(&mut a, "SELECT * FROM t"), BROKEN);
            assert_eq!(err(&mut b, "SELECT * FROM t"), BROKEN);
            assert_eq!(err(&mut b, "INSERT INTO t VALUES (3, 3)"), BROKEN);
            assert_eq!(err(&mut db.session(), "COMMIT"), BROKEN);
            tested = true;
        }
        db.close().unwrap();
        break;
    }
    assert!(tested, "no COMMIT failed");
}

#[test]
fn database_is_sync_and_session_is_send() {
    fn sync<T: Sync>() {}
    fn send<T: Send>() {}
    sync::<Database>();
    send::<Session<'static>>();
}
