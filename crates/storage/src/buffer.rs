//! Buffer pool: a fixed set of in-memory frames caching disk pages, with
//! clock (second-chance) eviction.
//!
//! Every page change goes through a mini-transaction (`mtr()`, see
//! `crate::mtr`): the pool itself only offers read access. The header page
//! (page 0: magic, version, `page_count`, `free_list_head`, `root_pointer`,
//! `next_txn_id`, `trx_sys`) is cached like any other page and changed only
//! through mtrs. The pool mirrors `page_count`, `root_pointer` and `trx_sys`
//! under its mutex, refreshed whenever the header's bytes change, so bounds
//! checks never need the header's page latch.
//!
//! # WAL rule
//!
//! Before a dirty page is written to the data file (eviction, `flush_all`),
//! the log is made durable past the page's LSN. A page with changes whose
//! records are not yet appended is pinned by its mtr, so eviction never sees
//! it, and `flush_all` skips it.
//!
//! # Lock order
//!
//! The whole engine's lock and latch order (spec §2), outermost first. A
//! thread holding one of these acquires only ones further down. The
//! `crate::latch::Level` named with a number is what the debug checker
//! enforces; the locks named without one are not tracked.
//!
//! 1. Engine locks: the schema lock, then the purge mutex
//!    (`purge_lock`), then the catalog mutex (and the engine's
//!    table-definition cache lock right after it).
//! 2. Row-lock waits (`crate::lock`): only with nothing below held.
//! 3. Tree latches (`tree_latch`): a table's clustered tree
//!    (`Level::Tree`, 30) before its secondary indexes
//!    (`Level::TreeSecondary`, 31).
//! 4. The checkpoint gate, shared (`Level::Gate`, 40).
//! 5. B+tree page latches (`Level::Page`, 50): parent before child, left
//!    before right; a newly allocated split page counts as a right
//!    sibling. Across trees only from a secondary index's leaf to its
//!    clustered tree's pages (the optimistic unique check), never a
//!    secondary page under a clustered one.
//! 6. The transaction's own undo-log pages (`Level::Undo`, 60).
//! 7. The transaction-system page (`Level::TrxSys`, 70), then the first
//!    page of the log at the history list's end (latched unchecked, at
//!    `Level::Undo`, and only under the transaction-system page X: see
//!    "History logs and the latch order" in `crate::mtr`).
//! 8. The allocator latch: the header page (`Level::Alloc`, 80), with the
//!    free list and page count.
//! 9. The pool mutex (`Level::Pool`, 90).
//! 10. The WAL append mutex (`Level::WalAppend`, 100), then the WAL file
//!     mutex (`Level::WalFile`, 101).
//!
//! The lock system's mutex may be taken under tree or page latches, and
//! nests only the in-memory active-transaction mutex (`crate::txn::TxnSys`).
//! The data-file mutex, the latch registry's, the `imaged` set's and the
//! flush policy's are leaves: nothing is acquired while one is held.
//!
//! # Locking protocol
//!
//! Locks: the `inner` mutex (the pool mutex: page table, frame metadata
//! and I/O states, clock hand, header mirror; its condition variable is
//! `io_done`), one page latch per frame holding the page bytes (a
//! hand-written S/X latch, `crate::latch::PageLatch`), the WAL's own
//! mutexes, the data-file mutex (`disk`, held only around one page read,
//! write or sync), and the `imaged` set's and flush policy's mutexes. Their
//! order is the "Lock order" above: page latch, then pool mutex, then WAL
//! mutexes; the WAL never takes a pool mutex or page latch. Every lock of
//! the pool mutex goes through `PoolGuard`. The checkpoint gate is an
//! `RwLock<()>`: every mtr holds it shared for its life, and `checkpoint`
//! takes it exclusively, so a checkpoint never runs with an mtr in
//! progress. Mtrs of different threads run at once, kept apart only by
//! their page latches (see `crate::mtr`); a thread never opens an mtr
//! while it has one open (debug builds panic). The tree latches are one
//! `RwLock<()>` per tree: B+tree reads and optimistic writes hold it
//! shared, pessimistic writes and rollback steps exclusively. Row-lock
//! waits happen with no tree latch and no mtr (checkpoint gate) held. The
//! purge mutex comes before the tree latches and the gate: it is waited
//! for only by a thread holding no tree latch, mtr or (engine) catalog
//! guard, and its holder makes only row-lock requests that never wait
//! (`LockWait::NoWait`), so a wait for it always ends. Its waiters are
//! `purge_all` (the engine's DDL purge, `Database::open` and
//! `Database::purge`) and the history readers `has_history`,
//! `history_len` and `history_pages`; `purge` only tries it. A waiter may
//! hold row locks: the holder never waits for one. So: purge mutex, then
//! row-lock requests, then tree latches, then the checkpoint gate and the
//! rest as above. The lock system's mutex may be taken
//! under a tree latch; while it is held nothing is acquired except the
//! transaction system's mutex (never the reverse), and it is held across
//! no wait other than its own condition-variable wait.
//!
//! - A frame is pinned (`pin_count += 1`) under the mutex, the mutex is
//!   released, and only then is the page latch acquired. The pool never
//!   blocks on a page latch while holding the mutex.
//! - The allowed nesting is "page latch, then mutex" (a latch holder fetching
//!   another page, a guard dropping, `flush_all`). The reverse never
//!   happens.
//! - **No I/O under the pool mutex**: no data-file read, write or sync and
//!   no WAL flush happens while it is held. The I/O wrappers check this in
//!   debug builds (`pool_mutex_held`). Instead each frame has an I/O state
//!   (`FrameState`: free, reading, ready, writing), changed under the mutex;
//!   only a ready frame is pinned, and a fetcher that finds its page reading
//!   or writing waits on `io_done` and looks it up again.
//! - A miss maps the page reading and pins it, then reads it with the mutex
//!   released. Two threads missing on the same page share the one read, and
//!   no thread can observe a frame before its bytes are loaded. A failed
//!   read unmaps the page and frees the frame; the waiters retry.
//! - Guards (and mtrs, at commit or rollback) release their page latch
//!   before unpinning, so a frame with `pin_count == 0` has no latch
//!   holder and nobody about to acquire it. Only such frames (and not in
//!   I/O) are eviction victims. A dirty victim is
//!   marked writing, so nobody can pin or reuse it; the evictor then copies
//!   it under its shared latch, flushes the log past its LSN and writes it,
//!   all without the mutex, and only then unmaps it. A fetcher of that page
//!   waits for the unmap and reads the page back from disk, which by then
//!   holds the newest bytes.
//! - `flush_all` pins each page, copies it under its shared latch while it
//!   marks it writing and clean, then writes it without the mutex. One write
//!   of a page is in flight at a time.
//! - When every frame is pinned, a fetch waits (on `io_done`, woken when a
//!   pin drop leaves a frame unpinned) for at most `FRAME_WAIT`, then fails
//!   with `PoolExhausted`: concurrent mtrs pin every page they latch until
//!   they commit, so a full pool usually empties a little soon.
//! - A frame I/O that panics (`IoRevert`) leaves no frame stuck: a read
//!   unmaps its page and frees the frame, a write-back leaves the frame
//!   ready and dirty, and `io_done` waiters are woken either way.
//!
//! # Lock poisoning
//!
//! Poisoned locks are recovered with `PoisonError::into_inner`. A page
//! latch is released by its guard on unwind, so a panic while holding an
//! exclusive guard leaves the page possibly half-modified; that is the
//! caller's bug and mirrors what an uncaught panic mid-update would do
//! anyway. The mutex critical sections
//! keep the metadata consistent at every point where they can fail with
//! `Err`, so recovery is preferred to turning one panic into panics (and
//! aborts in `Drop`) on every thread.
//!
//! # Caveats for callers
//!
//! Page latches are not reentrant: a thread holding a page's latch (through
//! a guard, or in its open mtr's memo, where it stays until the mtr commits
//! or rolls back) must not fetch that page again through the pool (debug
//! builds panic if it holds the page X; an S re-read waits forever,
//! silently, if an X request is queued), and must
//! not call `flush_all` (which takes every dirty frame's latch shared) while
//! holding any guard or open mtr. Inside an mtr, fetch through the mtr
//! (`Mtr::fetch_read`/`fetch_write`), which reuses the latch it holds.

use std::cell::Cell;
use std::collections::{HashMap, HashSet};
use std::ops::{Deref, DerefMut};
use std::path::Path;
use std::sync::atomic::AtomicUsize;
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError, RwLock, Weak};
use std::time::{Duration, Instant};

use crate::disk::{
    DiskManager, FORMAT_V4, FORMAT_VERSION, HDR_FREE_HEAD, HDR_NEXT_TXN, HDR_PAGE_COUNT, HDR_ROOT,
    HDR_TRX_SYS, HDR_VERSION, MAGIC, read_u32, read_u64,
};
use crate::error::{Error, Result};
use crate::io::{FileIo, OsFile};
use crate::latch::{Level, LevelHeld, PageLatch, PageS, latch_acquired, latch_released};
use crate::lock::LockSys;
use crate::mtr::Mtr;
use crate::page::{PAGE_SIZE, PAGE_USABLE, PageBuf, PageId, page_lsn, set_page_lsn};
use crate::recovery;
use crate::txn::{FlushPolicy, TxnSys};
use crate::undo;
use crate::wal::{Lsn, Record, Wal, log_path};

/// A frame: a page's bytes behind its page latch (see `crate::latch`).
pub(crate) type Frame = PageLatch;

/// Bookkeeping for one frame, protected by the `inner` mutex.
#[derive(Default)]
struct FrameMeta {
    page: Option<PageId>,
    pin_count: usize,
    dirty: bool,
    ref_bit: bool,
    /// Pins held by mtrs that changed the page and have not committed or
    /// rolled back yet: its newest changes are not in the log.
    mtr_pins: usize,
    state: FrameState,
}

/// A frame's I/O state (see the module docs). Only a `Ready` frame is
/// handed out; a fetcher that finds its page in another state waits on
/// `io_done`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum FrameState {
    /// Holds no page.
    #[default]
    Free,
    /// Mapped and pinned; its page is being read from disk.
    Reading,
    /// Mapped and loaded.
    Ready,
    /// Mapped; its page is being written to disk, by an eviction (then it
    /// is unmapped) or by `flush_all`.
    Writing,
}

struct Inner {
    page_table: HashMap<PageId, usize>,
    meta: Vec<FrameMeta>,
    hand: usize,
    /// Mirror of the header page's `page_count`.
    page_count: u64,
    /// Mirror of the header page's `root_pointer`.
    root_pointer: u64,
    /// Mirror of the header page's `trx_sys`.
    trx_sys: PageId,
    /// Threads in `claim_victim` waiting for a frame to become unpinned.
    frame_waiters: usize,
}

impl Inner {
    /// Drops one pin on `frame`. Returns whether that left the frame
    /// unpinned while a thread waits for a frame: the caller then wakes the
    /// waiters (`BufferPool::frame_freed`) once it has released the mutex.
    fn drop_pin(&mut self, frame: usize) -> bool {
        let m = &mut self.meta[frame];
        m.pin_count = m.pin_count.saturating_sub(1);
        m.pin_count == 0 && self.frame_waiters > 0
    }
}

/// `TreeLatch::height` before a descent has measured the tree.
pub(crate) const HEIGHT_UNKNOWN: usize = usize::MAX;

/// A tree's latch (`BufferPool::tree_latch`), dereferencing to its
/// `RwLock`, with what every handle on the tree shares besides it.
pub struct TreeLatch {
    latch: RwLock<()>,
    /// The tree's height as the last write found it (a pessimistic one
    /// stores it under the exclusive latch, root splits and collapses
    /// included): how many internal levels lie above its leaves (0: the
    /// root is a leaf), or `HEIGHT_UNKNOWN`. Only a hint: an optimistic write X-latches the
    /// page at this depth directly and corrects the hint if that page is
    /// not a leaf (see "Concurrency" in `crate::btree`).
    pub(crate) height: AtomicUsize,
    /// Debug builds: set once the tree took a secondary-index entry
    /// (`BTree::try_insert_entry`), so `BTree::delete`, which a secondary
    /// index must never get, can assert it is not one. The tree's kind is
    /// not stored anywhere (no format change for a check), so a tree that
    /// has taken no entry yet is not caught. The flag lives as long as this
    /// `TreeLatch`: it resets once the last `Arc` handle drops (the map
    /// holds only a `Weak`), and a tree whose meta page reuses a freed
    /// secondary index's inherits it if an `Arc` of the old one is still
    /// alive then (as the height hint does).
    #[cfg(debug_assertions)]
    pub(crate) secondary: std::sync::atomic::AtomicBool,
}

impl Deref for TreeLatch {
    type Target = RwLock<()>;

    fn deref(&self) -> &RwLock<()> {
        &self.latch
    }
}

/// How long `pin_page` waits for a frame when every frame is pinned before
/// it fails with `PoolExhausted`. Concurrent mtrs each pin every page they
/// latch until they commit, so a small pool can be briefly full of pins
/// that a commit is about to drop. The wait is bounded: a waiter holds its
/// own pins and latches, so waiters could otherwise wait for each other
/// forever; once the bound passes, the waiter fails and its mtr rolls back,
/// releasing what it holds. A wait reached inside `undo::history_push`
/// (the tail log's page not cached) holds the transaction-system page X
/// for up to this long, stalling every commit and first write meanwhile.
pub(crate) const FRAME_WAIT: Duration = Duration::from_millis(200);

/// The smallest number of frames a pool is given. An mtr pins every page it
/// changes until it commits: a worst-case B+tree insert pins about three
/// pages per level plus the meta, header and free-list pages.
pub const MIN_CAPACITY: usize = 32;

/// A fixed-capacity page cache over a `DiskManager`, logging to a `Wal`.
/// `Send + Sync`; share it as `Arc<BufferPool>`.
pub struct BufferPool {
    inner: Mutex<Inner>,
    /// Signalled, with the pool mutex, whenever a frame's read or write
    /// finishes (or fails).
    io_done: Condvar,
    /// The data file. A leaf lock, taken only for I/O.
    disk: Mutex<DiskManager>,
    frames: Vec<Frame>,
    wal: Arc<Wal>,
    /// Pages logged in full since the last checkpoint: their next change is
    /// logged as a `PageDiff`. Cleared by a checkpoint.
    pub(crate) imaged: Mutex<HashSet<PageId>>,
    /// How a commit makes its record durable (see `crate::txn`). A leaf
    /// lock.
    pub(crate) flush: Mutex<FlushPolicy>,
    /// The checkpoint gate: mtrs hold it shared, `checkpoint` exclusively.
    pub(crate) gate: RwLock<()>,
    /// The latch of each open tree, by meta page (a leaf lock).
    latches: Mutex<HashMap<PageId, Weak<TreeLatch>>>,
    /// Active transaction ids and read views (see `crate::txn`).
    pub(crate) txns: Mutex<TxnSys>,
    /// The row locks (see `crate::lock`).
    pub(crate) locks: LockSys,
    /// Lets one purge run at a time (see `crate::purge`): `purge` takes it
    /// with `try_lock`, `purge_all` waits for it. Taken before any tree
    /// latch, row-lock request or mtr (see the module docs).
    pub(crate) purge_lock: Mutex<()>,
    /// A commit checkpoints once the log is larger than this.
    checkpoint_bytes: u64,
    /// Page reads from the data file.
    #[cfg(test)]
    disk_reads: std::sync::atomic::AtomicU64,
    /// Threads waiting for a frame's I/O to finish.
    #[cfg(test)]
    io_waiters: std::sync::atomic::AtomicUsize,
    /// Batches `undo::free_log` tried again because a page was pinned.
    #[cfg(test)]
    pub(crate) free_retries: std::sync::atomic::AtomicU64,
    /// Overrides `FRAME_WAIT`, in milliseconds, if not zero.
    #[cfg(test)]
    frame_wait_ms: std::sync::atomic::AtomicU64,
    /// Runs before each page read or write of the data file; an `Err`
    /// fails the I/O.
    #[cfg(test)]
    io_hook: Mutex<Option<Arc<IoHook>>>,
}

/// A page I/O, as seen by the test hook.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Io {
    Read,
    Write,
}

#[cfg(test)]
type IoHook = dyn Fn(Io, PageId) -> Result<()> + Send + Sync;

thread_local! {
    /// Set while this thread holds a pool mutex (a `PoolGuard` is alive).
    static POOL_MUTEX_HELD: Cell<bool> = const { Cell::new(false) };
}

/// Whether the calling thread holds a buffer pool's mutex. The I/O
/// wrappers assert it is not: no disk or log I/O under the pool mutex.
pub(crate) fn pool_mutex_held() -> bool {
    POOL_MUTEX_HELD.get()
}

/// The pool mutex's guard. Every lock of `inner` goes through it, so it
/// keeps `POOL_MUTEX_HELD` up to date.
struct PoolGuard<'a> {
    /// `None` only inside `wait`.
    guard: Option<MutexGuard<'a, Inner>>,
}

impl<'a> PoolGuard<'a> {
    /// Locks `m`, recorded in the latch-order checker as `Level::Pool`.
    fn lock(m: &'a Mutex<Inner>) -> PoolGuard<'a> {
        latch_acquired(Level::Pool, "buffer pool mutex");
        PoolGuard::held(m.lock().unwrap_or_else(PoisonError::into_inner))
    }

    /// Wraps a guard just acquired (its checker entry already made).
    fn held(guard: MutexGuard<'a, Inner>) -> PoolGuard<'a> {
        POOL_MUTEX_HELD.set(true);
        PoolGuard { guard: Some(guard) }
    }

    /// Waits on `cv`, releasing the mutex meanwhile: for the checker too,
    /// the pool level is released during the wait and taken again after.
    fn wait(mut self, cv: &Condvar) -> PoolGuard<'a> {
        let guard = self.guard.take().expect("held");
        drop(self);
        let guard = cv.wait(guard).unwrap_or_else(PoisonError::into_inner);
        latch_acquired(Level::Pool, "buffer pool mutex");
        PoolGuard::held(guard)
    }

    /// `wait` for at most `dur`.
    fn wait_timeout(mut self, cv: &Condvar, dur: Duration) -> PoolGuard<'a> {
        let guard = self.guard.take().expect("held");
        drop(self);
        let (guard, _) = cv
            .wait_timeout(guard, dur)
            .unwrap_or_else(PoisonError::into_inner);
        latch_acquired(Level::Pool, "buffer pool mutex");
        PoolGuard::held(guard)
    }
}

impl Deref for PoolGuard<'_> {
    type Target = Inner;

    fn deref(&self) -> &Inner {
        self.guard.as_ref().expect("held")
    }
}

impl DerefMut for PoolGuard<'_> {
    fn deref_mut(&mut self) -> &mut Inner {
        self.guard.as_mut().expect("held")
    }
}

impl Drop for PoolGuard<'_> {
    fn drop(&mut self) {
        POOL_MUTEX_HELD.set(false);
        drop(self.guard.take());
        latch_released(Level::Pool);
    }
}

/// How a pool is opened.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct StorageOptions {
    /// Buffer pool frames (raised to `MIN_CAPACITY` if below).
    pub frames: usize,
    /// How `commit` makes its record durable.
    pub flush: FlushPolicy,
    /// A commit checkpoints once the log file is larger than this.
    pub checkpoint_bytes: u64,
}

impl Default for StorageOptions {
    fn default() -> StorageOptions {
        StorageOptions {
            frames: 1024,
            flush: FlushPolicy::Sync,
            checkpoint_bytes: 8 * 1024 * 1024,
        }
    }
}

impl BufferPool {
    /// Opens (creating if missing) the database at `path`, with its log at
    /// `log_path(path)`; see `open_with`.
    pub fn open(path: &Path, opts: StorageOptions) -> Result<Arc<BufferPool>> {
        // The data file's format is checked before the log file is created,
        // so a refused file leaves no stray `.wal` behind.
        let disk = DiskManager::new(Box::new(OsFile::open(path)?))?;
        BufferPool::open_disk(disk, Box::new(OsFile::open(log_path(path))?), opts)
    }

    /// Opens a database over the data file `data` and the log file `log`,
    /// recovering from a crash if needed. The open sequence:
    ///
    /// 1. Check the data file's magic and version only, v5 or v4 (an
    ///    empty file, or one whose header was never written, passes).
    /// 2. Open the log, writing a fresh header if it is empty. A missing
    ///    log means the last shutdown was clean.
    /// 3. Recovery's redo (`crate::recovery`): every complete mtr group is
    ///    replayed. Redo can rebuild the header page from its image.
    /// 4. Validate the header (`page_count`, `free_list_head`, `trx_sys`)
    ///    against the file, or bootstrap it in a logged mtr if it is still
    ///    all zeros (a brand-new database).
    /// 5. Recovery's rollback: every transaction still holding a slot in
    ///    the transaction-system page is rolled back from its undo log.
    ///    Then the in-memory transaction system starts past both the
    ///    header's `next_txn_id` and every transaction id committed in the
    ///    log, with the header's value as its persisted bound.
    /// 6. Upgrade a v4 header to v5 (a logged mtr), then checkpoint:
    ///    everything is on disk (the exact next id in the header) and the
    ///    log is empty.
    pub fn open_with(
        data: Box<dyn FileIo>,
        log: Box<dyn FileIo>,
        opts: StorageOptions,
    ) -> Result<Arc<BufferPool>> {
        BufferPool::open_disk(DiskManager::new(data)?, log, opts)
    }

    fn open_disk(
        disk: DiskManager,
        log: Box<dyn FileIo>,
        opts: StorageOptions,
    ) -> Result<Arc<BufferPool>> {
        let wal = Arc::new(Wal::open(log)?);
        let pool = Arc::new(BufferPool::build(disk, wal, &opts));
        let max_txn = recovery::recover(&pool)?;
        pool.finish_header(max_txn)?;
        recovery::rollback_active(&pool)?;
        pool.init_txn_sys(max_txn)?;
        pool.upgrade_format()?;
        pool.checkpoint()?;
        Ok(pool)
    }

    /// Open step 6's prelude: a v4 header gets version 5 in a logged mtr
    /// (as `set_root_pointer` writes the header), made durable by the
    /// checkpoint that follows. Nothing else differs between the formats.
    fn upgrade_format(&self) -> Result<()> {
        let version = read_u32(&self.fetch_read(PageId::HEADER)?[..], HDR_VERSION);
        if version == FORMAT_V4 {
            let mtr = self.mtr();
            mtr.fetch_write(PageId::HEADER)?[HDR_VERSION..HDR_VERSION + 4]
                .copy_from_slice(&FORMAT_VERSION.to_le_bytes());
            mtr.commit()?;
        }
        Ok(())
    }

    /// A pool with `opts.frames` frames over `disk`, logging to `wal`; no
    /// recovery or bootstrap.
    fn build(disk: DiskManager, wal: Arc<Wal>, opts: &StorageOptions) -> BufferPool {
        let capacity = opts.frames.max(MIN_CAPACITY);
        let frames = (0..capacity).map(|_| PageLatch::new()).collect();
        let meta = (0..capacity).map(|_| FrameMeta::default()).collect();
        let page_count = disk.initial_page_count();
        let root_pointer = disk.initial_root_pointer();
        let trx_sys = disk.initial_trx_sys();
        BufferPool {
            inner: Mutex::new(Inner {
                page_table: HashMap::new(),
                meta,
                hand: 0,
                page_count,
                root_pointer,
                trx_sys,
                frame_waiters: 0,
            }),
            io_done: Condvar::new(),
            disk: Mutex::new(disk),
            frames,
            wal,
            imaged: Mutex::new(HashSet::new()),
            flush: Mutex::new(opts.flush),
            gate: RwLock::new(()),
            latches: Mutex::new(HashMap::new()),
            txns: Mutex::new(TxnSys::default()),
            locks: LockSys::default(),
            purge_lock: Mutex::new(()),
            checkpoint_bytes: opts.checkpoint_bytes,
            #[cfg(test)]
            disk_reads: Default::default(),
            #[cfg(test)]
            io_waiters: Default::default(),
            #[cfg(test)]
            free_retries: Default::default(),
            #[cfg(test)]
            frame_wait_ms: Default::default(),
            #[cfg(test)]
            io_hook: Mutex::new(None),
        }
    }

    /// Open step 4: bootstraps an all-zero header page (its `next_txn_id`
    /// past `max_txn`), or validates it. A validated header's
    /// `next_txn_id` is left as it is: the transaction system starts past
    /// `max_txn` in memory (`init_txn_sys`).
    fn finish_header(&self, max_txn: u64) -> Result<()> {
        let (zero, magic, version, count, free, sys) = {
            let h = self.fetch_read(PageId::HEADER)?;
            (
                h[..PAGE_USABLE].iter().all(|&b| b == 0),
                h[0..8] == MAGIC,
                read_u32(&h[..], HDR_VERSION),
                read_u64(&h[..], HDR_PAGE_COUNT),
                read_u64(&h[..], HDR_FREE_HEAD),
                read_u64(&h[..], HDR_TRX_SYS),
            )
        };
        if zero {
            // Pages already in the file (a crash during an earlier bootstrap
            // can leave zero pages after the header) are counted, so the
            // length check of later opens holds; they stay unused (leaked).
            let len = self.lock_disk().len()?;
            let pages = len.div_ceil(PAGE_SIZE as u64).max(1);
            return self.bootstrap(max_txn + 1, pages);
        }
        if !magic || (version != FORMAT_VERSION && version != FORMAT_V4) {
            return Err(Error::Corrupt("bad header page after recovery".to_string()));
        }
        if count == 0 {
            return Err(Error::Corrupt("header page count is zero".to_string()));
        }
        if free >= count {
            return Err(Error::Corrupt(format!(
                "free list head {free} out of range (page count {count})"
            )));
        }
        if sys == 0 || sys >= count {
            return Err(Error::Corrupt(format!(
                "transaction-system page {sys} out of range (page count {count})"
            )));
        }
        let len = self.lock_disk().len()?;
        if len > count * PAGE_SIZE as u64 {
            return Err(Error::Corrupt(format!(
                "data file of {len} bytes is longer than its {count} pages"
            )));
        }
        Ok(())
    }

    /// Initialises the header page of a new database through a logged mtr
    /// (a `PageImage`, so a crash before the next checkpoint redoes it),
    /// counting `page_count` pages: the header plus any pages already in the
    /// file. The same mtr creates the transaction-system page.
    fn bootstrap(&self, next_txn: u64, page_count: u64) -> Result<()> {
        let mtr = self.mtr();
        {
            let mut h = mtr.fetch_write(PageId::HEADER)?;
            h[..PAGE_USABLE].fill(0);
            h[0..8].copy_from_slice(&MAGIC);
            h[HDR_VERSION..HDR_VERSION + 4].copy_from_slice(&FORMAT_VERSION.to_le_bytes());
            h[HDR_PAGE_COUNT..HDR_PAGE_COUNT + 8].copy_from_slice(&page_count.to_le_bytes());
            h[HDR_FREE_HEAD..HDR_FREE_HEAD + 8].copy_from_slice(&0u64.to_le_bytes());
            h[HDR_ROOT..HDR_ROOT + 8].copy_from_slice(&0u64.to_le_bytes());
            h[HDR_NEXT_TXN..HDR_NEXT_TXN + 8].copy_from_slice(&next_txn.max(1).to_le_bytes());
        }
        let sys = undo::create_trx_sys(&mtr)?;
        mtr.fetch_write(PageId::HEADER)?[HDR_TRX_SYS..HDR_TRX_SYS + 8]
            .copy_from_slice(&sys.0.to_le_bytes());
        mtr.commit()?;
        Ok(())
    }

    /// A sharp checkpoint: stores the transaction system's exact next id
    /// in the header, makes the log durable, writes and syncs every dirty
    /// page, then empties the log (its `base_lsn` becomes the end LSN) and
    /// clears the `imaged` set, so each page's next change is logged in
    /// full. It takes the checkpoint gate exclusively, so it waits for
    /// every mtr in progress and none starts until it is done. Open
    /// transactions don't matter: their undo is in pages, which the
    /// checkpoint writes like any other. The calling thread must hold no
    /// page guard or open mtr.
    pub fn checkpoint(&self) -> Result<()> {
        let _level = LevelHeld::acquire(Level::Gate, "checkpoint gate");
        let _gate = self.gate.write().unwrap_or_else(PoisonError::into_inner);
        if let Some(next) = self.next_txn_for_checkpoint() {
            self.store_next_txn(next)?;
        }
        self.wal.flush_to(self.wal.end_lsn())?;
        self.flush_all()?;
        if self.lock_inner().meta.iter().any(|m| m.dirty) {
            return Err(Error::Transaction(
                "cannot checkpoint while a mini-transaction is open".to_string(),
            ));
        }
        self.wal.reset()?;
        self.imaged
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clear();
        Ok(())
    }

    /// Writes `next` into the header's `next_txn_id` without logging, for
    /// `checkpoint` (under its exclusive gate, so no mtr holds the header).
    /// The header is dirtied and flushed with the rest; the log needs no
    /// record of it. A crash before the flush leaves the old value on disk,
    /// and the log it would have emptied, whose committed ids open steps
    /// past anyway. An mtr that changes the header after the checkpoint
    /// logs it in full (the `imaged` set is cleared), this value included.
    ///
    /// A crash after the header is flushed but before `wal.reset` leaves
    /// this value on disk together with the old log. If that log changed
    /// the header, its first header record is a full image (the first
    /// change after the previous checkpoint), which redo always replays,
    /// and every later header change follows it: the header goes back to
    /// the last logged `next_txn_id`. That is safe: an id the log can bring
    /// back (in a version, slot or history entry) had its first write
    /// logged after the header write covering it, so it is below that
    /// value or committed in the log, and open starts past both; the ids
    /// above it were handed out by no surviving write, so they are burned.
    /// If the log never changed the header, the flushed value stays.
    ///
    /// The unlogged write relies on `HDR_NEXT_TXN` (bytes 36..44) lying in
    /// the header's first 512-byte sector and on pages carrying no
    /// checksum: a torn header write keeps either the old or the new
    /// 8 bytes, both valid, and nothing rejects the page for the mix.
    fn store_next_txn(&self, next: u64) -> Result<()> {
        let frame = self.pin_page(PageId::HEADER, false)?;
        let mut pin = FramePin {
            pool: self,
            frame,
            id: PageId::HEADER,
            mark_dirty: false,
        };
        let mut g = self.frames[frame].exclusive();
        if read_u64(&g[..], HDR_NEXT_TXN) != next {
            g[HDR_NEXT_TXN..HDR_NEXT_TXN + 8].copy_from_slice(&next.to_le_bytes());
            pin.mark_dirty = true;
        }
        drop(g);
        drop(pin);
        Ok(())
    }

    /// Checkpoints if the log has grown past `checkpoint_bytes`. Run after
    /// each commit.
    pub(crate) fn maybe_checkpoint(&self) -> Result<()> {
        if self.wal.size() > self.checkpoint_bytes {
            self.checkpoint()?;
        }
        Ok(())
    }

    /// The number of row-lock entries, granted or waiting, held by every
    /// transaction of this pool (for tests).
    pub fn lock_count(&self) -> usize {
        self.locks.lock_count()
    }

    /// The latch of the tree with meta page `meta`: one per tree, shared
    /// by every handle on it while any is alive (see `crate::btree`).
    pub fn tree_latch(&self, meta: PageId) -> Arc<TreeLatch> {
        let mut map = self.latches.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(latch) = map.get(&meta).and_then(Weak::upgrade) {
            return latch;
        }
        map.retain(|_, w| w.strong_count() > 0);
        let latch = Arc::new(TreeLatch {
            latch: RwLock::new(()),
            height: AtomicUsize::new(HEIGHT_UNKNOWN),
            #[cfg(debug_assertions)]
            secondary: std::sync::atomic::AtomicBool::new(false),
        });
        map.insert(meta, Arc::downgrade(&latch));
        latch
    }

    /// The log this pool writes to.
    pub fn wal(&self) -> &Arc<Wal> {
        &self.wal
    }

    /// Starts a mini-transaction: the only way to change pages.
    pub fn mtr(&self) -> Mtr<'_> {
        Mtr::new(self)
    }

    /// Pins page `id` and returns a shared guard on its bytes.
    pub fn fetch_read(&self, id: PageId) -> Result<PageReadGuard<'_>> {
        let frame = self.pin_page(id, true)?;
        let pin = FramePin {
            pool: self,
            frame,
            id,
            mark_dirty: false,
        };
        let guard = self.frames[frame].shared();
        Ok(PageReadGuard { guard, pin })
    }

    /// Writes every dirty frame to disk (the log first, through each page's
    /// LSN), then syncs the data file. Pages with changes of an open mtr are
    /// skipped: their records are not in the log yet. No I/O happens under
    /// the pool mutex: each page is pinned, copied under its shared latch
    /// (before the mutex is taken), marked `Writing` (and clean) under the
    /// mutex while that latch is still held, then written without the
    /// mutex.
    pub fn flush_all(&self) -> Result<()> {
        let dirty: Vec<(usize, PageId)> = {
            let inner = self.lock_inner();
            inner
                .meta
                .iter()
                .enumerate()
                .filter_map(|(f, m)| {
                    m.page
                        .filter(|_| m.dirty && m.mtr_pins == 0)
                        .map(|p| (f, p))
                })
                .collect()
        };
        for (frame, id) in dirty {
            let mut inner = self.lock_inner();
            let pinned = loop {
                let m = &mut inner.meta[frame];
                if m.page != Some(id) || !m.dirty || m.mtr_pins > 0 {
                    break false; // evicted, changed or flushed meanwhile
                }
                if m.state == FrameState::Ready {
                    m.pin_count += 1;
                    break true;
                }
                // Another thread is writing it (evicting or flushing).
                inner = self.wait_io(inner);
            };
            drop(inner);
            if !pinned {
                continue;
            }
            let pin = FramePin {
                pool: self,
                frame,
                id,
                mark_dirty: false,
            };
            let (bytes, lsn) = {
                // Blocks (without the mutex) until no writer holds the frame.
                let buf = self.frames[frame].shared();
                // Copied before the pool mutex is taken (a 16 KiB copy does
                // not belong under it). The shared latch, held until the
                // frame is marked `Writing` below, keeps every writer out,
                // so the copy is the page as it is when marked clean; the
                // checks below re-validate the frame and drop the copy if
                // it no longer needs writing.
                let copy = (Box::new(*buf), page_lsn(&buf));
                let mut inner = self.lock_inner();
                let m = &mut inner.meta[frame];
                if m.mtr_pins > 0 || !m.dirty || m.state != FrameState::Ready {
                    // An mtr changed it before we latched it, or another
                    // thread flushed it meanwhile.
                    continue;
                }
                m.state = FrameState::Writing;
                // A writer that changes the page from now on re-marks it
                // dirty (`mtr_keep`, under its exclusive latch).
                m.dirty = false;
                copy
            };
            let revert = IoRevert {
                pool: self,
                frame,
                read: None,
            };
            let r = self.write_page(id, &bytes, lsn);
            std::mem::forget(revert);
            {
                let mut inner = self.lock_inner();
                let m = &mut inner.meta[frame];
                m.state = FrameState::Ready;
                if r.is_err() {
                    m.dirty = true;
                }
            }
            self.io_done.notify_all();
            drop(pin);
            r?;
        }
        self.lock_disk().sync()
    }

    /// Writes `bytes` (a copy of page `id`, whose LSN is `lsn`) to the data
    /// file, making the log durable past `lsn` first (the WAL rule). The
    /// caller holds no pool mutex, and has the frame marked `Writing`.
    fn write_page(&self, id: PageId, bytes: &PageBuf, lsn: Lsn) -> Result<()> {
        self.wal.flush_to(lsn.saturating_add(1))?;
        self.io_hook(Io::Write, id)?;
        self.lock_disk().write_page(id, bytes)
    }

    /// Closes the pool cleanly: checkpoints, reporting any error (dropping
    /// the pool only flushes pages, and can only ignore failures). After a
    /// successful close the log is empty, so the next open has nothing to
    /// redo. Every transaction should be committed or rolled back first:
    /// one still open keeps its slot, and the next open rolls it back.
    /// Other handles to the pool must not be in use.
    pub fn close(self: Arc<Self>) -> Result<()> {
        // On success, `Drop` then finds nothing dirty.
        self.checkpoint()
    }

    /// Total pages in the file, including the header page.
    pub fn page_count(&self) -> u64 {
        self.lock_inner().page_count
    }

    /// The pages on the free list, in list order, for page accounting in
    /// tests and tools: the list is read page by page, not atomically, so
    /// call it while no write runs. Fails with `Corrupt` if the list loops.
    pub fn free_pages(&self) -> Result<Vec<PageId>> {
        let mut out = Vec::new();
        let mut seen = std::collections::HashSet::new();
        let mut next = read_u64(&self.fetch_read(PageId::HEADER)?[..], HDR_FREE_HEAD);
        while next != 0 {
            if !seen.insert(next) {
                return Err(Error::Corrupt(format!(
                    "the free list loops at page {next}"
                )));
            }
            out.push(PageId(next));
            next = read_u64(&self.fetch_read(PageId(next))?[..], 0);
        }
        Ok(out)
    }

    /// The file format version this pool writes (opening an older file
    /// upgrades its header).
    pub fn format_version(&self) -> u32 {
        FORMAT_VERSION
    }

    /// The opaque root pointer stored in the file header (0 if never set).
    pub fn root_pointer(&self) -> u64 {
        self.lock_inner().root_pointer
    }

    /// The transaction-system page (see `crate::undo`).
    pub(crate) fn trx_sys(&self) -> PageId {
        self.lock_inner().trx_sys
    }

    /// Sets the header's root pointer in a one-step mtr.
    pub fn set_root_pointer(&self, v: u64) -> Result<()> {
        let mtr = self.mtr();
        mtr.set_root_pointer(v)?;
        mtr.commit()?;
        Ok(())
    }

    /// Recovery's redo entry: replays one complete mtr group without
    /// logging. `records` are the group's records in log order; `end` is the
    /// LSN of its `MtrEnd` (what `Mtr::commit` stamped into its pages).
    ///
    /// The decision is per (page, group), made at the page's first record
    /// in the group: either every record of the group for that page is
    /// applied in order (`PageImage` overwrites, `PageDiff` patches) and the
    /// page LSN is then set to `end`, or none is. They are applied if the
    /// page's LSN is below `end`, or if the group holds a `PageImage` of the
    /// page: an image is always replayed, because a torn data page can carry
    /// a newer LSN (its last sector) over older bytes. Lowering such a page's
    /// LSN to `end` is safe: every later group that changed the page follows
    /// in the log and is replayed after this one. Pages are not stamped until
    /// the group is fully applied. Replaying a group twice gives the same
    /// page. Records other than page records are ignored. Pages past
    /// `page_count` are allowed: the header change that grew the file may
    /// not be applied yet.
    pub(crate) fn redo_group(&self, records: &[(Lsn, Record)], end: Lsn) -> Result<()> {
        let page_of = |rec: &Record| match rec {
            Record::PageImage { page, .. } | Record::PageDiff { page, .. } => Some(*page),
            _ => None,
        };
        let imaged: Vec<PageId> = records
            .iter()
            .filter_map(|(_, r)| match r {
                Record::PageImage { page, .. } => Some(*page),
                _ => None,
            })
            .collect();
        let mut decided: Vec<(PageId, bool)> = Vec::new();
        let mut applied: Vec<PageId> = Vec::new();
        for (_, rec) in records {
            let Some(id) = page_of(rec) else {
                continue;
            };
            let frame = self.pin_page(id, false)?;
            let mut pin = FramePin {
                pool: self,
                frame,
                id,
                mark_dirty: false,
            };
            let mut g = self.frames[frame].exclusive();
            let apply = match decided.iter().find(|(p, _)| *p == id) {
                Some(&(_, a)) => a,
                None => {
                    let a = imaged.contains(&id) || page_lsn(&g) < end;
                    decided.push((id, a));
                    a
                }
            };
            if !apply {
                continue; // the page already holds this group
            }
            match rec {
                Record::PageImage { bytes, .. } => g[..PAGE_USABLE].copy_from_slice(&bytes[..]),
                Record::PageDiff { ranges, .. } => {
                    for (off, data) in ranges {
                        let off = *off as usize;
                        if off + data.len() > PAGE_USABLE {
                            return Err(Error::Corrupt(format!(
                                "log diff for page {id:?} overruns the page"
                            )));
                        }
                        g[off..off + data.len()].copy_from_slice(data);
                    }
                }
                _ => unreachable!("filtered above"),
            }
            if id == PageId::HEADER {
                self.refresh_header(&g);
            }
            pin.mark_dirty = true;
            drop(g);
            drop(pin);
            if !applied.contains(&id) {
                applied.push(id);
            }
        }
        for id in applied {
            let frame = self.pin_page(id, false)?;
            let pin = FramePin {
                pool: self,
                frame,
                id,
                mark_dirty: true,
            };
            let mut g = self.frames[frame].exclusive();
            set_page_lsn(&mut g, end);
            drop(g);
            drop(pin);
        }
        Ok(())
    }

    fn lock_inner(&self) -> PoolGuard<'_> {
        PoolGuard::lock(&self.inner)
    }

    fn lock_disk(&self) -> MutexGuard<'_, DiskManager> {
        self.disk.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Runs the test hook (if any) before a page I/O.
    #[cfg(test)]
    fn io_hook(&self, io: Io, id: PageId) -> Result<()> {
        if io == Io::Read {
            self.disk_reads
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        }
        let hook = self
            .io_hook
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone();
        hook.map_or(Ok(()), |h| h(io, id))
    }

    #[cfg(not(test))]
    fn io_hook(&self, _io: Io, _id: PageId) -> Result<()> {
        Ok(())
    }

    /// Installs (`Some`) or clears the hook run before each page I/O.
    #[cfg(test)]
    pub(crate) fn set_io_hook(&self, hook: Option<Arc<IoHook>>) {
        *self.io_hook.lock().unwrap_or_else(PoisonError::into_inner) = hook;
    }

    /// Page reads from the data file so far.
    #[cfg(test)]
    pub(crate) fn disk_reads(&self) -> u64 {
        self.disk_reads.load(std::sync::atomic::Ordering::Relaxed)
    }

    /// Threads now waiting for a frame's I/O to finish.
    #[cfg(test)]
    pub(crate) fn io_waiters(&self) -> usize {
        self.io_waiters.load(std::sync::atomic::Ordering::Relaxed)
    }

    pub(crate) fn frame(&self, f: usize) -> &Frame {
        &self.frames[f]
    }

    /// Updates the header mirror from header page bytes `buf`. Called with
    /// the header's page latch held (page latch, then mutex).
    pub(crate) fn refresh_header(&self, buf: &PageBuf) {
        let mut inner = self.lock_inner();
        inner.page_count = read_u64(buf, HDR_PAGE_COUNT);
        inner.root_pointer = read_u64(buf, HDR_ROOT);
        inner.trx_sys = PageId(read_u64(buf, HDR_TRX_SYS));
    }

    /// Pins on page `id`, or 0 if it is not cached.
    pub(crate) fn pin_count(&self, id: PageId) -> usize {
        let inner = self.lock_inner();
        inner
            .page_table
            .get(&id)
            .map_or(0, |&f| inner.meta[f].pin_count)
    }

    /// Drops one plain pin on `frame`.
    pub(crate) fn unpin(&self, frame: usize) {
        let mut inner = self.lock_inner();
        let freed = inner.drop_pin(frame);
        drop(inner);
        self.frame_freed(freed);
    }

    /// Wakes the threads waiting for a frame (`claim_victim`) if a pin
    /// drop `freed` one (see `Inner::drop_pin`). Called once the pool
    /// mutex is released.
    fn frame_freed(&self, freed: bool) {
        if freed {
            self.io_done.notify_all();
        }
    }

    /// An mtr changed the page in `frame` for the first time: marks it dirty
    /// and as holding changes whose records are not yet in the log
    /// (`mtr_pins`), so `flush_all` skips it. Called with the page's X latch
    /// held (in the mtr's memo), so `flush_all` cannot slip in between the
    /// change and this mark. The mtr's own pin, taken when it latched the
    /// page, is unchanged.
    pub(crate) fn mtr_keep(&self, frame: usize) {
        let mut inner = self.lock_inner();
        let m = &mut inner.meta[frame];
        m.dirty = true;
        m.mtr_pins += 1;
    }

    /// Drops the pins of an mtr's memo pages once it has released their
    /// latches (commit or rollback): one per page, and the `mtr_pins` mark
    /// of each page it changed. A page the mtr grew the file by that now
    /// lies past `page_count` (rolled back) is unmapped once unpinned.
    pub(crate) fn mtr_release(&self, pages: &[MtrPage]) {
        let mut lock = self.lock_inner();
        let inner = &mut *lock;
        let mut freed = false;
        for p in pages {
            freed |= inner.drop_pin(p.frame);
            let m = &mut inner.meta[p.frame];
            if p.changed {
                m.mtr_pins = m.mtr_pins.saturating_sub(1);
            }
            if p.grown && m.pin_count == 0 && m.page == Some(p.id) && p.id.0 >= inner.page_count {
                inner.page_table.remove(&p.id);
                inner.meta[p.frame] = FrameMeta::default();
            }
        }
        drop(lock);
        self.frame_freed(freed);
    }

    /// Testing aid: overwrites page `id`'s frame (trailer included) without
    /// logging, refreshing the header mirror if it is the header.
    #[cfg(test)]
    pub(crate) fn overwrite_page(&self, id: PageId, buf: &PageBuf) {
        let frame = self.pin_page(id, false).unwrap();
        let pin = FramePin {
            pool: self,
            frame,
            id,
            mark_dirty: true,
        };
        let mut g = self.frames[frame].exclusive();
        *g = *buf;
        if id == PageId::HEADER {
            self.refresh_header(&g);
        }
        drop(g);
        drop(pin);
    }

    /// Testing aid: whether page `id` is in a frame.
    #[cfg(test)]
    pub(crate) fn is_cached(&self, id: PageId) -> bool {
        self.lock_inner().page_table.contains_key(&id)
    }

    /// Pins page `id`, loading it into a frame if needed. Returns the frame.
    /// With `checked`, ids past `page_count` are refused.
    ///
    /// A miss maps the page `Reading` and pins it under the pool mutex,
    /// reads it with the mutex released, then marks it `Ready`. A fetcher
    /// that finds the page `Reading` or `Writing` waits on `io_done` and
    /// looks it up again: a page being evicted is unmapped once its write
    /// is done, and is then read back as a miss. A failed read unmaps the
    /// page and frees its frame; its waiters then retry (the first of them
    /// re-reads the page).
    pub(crate) fn pin_page(&self, id: PageId, checked: bool) -> Result<usize> {
        let mut inner = self.lock_inner();
        let f = loop {
            // A cached page is pinned before the bounds check. That leaves
            // a window: a page grown by an mtr that rolled back stays
            // mapped between its `unlock_x` and `mtr_release` (which then
            // unmaps it), so a thread naming that id could pin it there.
            // No legitimate caller can: nothing links to a grown page
            // until its mtr commits, so the id is only a guess.
            if let Some(&f) = inner.page_table.get(&id) {
                if inner.meta[f].state == FrameState::Ready {
                    let m = &mut inner.meta[f];
                    m.pin_count += 1;
                    m.ref_bit = true;
                    return Ok(f);
                }
                inner = self.wait_io(inner);
                continue;
            }
            // Reject bad ids before evicting anything for them.
            if checked && id != PageId::HEADER && id.0 >= inner.page_count {
                return Err(Error::PageOutOfBounds(id));
            }
            let (g, claimed) = self.claim_victim(inner);
            inner = g;
            let f = claimed?;
            // A write-back released the mutex: another thread may have
            // mapped `id` meanwhile. Then the free frame stays free.
            if !inner.page_table.contains_key(&id) {
                break f;
            }
        };
        inner.page_table.insert(id, f);
        inner.meta[f] = FrameMeta {
            page: Some(id),
            pin_count: 1,
            dirty: false,
            ref_bit: true,
            mtr_pins: 0,
            state: FrameState::Reading,
        };
        drop(inner);
        let revert = IoRevert {
            pool: self,
            frame: f,
            read: Some(id),
        };
        let read = {
            // Uncontended: nobody latches a frame that is not `Ready`. So it
            // is latched unchecked: the thread may hold any latch.
            let mut buf = self.frames[f].exclusive_unchecked();
            self.io_hook(Io::Read, id)
                .and_then(|()| self.lock_disk().read_page(id, &mut buf))
                .map(|()| {
                    (
                        read_u64(&buf[..], HDR_PAGE_COUNT),
                        read_u64(&buf[..], HDR_ROOT),
                    )
                })
        };
        std::mem::forget(revert);
        let mut inner = self.lock_inner();
        let r = match read {
            Ok((count, root)) => {
                if id == PageId::HEADER {
                    // Only reached when the header is not cached, so the
                    // disk copy is the newest one.
                    inner.page_count = count;
                    inner.root_pointer = root;
                }
                inner.meta[f].state = FrameState::Ready;
                Ok(f)
            }
            Err(e) => {
                inner.page_table.remove(&id);
                inner.meta[f] = FrameMeta::default();
                Err(e)
            }
        };
        drop(inner);
        self.io_done.notify_all();
        r
    }

    /// How long `claim_victim` waits for a frame (`FRAME_WAIT`, unless a
    /// test changed it).
    fn frame_wait(&self) -> Duration {
        #[cfg(test)]
        {
            let ms = self
                .frame_wait_ms
                .load(std::sync::atomic::Ordering::Relaxed);
            if ms != 0 {
                return Duration::from_millis(ms);
            }
        }
        FRAME_WAIT
    }

    /// Sets how long a fetch waits for a frame when all are pinned.
    #[cfg(test)]
    pub(crate) fn set_frame_wait(&self, d: Duration) {
        self.frame_wait_ms
            .store(d.as_millis() as u64, std::sync::atomic::Ordering::Relaxed);
    }

    /// Threads now waiting for a frame to become unpinned.
    #[cfg(test)]
    pub(crate) fn frame_waiters(&self) -> usize {
        self.lock_inner().frame_waiters
    }

    /// The frame holding page `id`, if it is cached.
    #[cfg(test)]
    pub(crate) fn frame_of(&self, id: PageId) -> Option<usize> {
        self.lock_inner().page_table.get(&id).copied()
    }

    /// Waits on `io_done` (the pool mutex released) until some frame's I/O
    /// finishes.
    fn wait_io<'s>(&'s self, inner: PoolGuard<'s>) -> PoolGuard<'s> {
        #[cfg(test)]
        self.io_waiters
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let inner = inner.wait(&self.io_done);
        #[cfg(test)]
        self.io_waiters
            .fetch_sub(1, std::sync::atomic::Ordering::Relaxed);
        inner
    }

    /// Runs the clock to find a frame to reuse and frees it (unmapped,
    /// `Free`, unpinned). A victim is unpinned and not in I/O; a dirty one
    /// is marked `Writing` and written back with the mutex released (log
    /// first), then unmapped. If every candidate is being written, waits for
    /// one. If every frame is pinned, waits for a pin to go, `FRAME_WAIT` at
    /// most, then fails with `PoolExhausted`. Takes and returns the pool
    /// mutex's guard, also on error.
    fn claim_victim<'s>(&'s self, mut inner: PoolGuard<'s>) -> (PoolGuard<'s>, Result<usize>) {
        let n = self.frames.len();
        let mut deadline = None;
        loop {
            let mut busy = false;
            let mut victim = None;
            // Two sweeps: the first clears ref bits, the second must then
            // find any frame that is free to take.
            for _ in 0..2 * n {
                let f = inner.hand;
                inner.hand = (f + 1) % n;
                let m = &mut inner.meta[f];
                if m.state == FrameState::Writing {
                    busy = true;
                    continue;
                }
                // A `Reading` frame is always pinned.
                if m.pin_count > 0 {
                    continue;
                }
                if m.ref_bit {
                    m.ref_bit = false;
                    continue;
                }
                victim = Some(f);
                break;
            }
            let Some(f) = victim else {
                if busy {
                    inner = self.wait_io(inner);
                    continue;
                }
                let deadline = *deadline.get_or_insert_with(|| Instant::now() + self.frame_wait());
                let left = deadline.saturating_duration_since(Instant::now());
                if left.is_zero() {
                    return (inner, Err(Error::PoolExhausted));
                }
                inner.frame_waiters += 1;
                inner = inner.wait_timeout(&self.io_done, left);
                inner.frame_waiters -= 1;
                continue;
            };
            let Some(old) = inner.meta[f].page else {
                return (inner, Ok(f)); // already free
            };
            if !inner.meta[f].dirty {
                inner.page_table.remove(&old);
                inner.meta[f] = FrameMeta::default();
                return (inner, Ok(f));
            }
            // Nobody can pin it now, so nobody latches or changes it: it is
            // latched unchecked (the thread may hold any latch).
            inner.meta[f].state = FrameState::Writing;
            drop(inner);
            let (bytes, lsn) = {
                let buf = self.frames[f].shared_unchecked();
                (Box::new(*buf), page_lsn(&buf))
            };
            let revert = IoRevert {
                pool: self,
                frame: f,
                read: None,
            };
            let r = self.write_page(old, &bytes, lsn);
            std::mem::forget(revert);
            let mut inner = self.lock_inner();
            let r = match r {
                Ok(()) => {
                    inner.page_table.remove(&old);
                    inner.meta[f] = FrameMeta::default();
                    Ok(f)
                }
                Err(e) => {
                    inner.meta[f].state = FrameState::Ready; // still dirty
                    Err(e)
                }
            };
            self.io_done.notify_all();
            return (inner, r);
        }
    }
}

impl Drop for BufferPool {
    fn drop(&mut self) {
        // Best effort. No guard or mtr can exist here (they borrow the
        // pool), so no frame latch is held. A frame I/O of another thread
        // can't be pending either, and one that panicked reverted its
        // frame's state (`IoRevert`), so no wait for `io_done` is left
        // hanging.
        let _ = self.flush_all();
    }
}

/// Reverts a frame's I/O state if its read or write-back unwinds (a panic
/// in the read, the test hook, the log flush or the write): a read unmaps
/// the page and frees the frame, a write-back makes the frame `Ready` and
/// dirty again. Then wakes the `io_done` waiters, so none waits forever.
/// The I/O path `mem::forget`s it once the I/O returned.
struct IoRevert<'a> {
    pool: &'a BufferPool,
    frame: usize,
    /// `Some(page)` for a read, `None` for a write-back.
    read: Option<PageId>,
}

impl Drop for IoRevert<'_> {
    fn drop(&mut self) {
        let mut lock = self.pool.lock_inner();
        let inner = &mut *lock;
        match self.read {
            Some(id) => {
                if inner.page_table.get(&id) == Some(&self.frame) {
                    inner.page_table.remove(&id);
                }
                inner.meta[self.frame] = FrameMeta::default();
            }
            None => {
                let m = &mut inner.meta[self.frame];
                m.state = FrameState::Ready;
                m.dirty = true;
            }
        }
        drop(lock);
        self.pool.io_done.notify_all();
    }
}

/// A page an mtr releases (`BufferPool::mtr_release`).
pub(crate) struct MtrPage {
    pub(crate) frame: usize,
    pub(crate) id: PageId,
    /// The mtr changed it (`mtr_keep` was called for it).
    pub(crate) changed: bool,
    /// The mtr grew the file by it.
    pub(crate) grown: bool,
}

/// Holds one pin on a frame; unpins on drop. Declared as the last field of
/// the guards so the page latch is released before the pin.
struct FramePin<'a> {
    pool: &'a BufferPool,
    frame: usize,
    id: PageId,
    mark_dirty: bool,
}

impl Drop for FramePin<'_> {
    fn drop(&mut self) {
        let mut inner = self.pool.lock_inner();
        let freed = inner.drop_pin(self.frame);
        if self.mark_dirty {
            inner.meta[self.frame].dirty = true;
        }
        drop(inner);
        self.pool.frame_freed(freed);
    }
}

/// Shared access to a pinned page. Dropping it unpins the page.
pub struct PageReadGuard<'a> {
    // Field order matters: `guard` drops (unlocks) before `pin` unpins.
    guard: PageS<'a>,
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::io::SimDisk;
    use crate::page::{PAGE_USABLE, page_lsn};
    use crate::test_util::{hold_pages, join_result, join_within, os_pool, sim_pool, tmp};
    use std::sync::{Arc, mpsc};
    use std::thread;
    use std::time::{Duration, Instant};

    /// Allocates `n` pages, one mtr each, page `i` filled with `i as u8`.
    fn fill_pages(pool: &BufferPool, n: usize) -> Vec<PageId> {
        (0..n)
            .map(|i| {
                let mtr = pool.mtr();
                let id = {
                    let mut g = mtr.new_page().unwrap();
                    g[..PAGE_USABLE].fill(i as u8);
                    g.page_id()
                };
                mtr.commit().unwrap();
                id
            })
            .collect()
    }

    fn usable(buf: &PageBuf) -> &[u8] {
        &buf[..PAGE_USABLE]
    }

    #[test]
    fn new_page_write_then_read() {
        let pool = sim_pool(&SimDisk::new(1), 4);
        let id = fill_pages(&pool, 8)[7];
        assert_eq!(
            usable(&pool.fetch_read(id).unwrap()),
            &[7u8; PAGE_USABLE][..]
        );
    }

    #[test]
    fn eviction_round_trips_through_disk() {
        let pool = sim_pool(&SimDisk::new(1), MIN_CAPACITY);
        let ids = fill_pages(&pool, 3 * MIN_CAPACITY);
        for (i, id) in ids.iter().enumerate() {
            let g = pool.fetch_read(*id).unwrap();
            assert_eq!(usable(&g), &[i as u8; PAGE_USABLE][..]);
        }
    }

    #[test]
    fn all_pinned_is_exhausted() {
        let pool = sim_pool(&SimDisk::new(1), MIN_CAPACITY);
        let ids = fill_pages(&pool, MIN_CAPACITY + 1);
        let held: Vec<_> = ids[..MIN_CAPACITY]
            .iter()
            .map(|&id| pool.fetch_read(id).unwrap())
            .collect();
        assert!(matches!(
            pool.fetch_read(ids[MIN_CAPACITY]),
            Err(Error::PoolExhausted)
        ));
        drop(held);
        assert!(pool.fetch_read(ids[MIN_CAPACITY]).is_ok());
    }

    #[test]
    fn capacity_is_clamped_to_minimum() {
        let pool = sim_pool(&SimDisk::new(1), 0);
        // A zero-frame pool would fail every fetch; the clamp gives it 32.
        let ids = fill_pages(&pool, MIN_CAPACITY + 1);
        let held: Vec<_> = ids[..MIN_CAPACITY]
            .iter()
            .map(|&id| pool.fetch_read(id).unwrap())
            .collect();
        assert!(matches!(
            pool.fetch_read(ids[MIN_CAPACITY]),
            Err(Error::PoolExhausted)
        ));
        drop(held);
    }

    #[test]
    fn mtr_pins_exhaust_pool_and_rollback_frees_them() {
        let pool = sim_pool(&SimDisk::new(1), MIN_CAPACITY);
        let mtr = pool.mtr();
        // The header plus 31 fresh pages pin every frame.
        for _ in 0..MIN_CAPACITY - 1 {
            mtr.new_page().unwrap()[0] = 1;
        }
        assert!(matches!(mtr.new_page(), Err(Error::PoolExhausted)));
        drop(mtr);
        // The header and the transaction-system page.
        assert_eq!(pool.page_count(), 2);
        assert_eq!(fill_pages(&pool, 1), vec![PageId(2)]);
    }

    #[test]
    fn close_flushes_dirty_pages() {
        let (_g, p) = tmp();
        let pool = os_pool(&p, MIN_CAPACITY);
        let id = fill_pages(&pool, 6)[5];
        let lsn = page_lsn(&pool.fetch_read(id).unwrap());
        pool.close().unwrap();
        let mut dm = DiskManager::open(&p).unwrap();
        let mut out = [0u8; PAGE_SIZE];
        dm.read_page(id, &mut out).unwrap();
        assert_eq!(usable(&out), &[5u8; PAGE_USABLE][..]);
        assert_eq!(page_lsn(&out), lsn);
    }

    #[test]
    fn drop_flushes_dirty_pages() {
        let (_g, p) = tmp();
        let id = {
            let pool = os_pool(&p, MIN_CAPACITY);
            fill_pages(&pool, 10)[9]
        };
        let mut dm = DiskManager::open(&p).unwrap();
        let mut out = [0u8; PAGE_SIZE];
        dm.read_page(id, &mut out).unwrap();
        assert_eq!(usable(&out), &[9u8; PAGE_USABLE][..]);
    }

    #[test]
    fn header_survives_reopen() {
        let (_g, p) = tmp();
        {
            let pool = os_pool(&p, MIN_CAPACITY);
            fill_pages(&pool, 3);
            pool.set_root_pointer(42).unwrap();
            pool.close().unwrap();
        }
        let pool = os_pool(&p, MIN_CAPACITY);
        // The header, the transaction-system page and three pages.
        assert_eq!(pool.page_count(), 5);
        assert_eq!(pool.root_pointer(), 42);
        let g = pool.fetch_read(PageId(4)).unwrap();
        assert_eq!(usable(&g), &[2u8; PAGE_USABLE][..]);
    }

    #[test]
    fn v4_file_upgraded_to_v5() {
        use std::io::{Read, Seek, SeekFrom, Write};
        let file_version = |p: &Path| {
            let mut b = [0u8; 4];
            let mut f = std::fs::File::open(p).unwrap();
            f.seek(SeekFrom::Start(HDR_VERSION as u64)).unwrap();
            f.read_exact(&mut b).unwrap();
            u32::from_le_bytes(b)
        };
        let patch_version = |p: &Path, v: u32| {
            let mut f = std::fs::OpenOptions::new().write(true).open(p).unwrap();
            f.seek(SeekFrom::Start(HDR_VERSION as u64)).unwrap();
            f.write_all(&v.to_le_bytes()).unwrap();
            f.sync_all().unwrap();
        };
        let pool_version = |pool: &BufferPool| {
            read_u32(&pool.fetch_read(PageId::HEADER).unwrap()[..], HDR_VERSION)
        };
        let (_g, p) = tmp();
        {
            let pool = os_pool(&p, MIN_CAPACITY);
            fill_pages(&pool, 3);
            pool.set_root_pointer(42).unwrap();
            pool.close().unwrap();
        }
        assert_eq!(file_version(&p), 5);
        patch_version(&p, 4);
        for _ in 0..2 {
            let pool = os_pool(&p, MIN_CAPACITY);
            assert_eq!(pool_version(&pool), 5);
            // Upgraded on disk at open, not only in the cached header.
            assert_eq!(file_version(&p), 5);
            assert_eq!(pool.root_pointer(), 42);
            assert_eq!(pool.page_count(), 5);
            let g = pool.fetch_read(PageId(4)).unwrap();
            assert_eq!(usable(&g), &[2u8; PAGE_USABLE][..]);
            drop(g);
            pool.close().unwrap();
        }
        patch_version(&p, 3);
        let err = BufferPool::open(&p, StorageOptions::default())
            .err()
            .expect("v3 refused");
        assert!(matches!(err, Error::OldFormat(3)));
    }

    #[test]
    fn fetch_out_of_bounds() {
        let pool = sim_pool(&SimDisk::new(1), MIN_CAPACITY);
        fill_pages(&pool, 2);
        assert!(matches!(
            pool.fetch_read(PageId(4)),
            Err(Error::PageOutOfBounds(PageId(4)))
        ));
        assert!(pool.fetch_read(PageId::HEADER).is_ok());
    }

    #[test]
    fn concurrent_readers() {
        let pool = sim_pool(&SimDisk::new(1), MIN_CAPACITY);
        let ids = Arc::new(fill_pages(&pool, 2 * MIN_CAPACITY));
        let handles: Vec<_> = (0..4usize)
            .map(|t| {
                let pool = Arc::clone(&pool);
                let ids = Arc::clone(&ids);
                thread::spawn(move || {
                    for n in 0..1000usize {
                        let k = (t * 3 + n * 7) % ids.len();
                        let g = pool.fetch_read(ids[k]).unwrap();
                        assert_eq!(g.page_id(), ids[k]);
                        assert!(g[..PAGE_USABLE].iter().all(|&b| b == k as u8));
                    }
                })
            })
            .collect();
        for h in handles {
            join_within(h);
        }
    }

    /// One writer committing mtrs while readers scan: the lock order (frame
    /// lock, then pool mutex, then WAL) must not deadlock.
    #[test]
    fn writer_with_concurrent_readers() {
        let pool = sim_pool(&SimDisk::new(1), MIN_CAPACITY);
        let ids = Arc::new(fill_pages(&pool, 2 * MIN_CAPACITY));
        let readers: Vec<_> = (0..3usize)
            .map(|t| {
                let pool = Arc::clone(&pool);
                let ids = Arc::clone(&ids);
                thread::spawn(move || {
                    for n in 0..500usize {
                        let k = (t + n * 5) % ids.len();
                        let g = pool.fetch_read(ids[k]).unwrap();
                        assert_eq!(g[PAGE_USABLE - 1], k as u8);
                    }
                })
            })
            .collect();
        for n in 0..300usize {
            let mtr = pool.mtr();
            let k = (n * 11) % ids.len();
            mtr.fetch_write(ids[k]).unwrap()[0] = n as u8;
            mtr.commit().unwrap();
        }
        for h in readers {
            join_within(h);
        }
        pool.flush_all().unwrap();
    }

    /// What the I/O hook does to the I/Os it watches.
    #[derive(Clone, Copy, PartialEq, Eq)]
    enum Then {
        /// Lets every one succeed.
        Succeed,
        /// Fails every one with an `Error::Io`.
        Fail,
        /// Panics in the first one, once released; later ones succeed.
        Panic,
    }

    /// A hook that, on the first `io` of page `id`, reports `entered` and
    /// then blocks until `release` (or a guard timeout); `then` says how
    /// such I/Os end.
    fn blocking_hook(
        io: Io,
        id: PageId,
        then: Then,
    ) -> (Arc<IoHook>, mpsc::Receiver<()>, mpsc::Sender<()>) {
        let (entered_tx, entered_rx) = mpsc::channel::<()>();
        let (release_tx, release_rx) = mpsc::channel::<()>();
        let entered_tx = Mutex::new(Some(entered_tx));
        let release_rx = Mutex::new(release_rx);
        let hook = move |op: Io, page: PageId| {
            if op != io || page != id {
                return Ok(());
            }
            let first = entered_tx.lock().unwrap().take();
            if let Some(tx) = &first {
                tx.send(()).unwrap();
                let _ = release_rx
                    .lock()
                    .unwrap()
                    .recv_timeout(Duration::from_secs(10));
            }
            match then {
                Then::Fail => Err(Error::Io(std::io::Error::other("injected I/O failure"))),
                Then::Panic if first.is_some() => panic!("injected I/O panic"),
                _ => Ok(()),
            }
        };
        (Arc::new(hook), entered_rx, release_tx)
    }

    /// Waits until `n` threads wait for a frame's I/O (a guard deadline,
    /// never the assertion).
    fn wait_for_io_waiters(pool: &BufferPool, n: usize) {
        let deadline = Instant::now() + Duration::from_secs(10);
        while pool.io_waiters() < n {
            assert!(Instant::now() < deadline, "the fetchers wait for the I/O");
            thread::sleep(Duration::from_millis(1));
        }
    }

    /// Eight threads missing on the same cold page share one disk read:
    /// the read is held until the seven others wait for it.
    #[test]
    fn concurrent_misses_read_once() {
        let pool = sim_pool(&SimDisk::new(1), MIN_CAPACITY);
        let ids = fill_pages(&pool, 2 * MIN_CAPACITY);
        let p = ids[1];
        assert!(!pool.is_cached(p));
        let (hook, entered, release) = blocking_hook(Io::Read, p, Then::Succeed);
        pool.set_io_hook(Some(hook));
        let before = pool.disk_reads();
        let handles: Vec<_> = (0..8)
            .map(|_| {
                let pool = Arc::clone(&pool);
                thread::spawn(move || {
                    let g = pool.fetch_read(p).unwrap();
                    g[..PAGE_USABLE].iter().all(|&b| b == 1)
                })
            })
            .collect();
        entered
            .recv_timeout(Duration::from_secs(10))
            .expect("the read started");
        wait_for_io_waiters(&pool, 7);
        release.send(()).unwrap();
        for h in handles {
            assert!(join_within(h), "every fetcher sees the page's bytes");
        }
        assert_eq!(pool.disk_reads() - before, 1);
        pool.set_io_hook(None);
    }

    /// A read that fails while others wait for it: every waiter gets an
    /// error, the page is unmapped, and its frame is free again. Only one
    /// frame is unpinned, so the later successful fetch proves the frame
    /// was given back each time.
    #[test]
    fn failed_read_wakes_all_waiters() {
        let pool = sim_pool(&SimDisk::new(1), MIN_CAPACITY);
        let ids = fill_pages(&pool, 2 * MIN_CAPACITY);
        let p = ids[1];
        let held: Vec<_> = ids[MIN_CAPACITY..2 * MIN_CAPACITY - 1]
            .iter()
            .map(|&id| pool.fetch_read(id).unwrap())
            .collect();
        assert!(!pool.is_cached(p));
        let (hook, entered, release) = blocking_hook(Io::Read, p, Then::Fail);
        pool.set_io_hook(Some(hook));
        let fetch = || {
            let pool = Arc::clone(&pool);
            thread::spawn(move || pool.fetch_read(p).err())
        };
        let issuer = fetch();
        entered
            .recv_timeout(Duration::from_secs(10))
            .expect("the read started");
        let waiters: Vec<_> = (0..4).map(|_| fetch()).collect();
        wait_for_io_waiters(&pool, 4);
        release.send(()).unwrap();
        let e = join_within(issuer);
        assert!(
            matches!(e, Some(Error::Io(_))),
            "the issuer gets the error: {e:?}"
        );
        for h in waiters {
            // Each waiter retries, re-reads the page and hits the hook's
            // failure itself.
            let e = join_within(h);
            assert!(
                matches!(e, Some(Error::Io(_))),
                "a waiter gets an I/O error: {e:?}"
            );
        }
        assert!(!pool.is_cached(p), "a failed read leaves no mapping");
        pool.set_io_hook(None);
        let g = pool.fetch_read(p).unwrap();
        assert!(g[..PAGE_USABLE].iter().all(|&b| b == 1));
        drop(g);
        drop(held);
    }

    /// While an eviction writes page A, another thread's hit on a cached
    /// page returns: the write does not hold the pool mutex.
    #[test]
    fn eviction_write_does_not_block_other_hits() {
        let pool = sim_pool(&SimDisk::new(1), MIN_CAPACITY);
        let ids = fill_pages(&pool, 40);
        let (a, b, c) = (ids[0], ids[1], ids[39]);
        // 31 frames pinned (by another thread: this one opens an mtr
        // next): the one left over is A's, once A is dirty.
        let held = hold_pages(&pool, &ids[1..MIN_CAPACITY]);
        let mtr = pool.mtr();
        mtr.fetch_write(a).unwrap()[0] = 0xEE;
        mtr.commit().unwrap();
        assert!(!pool.is_cached(c));
        let (hook, entered, release) = blocking_hook(Io::Write, a, Then::Succeed);
        pool.set_io_hook(Some(hook));
        let evictor = {
            let pool = Arc::clone(&pool);
            thread::spawn(move || pool.fetch_read(c).map(|g| g[0]).ok())
        };
        entered
            .recv_timeout(Duration::from_secs(10))
            .expect("the eviction reached its write");
        let hit = {
            let pool = Arc::clone(&pool);
            thread::spawn(move || pool.fetch_read(b).map(|g| g.page_id()).ok())
        };
        assert_eq!(join_within(hit), Some(b));
        release.send(()).unwrap();
        assert_eq!(join_within(evictor), Some(39));
        drop(held);
        pool.set_io_hook(None);
        assert_eq!(pool.fetch_read(a).unwrap()[0], 0xEE, "A's write survived");
    }

    /// A fetch of page A while A's eviction write is in flight waits for
    /// the write, then reads A back from disk exactly once and sees its
    /// newest bytes.
    #[test]
    fn fetch_waits_for_eviction_write_then_reads_back() {
        let pool = sim_pool(&SimDisk::new(1), MIN_CAPACITY);
        let ids = fill_pages(&pool, 40);
        let (a, c) = (ids[0], ids[39]);
        // 31 frames pinned (by other threads: this one opens an mtr next):
        // the one left over is A's, once A is dirty.
        let held = hold_pages(&pool, &ids[2..MIN_CAPACITY]);
        let one_more = hold_pages(&pool, &ids[1..2]);
        let mtr = pool.mtr();
        mtr.fetch_write(a).unwrap()[0] = 0xEE;
        mtr.commit().unwrap();
        assert!(!pool.is_cached(c));
        let (block, entered, release) = blocking_hook(Io::Write, a, Then::Succeed);
        let reads_of_a = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let hook = {
            let reads_of_a = Arc::clone(&reads_of_a);
            move |io: Io, page: PageId| {
                if io == Io::Read && page == a {
                    reads_of_a.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                }
                block(io, page)
            }
        };
        pool.set_io_hook(Some(Arc::new(hook)));
        let before = pool.disk_reads();
        let evictor = {
            let pool = Arc::clone(&pool);
            thread::spawn(move || pool.fetch_read(c).map(|g| g[0]).ok())
        };
        entered
            .recv_timeout(Duration::from_secs(10))
            .expect("the eviction reached its write");
        // A frame for reading A back once the eviction is done (the
        // evictor then holds A's old frame with C).
        drop(one_more);
        let fetcher = {
            let pool = Arc::clone(&pool);
            thread::spawn(move || pool.fetch_read(a).map(|g| g[0]).ok())
        };
        wait_for_io_waiters(&pool, 1);
        release.send(()).unwrap();
        assert_eq!(join_within(evictor), Some(39));
        assert_eq!(join_within(fetcher), Some(0xEE), "A's newest bytes");
        assert_eq!(
            reads_of_a.load(std::sync::atomic::Ordering::SeqCst),
            1,
            "A is read back from disk exactly once"
        );
        assert_eq!(
            pool.disk_reads() - before,
            2,
            "the only reads are C (the evictor's) and A (the fetcher's)"
        );
        pool.set_io_hook(None);
        drop(held);
    }

    /// A read that panics (here in the test hook) frees its frame and
    /// wakes its waiters: a waiter retries and reads the page itself,
    /// instead of waiting forever on a frame stuck `Reading`. Only one
    /// frame is unpinned, so the waiter's read proves the frame was freed.
    #[test]
    fn panicking_read_frees_frame_and_wakes_waiters() {
        let pool = sim_pool(&SimDisk::new(1), MIN_CAPACITY);
        let ids = fill_pages(&pool, 2 * MIN_CAPACITY);
        let p = ids[1];
        let held: Vec<_> = ids[MIN_CAPACITY..2 * MIN_CAPACITY - 1]
            .iter()
            .map(|&id| pool.fetch_read(id).unwrap())
            .collect();
        assert!(!pool.is_cached(p));
        let (hook, entered, release) = blocking_hook(Io::Read, p, Then::Panic);
        pool.set_io_hook(Some(hook));
        let fetch = || {
            let pool = Arc::clone(&pool);
            thread::spawn(move || {
                let g = pool.fetch_read(p).unwrap();
                g[..PAGE_USABLE].iter().all(|&b| b == 1)
            })
        };
        let issuer = fetch();
        entered
            .recv_timeout(Duration::from_secs(10))
            .expect("the read started");
        let waiter = fetch();
        wait_for_io_waiters(&pool, 1);
        release.send(()).unwrap();
        assert!(join_result(issuer).is_err(), "the issuer's read panicked");
        assert!(join_within(waiter), "the waiter reads the page itself");
        pool.set_io_hook(None);
        drop(held);
        // Nothing is left pinned or stuck: a flush (and the pool's drop)
        // completes.
        pool.flush_all().unwrap();
    }

    /// A write-back that panics leaves its frame `Ready` and dirty: a
    /// later flush writes it, instead of waiting forever on a frame stuck
    /// `Writing`.
    #[test]
    fn panicking_write_back_keeps_page_dirty() {
        let disk = SimDisk::new(1);
        let pool = sim_pool(&disk, MIN_CAPACITY);
        let a = fill_pages(&pool, 1)[0];
        pool.flush_all().unwrap();
        let mtr = pool.mtr();
        mtr.fetch_write(a).unwrap()[0] = 0xAB;
        mtr.commit().unwrap();
        let (hook, entered, release) = blocking_hook(Io::Write, a, Then::Panic);
        pool.set_io_hook(Some(hook));
        let flusher = {
            let pool = Arc::clone(&pool);
            thread::spawn(move || pool.flush_all())
        };
        entered
            .recv_timeout(Duration::from_secs(10))
            .expect("the write started");
        release.send(()).unwrap();
        assert!(join_result(flusher).is_err(), "the write panicked");
        let meta = |pool: &BufferPool| {
            let inner = pool.lock_inner();
            let m = &inner.meta[inner.page_table[&a]];
            (m.state, m.dirty, m.pin_count)
        };
        assert_eq!(
            meta(&pool),
            (FrameState::Ready, true, 0),
            "reverted, still dirty"
        );
        pool.set_io_hook(None);
        pool.flush_all().unwrap();
        assert_eq!(
            meta(&pool),
            (FrameState::Ready, false, 0),
            "written by the next flush"
        );
        let mut dm = DiskManager::new(Box::new(disk.file("data"))).unwrap();
        let mut out = [0u8; PAGE_SIZE];
        dm.read_page(a, &mut out).unwrap();
        assert_eq!(out[0], 0xAB);
    }

    /// Four threads update their own counter pages (more pages than frames)
    /// through mtrs: no update is lost to eviction, also after `flush_all`
    /// and a reopen.
    #[test]
    fn no_lost_write_under_eviction_pressure() {
        const PER_THREAD: usize = 16;
        const ROUNDS: u64 = 20;
        let disk = SimDisk::new(7);
        let pool = sim_pool(&disk, MIN_CAPACITY);
        let ids = Arc::new(fill_pages(&pool, 4 * PER_THREAD));
        let handles: Vec<_> = (0..4)
            .map(|t| {
                let (pool, ids) = (Arc::clone(&pool), Arc::clone(&ids));
                thread::spawn(move || {
                    for round in 1..=ROUNDS {
                        for &id in &ids[t * PER_THREAD..(t + 1) * PER_THREAD] {
                            let mtr = pool.mtr();
                            mtr.fetch_write(id).unwrap()[..8].copy_from_slice(&round.to_le_bytes());
                            mtr.commit().unwrap();
                        }
                    }
                })
            })
            .collect();
        for h in handles {
            join_within(h);
        }
        let check = |pool: &BufferPool| {
            for (i, &id) in ids.iter().enumerate() {
                let g = pool.fetch_read(id).unwrap();
                assert_eq!(read_u64(&g[..], 0), ROUNDS, "page {id:?}");
                assert!(g[8..PAGE_USABLE].iter().all(|&b| b == i as u8));
            }
        };
        check(&pool);
        pool.flush_all().unwrap();
        check(&pool);
        pool.close().unwrap();
        check(&sim_pool(&disk, MIN_CAPACITY));
    }

    /// Disk I/O with the pool mutex held trips the debug assertion.
    #[cfg(debug_assertions)]
    #[test]
    #[should_panic(expected = "pool mutex")]
    fn io_under_pool_mutex_panics_in_debug() {
        let pool = sim_pool(&SimDisk::new(1), MIN_CAPACITY);
        let _inner = pool.lock_inner();
        let mut buf = [0u8; PAGE_SIZE];
        let _ = pool.lock_disk().read_page(PageId::HEADER, &mut buf);
    }
}
