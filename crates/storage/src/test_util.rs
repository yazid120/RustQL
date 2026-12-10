//! Helpers shared by unit tests across the crate.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use crate::buffer::BufferPool;
use crate::disk::DiskManager;
use crate::io::{OsFile, SimDisk};
use crate::wal::{Wal, log_path};

static COUNTER: AtomicU64 = AtomicU64::new(0);

/// A unique temp file path that is removed (with its log) on drop.
pub(crate) struct TempPath(PathBuf);

impl Drop for TempPath {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
        let _ = std::fs::remove_file(log_path(&self.0));
    }
}

/// Returns a fresh, non-existent temp file path and a guard that deletes it.
pub(crate) fn tmp() -> (TempPath, PathBuf) {
    let n = COUNTER.fetch_add(1, Ordering::SeqCst);
    let p = std::env::temp_dir().join(format!("rustql-test-{}-{n}.rql", std::process::id()));
    let _ = std::fs::remove_file(&p);
    let _ = std::fs::remove_file(log_path(&p));
    (TempPath(p.clone()), p)
}

/// A pool over the real file at `path`, with its log at `log_path(path)`.
pub(crate) fn os_pool(path: &Path, capacity: usize) -> BufferPool {
    let disk = DiskManager::open(path).unwrap();
    let wal = Wal::open(Box::new(OsFile::open(log_path(path)).unwrap())).unwrap();
    BufferPool::new(disk, Arc::new(wal), capacity)
}

/// A pool over the simulated files "data" and "wal" of `disk`.
pub(crate) fn sim_pool(disk: &SimDisk, capacity: usize) -> BufferPool {
    let dm = DiskManager::new(Box::new(disk.file("data"))).unwrap();
    let wal = Wal::open(Box::new(disk.file("wal"))).unwrap();
    BufferPool::new(dm, Arc::new(wal), capacity)
}
