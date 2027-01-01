//! Helpers shared by unit tests across the crate.

use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::thread::{self, ScopedJoinHandle};
use std::time::{Duration, Instant};

static COUNTER: AtomicU64 = AtomicU64::new(0);

/// A unique temp file path that is removed on drop.
pub(crate) struct TempPath(PathBuf);

impl Drop for TempPath {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
        let _ = std::fs::remove_file(rustql_storage::log_path(&self.0));
    }
}

/// Returns a fresh, non-existent temp file path and a guard that deletes it.
pub(crate) fn tmp() -> (TempPath, PathBuf) {
    let n = COUNTER.fetch_add(1, Ordering::SeqCst);
    let p = std::env::temp_dir().join(format!("rustql-engine-test-{}-{n}.rql", std::process::id()));
    let _ = std::fs::remove_file(&p);
    let _ = std::fs::remove_file(rustql_storage::log_path(&p));
    (TempPath(p.clone()), p)
}

/// Deterministic linear congruential generator.
pub(crate) struct Lcg(pub(crate) u64);

impl Lcg {
    /// A value in `0..bound` (bound > 0).
    pub(crate) fn next(&mut self, bound: u64) -> u64 {
        self.0 = self
            .0
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407);
        (self.0 >> 33) % bound
    }
}

/// Opens a database on the `SimDisk` files `db` and `db.wal`.
pub(crate) fn try_open_sim(
    disk: &rustql_storage::SimDisk,
    opts: rustql_storage::StorageOptions,
) -> crate::Result<crate::Database> {
    crate::Database::open_on(
        Box::new(disk.file("db")),
        Box::new(disk.file("db.wal")),
        opts,
    )
}

/// `try_open_sim` with `frames` buffer frames and default options otherwise.
pub(crate) fn open_sim(disk: &rustql_storage::SimDisk, frames: usize) -> crate::Database {
    let opts = rustql_storage::StorageOptions {
        frames,
        ..rustql_storage::StorageOptions::default()
    };
    try_open_sim(disk, opts).unwrap()
}

/// Power loss, then a reopen with I/O working again.
pub(crate) fn crash_and_reopen(disk: &rustql_storage::SimDisk, frames: usize) -> crate::Database {
    disk.crash();
    disk.set_fail_after(None);
    let db = open_sim(disk, frames);
    assert!(!db.in_transaction());
    db
}

/// Power loss with `db` still open: nothing more reaches the disk (its
/// `Drop` rollback and flushes fail), then the disk keeps only synced data
/// plus a random part of the rest. I/O works again afterwards.
pub(crate) fn power_loss(disk: &rustql_storage::SimDisk, db: crate::Database) {
    disk.set_fail_after(Some(0));
    drop(db);
    disk.crash();
    disk.set_fail_after(None);
}

/// Polls `f` every 5 ms, failing after 2 s: a guard, so a wait that never
/// comes fails instead of hanging.
pub(crate) fn wait_for(what: &str, f: impl Fn() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(2);
    while !f() {
        assert!(Instant::now() < deadline, "timed out waiting: {what}");
        thread::sleep(Duration::from_millis(5));
    }
}

/// Joins `h`, failing if it has not finished within 10 s: a hard deadline
/// well past any test's lock waits (at most 2 s each), so a regression
/// fails rather than hangs.
pub(crate) fn join_in_time<T>(h: ScopedJoinHandle<'_, T>) -> T {
    let deadline = Instant::now() + Duration::from_secs(10);
    while !h.is_finished() {
        assert!(Instant::now() < deadline, "a session never returned");
        thread::sleep(Duration::from_millis(5));
    }
    h.join().unwrap()
}

/// Runs `sql` in `s`, panicking on an error.
pub(crate) fn run(s: &mut crate::Session<'_>, sql: &str) {
    if let Err(e) = s.execute(sql) {
        panic!("{sql}: {e}");
    }
}

/// Runs `sql` in `s`, expecting an error; returns its text.
pub(crate) fn err(s: &mut crate::Session<'_>, sql: &str) -> String {
    s.execute(sql).unwrap_err().to_string()
}

/// The rows of `sql`'s last result, panicking on an error.
pub(crate) fn query(s: &mut crate::Session<'_>, sql: &str) -> Vec<Vec<crate::Value>> {
    match s.execute(sql) {
        Ok(mut r) => match r.pop() {
            Some(crate::QueryResult::Rows { rows, .. }) => rows,
            other => panic!("{sql}: expected rows, got {other:?}"),
        },
        Err(e) => panic!("{sql}: {e}"),
    }
}

/// Appends `col` to `table`'s definition as if `ALTER TABLE … ADD COLUMN`
/// had added it instantly (`col.instant` should be `Some`): the stored rows
/// stay as they are, one column short. Rewrites the catalog entry in its
/// own transaction, then drops the cached definition.
pub(crate) fn add_instant_column_for_test(
    db: &mut crate::Database,
    table: &str,
    col: crate::catalog::Column,
) {
    let shared = &db.shared;
    let mut def = shared.catalog().get(table).unwrap().unwrap();
    def.columns.push(col);
    let txn = shared.pool.begin();
    shared.catalog().put(Some(&txn), &def).unwrap();
    txn.commit().unwrap();
    shared.forget_def(&def.name);
}
