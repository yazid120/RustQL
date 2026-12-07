//! Buffer pool: a fixed set of in-memory frames caching disk pages, with
//! clock (second-chance) eviction.
//!
//! # Locking protocol
//!
//! There are two kinds of lock: the single `inner` mutex (page table, frame
//! metadata, clock hand, `DiskManager`) and one `RwLock` per frame holding the
//! page bytes.
//!
//! - A frame is pinned (`pin_count += 1`) under the mutex, the mutex is
//!   released, and only then is the frame lock acquired. The pool never
//!   blocks on a frame lock while holding the mutex.
//! - The allowed nesting is "frame lock, then mutex" (a guard holder fetching
//!   another page, a guard dropping, `flush_all`). The reverse is only ever
//!   done with `try_write`, which cannot block.
//! - Guards release their frame lock before unpinning, so a frame with
//!   `pin_count == 0` has no lock holder and nobody about to acquire it. Only
//!   such frames are eviction victims; the evictor takes them with
//!   `try_write` (and skips a frame in the impossible case that fails).
//! - A missing page is read from disk into its frame while the mutex is held,
//!   before it is entered in the page table. So two threads fetching the same
//!   missing page are serialized: the second finds it in the table, and no
//!   thread can observe a frame before its bytes are loaded.
//!
//! # Lock poisoning
//!
//! Poisoned locks are recovered with `PoisonError::into_inner`. A poisoned
//! frame lock means a thread panicked while holding a write guard, so the page
//! may be half-modified; that is the caller's bug and mirrors what an
//! uncaught panic mid-update would do anyway. The mutex critical sections
//! keep the metadata consistent at every point where they can fail with
//! `Err`, so recovery is preferred to turning one panic into panics (and
//! aborts in `Drop`) on every thread.
//!
//! # Caveats for callers
//!
//! The frame locks are not reentrant: a thread holding a write guard on a page
//! must not fetch that page again, and must not call `flush_all` (which takes
//! a read lock on every dirty frame) while holding any write guard.

use std::collections::HashMap;
use std::ops::{Deref, DerefMut};
use std::sync::{
    Mutex, MutexGuard, PoisonError, RwLock, RwLockReadGuard, RwLockWriteGuard, TryLockError,
};

use crate::disk::DiskManager;
use crate::error::{Error, Result};
use crate::page::{PAGE_SIZE, PageBuf, PageId};

type Frame = RwLock<Box<PageBuf>>;

/// Bookkeeping for one frame, protected by the `inner` mutex.
#[derive(Default)]
struct FrameMeta {
    page: Option<PageId>,
    pin_count: usize,
    dirty: bool,
    ref_bit: bool,
}

struct Inner {
    page_table: HashMap<PageId, usize>,
    meta: Vec<FrameMeta>,
    hand: usize,
    disk: DiskManager,
}

/// The smallest number of frames a pool is given. The B+tree holds at most
/// three guards at once, so four frames always leave one to evict into.
pub const MIN_CAPACITY: usize = 4;

/// A fixed-capacity page cache over a `DiskManager`. `Send + Sync`; share it
/// as `Arc<BufferPool>`.
pub struct BufferPool {
    inner: Mutex<Inner>,
    frames: Vec<Frame>,
}

impl BufferPool {
    /// Creates a pool with `capacity` frames over `disk`. A capacity below
    /// `MIN_CAPACITY` is raised to `MIN_CAPACITY`.
    pub fn new(disk: DiskManager, capacity: usize) -> BufferPool {
        let capacity = capacity.max(MIN_CAPACITY);
        let frames = (0..capacity)
            .map(|_| RwLock::new(Box::new([0u8; PAGE_SIZE])))
            .collect();
        let meta = (0..capacity).map(|_| FrameMeta::default()).collect();
        BufferPool {
            inner: Mutex::new(Inner {
                page_table: HashMap::new(),
                meta,
                hand: 0,
                disk,
            }),
            frames,
        }
    }

    /// Pins page `id` and returns a shared guard on its bytes.
    pub fn fetch_read(&self, id: PageId) -> Result<PageReadGuard<'_>> {
        let frame = self.pin(id, false)?;
        let pin = FramePin {
            pool: self,
            frame,
            id,
            mark_dirty: false,
        };
        let guard = self.frames[frame]
            .read()
            .unwrap_or_else(PoisonError::into_inner);
        Ok(PageReadGuard { guard, pin })
    }

    /// Pins page `id`, marks it dirty and returns an exclusive guard on its bytes.
    pub fn fetch_write(&self, id: PageId) -> Result<PageWriteGuard<'_>> {
        let frame = self.pin(id, true)?;
        Ok(self.write_guard(frame, id))
    }

    /// Allocates a page on disk and returns an exclusive guard on its zeroed,
    /// dirty frame.
    pub fn new_page(&self) -> Result<PageWriteGuard<'_>> {
        let (frame, id) = {
            let mut lock = self.lock_inner();
            let inner = &mut *lock;
            // Claim a frame before allocating, so a full pool leaks no page.
            let (f, mut buf) = self.claim_victim(inner)?;
            let id = inner.disk.allocate_page()?;
            if let Some(stale) = inner.page_table.get(&id).copied() {
                // A free page should never be cached (`delete_page` unmaps
                // it). If it is, its bytes are stale: an unpinned copy is
                // simply discarded. A pinned one means someone still uses a
                // page the disk just handed out again: real corruption.
                if stale != f {
                    if inner.meta[stale].pin_count > 0 {
                        return Err(Error::Corrupt(format!(
                            "freshly allocated page {id:?} is pinned in the pool"
                        )));
                    }
                    inner.page_table.remove(&id);
                    inner.meta[stale] = FrameMeta::default();
                }
                // `stale == f`: the victim frame held the stale copy; it is
                // unmapped and overwritten below like any victim.
            }
            if let Some(old) = inner.meta[f].page {
                inner.page_table.remove(&old);
            }
            buf.fill(0);
            drop(buf);
            inner.page_table.insert(id, f);
            inner.meta[f] = FrameMeta {
                page: Some(id),
                pin_count: 1,
                dirty: true,
                ref_bit: true,
            };
            (f, id)
        };
        Ok(self.write_guard(frame, id))
    }

    /// Drops page `id` from the pool without writing it back and returns it
    /// to the disk free list. Fails with `PagePinned` if anyone holds it.
    pub fn delete_page(&self, id: PageId) -> Result<()> {
        let mut lock = self.lock_inner();
        let inner = &mut *lock;
        match inner.page_table.get(&id).copied() {
            Some(f) => {
                if inner.meta[f].pin_count > 0 {
                    return Err(Error::PagePinned(id));
                }
                // Deallocate first: on failure the cached page stays intact.
                inner.disk.deallocate_page(id)?;
                inner.page_table.remove(&id);
                inner.meta[f] = FrameMeta::default();
                Ok(())
            }
            None => inner.disk.deallocate_page(id),
        }
    }

    /// Writes every dirty frame to disk, then syncs the file.
    pub fn flush_all(&self) -> Result<()> {
        let dirty: Vec<(usize, PageId)> = {
            let inner = self.lock_inner();
            inner
                .meta
                .iter()
                .enumerate()
                .filter_map(|(f, m)| m.page.filter(|_| m.dirty).map(|p| (f, p)))
                .collect()
        };
        for (frame, id) in dirty {
            {
                let mut inner = self.lock_inner();
                let m = &mut inner.meta[frame];
                if m.page != Some(id) || !m.dirty {
                    continue; // evicted, deleted or flushed meanwhile
                }
                m.pin_count += 1;
            }
            let pin = FramePin {
                pool: self,
                frame,
                id,
                mark_dirty: false,
            };
            // Blocks (without the mutex) until no writer holds the frame.
            let buf = self.frames[frame]
                .read()
                .unwrap_or_else(PoisonError::into_inner);
            let result = {
                let mut lock = self.lock_inner();
                let inner = &mut *lock;
                let r = inner.disk.write_page(id, &buf);
                if r.is_ok() {
                    // A writer pinned after this point re-marks dirty on drop.
                    inner.meta[frame].dirty = false;
                }
                r
            };
            drop(buf);
            drop(pin);
            result?;
        }
        self.lock_inner().disk.sync()
    }

    /// Flushes every dirty page, syncs the file and closes the pool,
    /// reporting any error (dropping the pool flushes too, but can only
    /// ignore failures). The caller must hold no guards, which `self` by
    /// value guarantees.
    pub fn close(self) -> Result<()> {
        // On success, `Drop` then finds nothing dirty.
        self.flush_all()
    }

    /// Total pages in the underlying file, including the header page.
    pub fn page_count(&self) -> u64 {
        self.lock_inner().disk.page_count()
    }

    /// The opaque root pointer stored in the file header (0 if never set).
    pub fn root_pointer(&self) -> u64 {
        self.lock_inner().disk.root_pointer()
    }

    /// Sets the header's root pointer, written to disk immediately.
    pub fn set_root_pointer(&self, v: u64) -> Result<()> {
        self.lock_inner().disk.set_root_pointer(v)
    }

    fn lock_inner(&self) -> MutexGuard<'_, Inner> {
        self.inner.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn write_guard(&self, frame: usize, id: PageId) -> PageWriteGuard<'_> {
        let pin = FramePin {
            pool: self,
            frame,
            id,
            mark_dirty: true,
        };
        let guard = self.frames[frame]
            .write()
            .unwrap_or_else(PoisonError::into_inner);
        PageWriteGuard { guard, pin }
    }

    /// Pins page `id`, loading it into a frame if needed. Returns the frame.
    fn pin(&self, id: PageId, write: bool) -> Result<usize> {
        let mut lock = self.lock_inner();
        let inner = &mut *lock;
        if let Some(&f) = inner.page_table.get(&id) {
            let m = &mut inner.meta[f];
            m.pin_count += 1;
            m.ref_bit = true;
            if write {
                m.dirty = true;
            }
            return Ok(f);
        }
        // Reject bad ids before evicting anything for them.
        if id == PageId::HEADER || id.0 >= inner.disk.page_count() {
            return Err(Error::PageOutOfBounds(id));
        }
        let (f, mut buf) = self.claim_victim(inner)?;
        if let Some(old) = inner.meta[f].page {
            inner.page_table.remove(&old);
        }
        // The victim is clean now; if the read fails the frame stays empty.
        inner.meta[f] = FrameMeta::default();
        inner.disk.read_page(id, &mut buf)?;
        drop(buf);
        inner.page_table.insert(id, f);
        inner.meta[f] = FrameMeta {
            page: Some(id),
            pin_count: 1,
            dirty: write,
            ref_bit: true,
        };
        Ok(f)
    }

    /// Runs the clock to find an unpinned frame, writes it back if dirty and
    /// returns it write-locked. Its old page stays mapped (and is now clean)
    /// so the caller decides when to unmap it. Called with the mutex held;
    /// never blocks on a frame lock.
    fn claim_victim<'s>(
        &'s self,
        inner: &mut Inner,
    ) -> Result<(usize, RwLockWriteGuard<'s, Box<PageBuf>>)> {
        let n = self.frames.len();
        // Two sweeps: the first clears ref bits, the second must then find
        // any unpinned frame.
        for _ in 0..2 * n {
            let f = inner.hand;
            inner.hand = (inner.hand + 1) % n;
            let m = &mut inner.meta[f];
            if m.pin_count > 0 {
                continue;
            }
            if m.ref_bit {
                m.ref_bit = false;
                continue;
            }
            let buf = match self.frames[f].try_write() {
                Ok(g) => g,
                Err(TryLockError::Poisoned(e)) => e.into_inner(),
                // Unreachable while guards unlock before unpinning.
                Err(TryLockError::WouldBlock) => continue,
            };
            if m.dirty {
                if let Some(old) = m.page {
                    inner.disk.write_page(old, &buf)?;
                }
                m.dirty = false;
            }
            return Ok((f, buf));
        }
        Err(Error::PoolExhausted)
    }
}

impl Drop for BufferPool {
    fn drop(&mut self) {
        // Best effort: no guards can exist here, so this never blocks.
        let _ = self.flush_all();
    }
}

/// Holds one pin on a frame; unpins on drop. Declared as the last field of
/// the guards so the frame lock is released before the pin.
struct FramePin<'a> {
    pool: &'a BufferPool,
    frame: usize,
    id: PageId,
    mark_dirty: bool,
}

impl Drop for FramePin<'_> {
    fn drop(&mut self) {
        let mut inner = self.pool.lock_inner();
        let m = &mut inner.meta[self.frame];
        m.pin_count = m.pin_count.saturating_sub(1);
        if self.mark_dirty {
            m.dirty = true;
        }
    }
}

/// Shared access to a pinned page. Dropping it unpins the page.
pub struct PageReadGuard<'a> {
    // Field order matters: `guard` drops (unlocks) before `pin` unpins.
    guard: RwLockReadGuard<'a, Box<PageBuf>>,
    pin: FramePin<'a>,
}

impl PageReadGuard<'_> {
    pub fn page_id(&self) -> PageId {
        self.pin.id
    }
}

impl Deref for PageReadGuard<'_> {
    type Target = PageBuf;

    fn deref(&self) -> &PageBuf {
        &self.guard
    }
}

/// Exclusive access to a pinned, dirty page. Dropping it unpins the page.
pub struct PageWriteGuard<'a> {
    // Field order matters: `guard` drops (unlocks) before `pin` unpins.
    guard: RwLockWriteGuard<'a, Box<PageBuf>>,
    pin: FramePin<'a>,
}

impl PageWriteGuard<'_> {
    pub fn page_id(&self) -> PageId {
        self.pin.id
    }
}

impl Deref for PageWriteGuard<'_> {
    type Target = PageBuf;

    fn deref(&self) -> &PageBuf {
        &self.guard
    }
}

impl DerefMut for PageWriteGuard<'_> {
    fn deref_mut(&mut self) -> &mut PageBuf {
        &mut self.guard
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_util::tmp;
    use std::sync::Arc;
    use std::thread;

    fn pool(path: &std::path::Path, capacity: usize) -> BufferPool {
        BufferPool::new(DiskManager::open(path).unwrap(), capacity)
    }

    #[test]
    fn new_page_write_then_read() {
        let (_g, p) = tmp();
        let pool = pool(&p, 4);
        let id = {
            let mut g = pool.new_page().unwrap();
            *g = [7; PAGE_SIZE];
            g.page_id()
        };
        assert_eq!(*pool.fetch_read(id).unwrap(), [7u8; PAGE_SIZE]);
    }

    #[test]
    fn eviction_round_trips_through_disk() {
        let (_g, p) = tmp();
        let pool = pool(&p, MIN_CAPACITY);
        let mut ids = Vec::new();
        for i in 0..10u8 {
            let mut g = pool.new_page().unwrap();
            *g = [i; PAGE_SIZE];
            ids.push(g.page_id());
        }
        for (i, id) in ids.iter().enumerate() {
            let g = pool.fetch_read(*id).unwrap();
            assert_eq!(*g, [i as u8; PAGE_SIZE]);
        }
    }

    #[test]
    fn all_pinned_is_exhausted() {
        let (_g, p) = tmp();
        let pool = pool(&p, MIN_CAPACITY);
        let held: Vec<_> = (0..MIN_CAPACITY)
            .map(|_| pool.new_page().unwrap())
            .collect();
        assert!(matches!(pool.new_page(), Err(Error::PoolExhausted)));
        drop(held);
        assert!(pool.new_page().is_ok());
    }

    #[test]
    fn capacity_is_clamped_to_minimum() {
        let (_g, p) = tmp();
        let pool = pool(&p, 0);
        // A zero-frame pool would fail every fetch; the clamp gives it four.
        let held: Vec<_> = (0..MIN_CAPACITY)
            .map(|_| pool.new_page().unwrap())
            .collect();
        assert!(matches!(pool.new_page(), Err(Error::PoolExhausted)));
        drop(held);
    }

    #[test]
    fn close_flushes_dirty_pages() {
        let (_g, p) = tmp();
        let pool = pool(&p, MIN_CAPACITY);
        let id = {
            let mut g = pool.new_page().unwrap();
            *g = [5; PAGE_SIZE];
            g.page_id()
        };
        pool.close().unwrap();
        let mut dm = DiskManager::open(&p).unwrap();
        let mut out = [0u8; PAGE_SIZE];
        dm.read_page(id, &mut out).unwrap();
        assert_eq!(out, [5u8; PAGE_SIZE]);
    }

    #[test]
    fn new_page_discards_stale_unpinned_copy_of_free_page() {
        let (_g, p) = tmp();
        let pool = pool(&p, MIN_CAPACITY);
        let id = {
            let mut g = pool.new_page().unwrap();
            *g = [3; PAGE_SIZE];
            g.page_id()
        };
        // Free the page on disk behind the pool's back, leaving a stale
        // cached copy (the pool API itself never does this).
        pool.lock_inner().disk.deallocate_page(id).unwrap();
        let g = pool.new_page().unwrap();
        assert_eq!(g.page_id(), id);
        assert_eq!(*g, [0u8; PAGE_SIZE]);
        drop(g);
        let inner = pool.lock_inner();
        let mapped = inner.meta.iter().filter(|m| m.page == Some(id)).count();
        assert_eq!(mapped, 1, "exactly one frame maps the page");
    }

    #[test]
    fn delete_pinned_page_fails() {
        let (_g, p) = tmp();
        let pool = pool(&p, 4);
        let g = pool.new_page().unwrap();
        let id = g.page_id();
        assert!(matches!(pool.delete_page(id), Err(Error::PagePinned(x)) if x == id));
        drop(g);
        assert!(pool.delete_page(id).is_ok());
    }

    #[test]
    fn drop_flushes_dirty_pages() {
        let (_g, p) = tmp();
        let id = {
            let pool = pool(&p, 4);
            let mut g = pool.new_page().unwrap();
            *g = [9; PAGE_SIZE];
            let id = g.page_id();
            drop(g);
            id
        };
        let mut dm = DiskManager::open(&p).unwrap();
        let mut out = [0u8; PAGE_SIZE];
        dm.read_page(id, &mut out).unwrap();
        assert_eq!(out, [9u8; PAGE_SIZE]);
    }

    #[test]
    fn concurrent_readers() {
        let (_g, p) = tmp();
        let pool = Arc::new(pool(&p, 4));
        let mut ids = Vec::new();
        for i in 0..8u8 {
            let mut g = pool.new_page().unwrap();
            *g = [i; PAGE_SIZE];
            ids.push(g.page_id());
        }
        let ids = Arc::new(ids);
        let handles: Vec<_> = (0..4usize)
            .map(|t| {
                let pool = Arc::clone(&pool);
                let ids = Arc::clone(&ids);
                thread::spawn(move || {
                    for n in 0..1000usize {
                        let k = (t * 3 + n) % ids.len();
                        let g = pool.fetch_read(ids[k]).unwrap();
                        assert_eq!(g.page_id(), ids[k]);
                        assert!(g.iter().all(|&b| b == k as u8));
                    }
                })
            })
            .collect();
        for h in handles {
            h.join().unwrap();
        }
    }
}
