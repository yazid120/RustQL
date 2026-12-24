//! Helpers shared by unit tests across the crate.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

use crate::buffer::{BufferPool, StorageOptions};
use crate::io::SimDisk;
use crate::page::PageId;
use crate::wal::log_path;

static COUNTER: AtomicU64 = AtomicU64::new(0);

/// How long a concurrency test waits for a thread or a condition before
/// failing. Only a guard against a hang, never the assertion: a healthy
/// run is far below it.
pub(crate) const GUARD: Duration = Duration::from_secs(10);

/// A thread handle `join_result` can wait on: a spawned thread's or a
/// scoped one's.
pub(crate) trait Joinable<T> {
    fn is_finished(&self) -> bool;
    fn join(self) -> thread::Result<T>;
}

impl<T> Joinable<T> for thread::JoinHandle<T> {
    fn is_finished(&self) -> bool {
        thread::JoinHandle::is_finished(self)
    }
    fn join(self) -> thread::Result<T> {
        thread::JoinHandle::join(self)
    }
}

impl<T> Joinable<T> for thread::ScopedJoinHandle<'_, T> {
    fn is_finished(&self) -> bool {
        thread::ScopedJoinHandle::is_finished(self)
    }
    fn join(self) -> thread::Result<T> {
        thread::ScopedJoinHandle::join(self)
    }
}

/// Joins `h`, failing the test if it is still running after `GUARD`.
/// `Err` carries the thread's panic, for a test that expects one.
pub(crate) fn join_result<T>(h: impl Joinable<T>) -> thread::Result<T> {
    let deadline = Instant::now() + GUARD;
    while !h.is_finished() {
        assert!(Instant::now() < deadline, "thread did not finish");
        thread::sleep(Duration::from_millis(1));
    }
    h.join()
}

/// `join_result` for a thread that must not panic: its value.
pub(crate) fn join_within<T>(h: impl Joinable<T>) -> T {
    join_result(h).expect("thread panicked")
}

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

/// Pages pinned (read guards held) by a helper thread until this drops.
pub(crate) struct PinHolder {
    release: Option<mpsc::Sender<()>>,
    handle: Option<thread::JoinHandle<()>>,
}

/// Pins `ids` from a helper thread, as another session would, and returns
/// once they are all pinned. The test thread itself then holds no page
/// latch, so it may still open mtrs and take tree latches (which come
/// before page latches in the latch order).
pub(crate) fn hold_pages(pool: &Arc<BufferPool>, ids: &[PageId]) -> PinHolder {
    let (ready_tx, ready_rx) = mpsc::channel::<()>();
    let (release, release_rx) = mpsc::channel::<()>();
    let (pool, ids) = (Arc::clone(pool), ids.to_vec());
    let handle = thread::spawn(move || {
        let held: Vec<_> = ids.iter().map(|&id| pool.fetch_read(id).unwrap()).collect();
        ready_tx.send(()).unwrap();
        // Returns once the holder drops (the sender disconnects); the
        // timeout is only a guard against a leaked holder.
        let _ = release_rx.recv_timeout(Duration::from_secs(60));
        drop(held);
    });
    ready_rx
        .recv_timeout(Duration::from_secs(10))
        .expect("the helper pinned the pages");
    PinHolder {
        release: Some(release),
        handle: Some(handle),
    }
}

impl Drop for PinHolder {
    fn drop(&mut self) {
        drop(self.release.take());
        if let Some(h) = self.handle.take() {
            let r = h.join();
            if !thread::panicking() {
                r.expect("the pin holder panicked");
            }
        }
    }
}

/// The pages on the free list, in list order checked for loops.
pub(crate) fn free_list(pool: &BufferPool) -> std::collections::BTreeSet<PageId> {
    pool.free_pages().unwrap().into_iter().collect()
}

/// Asserts exact page accounting: every page of the file is exactly one
/// of the header, the transaction-system page, a page of one of `trees`,
/// a free page, or a page of a log in the history list.
pub(crate) fn assert_page_accounting(pool: &Arc<BufferPool>, trees: &[&crate::BTree]) {
    let mut used = std::collections::HashSet::from([PageId::HEADER, pool.trx_sys()]);
    for t in trees {
        for p in t.page_set().unwrap() {
            assert!(used.insert(p), "page {} is used twice", p.0);
        }
    }
    for p in crate::undo::history_page_list(pool, pool.trx_sys()).unwrap() {
        assert!(used.insert(p), "history page {} is used twice", p.0);
    }
    for p in free_list(pool) {
        assert!(used.insert(p), "free page {} is also in use", p.0);
    }
    assert_eq!(
        used.len() as u64,
        pool.page_count(),
        "page accounting: {} pages used, in history or free",
        used.len()
    );
}

/// Waits until `f` holds, failing the test after `GUARD`.
pub(crate) fn wait_for(f: impl Fn() -> bool) {
    let deadline = Instant::now() + GUARD;
    while !f() {
        assert!(Instant::now() < deadline, "condition never held");
        thread::sleep(Duration::from_millis(1));
    }
}
