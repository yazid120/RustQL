//! Helpers shared by unit tests across the crate.

use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};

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
