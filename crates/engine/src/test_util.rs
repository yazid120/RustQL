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
