//! Multi-session tests: session state, the schema lock and writers kept
//! apart by row locks. Then consistent reads, versioned writes and purge.

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use crate::database::{Database, QueryResult};
use crate::session::Session;
use crate::test_util::{TempPath, err, join_in_time, open_sim, query, run, tmp, wait_for};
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

/// Row-lock tests: `t` holds rows (1, 0) and (2, 0), and sessions opened
/// later wait 300 ms for a lock, so a wrong wait fails with 1205 instead of
/// hanging.
fn setup_rows() -> (TempPath, Database) {
    let (g, mut db) = setup();
    db.execute("INSERT INTO t VALUES (1, 0), (2, 0)").unwrap();
    db.set_lock_wait_timeout(Duration::from_millis(300));
    (g, db)
}

fn v_of(s: &mut Session<'_>, id: i64) -> i64 {
    match s
        .execute(&format!("SELECT v FROM t WHERE id = {id}"))
        .unwrap()
        .pop()
    {
        Some(QueryResult::Rows { rows, .. }) => match rows.as_slice() {
            [r] => match r[0] {
                Value::Int(v) => v,
                ref v => panic!("expected an int, got {v:?}"),
            },
            _ => panic!("expected one row, got {rows:?}"),
        },
        other => panic!("expected rows, got {other:?}"),
    }
}

#[test]
fn second_writer_on_same_row_waits_then_proceeds() {
    let (_g, db) = setup_rows();
    let pool = &db.shared.pool;
    let mut a = db.session();
    let mut b = db.session();
    // Longer than `join_in_time`'s 10 s guard: a lost wake-up fails the
    // guard instead of ending at the timeout with the grant already made.
    b.execute("SET innodb_lock_wait_timeout = 60").unwrap();
    run(&mut a, "BEGIN; UPDATE t SET v = 1 WHERE id = 1");
    let locks = pool.lock_count();
    let done = AtomicBool::new(false);
    thread::scope(|s| {
        let h = s.spawn(|| {
            let r = b.execute("UPDATE t SET v = 2 WHERE id = 1").map(|_| ());
            done.store(true, Ordering::SeqCst);
            r.map_err(|e| e.to_string())
        });
        wait_for("B queues on row 1", || pool.lock_count() > locks);
        thread::sleep(Duration::from_millis(100));
        assert!(
            !done.load(Ordering::SeqCst),
            "B's UPDATE did not wait for A's row lock"
        );
        run(&mut a, "COMMIT");
        // A's commit must wake it within the guard.
        join_in_time(h).unwrap();
    });
    assert_eq!(v_of(&mut a, 1), 2);
    assert_eq!(pool.lock_count(), 0);
}

#[test]
fn writers_on_different_rows_run_concurrently() {
    let (_g, db) = setup_rows();
    let mut a = db.session();
    let mut b = db.session();
    run(&mut a, "BEGIN; UPDATE t SET v = 1 WHERE id = 1");
    // A wrong wait would fail with 1205 after setup_rows' 300 ms timeout.
    run(&mut b, "BEGIN; UPDATE t SET v = 2 WHERE id = 2");
    run(&mut b, "INSERT INTO t VALUES (3, 3)");
    run(
        &mut a,
        "INSERT INTO t VALUES (4, 4); DELETE FROM t WHERE id = 4",
    );
    assert!(a.in_transaction() && b.in_transaction());
    run(&mut b, "COMMIT");
    run(&mut a, "COMMIT");
    assert_eq!(ids(&mut a), [1, 2, 3]);
    assert_eq!((v_of(&mut a, 1), v_of(&mut a, 2)), (1, 2));
    assert_eq!(db.shared.pool.lock_count(), 0);
}

/// No lost update: B's `v = v + 1` waits for A's and reads A's committed
/// value once it gets the lock.
#[test]
fn same_row_second_writer_sees_first_commit() {
    let (_g, db) = setup_rows();
    let pool = &db.shared.pool;
    let mut a = db.session();
    let mut b = db.session();
    b.execute("SET innodb_lock_wait_timeout = 2").unwrap();
    // B's snapshot is older than A's update: its UPDATE still reads the
    // latest committed version.
    run(&mut b, "BEGIN; SELECT * FROM t");
    run(&mut a, "BEGIN; UPDATE t SET v = v + 1 WHERE id = 1");
    let locks = pool.lock_count();
    thread::scope(|s| {
        let h = s.spawn(|| {
            let r = b.execute("UPDATE t SET v = v + 1 WHERE id = 1").map(|_| ());
            r.and_then(|()| b.execute("COMMIT").map(|_| ()))
                .map_err(|e| e.to_string())
        });
        wait_for("B queues on row 1", || pool.lock_count() > locks);
        run(&mut a, "COMMIT");
        join_in_time(h).unwrap();
    });
    assert_eq!(v_of(&mut a, 1), 2);
}

#[test]
fn second_writer_times_out_1205() {
    let (_g, db) = setup();
    db.set_lock_wait_timeout(Duration::from_millis(200));
    let mut a = db.session();
    let mut b = db.session();
    run(&mut a, "BEGIN; INSERT INTO t VALUES (1, 1)");
    let t0 = Instant::now();
    // The same row: B's duplicate check waits for A's insert.
    assert_eq!(
        err(
            &mut b,
            "BEGIN; SELECT * FROM t; INSERT INTO t VALUES (1, 2)"
        ),
        TIMEOUT_1205
    );
    let waited = t0.elapsed();
    assert!(waited >= Duration::from_millis(150), "{waited:?}");
    assert!(waited < Duration::from_secs(10), "{waited:?}");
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
    // B writes row 1 first and keeps its transaction open; A's write of
    // the same row times out without disturbing A's earlier write or B's
    // transaction.
    run(&mut a, "BEGIN; INSERT INTO t VALUES (5, 5)");
    run(&mut b, "BEGIN; INSERT INTO t VALUES (1, 1)");
    assert_eq!(err(&mut a, "INSERT INTO t VALUES (1, 2)"), TIMEOUT_1205);
    assert!(a.in_transaction());
    run(&mut b, "INSERT INTO t VALUES (3, 3); COMMIT");
    run(&mut a, "INSERT INTO t VALUES (2, 2); COMMIT");
    assert_eq!(ids(&mut b), [1, 2, 3, 5]);
}

/// A locks row 1 then row 2, B row 2 then row 1: exactly one of them gets
/// 1213 with its whole transaction rolled back; the other proceeds and
/// commits.
#[test]
fn two_sessions_deadlock_one_gets_1213() {
    let (_g, db) = setup_rows();
    let pool = &db.shared.pool;
    let mut a = db.session();
    let mut b = db.session();
    // A waits first, until B's request closes the cycle: a guard only, so
    // a slow B never turns A's wait into 1205.
    run(&mut a, "SET innodb_lock_wait_timeout = 2");
    run(&mut a, "BEGIN; UPDATE t SET v = 10 WHERE id = 1");
    run(&mut b, "BEGIN; UPDATE t SET v = 20 WHERE id = 2");
    let locks = pool.lock_count();
    let (ra, rb) = thread::scope(|s| {
        let ha = s.spawn(|| {
            let r = a.execute("UPDATE t SET v = 11 WHERE id = 2").map(|_| ());
            (r.map_err(|e| e.to_string()), a.in_transaction())
        });
        wait_for("A queues on row 2", || pool.lock_count() > locks);
        let r = b.execute("UPDATE t SET v = 21 WHERE id = 1").map(|_| ());
        let rb = (r.map_err(|e| e.to_string()), b.in_transaction());
        (join_in_time(ha), rb)
    });
    const DEADLOCK: &str =
        "ERROR 1213: Deadlock found when trying to get lock; try restarting transaction";
    let (winner, (v1, v2)) = match (&ra.0, &rb.0) {
        (Ok(()), Err(e)) if e == DEADLOCK => (&mut a, (10, 11)),
        (Err(e), Ok(())) if e == DEADLOCK => (&mut b, (21, 20)),
        _ => panic!("expected exactly one 1213: A {ra:?}, B {rb:?}"),
    };
    // The victim's transaction is gone; the winner's is still open.
    let victim_open = if ra.0.is_ok() { rb.1 } else { ra.1 };
    assert!(!victim_open, "the victim's transaction was rolled back");
    assert!(winner.in_transaction());
    run(winner, "COMMIT");
    let mut c = db.session();
    assert_eq!((v_of(&mut c, 1), v_of(&mut c, 2)), (v1, v2));
    assert!(!a.in_transaction() && !b.in_transaction());
    assert_eq!(pool.lock_count(), 0);
}

/// Two open transactions insert AUTO_INCREMENT rows side by side (no write
/// lock serialises them now): every value is handed out once, and the
/// rolled-back one leaves a gap.
#[test]
fn concurrent_inserts_get_distinct_auto_increment_values() {
    let (_g, mut db) = setup();
    db.execute("CREATE TABLE ai (id INT AUTO_INCREMENT PRIMARY KEY, s INT)")
        .unwrap();
    db.set_lock_wait_timeout(Duration::from_millis(300));
    let mut a = db.session();
    let mut b = db.session();
    run(&mut a, "BEGIN; INSERT INTO ai (s) VALUES (1)");
    run(&mut b, "BEGIN; INSERT INTO ai (s) VALUES (2), (2)");
    run(&mut a, "INSERT INTO ai (s) VALUES (1)");
    let (ia, ib) = (a.stmt_insert_id(), b.stmt_insert_id());
    assert_eq!((ia, ib), (4, 2));
    run(&mut b, "ROLLBACK");
    run(&mut a, "COMMIT");
    match a.execute("SELECT id FROM ai ORDER BY id").unwrap().pop() {
        Some(QueryResult::Rows { rows, .. }) => {
            assert_eq!(rows, [[Value::Int(1)], [Value::Int(4)]]);
        }
        other => panic!("expected rows, got {other:?}"),
    }
    run(&mut b, "INSERT INTO ai (s) VALUES (3)");
    assert_eq!(b.stmt_insert_id(), 5);
}

/// Purge runs alongside writers: it skips a delete-marked row a writer
/// holds (here, an insert writing over it), and removes it once the
/// writer has ended.
#[test]
fn purge_skips_row_a_writer_holds() {
    let (_g, db) = setup_rows();
    let mut a = db.session();
    let mut c = db.session();
    // C's read view keeps the delete from being purged at its commit.
    run(&mut c, "BEGIN; SELECT * FROM t");
    run(&mut a, "DELETE FROM t WHERE id = 1");
    run(&mut a, "BEGIN; INSERT INTO t VALUES (1, 5)");
    // C's commit runs a purge step, which stops at row 1 too.
    run(&mut c, "COMMIT");
    db.purge().unwrap();
    assert_eq!(history_len(&db), 1, "the delete's log stays at the head");
    run(&mut a, "ROLLBACK");
    assert_eq!(table_records(&db), 2, "1 is delete-marked again");
    db.purge().unwrap();
    assert_eq!(history_len(&db), 0);
    assert_eq!(table_records(&db), 1);
    assert_eq!(ids(&mut a), [2]);
    assert_eq!(db.shared.pool.lock_count(), 0);
}

#[test]
fn reader_never_blocks() {
    let (_g, db) = setup();
    let mut a = db.session();
    let mut b = db.session();
    run(&mut a, "BEGIN; INSERT INTO t VALUES (1, 1)");
    b.execute("SELECT * FROM t").unwrap();
    b.execute("BEGIN; SELECT * FROM t; COMMIT").unwrap();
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

// ---- Consistent reads, versioned writes and purge ----

fn affected(s: &mut Session<'_>, sql: &str) -> u64 {
    match s.execute(sql) {
        Ok(mut r) => match r.pop() {
            Some(QueryResult::Affected { rows }) => rows,
            other => panic!("{sql}: expected a count, got {other:?}"),
        },
        Err(e) => panic!("{sql}: {e}"),
    }
}

fn history_len(db: &Database) -> usize {
    db.shared.pool.history_len().unwrap()
}

/// Physical entries of `t`'s index `name` (stale ones included).
fn index_entries(db: &Database, name: &str) -> usize {
    let def = db.shared.lookup("t").unwrap();
    let idx = def
        .indexes
        .iter()
        .find(|i| i.name == name)
        .expect("the index");
    crate::index::open_tree(&db.shared, idx)
        .unwrap()
        .iter()
        .unwrap()
        .count()
}

/// Physical records of table `t` (delete-marked ones included).
fn table_records(db: &Database) -> usize {
    let def = db.shared.lookup("t").unwrap();
    db.shared.tree(&def).unwrap().iter().unwrap().count()
}

/// M4's `autocommit_off_opens_a_transaction`, rewritten to MySQL's rule:
/// with autocommit off, any statement (a SELECT too) opens a transaction.
#[test]
fn autocommit_off_select_opens_transaction() {
    let (_g, mut db) = setup();
    let ids = |db: &mut Database| -> Vec<Vec<Value>> {
        match db.execute("SELECT id FROM t").unwrap().pop() {
            Some(QueryResult::Rows { rows, .. }) => rows,
            other => panic!("expected rows, got {other:?}"),
        }
    };
    let ints = |v: &[i64]| -> Vec<Vec<Value>> { v.iter().map(|&i| vec![Value::Int(i)]).collect() };
    db.execute("SET autocommit = 0").unwrap();
    db.execute("SELECT 1 FROM t").unwrap();
    assert!(db.in_transaction());
    db.execute("COMMIT").unwrap();
    assert!(!db.in_transaction());
    db.execute("INSERT INTO t VALUES (1, 1)").unwrap();
    assert!(db.in_transaction());
    // A failed statement keeps the transaction and the earlier rows.
    assert!(db.execute("INSERT INTO t VALUES (2, 2), (1, 1)").is_err());
    assert!(db.in_transaction());
    assert_eq!(ids(&mut db), ints(&[1]));
    db.execute("COMMIT").unwrap();
    assert!(!db.in_transaction());
    db.execute("INSERT INTO t VALUES (3, 3); ROLLBACK").unwrap();
    // DDL commits; the next statement opens a new transaction.
    db.execute("INSERT INTO t VALUES (4, 4); CREATE TABLE u (a INT)")
        .unwrap();
    assert!(!db.in_transaction());
    db.execute("INSERT INTO t VALUES (5, 5); SET autocommit = 1")
        .unwrap();
    assert!(!db.in_transaction());
    db.execute("INSERT INTO t VALUES (6, 6); ROLLBACK").unwrap();
    assert_eq!(ids(&mut db), ints(&[1, 4, 5, 6]));

    // The SELECTs of one autocommit-off transaction share a snapshot.
    let mut a = db.session();
    let mut b = db.session();
    run(&mut a, "SET autocommit = 0");
    assert_eq!(ids_of(&mut a), [1, 4, 5, 6]);
    run(&mut b, "INSERT INTO t VALUES (7, 7)");
    assert_eq!(ids_of(&mut a), [1, 4, 5, 6]);
    run(&mut a, "COMMIT");
    assert_eq!(ids_of(&mut a), [1, 4, 5, 6, 7]);
    run(&mut a, "COMMIT");
}

fn ids_of(s: &mut Session<'_>) -> Vec<i64> {
    ids(s)
}

#[test]
fn two_sessions_snapshot_isolation() {
    let (_g, db) = setup();
    let mut a = db.session();
    let mut b = db.session();
    run(&mut b, "INSERT INTO t VALUES (1, 1)");
    run(&mut a, "BEGIN");
    assert_eq!(ids(&mut a), [1]);
    run(&mut b, "INSERT INTO t VALUES (2, 2)");
    assert_eq!(ids(&mut b), [1, 2]);
    assert_eq!(ids(&mut a), [1]);
    assert_eq!(
        query(&mut a, "SELECT v FROM t WHERE id = 2"),
        Vec::<Vec<Value>>::new()
    );
    run(&mut a, "COMMIT");
    assert_eq!(ids(&mut a), [1, 2]);
}

#[test]
fn no_dirty_reads() {
    let (_g, db) = setup();
    let mut a = db.session();
    let mut b = db.session();
    run(&mut b, "BEGIN; INSERT INTO t VALUES (1, 1)");
    assert_eq!(ids(&mut b), [1]);
    assert!(ids(&mut a).is_empty());
    run(&mut a, "BEGIN");
    assert!(ids(&mut a).is_empty());
    run(&mut b, "ROLLBACK");
    assert!(ids(&mut a).is_empty());
    run(&mut a, "COMMIT");
    assert!(ids(&mut a).is_empty());
    assert!(ids(&mut db.session()).is_empty());
}

#[test]
fn deleted_row_visible_to_older_view() {
    let (_g, db) = setup();
    let mut a = db.session();
    let mut b = db.session();
    run(&mut b, "INSERT INTO t VALUES (1, 10), (2, 20)");
    run(&mut a, "BEGIN");
    assert_eq!(ids(&mut a), [1, 2]);
    run(&mut b, "DELETE FROM t WHERE id = 1");
    assert_eq!(ids(&mut b), [2]);
    db.purge().unwrap();
    assert_eq!(ids(&mut a), [1, 2]);
    assert_eq!(
        query(&mut a, "SELECT v FROM t WHERE id = 1"),
        [[Value::Int(10)]]
    );
    run(&mut a, "COMMIT");
    assert_eq!(ids(&mut a), [2]);
    db.purge().unwrap();
    assert_eq!(history_len(&db), 0);
    assert_eq!(table_records(&db), 1);
}

#[test]
fn rr_vs_rc() {
    let (_g, db) = setup();
    let mut a = db.session();
    let mut b = db.session();
    run(&mut b, "INSERT INTO t VALUES (1, 1)");

    run(
        &mut a,
        "SET SESSION TRANSACTION ISOLATION LEVEL READ COMMITTED",
    );
    run(&mut a, "BEGIN");
    assert_eq!(ids(&mut a), [1]);
    run(&mut b, "INSERT INTO t VALUES (2, 2)");
    assert_eq!(ids(&mut a), [1, 2]);
    run(&mut a, "COMMIT");

    run(
        &mut a,
        "SET SESSION TRANSACTION ISOLATION LEVEL REPEATABLE READ",
    );
    run(&mut a, "BEGIN");
    assert_eq!(ids(&mut a), [1, 2]);
    run(&mut b, "INSERT INTO t VALUES (3, 3)");
    assert_eq!(ids(&mut a), [1, 2]);
    run(&mut a, "COMMIT");
    assert_eq!(ids(&mut a), [1, 2, 3]);
}

#[test]
fn update_under_rr_touches_rows_snapshot_missed() {
    let (_g, db) = setup();
    let mut a = db.session();
    let mut b = db.session();
    run(&mut b, "INSERT INTO t VALUES (1, 1), (2, 2)");
    run(&mut a, "BEGIN");
    assert_eq!(ids(&mut a), [1, 2]);
    run(&mut b, "INSERT INTO t VALUES (3, 3), (4, 4), (5, 5)");
    assert_eq!(ids(&mut a), [1, 2]);
    // A current read: the UPDATE finds B's rows too.
    assert_eq!(affected(&mut a, "UPDATE t SET v = 0"), 5);
    run(&mut a, "COMMIT");
    assert_eq!(
        query(&mut b, "SELECT COUNT(*) FROM t WHERE v = 0"),
        [[Value::Int(5)]]
    );
}

#[test]
fn session_readers_parallel_with_writer() {
    let (_g, db) = setup();
    let mut s = db.session();
    let values: Vec<String> = (1..=10).map(|i| format!("({i}, 100)")).collect();
    run(
        &mut s,
        &format!("INSERT INTO t VALUES {}", values.join(", ")),
    );
    let sum_sql = "SELECT SUM(v) FROM t";
    let expected = query(&mut s, sum_sql);
    drop(s);
    let writing = AtomicBool::new(true);
    thread::scope(|sc| {
        let readers: Vec<_> = (0..4)
            .map(|r| {
                let (db, writing, expected) = (&db, &writing, &expected);
                sc.spawn(move || {
                    let mut s = db.session();
                    let mut reads = 0;
                    while writing.load(Ordering::SeqCst) || reads < 20 {
                        if r % 2 == 0 {
                            assert_eq!(&query(&mut s, sum_sql), expected);
                        } else {
                            // Two reads in one REPEATABLE READ transaction.
                            run(&mut s, "BEGIN");
                            assert_eq!(&query(&mut s, sum_sql), expected);
                            assert_eq!(&query(&mut s, sum_sql), expected);
                            run(&mut s, "COMMIT");
                        }
                        reads += 1;
                    }
                    reads
                })
            })
            .collect();
        let mut w = db.session();
        let mut rng = crate::test_util::Lcg(7);
        for _ in 0..100 {
            let from = rng.next(10) + 1;
            let to = rng.next(10) + 1;
            let k = rng.next(30) + 1;
            run(
                &mut w,
                &format!(
                    "BEGIN; UPDATE t SET v = v - {k} WHERE id = {from}; \
                     UPDATE t SET v = v + {k} WHERE id = {to}; COMMIT"
                ),
            );
        }
        writing.store(false, Ordering::SeqCst);
        for r in readers {
            assert!(r.join().unwrap() >= 20);
        }
    });
    assert_eq!(query(&mut db.session(), sum_sql), expected);
}

#[test]
fn index_scan_no_stale_no_duplicates() {
    let (_g, db) = setup();
    let mut a = db.session();
    let mut c = db.session();
    let values: Vec<String> = (1..=20).map(|i| format!("({i}, {i})")).collect();
    run(
        &mut a,
        &format!("INSERT INTO t VALUES {}", values.join(", ")),
    );
    run(&mut a, "CREATE INDEX ix ON t (v)");
    let explain = query(
        &mut a,
        "EXPLAIN SELECT id, v FROM t WHERE v BETWEEN 0 AND 10000",
    );
    let plan: Vec<String> = explain.iter().map(|r| r[0].to_string()).collect();
    assert!(
        plan.iter()
            .any(|l| l.contains("Index range scan on t using ix")),
        "{plan:?}"
    );
    // C's view keeps the old versions, so the old entries stay.
    run(&mut c, "BEGIN");
    assert_eq!(query(&mut c, "SELECT COUNT(*) FROM t").len(), 1);
    for _ in 0..4 {
        assert_eq!(affected(&mut a, "UPDATE t SET v = v + 100"), 20);
    }
    let current: Vec<Vec<Value>> = (1..=20)
        .map(|i| vec![Value::Int(i), Value::Int(i + 400)])
        .collect();
    let original: Vec<Vec<Value>> = (1..=20)
        .map(|i| vec![Value::Int(i), Value::Int(i)])
        .collect();
    let all = "SELECT id, v FROM t WHERE v BETWEEN 0 AND 10000 ORDER BY id";
    let check = |a: &mut Session<'_>| {
        assert_eq!(query(a, all), current);
        assert!(query(a, "SELECT id FROM t WHERE v BETWEEN 1 AND 20").is_empty());
        assert_eq!(
            query(a, "SELECT id FROM t WHERE v BETWEEN 401 AND 403"),
            [[Value::Int(1)], [Value::Int(2)], [Value::Int(3)]]
        );
    };
    check(&mut a);
    assert!(index_entries(&db, "ix") > 20);
    // The old view reads the old versions through their old entries only.
    assert_eq!(query(&mut c, all), original);
    assert!(query(&mut c, "SELECT id FROM t WHERE v BETWEEN 401 AND 420").is_empty());
    run(&mut c, "COMMIT");
    db.purge().unwrap();
    check(&mut a);
    assert_eq!(index_entries(&db, "ix"), 20);
    crate::index::check_indexes(&db, "t").unwrap();
}

#[test]
fn unique_checks_latest_version() {
    let (_g, db) = setup();
    let mut s = db.session();
    let mut view = db.session();
    run(&mut s, "CREATE TABLE u (id INT PRIMARY KEY, e INT UNIQUE)");
    run(&mut s, "INSERT INTO u VALUES (1, 10)");
    // An open view keeps every stale entry and delete-marked row around.
    run(&mut view, "BEGIN");
    assert_eq!(query(&mut view, "SELECT id, e FROM u").len(), 1);
    run(
        &mut s,
        "BEGIN; DELETE FROM u WHERE id = 1; INSERT INTO u VALUES (2, 10); COMMIT",
    );
    assert_eq!(
        err(&mut s, "INSERT INTO u VALUES (3, 10)"),
        "ERROR 1062: Duplicate entry '10' for key 'e'"
    );
    // The entry (10, 2) is stale once row 2 moves to 11.
    run(&mut s, "UPDATE u SET e = 11 WHERE id = 2");
    run(&mut s, "INSERT INTO u VALUES (4, 10)");
    assert_eq!(
        err(&mut s, "UPDATE u SET e = 10 WHERE id = 2"),
        "ERROR 1062: Duplicate entry '10' for key 'e'"
    );
    // A primary key deleted and reinserted in one transaction.
    run(
        &mut s,
        "BEGIN; DELETE FROM u WHERE id = 4; INSERT INTO u VALUES (4, 12); COMMIT",
    );
    assert_eq!(
        err(&mut s, "INSERT INTO u VALUES (4, 13)"),
        "ERROR 1062: Duplicate entry '4' for key 'PRIMARY'"
    );
    assert_eq!(
        query(&mut s, "SELECT id, e FROM u ORDER BY id"),
        [
            [Value::Int(2), Value::Int(11)],
            [Value::Int(4), Value::Int(12)]
        ]
    );
    assert_eq!(
        query(&mut view, "SELECT id, e FROM u"),
        [[Value::Int(1), Value::Int(10)]]
    );
    run(&mut view, "COMMIT");
    crate::index::check_indexes(&db, "u").unwrap();
    db.purge().unwrap();
    crate::index::check_indexes(&db, "u").unwrap();
}

/// A statement that fails on a duplicate key inside a transaction with a
/// read view: since INSERT checks keys as it writes (`insert_row`), after
/// writing rows 2 and 3, which the statement's rollback undoes. Review
/// Focus 3 proper, a storage failure partway through the writes, is
/// `failed_update_mid_write_inside_snapshot_txn`.
#[test]
fn duplicate_key_inside_snapshot_txn() {
    let (_g, db) = setup();
    let mut s = db.session();
    run(&mut s, "BEGIN; INSERT INTO t VALUES (1, 1)");
    assert_eq!(ids(&mut s), [1]);
    assert_eq!(
        err(&mut s, "INSERT INTO t VALUES (2, 2), (3, 3), (1, 9)"),
        "ERROR 1062: Duplicate entry '1' for key 'PRIMARY'"
    );
    assert!(s.in_transaction());
    assert_eq!(ids(&mut s), [1]);
    assert_eq!(query(&mut s, "SELECT v FROM t"), [[Value::Int(1)]]);
    run(&mut s, "COMMIT");
    assert_eq!(ids(&mut db.session()), [1]);
}

/// A data file whose writes fail once: with `Some(n)` in `left`, its
/// `n + 1`-th write from now fails and `left` goes back to `None`, so the
/// next write (the statement's rollback, say) works again. Only page
/// writes of the data file fail, never the log's, so the failure never
/// poisons the log. `writes` counts the writes that reached the file.
struct FailOnce {
    file: rustql_storage::SimFile,
    left: Arc<Mutex<Option<u64>>>,
    writes: Arc<AtomicU64>,
}

impl rustql_storage::FileIo for FailOnce {
    fn read_at(&mut self, off: u64, buf: &mut [u8]) -> rustql_storage::Result<usize> {
        self.file.read_at(off, buf)
    }

    fn write_at(&mut self, off: u64, buf: &[u8]) -> rustql_storage::Result<()> {
        {
            let mut left = self.left.lock().unwrap();
            match *left {
                Some(0) => {
                    *left = None;
                    return Err(rustql_storage::Error::Io(std::io::Error::other(
                        "injected page write failure",
                    )));
                }
                Some(n) => *left = Some(n - 1),
                None => {}
            }
        }
        self.writes.fetch_add(1, Ordering::SeqCst);
        self.file.write_at(off, buf)
    }

    fn sync(&mut self) -> rustql_storage::Result<()> {
        self.file.sync()
    }

    fn len(&mut self) -> rustql_storage::Result<u64> {
        self.file.len()
    }

    fn set_len(&mut self, len: u64) -> rustql_storage::Result<()> {
        self.file.set_len(len)
    }
}

/// `failed_update_mid_write_inside_snapshot_txn` with its UPDATE's
/// `fail_at`-th page write failing (`None`: none fails). Returns how many
/// page writes the UPDATE made and whether it failed.
fn mid_write_failure(fail_at: Option<u64>) -> (u64, bool) {
    const ROWS: i64 = 1500;
    let ctx = format!("fail at {fail_at:?}");
    let disk = rustql_storage::SimDisk::new(1);
    let left = Arc::new(Mutex::new(None));
    let writes = Arc::new(AtomicU64::new(0));
    let data = FailOnce {
        file: disk.file("db"),
        left: Arc::clone(&left),
        writes: Arc::clone(&writes),
    };
    // 8 frames of 16 KiB: the table alone is about twice that, and the
    // UPDATE's undo as much again, so its writes evict dirty pages (steal).
    let opts = rustql_storage::StorageOptions {
        frames: 8,
        flush: rustql_storage::FlushPolicy::Sync,
        checkpoint_bytes: 1 << 30,
    };
    let db = Database::open_on(Box::new(data), Box::new(disk.file("db.wal")), opts).unwrap();
    let mut s = db.session();
    run(
        &mut s,
        "CREATE TABLE t (id INT PRIMARY KEY, v INT, pad VARCHAR(200))",
    );
    run(&mut s, "CREATE INDEX ix ON t (v)");
    let pad = "p".repeat(150);
    for chunk in (1..=ROWS).collect::<Vec<_>>().chunks(200) {
        let values: Vec<String> = chunk
            .iter()
            .map(|i| format!("({i}, {i}, '{pad}')"))
            .collect();
        run(
            &mut s,
            &format!("INSERT INTO t VALUES {}", values.join(", ")),
        );
    }

    // The transaction's view first, then statement A.
    run(&mut s, "BEGIN");
    assert_eq!(
        query(&mut s, "SELECT COUNT(*) FROM t"),
        [[Value::Int(ROWS)]]
    );
    run(
        &mut s,
        "UPDATE t SET v = -v WHERE id <= 5; DELETE FROM t WHERE id BETWEEN 6 AND 8; \
         INSERT INTO t VALUES (100000, 5000, 'a')",
    );
    let mut want: Vec<Vec<Value>> = (1..=ROWS)
        .filter(|i| !(6..=8).contains(i))
        .map(|i| vec![Value::Int(i), Value::Int(if i <= 5 { -i } else { i })])
        .collect();
    want.push(vec![Value::Int(100000), Value::Int(5000)]);
    let table_scan = "SELECT id, v FROM t ORDER BY id";
    let index_scan = "SELECT id, v FROM t WHERE v BETWEEN -100000 AND 100000 ORDER BY id";
    assert_eq!(query(&mut s, table_scan), want, "{ctx}");

    // Every page clean: the UPDATE's checks (phase 1) only read, so every
    // page write it makes evicts a page its writes (phase 2) dirtied.
    db.shared.pool.checkpoint().unwrap();
    let lsn = db.shared.pool.wal().end_lsn();
    writes.store(0, Ordering::SeqCst);
    *left.lock().unwrap() = fail_at;
    let r = s.execute(&format!(
        "UPDATE t SET v = v + 10000, pad = '{}'",
        "q".repeat(150)
    ));
    let fired = left.lock().unwrap().is_none() && fail_at.is_some();
    *left.lock().unwrap() = None;
    let made = writes.load(Ordering::SeqCst);
    let failed = match r {
        Ok(_) => {
            assert!(!fired, "{ctx}: the injected failure was swallowed");
            false
        }
        Err(crate::Error::Storage(rustql_storage::Error::Io(_))) => {
            assert!(fired, "{ctx}");
            true
        }
        Err(e) => panic!("{ctx}: {e}"),
    };
    if !failed {
        return (made, false);
    }
    // Phase 2 had begun: its mtrs (and the statement's rollback) logged.
    assert!(
        db.shared.pool.wal().end_lsn() > lsn,
        "{ctx}: failed before writing"
    );
    assert!(made > 0 || fail_at == Some(0), "{ctx}");

    // Only the statement failed: the transaction is open, the database
    // works, and the session reads A's changes and none of the UPDATE's.
    assert!(s.in_transaction(), "{ctx}");
    assert_eq!(
        query(&mut db.session(), "SELECT COUNT(*) FROM t"),
        [[Value::Int(ROWS)]],
        "{ctx}: another session reads the committed rows"
    );
    let plan: Vec<String> = query(&mut s, &format!("EXPLAIN {index_scan}"))
        .iter()
        .map(|r| r[0].to_string())
        .collect();
    assert!(plan.iter().any(|l| l.contains("using ix")), "{plan:?}");
    assert_eq!(query(&mut s, table_scan), want, "{ctx}: table scan");
    assert_eq!(query(&mut s, index_scan), want, "{ctx}: index scan");
    assert!(
        query(&mut s, "SELECT id FROM t WHERE v >= 10000").is_empty(),
        "{ctx}: an entry of the failed UPDATE"
    );
    assert_eq!(
        query(&mut s, "SELECT COUNT(*) FROM t WHERE pad = 'a'"),
        [[Value::Int(1)]],
        "{ctx}"
    );
    crate::index::check_indexes(&db, "t").unwrap_or_else(|e| panic!("{ctx}: {e}"));

    run(&mut s, "COMMIT");
    let mut fresh = db.session();
    assert_eq!(query(&mut fresh, table_scan), want, "{ctx}: after commit");
    assert_eq!(query(&mut fresh, index_scan), want, "{ctx}: after commit");
    db.purge().unwrap();
    assert_eq!(history_len(&db), 0, "{ctx}");
    assert_eq!(table_records(&db), want.len(), "{ctx}");
    assert_eq!(
        index_entries(&db, "ix"),
        want.len(),
        "{ctx}: entries == live rows"
    );
    crate::index::check_indexes(&db, "t").unwrap_or_else(|e| panic!("{ctx}: {e}"));
    drop((s, fresh));
    db.close().unwrap();
    (made, true)
}

/// Review Focus 3: inside a transaction that already has a read view, a
/// statement fails partway through its writes (an I/O error on a page
/// write that evicts a page it dirtied, after some of its versions, index
/// entries and left-entry records were written). Its partial changes vanish
/// from the session's own reads, the earlier statement's stay; after the
/// commit and a purge everything agrees.
#[test]
fn failed_update_mid_write_inside_snapshot_txn() {
    let (total, failed) = mid_write_failure(None);
    assert!(!failed);
    assert!(total >= 8, "the UPDATE evicts dirty pages ({total} writes)");
    // The first write, the last, and points in between.
    let mut points: Vec<u64> = (0..5).map(|k| k * (total - 1) / 4).collect();
    points.dedup();
    for n in points {
        let (_, failed) = mid_write_failure(Some(n));
        assert!(failed, "write {n} of {total} did not fail the UPDATE");
    }
}

/// Purge keeps an index entry that an intermediate version still needs:
/// T1 moves v 1 -> 2, T2 2 -> 1, then V's view (sees T2), then T3 1 -> 3.
/// Purging T1 and T2 must keep entry 1 (T3's left entry, but T2's version
/// has it), so V still finds the row through the index on v = 1.
#[test]
fn purge_keeps_entry_of_intermediate_version() {
    let (_g, db) = setup();
    let mut s = db.session();
    let mut hold = db.session();
    let mut view = db.session();
    run(
        &mut s,
        "CREATE INDEX ix ON t (v); INSERT INTO t VALUES (1, 1)",
    );
    // Holds back the purge steps after T1, T2 and T3's commits.
    run(&mut hold, "BEGIN");
    assert_eq!(ids(&mut hold), [1]);
    run(&mut s, "UPDATE t SET v = 2 WHERE id = 1");
    run(&mut s, "UPDATE t SET v = 1 WHERE id = 1");
    run(&mut view, "BEGIN");
    assert_eq!(ids(&mut view), [1]);
    run(&mut s, "UPDATE t SET v = 3 WHERE id = 1");
    assert_eq!(history_len(&db), 3);
    // Its commit's purge step purges T1 and T2 (all that is purgeable).
    run(&mut hold, "COMMIT");
    db.purge().unwrap();
    assert_eq!(history_len(&db), 1, "V needs T3's log");
    assert_eq!(index_entries(&db, "ix"), 2, "entries 1 (V's) and 3");
    let by_index = "SELECT id, v FROM t WHERE v = 1";
    let plan: Vec<String> = query(&mut view, &format!("EXPLAIN {by_index}"))
        .iter()
        .map(|r| r[0].to_string())
        .collect();
    assert!(plan.iter().any(|l| l.contains("using ix")), "{plan:?}");
    assert_eq!(query(&mut view, by_index), [[Value::Int(1), Value::Int(1)]]);
    assert!(query(&mut s, by_index).is_empty());
    run(&mut view, "COMMIT");
    db.purge().unwrap();
    assert_eq!(history_len(&db), 0);
    assert_eq!(table_records(&db), 1);
    assert_eq!(index_entries(&db, "ix"), 1, "one entry per live row");
    assert_eq!(
        query(&mut s, "SELECT id, v FROM t WHERE v = 3"),
        [[Value::Int(1), Value::Int(3)]]
    );
    crate::index::check_indexes(&db, "t").unwrap();
}

#[test]
fn ddl_purges_history() {
    let (_g, db) = setup();
    let mut s = db.session();
    let mut view = db.session();
    let values: Vec<String> = (1..=30).map(|i| format!("({i}, {i})")).collect();
    run(
        &mut s,
        &format!("INSERT INTO t VALUES {}", values.join(", ")),
    );
    run(&mut view, "BEGIN");
    assert_eq!(ids(&mut view).len(), 30);
    for k in 1..=20 {
        run(&mut s, &format!("DELETE FROM t WHERE id = {k}"));
    }
    run(&mut view, "COMMIT");
    assert!(history_len(&db) > 0);
    assert!(table_records(&db) > 10);
    run(&mut s, "CREATE INDEX ix ON t (v)");
    assert_eq!(history_len(&db), 0);
    assert_eq!(table_records(&db), 10);
    assert_eq!(index_entries(&db, "ix"), 10);
    crate::index::check_indexes(&db, "t").unwrap();
}

#[test]
fn row_limit_unchanged() {
    let (_g, db) = setup();
    let mut s = db.session();
    run(&mut s, "CREATE TABLE r (a TEXT, b TEXT)");
    // Key 6 bytes + row (2 count + 1 bitmap + 4 length + n) = n + 13.
    let fits = "x".repeat(3987);
    let over = "x".repeat(3988);
    run(&mut s, &format!("INSERT INTO r (a) VALUES ('{fits}')"));
    let e = err(&mut s, &format!("INSERT INTO r (a) VALUES ('{over}')"));
    assert_eq!(
        e,
        "ERROR 1118: Row size too large. The maximum row size for the used table type is 4000 bytes"
    );
    assert_eq!(err(&mut s, &format!("UPDATE r SET b = '{over}'")), e);
    // A 4000-byte row gets a new version over an old one.
    let other = "y".repeat(3987);
    assert_eq!(affected(&mut s, &format!("UPDATE r SET a = '{other}'")), 1);
    assert_eq!(
        query(&mut s, "SELECT a FROM r"),
        [[Value::Text(other.clone())]]
    );
    run(&mut s, "DELETE FROM r");
    assert!(query(&mut s, "SELECT a FROM r").is_empty());
}

#[test]
fn too_many_transactions_is_1637() {
    let e = crate::Error::from(rustql_storage::Error::TooManyTransactions);
    assert_eq!(
        e.to_string(),
        "ERROR 1637: Too many active concurrent transactions"
    );
}

#[test]
fn read_committed_sees_each_commit() {
    let (_g, db) = setup();
    let mut a = db.session();
    let mut b = db.session();
    run(
        &mut a,
        "SET SESSION TRANSACTION ISOLATION LEVEL READ COMMITTED",
    );
    run(&mut a, "BEGIN");
    assert_eq!(ids(&mut a), Vec::<i64>::new());
    run(&mut b, "INSERT INTO t VALUES (1, 1)");
    assert_eq!(ids(&mut a), [1]);
    run(&mut b, "INSERT INTO t VALUES (2, 2)");
    assert_eq!(ids(&mut a), [1, 2]);
    run(&mut a, "COMMIT");
}

#[test]
fn next_txn_level_applies_once() {
    let (_g, db) = setup();
    let mut a = db.session();
    let mut b = db.session();
    run(&mut a, "SET TRANSACTION ISOLATION LEVEL READ COMMITTED");
    run(&mut a, "BEGIN");
    assert_eq!(ids(&mut a), Vec::<i64>::new());
    run(&mut b, "INSERT INTO t VALUES (1, 1)");
    assert_eq!(ids(&mut a), [1]);
    run(&mut a, "COMMIT");
    // The next transaction is back to the session level, REPEATABLE READ.
    run(&mut a, "BEGIN");
    assert_eq!(ids(&mut a), [1]);
    run(&mut b, "INSERT INTO t VALUES (2, 2)");
    assert_eq!(ids(&mut a), [1]);
    run(&mut a, "COMMIT");
    // The session form does not touch a transaction already open.
    run(&mut a, "BEGIN");
    assert_eq!(ids(&mut a), [1, 2]);
    run(
        &mut a,
        "SET SESSION TRANSACTION ISOLATION LEVEL READ COMMITTED",
    );
    run(&mut b, "INSERT INTO t VALUES (3, 3)");
    assert_eq!(ids(&mut a), [1, 2]);
    run(&mut a, "COMMIT");
    run(&mut a, "BEGIN");
    assert_eq!(ids(&mut a), [1, 2, 3]);
    run(&mut b, "INSERT INTO t VALUES (4, 4)");
    assert_eq!(ids(&mut a), [1, 2, 3, 4]);
}

#[test]
fn serializable_refused_1235() {
    let (_g, db) = setup();
    let mut a = db.session();
    for (sql, level) in [
        (
            "SET TRANSACTION ISOLATION LEVEL SERIALIZABLE",
            "SERIALIZABLE",
        ),
        (
            "SET SESSION TRANSACTION ISOLATION LEVEL SERIALIZABLE",
            "SERIALIZABLE",
        ),
        (
            "SET TRANSACTION ISOLATION LEVEL READ UNCOMMITTED",
            "READ UNCOMMITTED",
        ),
        (
            "SET SESSION TRANSACTION ISOLATION LEVEL READ UNCOMMITTED",
            "READ UNCOMMITTED",
        ),
    ] {
        assert_eq!(
            err(&mut a, sql),
            format!("ERROR 1235: This version of RustQL doesn't yet support '{level}'"),
            "{sql}"
        );
    }
}

/// The `rows=` and `loops=` of the table scan line of `EXPLAIN ANALYZE
/// <sql>` (the last line).
fn scan_actual(s: &mut Session<'_>, sql: &str) -> String {
    let lines = query(s, &format!("EXPLAIN ANALYZE {sql}"));
    let last = lines.last().and_then(|r| r.first()).map(|v| v.to_string());
    let last = last.unwrap_or_default();
    assert!(last.contains("-> Table scan on t"), "{last}");
    let actual = &last[last.find(" (actual time=").expect(&last)..];
    let counts = &actual[actual.find(" rows=").expect(&last) + 1..];
    counts.trim_end_matches(')').to_string()
}

#[test]
fn explain_analyze_reads_like_its_select() {
    let (_g, db) = setup();
    let mut a = db.session();
    let mut b = db.session();
    run(&mut a, "BEGIN");
    run(&mut a, "INSERT INTO t VALUES (1, 10), (2, 20)");
    // The transaction sees its own rows; another session's consistent read
    // does not, and does not wait for them.
    assert_eq!(
        scan_actual(&mut a, "SELECT * FROM t"),
        "rows=2 loops=1 batches=1"
    );
    assert_eq!(
        scan_actual(&mut b, "SELECT * FROM t"),
        "rows=0 loops=1 batches=0"
    );
    // A locking read locks as its SELECT would: a's insert locks hold it off.
    assert_eq!(
        err(&mut b, "EXPLAIN ANALYZE SELECT * FROM t FOR UPDATE NOWAIT"),
        err(&mut b, "SELECT * FROM t FOR UPDATE NOWAIT"),
    );
    run(&mut a, "COMMIT");
    assert_eq!(
        scan_actual(&mut b, "SELECT * FROM t"),
        "rows=2 loops=1 batches=1"
    );
    // A locking read scans row by row.
    assert_eq!(
        scan_actual(&mut b, "SELECT * FROM t FOR UPDATE NOWAIT"),
        "rows=2 loops=1"
    );
}

#[test]
fn next_level_inside_txn_1568() {
    let (_g, db) = setup();
    let mut a = db.session();
    run(&mut a, "BEGIN");
    assert_eq!(
        err(&mut a, "SET TRANSACTION ISOLATION LEVEL READ COMMITTED"),
        "ERROR 1568: Transaction characteristics can't be changed while a transaction is in progress"
    );
    // The transaction stays open.
    assert!(a.in_transaction());
}

// AUTO_INCREMENT and hidden row-id counters are not transactional (Task 6
// of milestone 5b): a value handed out is never handed out again, whatever
// happens to the statement or transaction that took it.

/// The first column of `sql`'s rows, as integers.
fn ints(s: &mut Session<'_>, sql: &str) -> Vec<i64> {
    match s.execute(sql).unwrap().pop() {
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

/// The hidden row ids of `table`, in key order (latest versions).
fn row_ids(db: &Database, table: &str) -> Vec<u64> {
    let def = db.shared.lookup(table).unwrap();
    let tree = db.shared.tree(&def).unwrap();
    tree.rows(
        std::ops::Bound::Unbounded,
        std::ops::Bound::Unbounded,
        rustql_storage::ReadMode::Latest,
    )
    .unwrap()
    .map(|e| {
        let (key, _) = e.unwrap();
        let mut b = [0u8; 8];
        b[2..].copy_from_slice(&key);
        u64::from_be_bytes(b)
    })
    .collect()
}

#[test]
fn auto_increment_rollback_leaves_gap() {
    let (_g, db) = setup();
    let mut a = db.session();
    run(
        &mut a,
        "CREATE TABLE ai (id INT AUTO_INCREMENT PRIMARY KEY, v INT)",
    );
    run(&mut a, "BEGIN; INSERT INTO ai (v) VALUES (1)");
    assert_eq!(ints(&mut a, "SELECT LAST_INSERT_ID()"), [1]);
    run(&mut a, "ROLLBACK");
    run(&mut a, "INSERT INTO ai (v) VALUES (2)");
    assert_eq!(ints(&mut a, "SELECT id FROM ai"), [2]);
    // Autocommit off: the same.
    run(
        &mut a,
        "SET autocommit = 0; INSERT INTO ai (v) VALUES (3); ROLLBACK",
    );
    run(&mut a, "INSERT INTO ai (v) VALUES (4); COMMIT");
    assert_eq!(ints(&mut a, "SELECT id FROM ai"), [2, 4]);
}

#[test]
fn failed_insert_consumes_values() {
    let (_g, p) = tmp();
    let db = Database::open(&p).unwrap();
    {
        let mut a = db.session();
        run(
            &mut a,
            "CREATE TABLE ai (id INT AUTO_INCREMENT PRIMARY KEY, v INT)",
        );
        run(&mut a, "INSERT INTO ai (v) VALUES (1), (2)");
        assert_eq!(ints(&mut a, "SELECT id FROM ai"), [1, 2]);
        // The two NULLs take 3 and 4 before the duplicate fails the statement.
        assert_eq!(
            err(&mut a, "INSERT INTO ai VALUES (NULL, 3), (NULL, 4), (1, 5)"),
            "ERROR 1062: Duplicate entry '1' for key 'PRIMARY'"
        );
        // DDL rewrites the table's definition from the catalog: the values
        // handed out above stay used.
        run(&mut a, "CREATE INDEX iv ON ai (v)");
        run(&mut a, "INSERT INTO ai (v) VALUES (6)");
        assert_eq!(ints(&mut a, "SELECT id FROM ai"), [1, 2, 5]);
    }
    db.close().unwrap();
    let db = Database::open(&p).unwrap();
    let mut a = db.session();
    run(&mut a, "INSERT INTO ai (v) VALUES (7)");
    assert_eq!(ints(&mut a, "SELECT id FROM ai"), [1, 2, 5, 6]);
}

#[test]
fn hidden_row_id_not_reused_after_rollback() {
    let (_g, p) = tmp();
    let db = Database::open(&p).unwrap();
    {
        let mut a = db.session();
        run(&mut a, "CREATE TABLE h (x INT)");
        run(&mut a, "BEGIN; INSERT INTO h VALUES (1); ROLLBACK");
        run(&mut a, "INSERT INTO h VALUES (2)");
        // A failed statement consumes its row ids too.
        assert_eq!(
            err(&mut a, "INSERT INTO h VALUES (3), (4, 5)"),
            "ERROR 1136: Column count doesn't match value count at row 2"
        );
        run(&mut a, "INSERT INTO h VALUES (4)");
    }
    assert_eq!(row_ids(&db, "h"), [2, 4]);
    db.close().unwrap();
    let db = Database::open(&p).unwrap();
    db.session().execute("INSERT INTO h VALUES (5)").unwrap();
    assert_eq!(row_ids(&db, "h"), [2, 4, 5]);
}

#[test]
fn counters_survive_crash() {
    let q = |db: &mut Database, sql: &str| match db.execute(sql).unwrap().pop() {
        Some(QueryResult::Rows { rows, .. }) => rows
            .into_iter()
            .map(|r| match r[0] {
                Value::Int(i) => i,
                ref v => panic!("expected an int, got {v:?}"),
            })
            .collect::<Vec<i64>>(),
        other => panic!("expected rows, got {other:?}"),
    };
    for seed in 0..8 {
        let disk = rustql_storage::SimDisk::new(seed);
        let mut db = open_sim(&disk, 32);
        db.execute(
            "CREATE TABLE ai (id INT AUTO_INCREMENT PRIMARY KEY, v INT); \
             CREATE TABLE h (x INT); \
             INSERT INTO ai (v) VALUES (1), (2), (3); \
             INSERT INTO h VALUES (1), (2)",
        )
        .unwrap();
        // A rolled-back insert leaves a gap; the next committed row is
        // above it.
        db.execute("BEGIN; INSERT INTO ai (v) VALUES (4); ROLLBACK")
            .unwrap();
        db.execute("INSERT INTO ai (v) VALUES (5)").unwrap();
        assert_eq!(q(&mut db, "SELECT id FROM ai"), [1, 2, 3, 5]);
        // Uncommitted at the crash: these ids may be handed out again.
        db.execute("BEGIN; INSERT INTO ai (v) VALUES (6); INSERT INTO h VALUES (3)")
            .unwrap();
        crate::test_util::power_loss(&disk, db);
        let mut db = open_sim(&disk, 32);
        assert_eq!(q(&mut db, "SELECT id FROM ai"), [1, 2, 3, 5], "seed {seed}");
        assert_eq!(row_ids(&db, "h"), [1, 2], "seed {seed}");
        // New ids are above every id a committed row got.
        db.execute("INSERT INTO ai (v) VALUES (7); INSERT INTO h VALUES (4)")
            .unwrap();
        let ai = q(&mut db, "SELECT id FROM ai");
        assert_eq!(ai[..4], [1, 2, 3, 5], "seed {seed}");
        assert!(ai.len() == 5 && ai[4] > 5, "seed {seed}: {ai:?}");
        let h = row_ids(&db, "h");
        assert!(h.len() == 3 && h[2] > 2, "seed {seed}: {h:?}");
        db.close().unwrap();
    }
}

// ---- INSERT's duplicate-check and insert-intention locks ----
//
// The blocking party is a raw storage transaction, so each test controls
// exactly which lock is held (two-session tests are at the top of this
// file).

mod insert_locks {
    use std::thread;
    use std::time::{Duration, Instant};

    use rustql_storage::{BTree, Implicit, LockKey, LockKind, LockMode, LockWait, TryInsert, Txn};

    use super::{TIMEOUT_1205, err, ids, run};
    use crate::database::Database;
    use crate::encoding::{encode_key, encode_row};
    use crate::test_util::{TempPath, tmp};
    use crate::value::Value;

    const DUP_5: &str = "ERROR 1062: Duplicate entry '5' for key 'PRIMARY'";

    /// `t` with rows 1 and 10; sessions opened later wait 300 ms for a
    /// row lock.
    fn setup() -> (TempPath, Database) {
        let (g, p) = tmp();
        let mut db = Database::open(&p).unwrap();
        db.execute(
            "CREATE TABLE t (id INT PRIMARY KEY, v INT); INSERT INTO t VALUES (1, 1), (10, 10)",
        )
        .unwrap();
        db.set_lock_wait_timeout(Duration::from_millis(300));
        (g, db)
    }

    fn table(db: &Database, name: &str) -> BTree {
        let def = db.shared.lookup(name).unwrap();
        db.shared.tree(&def).unwrap()
    }

    fn key(id: i64) -> Vec<u8> {
        encode_key(&[Value::Int(id)])
    }

    /// The raw transaction inserts row `(id, v)` of `t`.
    fn raw_insert(raw: &Txn, tree: &mut BTree, id: i64, v: i64) {
        let row = encode_row(&[Value::Int(id), Value::Int(v)]);
        assert_eq!(
            tree.try_insert_version(raw, &key(id), &row).unwrap(),
            TryInsert::Inserted
        );
    }

    /// Runs `sql` in `s` and returns its error text and how long it took.
    fn timed_err(s: &mut crate::session::Session<'_>, sql: &str) -> (String, Duration) {
        let t0 = Instant::now();
        let e = err(s, sql);
        (e, t0.elapsed())
    }

    #[test]
    fn insert_waits_for_gap_lock() {
        let (_g, db) = setup();
        let tree = table(&db, "t");
        let pool = &db.shared.pool;
        let raw = pool.begin();
        raw.lock(
            &tree,
            LockKey::Key(key(10)),
            LockMode::Shared,
            LockKind::GapOnly,
            LockWait::NoWait,
            Implicit::None,
        )
        .unwrap();
        let mut s = db.session();
        let (e, waited) = timed_err(&mut s, "INSERT INTO t VALUES (5, 5)");
        assert_eq!(e, TIMEOUT_1205);
        assert!(
            waited >= Duration::from_millis(250) && waited < Duration::from_secs(10),
            "{waited:?}"
        );
        assert_eq!(ids(&mut s), [1, 10]);
        raw.rollback().unwrap();
        assert_eq!(pool.lock_count(), 0);
        run(&mut s, "INSERT INTO t VALUES (5, 5)");
        assert_eq!(ids(&mut s), [1, 5, 10]);
        assert_eq!(pool.lock_count(), 0);
    }

    #[test]
    fn insert_into_other_gap_proceeds() {
        let (_g, db) = setup();
        let tree = table(&db, "t");
        let pool = &db.shared.pool;
        let raw = pool.begin();
        raw.lock(
            &tree,
            LockKey::Key(key(10)),
            LockMode::Shared,
            LockKind::GapOnly,
            LockWait::NoWait,
            Implicit::None,
        )
        .unwrap();
        let mut s = db.session();
        // Below 1 and above 10: other gaps than (1, 10).
        run(&mut s, "INSERT INTO t VALUES (0, 0), (20, 20)");
        assert_eq!(ids(&mut s), [0, 1, 10, 20]);
        raw.rollback().unwrap();
        assert_eq!(pool.lock_count(), 0);
    }

    #[test]
    fn insert_over_uncommitted_insert_waits() {
        let (_g, db) = setup();
        let mut tree = table(&db, "t");
        let pool = &db.shared.pool;
        let raw = pool.begin();
        raw_insert(&raw, &mut tree, 5, 50);
        let mut s = db.session();
        let (e, waited) = timed_err(&mut s, "INSERT INTO t VALUES (5, 5)");
        assert_eq!(e, TIMEOUT_1205);
        assert!(
            waited >= Duration::from_millis(250) && waited < Duration::from_secs(10),
            "{waited:?}"
        );
        // Inside a transaction too; the transaction stays open.
        run(&mut s, "BEGIN; INSERT INTO t VALUES (7, 7)");
        assert_eq!(err(&mut s, "INSERT INTO t VALUES (5, 5)"), TIMEOUT_1205);
        assert!(s.in_transaction());
        run(&mut s, "COMMIT");
        raw.rollback().unwrap();
        assert_eq!(pool.lock_count(), 0);
        assert_eq!(ids(&mut s), [1, 7, 10]);
    }

    /// The raw transaction inserts row 5 and ends (`commit`) after 200 ms
    /// while the session's INSERT of 5 waits; returns the INSERT's result
    /// and how long it waited.
    fn insert_while_holder_ends(db: &Database, commit: bool) -> (Result<(), String>, Duration) {
        let pool = &db.shared.pool;
        let raw = pool.begin();
        raw_insert(&raw, &mut table(db, "t"), 5, 50);
        let mut s = db.session();
        s.execute("SET innodb_lock_wait_timeout = 2").unwrap();
        thread::scope(|sc| {
            let ender = sc.spawn(move || {
                thread::sleep(Duration::from_millis(200));
                if commit {
                    raw.commit().unwrap();
                } else {
                    raw.rollback().unwrap();
                }
            });
            let t0 = Instant::now();
            let r = s
                .execute("INSERT INTO t VALUES (5, 5)")
                .map(|_| ())
                .map_err(|e| e.to_string());
            let waited = t0.elapsed();
            ender.join().unwrap();
            (r, waited)
        })
    }

    #[test]
    fn insert_duplicate_after_holder_commits_is_1062() {
        let (_g, db) = setup();
        let (r, waited) = insert_while_holder_ends(&db, true);
        assert_eq!(r.unwrap_err(), DUP_5);
        assert!(
            waited >= Duration::from_millis(150) && waited < Duration::from_secs(10),
            "{waited:?}"
        );
        assert_eq!(ids(&mut db.session()), [1, 5, 10]);
        assert_eq!(db.shared.pool.lock_count(), 0);
    }

    #[test]
    fn insert_after_holder_rolls_back_succeeds() {
        let (_g, db) = setup();
        let (r, waited) = insert_while_holder_ends(&db, false);
        r.unwrap();
        assert!(
            waited >= Duration::from_millis(150) && waited < Duration::from_secs(10),
            "{waited:?}"
        );
        let mut s = db.session();
        assert_eq!(ids(&mut s), [1, 5, 10]);
        assert_eq!(
            super::query(&mut s, "SELECT v FROM t WHERE id = 5"),
            [[Value::Int(5)]]
        );
        assert_eq!(db.shared.pool.lock_count(), 0);
    }

    #[test]
    fn unique_secondary_duplicate_waits_then_1062() {
        let (_g, mut db) = setup();
        db.execute("CREATE TABLE u (id INT PRIMARY KEY, e INT UNIQUE)")
            .unwrap();
        let def = db.shared.lookup("u").unwrap();
        let mut index = crate::index::open_tree(&db.shared, &def.indexes[0]).unwrap();
        let pool = &db.shared.pool;

        // Uncommitted row (5, 7) and its entry; the session's (6, 7) times
        // out on the entry.
        let raw = pool.begin();
        let mut tree = table(&db, "u");
        raw_insert(&raw, &mut tree, 5, 7);
        let mut entry = encode_key(&[Value::Int(7)]);
        entry.extend_from_slice(&key(5));
        assert_eq!(
            index.try_insert_entry(&raw, &entry, &key(5), None).unwrap(),
            TryInsert::Inserted
        );
        let mut s = db.session();
        let (e, waited) = timed_err(&mut s, "INSERT INTO u VALUES (6, 7)");
        assert_eq!(e, TIMEOUT_1205);
        assert!(
            waited >= Duration::from_millis(250) && waited < Duration::from_secs(10),
            "{waited:?}"
        );
        assert!(super::query(&mut s, "SELECT id FROM u").is_empty());

        // Once the holder commits, the waiting INSERT is a duplicate.
        s.execute("SET innodb_lock_wait_timeout = 2").unwrap();
        thread::scope(|sc| {
            let ender = sc.spawn(move || {
                thread::sleep(Duration::from_millis(200));
                raw.commit().unwrap();
            });
            let t0 = Instant::now();
            let e = err(&mut s, "INSERT INTO u VALUES (6, 7)");
            let waited = t0.elapsed();
            ender.join().unwrap();
            assert_eq!(e, "ERROR 1062: Duplicate entry '7' for key 'e'");
            assert!(
                waited >= Duration::from_millis(150) && waited < Duration::from_secs(10),
                "{waited:?}"
            );
        });
        assert_eq!(
            super::query(&mut s, "SELECT id, e FROM u"),
            [[Value::Int(5), Value::Int(7)]]
        );
        assert_eq!(pool.lock_count(), 0);
        crate::index::check_indexes(&db, "u").unwrap();
    }

    #[test]
    fn statement_failing_midway_changes_nothing() {
        let (_g, db) = setup();
        let pool = &db.shared.pool;
        let mut s = db.session();
        let dup = "ERROR 1062: Duplicate entry '10' for key 'PRIMARY'";
        // Autocommit: rows 2 and 3 are written, then row 10 fails.
        assert_eq!(
            err(&mut s, "INSERT INTO t VALUES (2, 2), (3, 3), (10, 0)"),
            dup
        );
        assert!(!s.in_transaction());
        assert_eq!(ids(&mut s), [1, 10]);
        assert_eq!(pool.lock_count(), 0);
        // Inside BEGIN: only the statement is undone.
        run(&mut s, "BEGIN; INSERT INTO t VALUES (4, 4)");
        assert_eq!(
            err(&mut s, "INSERT INTO t VALUES (2, 2), (3, 3), (10, 0)"),
            dup
        );
        assert!(s.in_transaction());
        assert_eq!(ids(&mut s), [1, 4, 10]);
        run(&mut s, "COMMIT");
        assert_eq!(ids(&mut db.session()), [1, 4, 10]);
        assert_eq!(pool.lock_count(), 0);
        crate::index::check_indexes(&db, "t").unwrap();
    }
}

// ---- UPDATE and DELETE: index access paths and the locks they scan ----
//
// As above, the blocking party is always a raw storage transaction.

mod scan_locks {
    use std::time::{Duration, Instant};

    use rustql_storage::{BTree, Implicit, LockKey, LockKind, LockMode, LockWait, TryInsert, Txn};

    use super::{TIMEOUT_1205, affected, err, ids, query, run};
    use crate::database::Database;
    use crate::encoding::{encode_key, encode_row};
    use crate::test_util::{TempPath, tmp};
    use crate::value::Value;

    /// `t (id, v, s)` with an index on `s` and rows (1, 1, 10), (2, 7,
    /// 20), (3, 7, 30), (4, 4, 40); sessions opened later wait 300 ms for
    /// a row lock.
    fn setup() -> (TempPath, Database) {
        let (g, p) = tmp();
        let mut db = Database::open(&p).unwrap();
        db.execute(
            "CREATE TABLE t (id INT PRIMARY KEY, v INT, s INT, KEY (s)); \
             INSERT INTO t VALUES (1, 1, 10), (2, 7, 20), (3, 7, 30), (4, 4, 40)",
        )
        .unwrap();
        db.set_lock_wait_timeout(Duration::from_millis(300));
        (g, db)
    }

    fn table(db: &Database, name: &str) -> BTree {
        let def = db.shared.lookup(name).unwrap();
        db.shared.tree(&def).unwrap()
    }

    fn key(id: i64) -> Vec<u8> {
        encode_key(&[Value::Int(id)])
    }

    /// The raw transaction X-locks row `id` of `tree` (record only).
    fn raw_x(raw: &Txn, tree: &BTree, id: i64) -> rustql_storage::Result<()> {
        raw.lock(
            tree,
            LockKey::Key(key(id)),
            LockMode::Exclusive,
            LockKind::RecordOnly,
            LockWait::NoWait,
            Implicit::Record,
        )
        .map(|_| ())
    }

    /// Runs `sql` in `s`, expecting ERROR 1205 after about the 300 ms wait.
    fn times_out(s: &mut crate::session::Session<'_>, sql: &str) {
        let t0 = Instant::now();
        assert_eq!(err(s, sql), TIMEOUT_1205, "{sql}");
        let waited = t0.elapsed();
        assert!(
            waited >= Duration::from_millis(250) && waited < Duration::from_secs(10),
            "{sql}: {waited:?}"
        );
    }

    /// Runs `sql` in `s`, expecting it to succeed without waiting. No
    /// wall-clock bound: nothing releases a lock while it runs, so a
    /// statement that blocked on a row lock would fail with ERROR 1205
    /// (and `run` panic) instead of succeeding slowly; a time bound would
    /// only measure the machine's load (fsync included).
    fn at_once(s: &mut crate::session::Session<'_>, sql: &str) {
        run(s, sql);
    }

    fn vs(s: &mut crate::session::Session<'_>) -> Vec<Vec<Value>> {
        query(s, "SELECT id, v FROM t ORDER BY id")
    }

    fn row(id: i64, v: i64) -> Vec<Value> {
        vec![Value::Int(id), Value::Int(v)]
    }

    #[test]
    fn update_by_pk_waits_only_for_that_row() {
        let (_g, db) = setup();
        let tree = table(&db, "t");
        let pool = &db.shared.pool;
        let raw = pool.begin();
        raw_x(&raw, &tree, 1).unwrap();
        let mut s = db.session();
        at_once(&mut s, "UPDATE t SET v = 0 WHERE id = 2");
        at_once(&mut s, "DELETE FROM t WHERE id = 4");
        times_out(&mut s, "UPDATE t SET v = 0 WHERE id = 1");
        times_out(&mut s, "DELETE FROM t WHERE id = 1");
        // A primary-key range that reaches row 1.
        times_out(&mut s, "UPDATE t SET v = 0 WHERE id < 3");
        raw.rollback().unwrap();
        assert_eq!(pool.lock_count(), 0);
        assert_eq!(vs(&mut s), [row(1, 1), row(2, 0), row(3, 7)]);
    }

    #[test]
    fn update_full_scan_rr_locks_supremum() {
        let (_g, db) = setup();
        let tree = table(&db, "t");
        let pool = &db.shared.pool;
        let mut s = db.session();
        run(&mut s, "BEGIN");
        assert_eq!(affected(&mut s, "UPDATE t SET v = v"), 0);
        // A next-key lock on each of the four rows, and on the supremum.
        assert_eq!(pool.lock_count(), 5);
        let raw = pool.begin();
        let insert_after_last = |raw: &Txn| {
            raw.lock(
                &tree,
                LockKey::Supremum,
                LockMode::Exclusive,
                LockKind::InsertIntention,
                LockWait::Wait(Duration::from_millis(300)),
                Implicit::None,
            )
        };
        let t0 = Instant::now();
        assert!(matches!(
            insert_after_last(&raw),
            Err(rustql_storage::Error::LockWaitTimeout)
        ));
        assert!(t0.elapsed() < Duration::from_secs(10));
        // Every row is locked too.
        assert!(matches!(
            raw_x(&raw, &tree, 4),
            Err(rustql_storage::Error::LockNotAvailable)
        ));
        run(&mut s, "COMMIT");
        insert_after_last(&raw).unwrap();
        raw.rollback().unwrap();
        assert_eq!(pool.lock_count(), 0);
    }

    #[test]
    fn update_rc_releases_rejected_rows() {
        let (_g, db) = setup();
        let tree = table(&db, "t");
        let pool = &db.shared.pool;
        let mut s = db.session();
        run(
            &mut s,
            "SET SESSION TRANSACTION ISOLATION LEVEL READ COMMITTED; BEGIN",
        );
        // `v` has no index: a full scan, which rejects rows 1 and 4.
        assert_eq!(affected(&mut s, "UPDATE t SET v = 0 WHERE v = 7"), 2);
        // Only the matched rows stay locked: no gap, no supremum.
        assert_eq!(pool.lock_count(), 2);
        let raw = pool.begin();
        raw_x(&raw, &tree, 1).unwrap();
        raw_x(&raw, &tree, 4).unwrap();
        assert!(matches!(
            raw_x(&raw, &tree, 2),
            Err(rustql_storage::Error::LockNotAvailable)
        ));
        raw.rollback().unwrap();
        run(&mut s, "COMMIT");
        assert_eq!(pool.lock_count(), 0);
        assert_eq!(vs(&mut s), [row(1, 1), row(2, 0), row(3, 0), row(4, 4)]);
    }

    /// `s` (READ COMMITTED, in BEGIN) runs one statement that locks row
    /// `id` of `t` record-only in `mode`, outside any scan.
    fn session_lock(s: &mut crate::session::Session<'_>, tree: &BTree, id: i64, mode: LockMode) {
        s.run_test_statement(|x| {
            x.lock_row(
                tree,
                LockKey::Key(key(id)),
                mode,
                LockKind::RecordOnly,
                rustql_sql::LockWaitPolicy::Wait,
                Implicit::Record,
            )?;
            Ok(crate::database::QueryResult::Affected { rows: 0 })
        })
        .unwrap();
    }

    /// The raw transaction's X request on row `id` waits 300 ms and times
    /// out.
    fn raw_x_times_out(raw: &Txn, tree: &BTree, id: i64) {
        let t0 = Instant::now();
        let r = raw.lock(
            tree,
            LockKey::Key(key(id)),
            LockMode::Exclusive,
            LockKind::RecordOnly,
            LockWait::Wait(Duration::from_millis(300)),
            Implicit::Record,
        );
        assert!(
            matches!(r, Err(rustql_storage::Error::LockWaitTimeout)),
            "{r:?}"
        );
        assert!(t0.elapsed() < Duration::from_secs(10));
    }

    #[test]
    fn rc_reject_keeps_lock_from_earlier_statement() {
        let (_g, db) = setup();
        let tree = table(&db, "t");
        let pool = &db.shared.pool;
        let mut s = db.session();
        run(
            &mut s,
            "SET SESSION TRANSACTION ISOLATION LEVEL READ COMMITTED; BEGIN",
        );
        // An earlier statement X-locks row 4 (it matches, changes nothing).
        assert_eq!(affected(&mut s, "UPDATE t SET v = v WHERE id = 4"), 0);
        // And another one row 1, outside any scan.
        session_lock(&mut s, &tree, 1, LockMode::Exclusive);
        assert_eq!(pool.lock_count(), 2);
        // A full scan rejects rows 1 and 4: their locks were not its own.
        assert_eq!(affected(&mut s, "UPDATE t SET v = 0 WHERE v = 7"), 2);
        assert_eq!(pool.lock_count(), 4);
        let raw = pool.begin();
        raw_x_times_out(&raw, &tree, 4);
        raw_x_times_out(&raw, &tree, 1);
        // The same through a secondary index.
        assert_eq!(affected(&mut s, "DELETE FROM t WHERE s <= 40 AND v = 9"), 0);
        raw_x_times_out(&raw, &tree, 4);
        raw.rollback().unwrap();
        run(&mut s, "COMMIT");
        assert_eq!(pool.lock_count(), 0);
    }

    #[test]
    fn rc_reject_releases_only_new_locks() {
        let (_g, db) = setup();
        let tree = table(&db, "t");
        let pool = &db.shared.pool;
        let mut s = db.session();
        run(
            &mut s,
            "SET SESSION TRANSACTION ISOLATION LEVEL READ COMMITTED; BEGIN",
        );
        // An earlier S lock on row 1; the scan's X lock on it is new.
        session_lock(&mut s, &tree, 1, LockMode::Shared);
        assert_eq!(affected(&mut s, "UPDATE t SET v = 0 WHERE v = 7"), 2);
        // Rows 2 and 3 (X), plus row 1's earlier S: the new X on row 1,
        // and row 4's, were given back.
        assert_eq!(pool.lock_count(), 3);
        let raw = pool.begin();
        raw_x(&raw, &tree, 4).unwrap();
        assert!(matches!(
            raw_x(&raw, &tree, 1),
            Err(rustql_storage::Error::LockNotAvailable)
        ));
        raw.lock(
            &tree,
            LockKey::Key(key(1)),
            LockMode::Shared,
            LockKind::RecordOnly,
            LockWait::NoWait,
            Implicit::Record,
        )
        .unwrap();
        raw.rollback().unwrap();
        // Through a secondary index: both the entry's and the clustered
        // record's new locks of a rejected row are given back.
        run(&mut s, "COMMIT; BEGIN");
        assert_eq!(pool.lock_count(), 0);
        assert_eq!(
            affected(
                &mut s,
                "UPDATE t SET v = 5 WHERE s BETWEEN 10 AND 40 AND v = 0"
            ),
            2
        );
        // Rows 2 and 3: an entry lock and a clustered lock each.
        assert_eq!(pool.lock_count(), 4);
        let raw = pool.begin();
        raw_x(&raw, &tree, 1).unwrap();
        raw_x(&raw, &tree, 4).unwrap();
        raw.rollback().unwrap();
        run(&mut s, "COMMIT");
        assert_eq!(pool.lock_count(), 0);
    }

    #[test]
    fn delete_through_secondary_locks_clustered() {
        let (_g, db) = setup();
        let tree = table(&db, "t");
        let pool = &db.shared.pool;
        let raw = pool.begin();
        raw_x(&raw, &tree, 3).unwrap();
        let mut s = db.session();
        // Row 3's index entry is free; its clustered record is not.
        times_out(&mut s, "DELETE FROM t WHERE s = 30");
        times_out(&mut s, "UPDATE t SET v = 0 WHERE s BETWEEN 25 AND 35");
        // Through the index, other rows are never reached.
        at_once(&mut s, "DELETE FROM t WHERE s = 20");
        at_once(&mut s, "UPDATE t SET v = 9 WHERE s > 35");
        raw.rollback().unwrap();
        assert_eq!(pool.lock_count(), 0);
        assert_eq!(vs(&mut s), [row(1, 1), row(3, 7), row(4, 9)]);
        crate::index::check_indexes(&db, "t").unwrap();
    }

    #[test]
    fn update_pk_change_checks_duplicate() {
        let (_g, db) = setup();
        let pool = &db.shared.pool;
        let mut s = db.session();
        run(
            &mut s,
            "CREATE TABLE p (id INT PRIMARY KEY, v INT); INSERT INTO p VALUES (1, 1), (2, 2), (3, 3)",
        );
        let pids = |s: &mut crate::session::Session<'_>| -> Vec<Vec<Value>> {
            query(s, "SELECT id, v FROM p ORDER BY id")
        };
        // An uncommitted row 5: the key change waits for its writer, as an
        // INSERT of 5 would.
        let raw = pool.begin();
        let mut ptree = table(&db, "p");
        assert_eq!(
            ptree
                .try_insert_version(&raw, &key(5), &encode_row(&[Value::Int(5), Value::Int(50)]))
                .unwrap(),
            TryInsert::Inserted
        );
        times_out(&mut s, "UPDATE p SET id = 5 WHERE id = 1");
        raw.commit().unwrap();
        assert_eq!(
            err(&mut s, "UPDATE p SET id = 5 WHERE id = 1"),
            "ERROR 1062: Duplicate entry '5' for key 'PRIMARY'"
        );
        // Two changed rows on one key: caught before any write.
        assert_eq!(
            err(&mut s, "UPDATE p SET id = 9 WHERE id < 3"),
            "ERROR 1062: Duplicate entry '9' for key 'PRIMARY'"
        );
        // A swap, and a key freed by a delete, are no duplicates.
        run(&mut s, "UPDATE p SET id = 3 - id WHERE id IN (1, 2)");
        run(&mut s, "DELETE FROM p WHERE id = 5");
        run(&mut s, "UPDATE p SET id = 5 WHERE id = 3");
        assert_eq!(pids(&mut s), [row(1, 2), row(2, 1), row(5, 3)]);
        assert_eq!(pool.lock_count(), 0);
        assert_eq!(ids(&mut s), [1, 2, 3, 4]);
    }
}

// ---- Locking reads: SELECT ... FOR UPDATE / FOR SHARE ----
//
// Two sessions conflict on row locks: a locking read against a writer or
// another locking read.

mod locking_reads {
    use std::thread;
    use std::time::{Duration, Instant};

    use rustql_storage::{BTree, Implicit, LockKey, LockKind, LockMode, LockWait, Locked, Txn};

    use super::{TIMEOUT_1205, err, query, run};
    use crate::database::Database;
    use crate::encoding::encode_key;
    use crate::session::Session;
    use crate::test_util::{TempPath, join_in_time, tmp, wait_for};
    use crate::value::Value;

    const NOWAIT_3572: &str = "ERROR 3572: Statement aborted because lock(s) could not be \
                               acquired immediately and NOWAIT is set.";

    /// `t (id, v, s)` with an index on `s` and rows (1, 1, 10), (2, 7,
    /// 20), (3, 7, 30), (4, 4, 40); `g (id, v)` with rows (1, 10), (5,
    /// 50), (9, 90); sessions opened later wait 2 s for a row lock.
    fn setup() -> (TempPath, Database) {
        let (g, p) = tmp();
        let mut db = Database::open(&p).unwrap();
        db.execute(
            "CREATE TABLE t (id INT PRIMARY KEY, v INT, s INT, KEY (s)); \
             INSERT INTO t VALUES (1, 1, 10), (2, 7, 20), (3, 7, 30), (4, 4, 40); \
             CREATE TABLE g (id INT PRIMARY KEY, v INT); \
             INSERT INTO g VALUES (1, 10), (5, 50), (9, 90)",
        )
        .unwrap();
        db.set_lock_wait_timeout(Duration::from_secs(2));
        (g, db)
    }

    fn table(db: &Database, name: &str) -> BTree {
        let def = db.shared.lookup(name).unwrap();
        db.shared.tree(&def).unwrap()
    }

    fn key(id: i64) -> Vec<u8> {
        encode_key(&[Value::Int(id)])
    }

    /// The first column of each row of `sql`, as integers.
    fn ints(s: &mut Session<'_>, sql: &str) -> Vec<i64> {
        query(s, sql)
            .into_iter()
            .map(|r| match r[0] {
                Value::Int(i) => i,
                ref v => panic!("{sql}: expected an int, got {v:?}"),
            })
            .collect()
    }

    /// A raw transaction's request on `key` of `tree`, without waiting.
    fn raw_lock(raw: &Txn, tree: &BTree, key: LockKey, kind: LockKind) -> bool {
        match raw.lock(
            tree,
            key,
            LockMode::Exclusive,
            kind,
            LockWait::NoWait,
            Implicit::None,
        ) {
            Ok(Locked::Granted) => true,
            Err(rustql_storage::Error::LockNotAvailable) => false,
            r => panic!("unexpected {r:?}"),
        }
    }

    /// The raw transaction X-locks row `id` of `tree` (record only).
    fn raw_x(raw: &Txn, tree: &BTree, id: i64) -> bool {
        raw_lock(raw, tree, LockKey::Key(key(id)), LockKind::RecordOnly)
    }

    /// Runs `sql` in `s`, expecting ERROR 1205 after about the 2 s wait.
    fn times_out(s: &mut Session<'_>, sql: &str) {
        let t0 = Instant::now();
        assert_eq!(err(s, sql), TIMEOUT_1205, "{sql}");
        let waited = t0.elapsed();
        assert!(
            waited >= Duration::from_millis(1800) && waited < Duration::from_secs(10),
            "{sql}: {waited:?}"
        );
    }

    /// Runs `sql` in `s`, expecting it to succeed without waiting. No
    /// wall-clock bound: nothing releases a lock while it runs, so a
    /// statement that blocked on a row lock would fail with ERROR 1205
    /// (and `run` panic) instead of succeeding slowly; a time bound would
    /// only measure the machine's load (fsync included).
    fn at_once(s: &mut Session<'_>, sql: &str) {
        run(s, sql);
    }

    fn rc_begin(s: &mut Session<'_>) {
        run(
            s,
            "SET SESSION TRANSACTION ISOLATION LEVEL READ COMMITTED; BEGIN",
        );
    }

    #[test]
    fn for_update_blocks_update() {
        let (_g, db) = setup();
        let pool = &db.shared.pool;
        let mut a = db.session();
        let mut b = db.session();
        run(&mut a, "BEGIN");
        assert_eq!(
            query(&mut a, "SELECT id, v FROM t WHERE id = 1 FOR UPDATE"),
            [[Value::Int(1), Value::Int(1)]]
        );
        times_out(&mut b, "UPDATE t SET v = 0 WHERE id = 1");
        at_once(&mut b, "UPDATE t SET v = 0 WHERE id = 2");
        run(&mut a, "COMMIT");
        assert_eq!(pool.lock_count(), 0);
        at_once(&mut b, "UPDATE t SET v = 0 WHERE id = 1");

        // A's commit wakes a waiting UPDATE. B's timeout is long (8 s, under
        // the 10 s join guard), so its success proves the wake-up: a lost
        // one would end in ERROR 1205, never in success. No wall-clock
        // bound on either side.
        run(&mut a, "BEGIN; SELECT id FROM t WHERE id = 1 FOR UPDATE");
        b.execute("SET innodb_lock_wait_timeout = 8").unwrap();
        thread::scope(|sc| {
            let h = sc.spawn(move || {
                b.execute("UPDATE t SET v = 5 WHERE id = 1")
                    .map(|_| ())
                    .map_err(|e| e.to_string())
            });
            wait_for("B queues on row 1", || pool.lock_count() == 2);
            run(&mut a, "COMMIT");
            join_in_time(h).unwrap();
        });
        assert_eq!(pool.lock_count(), 0);
        assert_eq!(ints(&mut a, "SELECT v FROM t WHERE id = 1"), [5]);
    }

    #[test]
    fn for_share_compatible_with_for_share() {
        let (_g, db) = setup();
        let pool = &db.shared.pool;
        let mut a = db.session();
        let mut b = db.session();
        run(&mut a, "BEGIN");
        assert_eq!(ints(&mut a, "SELECT id FROM t WHERE id = 1 FOR SHARE"), [1]);
        run(&mut b, "BEGIN");
        // Granted, not waited for: a wait would end in ERROR 1205 (nothing
        // releases A's lock meanwhile), and both S locks are held after.
        assert_eq!(
            ints(&mut b, "SELECT id FROM t WHERE id = 1 LOCK IN SHARE MODE"),
            [1]
        );
        assert_eq!(pool.lock_count(), 2);
        run(&mut a, "COMMIT");
        run(&mut b, "COMMIT");
        assert_eq!(pool.lock_count(), 0);
    }

    #[test]
    fn for_share_blocks_for_update() {
        let (_g, db) = setup();
        let pool = &db.shared.pool;
        let mut a = db.session();
        let mut b = db.session();
        run(&mut a, "BEGIN; SELECT * FROM t WHERE id = 1 FOR SHARE");
        times_out(&mut b, "SELECT * FROM t WHERE id = 1 FOR UPDATE");
        times_out(&mut b, "UPDATE t SET v = 0 WHERE id = 1");
        at_once(&mut b, "SELECT * FROM t WHERE id = 2 FOR UPDATE");
        run(&mut a, "COMMIT");
        assert_eq!(pool.lock_count(), 0);
        at_once(&mut b, "SELECT * FROM t WHERE id = 1 FOR UPDATE");
        assert_eq!(pool.lock_count(), 0);
    }

    #[test]
    fn rr_range_for_update_blocks_insert_in_range_only() {
        let (_g, db) = setup();
        let pool = &db.shared.pool;
        let mut a = db.session();
        let mut b = db.session();
        run(
            &mut a,
            "CREATE TABLE r (id INT PRIMARY KEY, v INT); \
             INSERT INTO r VALUES (10, 10), (20, 20), (30, 30)",
        );
        run(&mut a, "BEGIN");
        assert_eq!(
            ints(
                &mut a,
                "SELECT id FROM r WHERE id BETWEEN 10 AND 20 FOR UPDATE"
            ),
            [10, 20]
        );
        times_out(&mut b, "INSERT INTO r VALUES (15, 15)");
        at_once(&mut b, "INSERT INTO r VALUES (100, 100)");
        run(&mut a, "COMMIT");
        assert_eq!(pool.lock_count(), 0);
        at_once(&mut b, "INSERT INTO r VALUES (15, 15)");
        assert_eq!(ints(&mut b, "SELECT id FROM r"), [10, 15, 20, 30, 100]);
    }

    #[test]
    fn rc_range_for_update_does_not_block_insert() {
        let (_g, db) = setup();
        let pool = &db.shared.pool;
        let mut a = db.session();
        let mut b = db.session();
        run(
            &mut a,
            "CREATE TABLE r (id INT PRIMARY KEY, v INT); \
             INSERT INTO r VALUES (10, 10), (20, 20), (30, 30)",
        );
        rc_begin(&mut a);
        assert_eq!(
            ints(
                &mut a,
                "SELECT id FROM r WHERE id BETWEEN 10 AND 20 FOR UPDATE"
            ),
            [10, 20]
        );
        // Record locks only: no gap, no range end.
        assert_eq!(pool.lock_count(), 2);
        at_once(&mut b, "INSERT INTO r VALUES (15, 15)");
        at_once(&mut b, "INSERT INTO r VALUES (25, 25)");
        times_out(&mut b, "UPDATE r SET v = 0 WHERE id = 20");
        run(&mut a, "COMMIT");
        assert_eq!(pool.lock_count(), 0);
    }

    #[test]
    fn rc_rejected_rows_unlocked() {
        let (_g, db) = setup();
        let tree = table(&db, "t");
        let pool = &db.shared.pool;
        let mut s = db.session();
        rc_begin(&mut s);
        // `v` has no index: a full scan that rejects rows 1 and 4.
        assert_eq!(
            ints(&mut s, "SELECT id FROM t WHERE v = 7 FOR UPDATE"),
            [2, 3]
        );
        assert_eq!(pool.lock_count(), 2);
        // Through the index on `s`: rows 2 and 3 gain their entries' locks
        // (their clustered records' are held already).
        assert_eq!(
            ints(
                &mut s,
                "SELECT id FROM t WHERE s BETWEEN 10 AND 40 AND v = 7 FOR UPDATE"
            ),
            [2, 3]
        );
        assert_eq!(pool.lock_count(), 4);
        let raw = pool.begin();
        assert!(raw_x(&raw, &tree, 1));
        assert!(raw_x(&raw, &tree, 4));
        assert!(!raw_x(&raw, &tree, 2));
        raw.rollback().unwrap();
        run(&mut s, "COMMIT");
        assert_eq!(pool.lock_count(), 0);

        // Under REPEATABLE READ every scanned row stays locked, and the
        // supremum closes the range.
        run(
            &mut s,
            "SET SESSION TRANSACTION ISOLATION LEVEL REPEATABLE READ; BEGIN",
        );
        assert_eq!(
            ints(&mut s, "SELECT id FROM t WHERE v = 7 FOR UPDATE"),
            [2, 3]
        );
        assert_eq!(pool.lock_count(), 5);
        run(&mut s, "ROLLBACK");
        assert_eq!(pool.lock_count(), 0);
    }

    /// A delete-marked row (kept from purge by an older read view) is
    /// scanned and skipped: READ COMMITTED gives its lock back,
    /// REPEATABLE READ keeps it.
    #[test]
    fn rc_skipped_deleted_row_unlocked() {
        let (_g, db) = setup();
        let pool = &db.shared.pool;
        let mut old = db.session();
        run(&mut old, "BEGIN; SELECT * FROM t");
        run(&mut db.session(), "DELETE FROM t WHERE id = 4");
        let mut s = db.session();
        rc_begin(&mut s);
        assert_eq!(ints(&mut s, "SELECT id FROM t FOR UPDATE"), [1, 2, 3]);
        assert_eq!(pool.lock_count(), 3);
        run(&mut s, "COMMIT");
        run(
            &mut s,
            "SET SESSION TRANSACTION ISOLATION LEVEL REPEATABLE READ; BEGIN",
        );
        assert_eq!(ints(&mut s, "SELECT id FROM t FOR UPDATE"), [1, 2, 3]);
        // Rows 1 to 4 and the supremum.
        assert_eq!(pool.lock_count(), 5);
        run(&mut s, "COMMIT");
        run(&mut old, "COMMIT");
        assert_eq!(pool.lock_count(), 0);
    }

    #[test]
    fn nowait_gives_3572() {
        let (_g, db) = setup();
        let tree = table(&db, "t");
        let pool = &db.shared.pool;
        let raw = pool.begin();
        assert!(raw_x(&raw, &tree, 1));
        let mut s = db.session();
        for sql in [
            "SELECT * FROM t WHERE id = 1 FOR UPDATE NOWAIT",
            "SELECT * FROM t WHERE id = 1 FOR SHARE NOWAIT",
            "SELECT * FROM t FOR UPDATE NOWAIT",
        ] {
            assert_eq!(err(&mut s, sql), NOWAIT_3572, "{sql}");
        }
        assert_eq!(
            ints(&mut s, "SELECT id FROM t WHERE id = 2 FOR UPDATE NOWAIT"),
            [2]
        );
        // Inside a transaction only the statement fails.
        run(&mut s, "BEGIN; SELECT id FROM t WHERE id = 2 FOR UPDATE");
        assert_eq!(
            err(&mut s, "SELECT * FROM t WHERE id = 1 FOR UPDATE NOWAIT"),
            NOWAIT_3572
        );
        assert!(s.in_transaction());
        assert_eq!(pool.lock_count(), 2);
        run(&mut s, "COMMIT");
        raw.rollback().unwrap();
        assert_eq!(pool.lock_count(), 0);
    }

    #[test]
    fn skip_locked_returns_unlocked_rows() {
        let (_g, db) = setup();
        let tree = table(&db, "t");
        let pool = &db.shared.pool;
        let raw = pool.begin();
        assert!(raw_x(&raw, &tree, 2));
        let mut s = db.session();
        assert_eq!(
            ints(&mut s, "SELECT id FROM t FOR UPDATE SKIP LOCKED"),
            [1, 3, 4]
        );
        assert_eq!(
            ints(
                &mut s,
                "SELECT id FROM t ORDER BY id LIMIT 1 FOR SHARE SKIP LOCKED"
            ),
            [1]
        );
        assert_eq!(
            ints(
                &mut s,
                "SELECT id FROM t WHERE id = 2 FOR UPDATE SKIP LOCKED"
            ),
            Vec::<i64>::new()
        );
        assert_eq!(pool.lock_count(), 1);
        // In a transaction: next-key locks on rows 1, 3 and 4 and the
        // supremum; nothing for row 2.
        run(&mut s, "BEGIN");
        assert_eq!(
            ints(&mut s, "SELECT id FROM t FOR UPDATE SKIP LOCKED"),
            [1, 3, 4]
        );
        assert_eq!(pool.lock_count(), 5);
        run(&mut s, "ROLLBACK");
        raw.rollback().unwrap();
        assert_eq!(pool.lock_count(), 0);
    }

    #[test]
    fn skip_locked_through_index_leaves_no_entry_lock() {
        let (_g, db) = setup();
        let tree = table(&db, "t");
        let def = db.shared.lookup("t").unwrap();
        let index = crate::index::open_tree(&db.shared, &def.indexes[0]).unwrap();
        let pool = &db.shared.pool;
        // Row 3's clustered record is locked; its entry (30, 3) is free.
        let raw = pool.begin();
        assert!(raw_x(&raw, &tree, 3));
        let mut s = db.session();
        run(&mut s, "BEGIN");
        assert_eq!(
            ints(
                &mut s,
                "SELECT id FROM t WHERE s >= 10 FOR UPDATE SKIP LOCKED"
            ),
            [1, 2, 4]
        );
        // Entries and clustered records of rows 1, 2 and 4, and the
        // index's supremum; the raw transaction's lock on row 3.
        assert_eq!(pool.lock_count(), 8);
        // The entry lock row 3 got before its clustered record was found
        // locked was given back.
        let mut entry = encode_key(&[Value::Int(30)]);
        entry.extend_from_slice(&key(3));
        let other = pool.begin();
        assert!(raw_lock(
            &other,
            &index,
            LockKey::Key(entry),
            LockKind::RecordOnly
        ));
        other.rollback().unwrap();
        run(&mut s, "ROLLBACK");
        raw.rollback().unwrap();
        assert_eq!(pool.lock_count(), 0);
    }

    #[test]
    fn skip_locked_range_end_gives_up_gap() {
        let (_g, db) = setup();
        let tree = table(&db, "t");
        let pool = &db.shared.pool;
        // Row 3, the first after the range, is locked.
        let raw = pool.begin();
        assert!(raw_x(&raw, &tree, 3));
        let mut s = db.session();
        run(&mut s, "BEGIN");
        assert_eq!(
            ints(
                &mut s,
                "SELECT id FROM t WHERE id <= 2 FOR UPDATE SKIP LOCKED"
            ),
            [1, 2]
        );
        // Rows 1 and 2 only: the range end was skipped, so the gap before
        // row 3 is open to inserts.
        assert_eq!(pool.lock_count(), 3);
        let other = pool.begin();
        assert!(raw_lock(
            &other,
            &tree,
            LockKey::Key(key(3)),
            LockKind::InsertIntention
        ));
        other.rollback().unwrap();
        run(&mut s, "ROLLBACK");
        raw.rollback().unwrap();
        assert_eq!(pool.lock_count(), 0);
    }

    /// Another session's uncommitted INSERT is locked only implicitly; a
    /// locking read that meets it converts the implicit lock and then
    /// skips the row (SKIP LOCKED) or fails (NOWAIT).
    #[test]
    fn skip_locked_skips_uncommitted_insert() {
        let (_g, db) = setup();
        let pool = &db.shared.pool;
        let mut a = db.session();
        let mut b = db.session();
        run(&mut b, "BEGIN; INSERT INTO t VALUES (6, 6, 60)");
        assert_eq!(pool.lock_count(), 0, "an insert is locked implicitly");
        run(&mut a, "BEGIN");
        assert_eq!(
            ints(&mut a, "SELECT id FROM t FOR UPDATE SKIP LOCKED"),
            [1, 2, 3, 4]
        );
        // B's row stays B's: it commits and then shows up.
        run(&mut b, "COMMIT");
        run(&mut a, "COMMIT");
        assert_eq!(pool.lock_count(), 0);
        assert_eq!(
            ints(&mut a, "SELECT id FROM t FOR UPDATE SKIP LOCKED"),
            [1, 2, 3, 4, 6]
        );
        assert_eq!(pool.lock_count(), 0);
    }

    #[test]
    fn nowait_fails_on_uncommitted_insert() {
        let (_g, db) = setup();
        let pool = &db.shared.pool;
        let mut a = db.session();
        let mut b = db.session();
        run(&mut b, "BEGIN; INSERT INTO t VALUES (6, 6, 60)");
        run(&mut a, "BEGIN");
        for sql in [
            "SELECT * FROM t WHERE id = 6 FOR UPDATE NOWAIT",
            "SELECT * FROM t FOR UPDATE NOWAIT",
        ] {
            assert_eq!(err(&mut a, sql), NOWAIT_3572, "{sql}");
            assert!(a.in_transaction());
        }
        // Rows B did not touch are still lockable.
        assert_eq!(
            ints(&mut a, "SELECT id FROM t WHERE id = 1 FOR UPDATE NOWAIT"),
            [1]
        );
        run(&mut a, "ROLLBACK");
        run(&mut b, "ROLLBACK");
        assert_eq!(pool.lock_count(), 0);
        assert_eq!(ints(&mut a, "SELECT id FROM t ORDER BY id"), [1, 2, 3, 4]);
    }

    #[test]
    fn locking_read_sees_latest_committed() {
        let (_g, db) = setup();
        let mut a = db.session();
        let mut b = db.session();
        run(&mut a, "BEGIN");
        assert_eq!(ints(&mut a, "SELECT v FROM t WHERE id = 1"), [1]);
        run(
            &mut b,
            "UPDATE t SET v = 100 WHERE id = 1; DELETE FROM t WHERE id = 4",
        );
        // The consistent read keeps its snapshot; the locking read reads
        // the latest committed versions.
        assert_eq!(ints(&mut a, "SELECT v FROM t WHERE id = 1"), [1]);
        assert_eq!(
            ints(&mut a, "SELECT v FROM t WHERE id = 1 FOR SHARE"),
            [100]
        );
        assert_eq!(ints(&mut a, "SELECT id FROM t FOR UPDATE"), [1, 2, 3]);
        assert_eq!(ints(&mut a, "SELECT id FROM t"), [1, 2, 3, 4]);
        run(&mut a, "COMMIT");
        // A locking read first does not fix the snapshot of later
        // consistent reads.
        run(&mut a, "BEGIN; SELECT id FROM t WHERE id = 2 FOR UPDATE");
        run(&mut b, "UPDATE t SET v = 200 WHERE id = 1");
        assert_eq!(ints(&mut a, "SELECT v FROM t WHERE id = 1"), [200]);
        run(&mut a, "COMMIT");
        assert_eq!(db.shared.pool.lock_count(), 0);
    }

    #[test]
    fn autocommit_locking_read_releases() {
        let (_g, db) = setup();
        let tree = table(&db, "t");
        let pool = &db.shared.pool;
        let mut s = db.session();
        assert_eq!(ints(&mut s, "SELECT id FROM t FOR UPDATE"), [1, 2, 3, 4]);
        assert!(!s.in_transaction());
        assert_eq!(pool.lock_count(), 0);
        let raw = pool.begin();
        assert!(raw_x(&raw, &tree, 1));
        raw.rollback().unwrap();
        // With autocommit off the read opens a transaction that keeps them.
        run(&mut s, "SET autocommit = 0");
        assert_eq!(
            ints(&mut s, "SELECT id FROM t WHERE id = 1 FOR UPDATE"),
            [1]
        );
        assert!(s.in_transaction());
        assert_eq!(pool.lock_count(), 1);
        run(&mut s, "COMMIT");
        assert_eq!(pool.lock_count(), 0);
    }

    #[test]
    fn join_locks_every_table() {
        let (_g, db) = setup();
        let pool = &db.shared.pool;
        let mut s = db.session();
        run(
            &mut s,
            "CREATE TABLE u (id INT PRIMARY KEY, tid INT, KEY (tid)); \
             INSERT INTO u VALUES (100, 2), (101, 3)",
        );
        let utree = table(&db, "u");
        let tree = table(&db, "t");
        let sql = "SELECT t.id, u.id FROM t JOIN u ON u.tid = t.id WHERE t.id = 2 FOR UPDATE";
        let plan: Vec<String> = query(&mut s, &format!("EXPLAIN {sql}"))
            .into_iter()
            .flatten()
            .map(|v| v.to_string())
            .collect();
        assert!(
            plan.iter()
                .any(|l| l.contains("Index lookup on u using tid")),
            "{plan:?}"
        );
        run(&mut s, "BEGIN");
        assert_eq!(query(&mut s, sql), [[Value::Int(2), Value::Int(100)]]);
        let raw = pool.begin();
        assert!(!raw_x(&raw, &tree, 2));
        assert!(!raw_x(&raw, &utree, 100));
        // Row 101 was never reached through the index.
        assert!(raw_x(&raw, &utree, 101));
        raw.rollback().unwrap();
        run(&mut s, "COMMIT");
        // A hash join's sides are locked too.
        run(&mut s, "BEGIN");
        assert_eq!(
            query(
                &mut s,
                "SELECT t.id, g.id FROM t JOIN g ON g.v = t.s FOR UPDATE"
            ),
            [[Value::Int(1), Value::Int(1)]]
        );
        let gtree = table(&db, "g");
        let raw = pool.begin();
        assert!(!raw_x(&raw, &gtree, 9));
        assert!(!raw_x(&raw, &tree, 4));
        raw.rollback().unwrap();
        run(&mut s, "COMMIT");
        assert_eq!(pool.lock_count(), 0);
    }

    #[test]
    fn explain_ignores_lock_clause() {
        let (_g, db) = setup();
        let mut s = db.session();
        run(&mut s, "BEGIN");
        let plain = query(&mut s, "EXPLAIN SELECT * FROM t WHERE s = 20");
        let locking = query(&mut s, "EXPLAIN SELECT * FROM t WHERE s = 20 FOR UPDATE");
        assert_eq!(plain, locking);
        assert_eq!(db.shared.pool.lock_count(), 0);
        run(&mut s, "COMMIT");
    }

    /// READ COMMITTED: a key that enters the gap before a record while the
    /// scan waits for that record's lock is visited first; the record's
    /// lock, taken before the scan went back, is given back with the
    /// record when the WHERE clause rejects it.
    #[test]
    fn rc_scan_visits_key_inserted_while_waiting() {
        let (_g, db) = setup();
        let gtree = table(&db, "g");
        let pool = &db.shared.pool;
        let raw = pool.begin();
        assert!(raw_x(&raw, &gtree, 5));
        let mut a = db.session();
        let mut b = db.session();
        a.execute("SET innodb_lock_wait_timeout = 2").unwrap();
        rc_begin(&mut a);
        thread::scope(|sc| {
            let h = sc.spawn(move || {
                let r = ints(&mut a, "SELECT id FROM g WHERE v <> 50 FOR UPDATE");
                (a, r)
            });
            // A holds row 1 and waits for row 5.
            wait_for("A queues on row 5", || pool.lock_count() == 3);
            // Under READ COMMITTED the gap before 5 is free.
            at_once(&mut b, "INSERT INTO g VALUES (3, 30)");
            raw.rollback().unwrap();
            let (mut a, r) = join_in_time(h);
            assert_eq!(r, [1, 3, 9]);
            // Rows 1, 3 and 9: row 5's lock went with its rejection.
            assert_eq!(pool.lock_count(), 3);
            run(&mut a, "COMMIT");
        });
        assert_eq!(pool.lock_count(), 0);
    }

    /// REPEATABLE READ: the record closing the range is removed (its
    /// insert rolled back) while the scan waits for it; the scan then
    /// closes the range at the new next record.
    #[test]
    fn rr_scan_closes_range_at_new_next_record() {
        let (_g, db) = setup();
        let gtree = table(&db, "g");
        let pool = &db.shared.pool;
        let mut a = db.session();
        let mut b = db.session();
        a.execute("SET innodb_lock_wait_timeout = 2").unwrap();
        run(&mut b, "BEGIN; INSERT INTO g VALUES (7, 70)");
        let base = pool.lock_count();
        run(&mut a, "BEGIN");
        thread::scope(|sc| {
            let h = sc.spawn(move || {
                let r = ints(&mut a, "SELECT id FROM g WHERE id <= 5 FOR UPDATE");
                (a, r)
            });
            // A's next-key locks on 1 and 5, B's lock on 7 made explicit,
            // and A's request on 7, waiting.
            wait_for("A queues on row 7", || pool.lock_count() >= base + 4);
            run(&mut b, "ROLLBACK");
            let (mut a, r) = join_in_time(h);
            assert_eq!(r, [1, 5]);
            // Next-key 1 and 5; on 9, the gap lock inherited from 7 and the
            // next-key lock that closes the range now.
            assert_eq!(pool.lock_count(), 4);
            let raw = pool.begin();
            assert!(!raw_lock(
                &raw,
                &gtree,
                LockKey::Key(key(9)),
                LockKind::InsertIntention
            ));
            raw.rollback().unwrap();
            run(&mut a, "COMMIT");
        });
        assert_eq!(pool.lock_count(), 0);
    }
}

// ---- Subqueries: what they lock ----
//
// In writes, under REPEATABLE READ, the tables a subquery or an INSERT ...
// SELECT source reads are read with shared next-key locks; under READ
// COMMITTED with consistent reads. In a SELECT, a lock clause locks only
// the tables of the query it is written on; a subquery or derived table
// without one of its own reads the statement's snapshot.

mod subquery_locks {
    use std::time::Duration;

    use super::{TIMEOUT_1205, err, query, run};
    use crate::database::Database;
    use crate::session::Session;
    use crate::test_util::{TempPath, tmp};
    use crate::value::Value;

    /// `t1 (a)` with rows 1, 3, 20 and `t2 (x)` with rows 1, 3, 50;
    /// sessions opened later wait 300 ms for a row lock, so a wrong wait
    /// fails with 1205 instead of hanging.
    fn setup() -> (TempPath, Database) {
        let (g, p) = tmp();
        let mut db = Database::open(&p).unwrap();
        db.execute(
            "CREATE TABLE t1 (a INT PRIMARY KEY); INSERT INTO t1 VALUES (1), (3), (20); \
             CREATE TABLE t2 (x INT PRIMARY KEY); INSERT INTO t2 VALUES (1), (3), (50)",
        )
        .unwrap();
        db.set_lock_wait_timeout(Duration::from_millis(300));
        (g, db)
    }

    fn ints(s: &mut Session<'_>, sql: &str) -> Vec<i64> {
        query(s, sql)
            .into_iter()
            .flatten()
            .map(|v| match v {
                Value::Int(i) => i,
                v => panic!("{sql}: expected an int, got {v:?}"),
            })
            .collect()
    }

    fn rc_begin(s: &mut Session<'_>) {
        run(
            s,
            "SET SESSION TRANSACTION ISOLATION LEVEL READ COMMITTED; BEGIN",
        );
    }

    #[test]
    fn insert_select_locks_source_in_rr() {
        let (_g, db) = setup();
        let mut a = db.session();
        let mut b = db.session();
        run(&mut a, "DELETE FROM t2");
        run(
            &mut a,
            "BEGIN; INSERT INTO t2 SELECT * FROM t1 WHERE a < 10",
        );
        // The gap before 20 is locked by A's next-key lock on 20.
        assert_eq!(err(&mut b, "INSERT INTO t1 VALUES (5)"), TIMEOUT_1205);
        // And row 1 is S-locked.
        assert_eq!(err(&mut b, "DELETE FROM t1 WHERE a = 1"), TIMEOUT_1205);
        run(&mut a, "COMMIT");
        run(&mut b, "INSERT INTO t1 VALUES (5)");
        assert_eq!(ints(&mut a, "SELECT x FROM t2 ORDER BY x"), [1, 3]);
        assert_eq!(db.shared.pool.lock_count(), 0);
    }

    #[test]
    fn insert_select_no_locks_in_rc() {
        let (_g, db) = setup();
        let mut a = db.session();
        let mut b = db.session();
        run(&mut a, "DELETE FROM t2");
        rc_begin(&mut a);
        run(&mut a, "INSERT INTO t2 SELECT * FROM t1 WHERE a < 10");
        // Neither waits: a wait would end in ERROR 1205.
        run(&mut b, "INSERT INTO t1 VALUES (5)");
        run(&mut b, "DELETE FROM t1 WHERE a = 1");
        run(&mut a, "COMMIT");
        assert_eq!(ints(&mut a, "SELECT x FROM t2 ORDER BY x"), [1, 3]);
    }

    #[test]
    fn update_subquery_locks_in_rr() {
        let (_g, db) = setup();
        let mut a = db.session();
        let mut b = db.session();
        run(
            &mut a,
            "BEGIN; UPDATE t2 SET x = x + 100 WHERE x IN (SELECT a FROM t1 WHERE a < 10)",
        );
        assert_eq!(err(&mut b, "INSERT INTO t1 VALUES (5)"), TIMEOUT_1205);
        run(&mut a, "COMMIT");
        run(&mut b, "INSERT INTO t1 VALUES (5)");
        assert_eq!(ints(&mut a, "SELECT x FROM t2 ORDER BY x"), [50, 101, 103]);

        // Under READ COMMITTED the subquery locks nothing.
        rc_begin(&mut a);
        run(
            &mut a,
            "DELETE FROM t2 WHERE x IN (SELECT a + 100 FROM t1 WHERE a < 10)",
        );
        run(&mut b, "INSERT INTO t1 VALUES (6)");
        run(&mut a, "COMMIT");
        assert_eq!(ints(&mut a, "SELECT x FROM t2 ORDER BY x"), [50]);
    }

    #[test]
    fn outer_lock_clause_skips_subquery() {
        let (_g, db) = setup();
        let mut a = db.session();
        let mut b = db.session();
        run(&mut a, "BEGIN");
        assert_eq!(
            ints(
                &mut a,
                "SELECT * FROM t2 WHERE x IN (SELECT a FROM t1) FOR UPDATE"
            ),
            [1, 3]
        );
        // t1 is not locked ...
        run(&mut b, "UPDATE t1 SET a = 2 WHERE a = 1");
        run(&mut b, "INSERT INTO t1 VALUES (5)");
        // ... the t2 rows A read are.
        assert_eq!(err(&mut b, "UPDATE t2 SET x = 4 WHERE x = 3"), TIMEOUT_1205);
        run(&mut a, "COMMIT");
        run(&mut b, "UPDATE t2 SET x = 4 WHERE x = 3");
    }

    /// Under an outer lock clause, subqueries and derived tables without
    /// one of their own read the transaction's snapshot, not the latest
    /// rows.
    #[test]
    fn outer_lock_clause_subquery_reads_snapshot() {
        let (_g, db) = setup();
        let mut a = db.session();
        let mut b = db.session();
        run(&mut a, "BEGIN");
        assert_eq!(ints(&mut a, "SELECT COUNT(*) FROM t1"), [3]);
        run(&mut b, "INSERT INTO t1 VALUES (5)");
        assert_eq!(
            ints(&mut a, "SELECT (SELECT COUNT(*) FROM t1)"),
            [3],
            "a plain SELECT's subquery"
        );
        assert_eq!(
            ints(
                &mut a,
                "SELECT x, (SELECT COUNT(*) FROM t1) FROM t2 WHERE x = 1 FOR UPDATE"
            ),
            [1, 3]
        );
        assert_eq!(
            ints(
                &mut a,
                "SELECT x, n FROM t2, (SELECT COUNT(*) AS n FROM t1) d WHERE x = 3 FOR SHARE"
            ),
            [3, 3]
        );
        // The locking read itself reads the latest rows.
        assert_eq!(ints(&mut a, "SELECT COUNT(*) FROM t1 FOR SHARE"), [4]);
        run(&mut a, "COMMIT");
    }

    #[test]
    fn subquery_own_lock_clause() {
        let (_g, db) = setup();
        let mut a = db.session();
        let mut b = db.session();
        run(&mut a, "BEGIN");
        assert_eq!(
            ints(
                &mut a,
                "SELECT * FROM t2 WHERE x IN (SELECT a FROM t1 WHERE a < 10 FOR SHARE)"
            ),
            [1, 3]
        );
        assert_eq!(err(&mut b, "UPDATE t1 SET a = 2 WHERE a = 1"), TIMEOUT_1205);
        // The outer query has no lock clause: t2 is not locked.
        run(&mut b, "UPDATE t2 SET x = 4 WHERE x = 3");
        run(&mut a, "COMMIT");
        run(&mut b, "UPDATE t1 SET a = 2 WHERE a = 1");
    }

    #[test]
    fn derived_own_lock_clause() {
        let (_g, db) = setup();
        let mut a = db.session();
        let mut b = db.session();
        run(&mut a, "BEGIN");
        assert_eq!(
            ints(
                &mut a,
                "SELECT d.a FROM (SELECT a FROM t1 WHERE a = 1 FOR SHARE) d"
            ),
            [1]
        );
        assert_eq!(err(&mut b, "UPDATE t1 SET a = 2 WHERE a = 1"), TIMEOUT_1205);
        run(&mut b, "UPDATE t1 SET a = 21 WHERE a = 20");
        run(&mut a, "COMMIT");
        run(&mut b, "UPDATE t1 SET a = 2 WHERE a = 1");
    }
}

/// A derived table over the UPDATE target, inside an explicit REPEATABLE
/// READ transaction: it is materialized (S-locking the target's rows) while
/// the same statement X-locks them; the locks are the same transaction's,
/// so nothing waits.
#[test]
fn update_derived_over_target_in_rr_txn() {
    let (_g, db) = setup_rows();
    let mut a = db.session();
    run(
        &mut a,
        "BEGIN; UPDATE t SET v = v + 1 WHERE id IN (SELECT id FROM (SELECT id FROM t) d)",
    );
    run(
        &mut a,
        "UPDATE t SET v = v + 1 WHERE id IN (SELECT id FROM (SELECT id FROM t) d)",
    );
    run(&mut a, "COMMIT");
    assert_eq!(v_of(&mut a, 1), 2);
    assert_eq!(v_of(&mut a, 2), 2);
    assert_eq!(db.shared.pool.lock_count(), 0);
}
