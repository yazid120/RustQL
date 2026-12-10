//! Helpers shared by unit tests across the crate.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use crate::buffer::{BufferPool, StorageOptions};
use crate::io::SimDisk;
use crate::wal::log_path;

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

fn opts(capacity: usize) -> StorageOptions {
    StorageOptions {
        frames: capacity,
        ..StorageOptions::default()
    }
}

/// A pool over the real file at `path`, with its log at `log_path(path)`.
pub(crate) fn os_pool(path: &Path, capacity: usize) -> Arc<BufferPool> {
    BufferPool::open(path, opts(capacity)).unwrap()
}

/// A pool over the simulated files "data" and "wal" of `disk`.
pub(crate) fn sim_pool(disk: &SimDisk, capacity: usize) -> Arc<BufferPool> {
    BufferPool::open_with(
        Box::new(disk.file("data")),
        Box::new(disk.file("wal")),
        opts(capacity),
    )
    .unwrap()
}
