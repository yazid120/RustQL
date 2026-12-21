//! Engine-side row locks: a statement's lock requests go through
//! `Exec::lock_row`, on the session's open transaction, waiting at most the
//! session's `innodb_lock_wait_timeout`.
//!
//! A failed request is an error of the statement, mapped as MySQL's (see
//! `Error`'s `From<rustql_storage::Error>`), and the statement loop
//! (`Exec::run_in_txn`) applies MySQL's rules to it:
//!
//! - ERROR 1205 (lock wait timeout) and ERROR 3572 (NOWAIT) roll back the
//!   statement only: the transaction stays open with its earlier work and
//!   its locks;
//! - ERROR 1213 (deadlock: this transaction is the victim) rolls back the
//!   whole transaction, releasing its locks, so the other transactions of
//!   the cycle can go on; no transaction is left open.
//!
//! Under autocommit the statement's own transaction ends with it either way.

use std::time::Duration;

use rustql_sql::{IsolationLevel, LockStrength, LockWaitPolicy};
use rustql_storage::{
    BTree, Implicit, LockKey, LockKind, LockMode, LockWait, Locked, NewLock, Txn,
};

use crate::error::Result;
use crate::session::Exec;

/// The storage wait of a statement's `policy`: `Wait` waits at most
/// `timeout`.
fn lock_wait(policy: LockWaitPolicy, timeout: Duration) -> LockWait {
    match policy {
        LockWaitPolicy::Wait => LockWait::Wait(timeout),
        LockWaitPolicy::NoWait => LockWait::NoWait,
        LockWaitPolicy::SkipLocked => LockWait::SkipLocked,
    }
}

/// How one statement's scans lock the rows they read (`locking_scan`):
/// the open transaction, the lock mode, what a conflict does, and whether
/// READ COMMITTED's early release applies. Made by `Exec::row_locking`;
/// it borrows the transaction only, so operators can hold it while the
/// statement runs.
pub(crate) struct RowLocking<'a> {
    pub(crate) txn: &'a Txn,
    pub(crate) mode: LockMode,
    pub(crate) wait: LockWaitPolicy,
    pub(crate) timeout: Duration,
    pub(crate) read_committed: bool,
}

impl RowLocking<'_> {
    /// Requests a lock of this statement's mode on `key` of `tree`, as
    /// `Exec::lock_row_new` does. Call it with no tree latch held.
    pub(crate) fn lock(
        &self,
        tree: &BTree,
        key: LockKey,
        kind: LockKind,
        implicit: Implicit<'_>,
    ) -> Result<(Locked, Option<NewLock>)> {
        let wait = lock_wait(self.wait, self.timeout);
        Ok(self
            .txn
            .lock_new(tree, key, self.mode, kind, wait, implicit)?)
    }

    /// Gives back `created`, locks this statement's requests newly
    /// created (`Txn::release_new`).
    pub(crate) fn release(&self, created: Vec<NewLock>) {
        for lock in created {
            self.txn.release_new(lock);
        }
    }
}

/// The lock mode of a locking read's `FOR SHARE` / `FOR UPDATE`.
pub(crate) fn lock_mode(strength: LockStrength) -> LockMode {
    match strength {
        LockStrength::Share => LockMode::Shared,
        LockStrength::Update => LockMode::Exclusive,
    }
}

impl Exec<'_> {
    /// The `RowLocking` of a statement of the open transaction that locks
    /// in `mode` with `wait`.
    pub(crate) fn row_locking(
        &self,
        mode: LockMode,
        wait: LockWaitPolicy,
    ) -> Result<RowLocking<'_>> {
        Ok(RowLocking {
            txn: self.txn()?,
            mode,
            wait,
            timeout: self.lock_wait_timeout(),
            read_committed: self.st.txn_isolation == IsolationLevel::ReadCommitted,
        })
    }

    /// Requests a row lock on `key` of `tree` for the open transaction
    /// (see `rustql_storage::Txn::lock`). `LockWaitPolicy::Wait` waits at
    /// most the session's lock-wait timeout (ERROR 1205), `NoWait` fails at
    /// once (ERROR 3572), `SkipLocked` returns `Locked::Skipped`; a wait
    /// that closes a deadlock with this transaction as the victim is ERROR
    /// 1213. Call it with no tree latch held.
    pub(crate) fn lock_row(
        &mut self,
        tree: &BTree,
        key: LockKey,
        mode: LockMode,
        kind: LockKind,
        wait: LockWaitPolicy,
        implicit: Implicit<'_>,
    ) -> Result<Locked> {
        Ok(self.lock_row_new(tree, key, mode, kind, wait, implicit)?.0)
    }

    /// `lock_row`, also returning the lock the request newly created, if
    /// any (see `rustql_storage::Txn::lock_new`): the only lock READ
    /// COMMITTED may give back early (`Txn::release_new`).
    pub(crate) fn lock_row_new(
        &mut self,
        tree: &BTree,
        key: LockKey,
        mode: LockMode,
        kind: LockKind,
        wait: LockWaitPolicy,
        implicit: Implicit<'_>,
    ) -> Result<(Locked, Option<NewLock>)> {
        self.row_locking(mode, wait)?
            .lock(tree, key, kind, implicit)
    }
}

#[cfg(test)]
mod tests {
    use std::thread;
    use std::time::{Duration, Instant};

    use rustql_sql::LockWaitPolicy;
    use rustql_storage::{BTree, Implicit, LockKey, LockKind, LockMode, LockWait, Locked, Txn};

    use crate::database::{Database, QueryResult};
    use crate::encoding::encode_key;
    use crate::error::Result;
    use crate::session::Session;
    use crate::test_util::{TempPath, tmp};
    use crate::value::Value;

    const TIMEOUT_1205: &str = "ERROR 1205: Lock wait timeout exceeded; try restarting transaction";
    const DEADLOCK_1213: &str =
        "ERROR 1213: Deadlock found when trying to get lock; try restarting transaction";
    const NOWAIT_3572: &str = "ERROR 3572: Statement aborted because lock(s) could not be \
                               acquired immediately and NOWAIT is set.";

    /// `t` with rows 1 and 2; sessions opened later wait 500 ms for a lock.
    fn setup() -> (TempPath, Database) {
        let (g, p) = tmp();
        let mut db = Database::open(&p).unwrap();
        db.execute(
            "CREATE TABLE t (id INT PRIMARY KEY, v INT); INSERT INTO t VALUES (1, 1), (2, 2)",
        )
        .unwrap();
        db.set_lock_wait_timeout(Duration::from_millis(500));
        (g, db)
    }

    fn table(db: &Database) -> BTree {
        let def = db.shared.lookup("t").unwrap();
        db.shared.tree(&def).unwrap()
    }

    fn key(id: i64) -> LockKey {
        LockKey::Key(encode_key(&[Value::Int(id)]))
    }

    fn run(s: &mut Session<'_>, sql: &str) {
        if let Err(e) = s.execute(sql) {
            panic!("{sql}: {e}");
        }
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

    /// One statement of `s` that X-locks row `id` (record only).
    fn lock(s: &mut Session<'_>, tree: &BTree, id: i64, wait: LockWaitPolicy) -> Result<Locked> {
        let mut out = None;
        s.run_test_statement(false, |x| {
            let r = x.lock_row(
                tree,
                key(id),
                LockMode::Exclusive,
                LockKind::RecordOnly,
                wait,
                Implicit::None,
            )?;
            out = Some(r);
            Ok(QueryResult::Affected { rows: 0 })
        })?;
        Ok(out.expect("the statement ran"))
    }

    /// X-locks row `id` (record only) for a raw storage transaction.
    fn raw_lock(
        txn: &Txn,
        tree: &BTree,
        id: i64,
        wait: LockWait,
    ) -> rustql_storage::Result<Locked> {
        txn.lock(
            tree,
            key(id),
            LockMode::Exclusive,
            LockKind::RecordOnly,
            wait,
            Implicit::None,
        )
    }

    #[test]
    fn deadlock_error_rolls_back_whole_txn() {
        let (_g, db) = setup();
        let tree = table(&db);
        let pool = &db.shared.pool;
        let mut s = db.session();
        run(&mut s, "BEGIN; INSERT INTO t VALUES (10, 10)");
        assert_eq!(
            lock(&mut s, &tree, 1, LockWaitPolicy::Wait).unwrap(),
            Locked::Granted
        );
        // The session's weight is 2 (one undo record, one lock); the raw
        // transaction's 4 (four locks), so the session is the victim.
        let raw = pool.begin();
        for id in [2, 3, 4, 5] {
            raw_lock(&raw, &tree, id, LockWait::NoWait).unwrap();
        }
        assert_eq!(pool.lock_count(), 5);
        thread::scope(|sc| {
            let waiter =
                sc.spawn(|| raw_lock(&raw, &tree, 1, LockWait::Wait(Duration::from_secs(2))));
            let deadline = Instant::now() + Duration::from_secs(2);
            while pool.lock_count() < 6 {
                assert!(
                    Instant::now() < deadline,
                    "the raw transaction never queued"
                );
                thread::sleep(Duration::from_millis(5));
            }
            // The session's wait closes the cycle: 1213 at once.
            let e = lock(&mut s, &tree, 2, LockWaitPolicy::Wait).unwrap_err();
            assert_eq!(e.to_string(), DEADLOCK_1213);
            assert_eq!((e.code(), e.sqlstate()), (1213, "40001"));
            // Its rollback released row 1: the raw transaction gets it.
            assert_eq!(waiter.join().unwrap().unwrap(), Locked::Granted);
        });
        // The whole transaction is gone, its insert with it.
        assert!(!s.in_transaction());
        assert_eq!(ids(&mut s), [1, 2]);
        // COMMIT finds nothing to commit.
        run(&mut s, "COMMIT");
        assert_eq!(ids(&mut s), [1, 2]);
        // The next statement runs under autocommit: committed at once.
        run(&mut s, "INSERT INTO t VALUES (11, 11)");
        assert!(!s.in_transaction());
        assert_eq!(ids(&mut db.session()), [1, 2, 11]);
        raw.rollback().unwrap();
        assert_eq!(pool.lock_count(), 0);
    }

    #[test]
    fn deadlock_with_autocommit_off_rolls_back_whole_txn() {
        let (_g, db) = setup();
        let tree = table(&db);
        let pool = &db.shared.pool;
        let mut s = db.session();
        run(&mut s, "SET autocommit = 0; INSERT INTO t VALUES (10, 10)");
        lock(&mut s, &tree, 1, LockWaitPolicy::Wait).unwrap();
        let raw = pool.begin();
        for id in [2, 3, 4, 5] {
            raw_lock(&raw, &tree, id, LockWait::NoWait).unwrap();
        }
        thread::scope(|sc| {
            let waiter =
                sc.spawn(|| raw_lock(&raw, &tree, 1, LockWait::Wait(Duration::from_secs(2))));
            let deadline = Instant::now() + Duration::from_secs(2);
            while pool.lock_count() < 6 {
                assert!(
                    Instant::now() < deadline,
                    "the raw transaction never queued"
                );
                thread::sleep(Duration::from_millis(5));
            }
            let e = lock(&mut s, &tree, 2, LockWaitPolicy::Wait).unwrap_err();
            assert_eq!(e.to_string(), DEADLOCK_1213);
            assert_eq!(waiter.join().unwrap().unwrap(), Locked::Granted);
        });
        assert!(!s.in_transaction());
        raw.rollback().unwrap();
        // Autocommit is still off: the next statement opens a new
        // transaction, without the rolled-back insert.
        assert_eq!(ids(&mut s), [1, 2]);
        assert!(s.in_transaction());
        run(&mut s, "ROLLBACK");
        assert_eq!(pool.lock_count(), 0);
    }

    #[test]
    fn lock_timeout_keeps_txn_and_locks() {
        let (_g, db) = setup();
        let tree = table(&db);
        let pool = &db.shared.pool;
        let mut s = db.session();
        run(&mut s, "BEGIN; INSERT INTO t VALUES (10, 10)");
        lock(&mut s, &tree, 1, LockWaitPolicy::Wait).unwrap();
        let raw = pool.begin();
        raw_lock(&raw, &tree, 2, LockWait::NoWait).unwrap();
        let start = Instant::now();
        let e = lock(&mut s, &tree, 2, LockWaitPolicy::Wait).unwrap_err();
        let waited = start.elapsed();
        assert_eq!(e.to_string(), TIMEOUT_1205);
        assert_eq!((e.code(), e.sqlstate()), (1205, "HY000"));
        assert!(
            waited >= Duration::from_millis(400) && waited < Duration::from_secs(2),
            "{waited:?}"
        );
        // Only the statement failed: the transaction, its insert and its
        // lock on row 1 are all still there.
        assert!(s.in_transaction());
        assert_eq!(ids(&mut s), [1, 2, 10]);
        assert_eq!(pool.lock_count(), 2);
        assert!(matches!(
            raw_lock(&raw, &tree, 1, LockWait::NoWait),
            Err(rustql_storage::Error::LockNotAvailable)
        ));
        raw.rollback().unwrap();
        run(&mut s, "COMMIT");
        assert_eq!(pool.lock_count(), 0);
        assert_eq!(ids(&mut db.session()), [1, 2, 10]);
    }

    #[test]
    fn nowait_maps_to_3572() {
        let (_g, db) = setup();
        let tree = table(&db);
        let pool = &db.shared.pool;
        let raw = pool.begin();
        raw_lock(&raw, &tree, 1, LockWait::NoWait).unwrap();
        let mut s = db.session();
        run(&mut s, "BEGIN; INSERT INTO t VALUES (10, 10)");
        let start = Instant::now();
        let e = lock(&mut s, &tree, 1, LockWaitPolicy::NoWait).unwrap_err();
        assert!(start.elapsed() < Duration::from_millis(400));
        assert_eq!(e.to_string(), NOWAIT_3572);
        assert_eq!((e.code(), e.sqlstate()), (3572, "HY000"));
        // Statement only: the transaction stays open.
        assert!(s.in_transaction());
        assert_eq!(ids(&mut s), [1, 2, 10]);
        // SKIP LOCKED takes nothing and fails nothing.
        assert_eq!(
            lock(&mut s, &tree, 1, LockWaitPolicy::SkipLocked).unwrap(),
            Locked::Skipped
        );
        run(&mut s, "COMMIT");
        // Under autocommit, the statement's own transaction ends with it.
        let e = lock(&mut s, &tree, 1, LockWaitPolicy::NoWait).unwrap_err();
        assert_eq!(e.code(), 3572);
        assert!(!s.in_transaction());
        raw.rollback().unwrap();
        assert_eq!(pool.lock_count(), 0);
        assert_eq!(ids(&mut s), [1, 2, 10]);
    }
}
