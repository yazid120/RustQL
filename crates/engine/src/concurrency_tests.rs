//! End-to-end concurrency: sessions on threads, kept apart by row locks
//! alone. Duplicate keys inserted side by side, the classic insert
//! deadlock, a cross-update deadlock, phantoms under locking reads, the
//! lock table emptying, and a transfer stress test.
//!
//! Every lock wait has a timeout of at most 2 s and every thread a hard
//! join deadline. Both are guards, so a regression fails rather than
//! hangs; the tests assert outcomes, never wall-clock times.

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use crate::database::Database;
use crate::error::Error;
use crate::session::Session;
use crate::test_util::{Lcg, TempPath, err, join_in_time, query, run, tmp, wait_for};
use crate::value::Value;

const DEADLOCK_1213: &str =
    "ERROR 1213: Deadlock found when trying to get lock; try restarting transaction";
const DUP_5: &str = "ERROR 1062: Duplicate entry '5' for key 'PRIMARY'";

/// `t (id, v)` with `rows`; sessions opened later wait at most 2 s for a
/// lock.
fn setup(rows: &str) -> (TempPath, Database) {
    let (g, p) = tmp();
    let mut db = Database::open(&p).unwrap();
    db.execute("CREATE TABLE t (id INT PRIMARY KEY, v INT)")
        .unwrap();
    if !rows.is_empty() {
        db.execute(&format!("INSERT INTO t VALUES {rows}")).unwrap();
    }
    db.set_lock_wait_timeout(Duration::from_secs(2));
    (g, db)
}

/// The rows of `t` as `(id, v)` pairs, in key order.
fn rows_of(s: &mut Session<'_>) -> Vec<(i64, i64)> {
    query(s, "SELECT id, v FROM t ORDER BY id")
        .into_iter()
        .map(|r| match (&r[0], &r[1]) {
            (Value::Int(id), Value::Int(v)) => (*id, *v),
            other => panic!("expected two ints, got {other:?}"),
        })
        .collect()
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

/// Runs `sql` in `s`: `Ok` or the error's text.
fn outcome(s: &mut Session<'_>, sql: &str) -> Result<(), String> {
    s.execute(sql).map(|_| ()).map_err(|e| e.to_string())
}

/// A second session inserts a key the first has inserted but not
/// committed: it waits, and fails with 1062 once the first commits.
#[test]
fn duplicate_new_key_second_waits_then_1062() {
    let (_g, db) = setup("");
    let pool = &db.shared.pool;
    let mut a = db.session();
    let mut b = db.session();
    run(&mut a, "BEGIN; INSERT INTO t VALUES (5, 1)");
    let locks = pool.lock_count();
    let done = AtomicBool::new(false);
    thread::scope(|s| {
        let h = s.spawn(|| {
            let r = outcome(&mut b, "INSERT INTO t VALUES (5, 2)");
            done.store(true, Ordering::SeqCst);
            r
        });
        wait_for("B queues on key 5", || pool.lock_count() > locks);
        assert!(!done.load(Ordering::SeqCst), "B did not wait for A");
        run(&mut a, "COMMIT");
        assert_eq!(join_in_time(h), Err(DUP_5.to_string()));
    });
    assert_eq!(rows_of(&mut a), [(5, 1)]);
    assert!(!b.in_transaction());
    assert_eq!(pool.lock_count(), 0);
}

/// As above, but the first session rolls back: the second's insert then
/// succeeds.
#[test]
fn duplicate_new_key_second_inserts_after_rollback() {
    let (_g, db) = setup("");
    let pool = &db.shared.pool;
    let mut a = db.session();
    let mut b = db.session();
    run(&mut a, "BEGIN; INSERT INTO t VALUES (5, 1)");
    let locks = pool.lock_count();
    let done = AtomicBool::new(false);
    thread::scope(|s| {
        let h = s.spawn(|| {
            let r = outcome(&mut b, "INSERT INTO t VALUES (5, 2)");
            done.store(true, Ordering::SeqCst);
            r
        });
        wait_for("B queues on key 5", || pool.lock_count() > locks);
        assert!(!done.load(Ordering::SeqCst), "B did not wait for A");
        run(&mut a, "ROLLBACK");
        join_in_time(h).unwrap();
    });
    assert_eq!(rows_of(&mut a), [(5, 2)]);
    assert_eq!(pool.lock_count(), 0);
}

/// InnoDB's classic insert deadlock. T1 inserts k; T2 and T3 insert k
/// too and wait with S locks on T1's uncommitted record. T1 rolls back:
/// the record is removed and the waiters' locks are inherited as gap
/// locks. Each now needs an insert-intention lock in that gap, which the
/// other's gap lock blocks: a deadlock. Exactly one gets 1213, the other
/// inserts and commits, and k exists once.
#[test]
fn classic_insert_deadlock() {
    let (_g, db) = setup("(1, 0), (9, 0)");
    let pool = &db.shared.pool;
    let mut t1 = db.session();
    let mut t2 = db.session();
    let mut t3 = db.session();
    run(&mut t1, "BEGIN; INSERT INTO t VALUES (5, 1)");
    run(&mut t2, "BEGIN");
    run(&mut t3, "BEGIN");
    let insert = |s: &mut Session<'_>, v: i64| {
        let r = outcome(s, &format!("INSERT INTO t VALUES (5, {v})"));
        let open = s.in_transaction();
        let r = r.and_then(|()| outcome(s, "COMMIT"));
        (r, open)
    };
    let (r2, r3) = thread::scope(|s| {
        let locks = pool.lock_count();
        let h2 = s.spawn(|| insert(&mut t2, 2));
        wait_for("T2 queues on key 5", || pool.lock_count() > locks);
        let locks = pool.lock_count();
        let h3 = s.spawn(|| insert(&mut t3, 3));
        wait_for("T3 queues on key 5", || pool.lock_count() > locks);
        run(&mut t1, "ROLLBACK");
        (join_in_time(h2), join_in_time(h3))
    });
    let v = match (&r2, &r3) {
        ((Ok(()), _), (Err(e), open)) if e == DEADLOCK_1213 => {
            assert!(!open, "T3's transaction was rolled back");
            2
        }
        ((Err(e), open), (Ok(()), _)) if e == DEADLOCK_1213 => {
            assert!(!open, "T2's transaction was rolled back");
            3
        }
        _ => panic!("expected exactly one 1213: T2 {r2:?}, T3 {r3:?}"),
    };
    assert_eq!(rows_of(&mut t1), [(1, 0), (5, v), (9, 0)]);
    assert!(!t2.in_transaction() && !t3.in_transaction());
    assert_eq!(pool.lock_count(), 0);
}

/// A updates row 1 then row 2, B row 2 then row 1, each second update on
/// its own thread (no order forced between them: whichever request closes
/// the cycle is refused). Exactly one gets 1213 with its whole transaction
/// rolled back; the other commits.
#[test]
fn cross_update_deadlock() {
    let (_g, db) = setup("(1, 0), (2, 0)");
    let pool = &db.shared.pool;
    let mut a = db.session();
    let mut b = db.session();
    run(&mut a, "BEGIN; UPDATE t SET v = 10 WHERE id = 1");
    run(&mut b, "BEGIN; UPDATE t SET v = 20 WHERE id = 2");
    let second = |s: &mut Session<'_>, sql: &str| {
        let r = outcome(s, sql);
        let open = s.in_transaction();
        (r.and_then(|()| outcome(s, "COMMIT")), open)
    };
    let (ra, rb) = thread::scope(|s| {
        let ha = s.spawn(|| second(&mut a, "UPDATE t SET v = 11 WHERE id = 2"));
        let hb = s.spawn(|| second(&mut b, "UPDATE t SET v = 21 WHERE id = 1"));
        (join_in_time(ha), join_in_time(hb))
    });
    // The victim's changes are gone, the winner's all there.
    let want = match (&ra, &rb) {
        ((Ok(()), _), (Err(e), open)) if e == DEADLOCK_1213 => {
            assert!(!open, "B's transaction was rolled back");
            [(1, 10), (2, 11)]
        }
        ((Err(e), open), (Ok(()), _)) if e == DEADLOCK_1213 => {
            assert!(!open, "A's transaction was rolled back");
            [(1, 21), (2, 20)]
        }
        _ => panic!("expected exactly one 1213: A {ra:?}, B {rb:?}"),
    };
    assert_eq!(rows_of(&mut db.session()), want);
    assert_eq!(pool.lock_count(), 0);
}

/// Under REPEATABLE READ a repeated `FOR UPDATE` range read returns the
/// same rows: B's insert into the range waits for A's next-key locks.
#[test]
fn rr_no_phantom_for_locking_reads() {
    let (_g, db) = setup("(1, 0), (2, 0), (3, 0), (5, 0), (8, 0)");
    let pool = &db.shared.pool;
    let mut a = db.session();
    let mut b = db.session();
    const RANGE: &str = "SELECT id FROM t WHERE id >= 2 AND id <= 6 FOR UPDATE";
    run(&mut a, "BEGIN");
    assert_eq!(ints(&mut a, RANGE), [2, 3, 5]);
    let locks = pool.lock_count();
    let done = AtomicBool::new(false);
    thread::scope(|s| {
        let h = s.spawn(|| {
            let r = outcome(&mut b, "INSERT INTO t VALUES (4, 4)");
            done.store(true, Ordering::SeqCst);
            r
        });
        wait_for("B queues in the range", || pool.lock_count() > locks);
        assert_eq!(ints(&mut a, RANGE), [2, 3, 5], "no phantom");
        assert!(!done.load(Ordering::SeqCst), "B's insert did not wait");
        run(&mut a, "COMMIT");
        join_in_time(h).unwrap();
    });
    run(&mut a, "BEGIN");
    assert_eq!(ints(&mut a, RANGE), [2, 3, 4, 5]);
    run(&mut a, "COMMIT");
    assert_eq!(pool.lock_count(), 0);
}

/// Every kind of lock (record, gap and next-key locks from inserts,
/// updates, deletes and locking reads, plus the ones left by a 1062, a
/// 1205 and a 3572) is gone once every session has committed or rolled
/// back.
#[test]
fn lock_table_empty_after_all_commit() {
    let (_g, db) = setup("(1, 0), (2, 0), (3, 0), (4, 0)");
    db.set_lock_wait_timeout(Duration::from_millis(300));
    let pool = &db.shared.pool;
    let mut a = db.session();
    let mut b = db.session();
    let mut c = db.session();
    run(&mut a, "BEGIN; UPDATE t SET v = 1 WHERE id = 1");
    run(&mut a, "SELECT * FROM t WHERE id >= 3 FOR SHARE");
    run(&mut b, "BEGIN; INSERT INTO t VALUES (0, 0)");
    run(&mut b, "DELETE FROM t WHERE id = 2");
    assert!(err(&mut b, "INSERT INTO t VALUES (0, 1)").starts_with("ERROR 1062"));
    assert!(err(&mut b, "INSERT INTO t VALUES (1, 9)").starts_with("ERROR 1205"));
    run(&mut c, "BEGIN; SELECT * FROM t WHERE id = 4 FOR SHARE");
    assert!(
        err(&mut c, "SELECT * FROM t WHERE id = 2 FOR UPDATE NOWAIT").starts_with("ERROR 3572")
    );
    assert!(pool.lock_count() > 0);
    run(&mut a, "UPDATE t SET v = 2 WHERE id = 1; COMMIT");
    run(&mut b, "ROLLBACK");
    run(&mut c, "COMMIT");
    assert_eq!(pool.lock_count(), 0);
    assert_eq!(rows_of(&mut c), [(1, 2), (2, 0), (3, 0), (4, 0)]);
}

const ACCOUNTS: u64 = 10;
const OPENING: i64 = 1000;
const THREADS: u64 = 8;
const TRANSFERS: u64 = 200;
/// A guard on a whole thread, well past the expected runtime.
const STRESS_DEADLINE: Duration = Duration::from_secs(120);

/// One transfer of `amount` from `from` to `to` in a transaction: the
/// debit only if the balance covers it, checked under `FOR UPDATE`.
/// Returns whether money moved, or the error that ended it.
fn transfer(s: &mut Session<'_>, from: u64, to: u64, amount: i64) -> Result<bool, Error> {
    s.execute("BEGIN")?;
    let covered = s.execute(&format!(
        "SELECT balance FROM acct WHERE id = {from} AND balance >= {amount} FOR UPDATE"
    ))?;
    let covered = match covered.last() {
        Some(crate::QueryResult::Rows { rows, .. }) => !rows.is_empty(),
        other => panic!("expected rows, got {other:?}"),
    };
    if !covered {
        s.execute("ROLLBACK")?;
        return Ok(false);
    }
    s.execute(&format!(
        "UPDATE acct SET balance = balance - {amount} WHERE id = {from}"
    ))?;
    s.execute(&format!(
        "UPDATE acct SET balance = balance + {amount} WHERE id = {to}"
    ))?;
    s.execute("COMMIT")?;
    Ok(true)
}

/// Sets its flag when dropped, unwinding included.
struct StopOnDrop<'a>(&'a AtomicBool);

impl Drop for StopOnDrop<'_> {
    fn drop(&mut self) {
        self.0.store(true, Ordering::SeqCst);
    }
}

#[derive(Default)]
struct Counts {
    moved: AtomicU64,
    uncovered: AtomicU64,
    deadlocks: AtomicU64,
    timeouts: AtomicU64,
}

/// 8 threads × 200 random transfers between 10 accounts opened with 1000
/// each, retrying on 1213 and 1205. A reader checks the total through
/// consistent snapshots meanwhile. At the end the total is still 10000,
/// no balance is negative, the history purges to empty and no lock is
/// left.
#[test]
fn stress_transfers() {
    let (_g, p) = tmp();
    // Without a log sync per commit: durability is not under test here, and
    // 1600 fsyncs would dominate the runtime.
    let opts = crate::StorageOptions {
        flush: crate::FlushPolicy::NoSync,
        ..Default::default()
    };
    let mut db = Database::open_with(&p, opts).unwrap();
    db.execute("CREATE TABLE acct (id INT PRIMARY KEY, balance INT)")
        .unwrap();
    for id in 0..ACCOUNTS {
        db.execute(&format!("INSERT INTO acct VALUES ({id}, {OPENING})"))
            .unwrap();
    }
    db.set_lock_wait_timeout(Duration::from_secs(2));
    let total = ACCOUNTS as i64 * OPENING;
    let counts = Counts::default();
    let stop = AtomicBool::new(false);
    let t0 = Instant::now();
    thread::scope(|s| {
        let mut workers = Vec::new();
        for n in 0..THREADS {
            let mut session = db.session();
            let counts = &counts;
            workers.push(s.spawn(move || {
                let mut rng = Lcg(0x5EED ^ n.wrapping_mul(0x9E37_79B9_7F4A_7C15));
                for _ in 0..TRANSFERS {
                    let from = rng.next(ACCOUNTS);
                    let to = (from + 1 + rng.next(ACCOUNTS - 1)) % ACCOUNTS;
                    let amount = 1 + rng.next(300) as i64;
                    let mut tries = 0;
                    loop {
                        tries += 1;
                        assert!(tries < 1000, "a transfer never went through");
                        match transfer(&mut session, from, to, amount) {
                            Ok(true) => counts.moved.fetch_add(1, Ordering::Relaxed),
                            Ok(false) => counts.uncovered.fetch_add(1, Ordering::Relaxed),
                            // The whole transaction was rolled back.
                            Err(e) if e.code() == 1213 => {
                                assert!(!session.in_transaction());
                                counts.deadlocks.fetch_add(1, Ordering::Relaxed);
                                continue;
                            }
                            // Only the statement failed.
                            Err(e) if e.code() == 1205 => {
                                run(&mut session, "ROLLBACK");
                                counts.timeouts.fetch_add(1, Ordering::Relaxed);
                                continue;
                            }
                            Err(e) => panic!("transfer {from} -> {to} ({amount}): {e}"),
                        };
                        break;
                    }
                }
            }));
        }
        let mut reader = db.session();
        let stop = &stop;
        let r = s.spawn(move || {
            let mut checks = 0u64;
            while !stop.load(Ordering::SeqCst) {
                let sum = ints(&mut reader, "SELECT SUM(balance) FROM acct");
                assert_eq!(sum, [total], "a snapshot saw a partial transfer");
                checks += 1;
            }
            checks
        });
        // Stops the reader on every way out of this closure, a panicking
        // worker or a tripped deadline included: the scope joins the
        // reader before it propagates the panic.
        let stop_reader = StopOnDrop(stop);
        let deadline = Instant::now() + STRESS_DEADLINE;
        while !workers.iter().all(|h| h.is_finished()) {
            assert!(Instant::now() < deadline, "the transfers never finished");
            thread::sleep(Duration::from_millis(20));
        }
        for h in workers {
            h.join().unwrap();
        }
        drop(stop_reader);
        assert!(join_in_time(r) > 0);
    });
    let elapsed = t0.elapsed();
    eprintln!(
        "stress_transfers: {elapsed:?}; {} moved, {} uncovered, {} deadlocks, {} timeouts",
        counts.moved.load(Ordering::Relaxed),
        counts.uncovered.load(Ordering::Relaxed),
        counts.deadlocks.load(Ordering::Relaxed),
        counts.timeouts.load(Ordering::Relaxed),
    );
    assert_eq!(
        counts.moved.load(Ordering::Relaxed) + counts.uncovered.load(Ordering::Relaxed),
        THREADS * TRANSFERS
    );
    let mut s = db.session();
    assert_eq!(ints(&mut s, "SELECT SUM(balance) FROM acct"), [total]);
    let balances = ints(&mut s, "SELECT balance FROM acct");
    assert_eq!(balances.len() as u64, ACCOUNTS);
    assert!(balances.iter().all(|&b| b >= 0), "{balances:?}");
    drop(s);
    // Purge is asserted only now, with every writer gone.
    let pool = &db.shared.pool;
    for _ in 0..100 {
        if !pool.has_history().unwrap() {
            break;
        }
        db.purge().unwrap();
    }
    assert_eq!(pool.history_len().unwrap(), 0);
    assert_eq!(pool.lock_count(), 0);
}
