//! Buffer pool: a fixed set of in-memory frames caching disk pages, with
//! clock (second-chance) eviction.
//!
//! Every page change goes through a mini-transaction (`mtr()`, see
//! `crate::mtr`): the pool itself only offers read access. The header page
//! (page 0: magic, version, `page_count`, `free_list_head`, `root_pointer`,
//! `next_txn_id`, `trx_sys`) is cached like any other page and changed only
//! through mtrs. The pool mirrors `page_count`, `root_pointer` and `trx_sys`
//! under its mutex, refreshed whenever the header's bytes change, so bounds
//! checks never need the header's frame lock.
//!
//! # WAL rule
//!
//! Before a dirty page is written to the data file (eviction, `flush_all`),
//! the log is made durable past the page's LSN. A page with changes whose
//! records are not yet appended is pinned by its mtr, so eviction never sees
//! it, and `flush_all` skips it.
//!
//! # Locking protocol
//!
//! Locks: the `inner` mutex (page table, frame metadata, clock hand,
//! `DiskManager`, header mirror), one `RwLock` per frame holding the page
//! bytes, the WAL's own mutex, and the `imaged` set's and flush policy's
//! mutexes (leaves: nothing is acquired while holding them). The order is
//! frame lock, then pool mutex, then WAL mutex; the WAL never takes a pool
//! or frame lock. Before all of them comes the checkpoint gate (an
//! `RwLock<()>`): every mtr holds it shared for its life, and `checkpoint`
//! takes it exclusively, so a checkpoint never runs with an mtr in
//! progress. Before the gate comes the mtr mutex (`mtr_lock`): every mtr
//! holds it for its life, so mtrs run one at a time, pool-wide, and a
//! thread never opens an mtr while it has one open (it would wait for
//! itself; debug builds panic instead). Before the mtr mutex come the tree
//! latches (`tree_latch`, one
//! `RwLock<()>` per tree: B+tree reads hold it shared, writes and rollback
//! steps exclusively). The latch registry's mutex and the transaction
//! system's (`crate::txn::TxnSys`) are leaves. Row-lock waits
//! (`crate::lock`) come before everything: they happen with no tree latch
//! and no mtr (checkpoint gate) held. The purge mutex (`purge_lock`) comes
//! before the tree latches and the mtr mutex: it is waited for only by a
//! thread holding no tree latch, mtr or (engine) catalog guard, and its
//! holder makes only row-lock requests that never wait
//! (`LockWait::NoWait`), so a wait for it always ends. Its waiters are
//! `purge_all` (the engine's DDL purge, `Database::open` and
//! `Database::purge`) and the history readers `has_history`,
//! `history_len` and `history_pages`; `purge` only tries it. A waiter may
//! hold row locks: the holder never waits for one. So: purge mutex, then
//! row-lock requests, then tree latches, then the mtr mutex and the rest
//! as above. The lock system's mutex may be taken
//! under a tree latch; while it is held nothing is acquired except the
//! transaction system's mutex (never the reverse), and it is held across
//! no wait other than its own condition-variable wait.
//!
//! - A frame is pinned (`pin_count += 1`) under the mutex, the mutex is
//!   released, and only then is the frame lock acquired. The pool never
//!   blocks on a frame lock while holding the mutex.
//! - The allowed nesting is "frame lock, then mutex" (a guard holder fetching
//!   another page, a guard dropping, `flush_all`). The reverse is only ever
//!   done with `try_write`, which cannot block.
//! - Eviction calls `wal.flush_to` (a log fsync) under the pool mutex.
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
//! a read lock on every dirty frame) while holding any guard or open mtr.

use std::collections::{HashMap, HashSet};
use std::ops::Deref;
use std::path::Path;
use std::sync::{
    Arc, Mutex, MutexGuard, PoisonError, RwLock, RwLockReadGuard, RwLockWriteGuard, TryLockError,
    Weak,
};

use crate::disk::{
    DiskManager, FORMAT_VERSION, HDR_FREE_HEAD, HDR_NEXT_TXN, HDR_PAGE_COUNT, HDR_ROOT,
    HDR_TRX_SYS, HDR_VERSION, MAGIC, read_u32, read_u64,
};
use crate::error::{Error, Result};
use crate::io::{FileIo, OsFile};
use crate::lock::LockSys;
use crate::mtr::Mtr;
use crate::page::{PAGE_SIZE, PAGE_USABLE, PageBuf, PageId, page_lsn, set_page_lsn};
use crate::recovery;
use crate::txn::{FlushPolicy, TxnSys};
use crate::undo;
use crate::wal::{Lsn, Record, Wal, log_path};

pub(crate) type Frame = RwLock<Box<PageBuf>>;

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
}

struct Inner {
    page_table: HashMap<PageId, usize>,
    meta: Vec<FrameMeta>,
    hand: usize,
    disk: DiskManager,
    /// Mirror of the header page's `page_count`.
    page_count: u64,
    /// Mirror of the header page's `root_pointer`.
    root_pointer: u64,
    /// Mirror of the header page's `trx_sys`.
    trx_sys: PageId,
}

/// The smallest number of frames a pool is given. An mtr pins every page it
/// changes until it commits: a worst-case B+tree insert pins about three
/// pages per level plus the meta, header and free-list pages.
pub const MIN_CAPACITY: usize = 32;

/// A fixed-capacity page cache over a `DiskManager`, logging to a `Wal`.
/// `Send + Sync`; share it as `Arc<BufferPool>`.
pub struct BufferPool {
    inner: Mutex<Inner>,
    frames: Vec<Frame>,
    wal: Arc<Wal>,
    /// Pages logged in full since the last checkpoint: their next change is
    /// logged as a `PageDiff`. Cleared by a checkpoint.
    pub(crate) imaged: Mutex<HashSet<PageId>>,
    /// How a commit makes its record durable (see `crate::txn`). A leaf
    /// lock.
    pub(crate) flush: Mutex<FlushPolicy>,
    /// Serializes mtrs: each holds it from creation until it commits or
    /// drops, before the checkpoint gate (see the module docs).
    pub(crate) mtr_lock: Mutex<()>,
    /// The checkpoint gate: mtrs hold it shared, `checkpoint` exclusively.
    pub(crate) gate: RwLock<()>,
    /// The latch of each open tree, by meta page (a leaf lock).
    latches: Mutex<HashMap<PageId, Weak<RwLock<()>>>>,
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
    /// 1. Check the data file's magic and version only (an empty file, or
    ///    one whose header was never written, passes).
    /// 2. Open the log, writing a fresh header if it is empty. A missing
    ///    log means the last shutdown was clean.
    /// 3. Recovery's redo (`crate::recovery`): every complete mtr group is
    ///    replayed. Redo can rebuild the header page from its image.
    /// 4. Validate the header (`page_count`, `free_list_head`, `trx_sys`)
    ///    against the file, or bootstrap it in a logged mtr if it is still
    ///    all zeros (a brand-new database). `next_txn_id` is raised past
    ///    every transaction id in the log.
    /// 5. Recovery's rollback: every transaction still holding a slot in
    ///    the transaction-system page is rolled back from its undo log.
    ///    Then the in-memory transaction system starts at `next_txn_id`.
    /// 6. Checkpoint: everything is on disk and the log is empty.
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
        pool.init_txn_sys()?;
        pool.checkpoint()?;
        Ok(pool)
    }

    /// A pool with `opts.frames` frames over `disk`, logging to `wal`; no
    /// recovery or bootstrap.
    fn build(disk: DiskManager, wal: Arc<Wal>, opts: &StorageOptions) -> BufferPool {
        let capacity = opts.frames.max(MIN_CAPACITY);
        let frames = (0..capacity)
            .map(|_| RwLock::new(Box::new([0u8; PAGE_SIZE])))
            .collect();
        let meta = (0..capacity).map(|_| FrameMeta::default()).collect();
        let page_count = disk.initial_page_count();
        let root_pointer = disk.initial_root_pointer();
        let trx_sys = disk.initial_trx_sys();
        BufferPool {
            inner: Mutex::new(Inner {
                page_table: HashMap::new(),
                meta,
                hand: 0,
                disk,
                page_count,
                root_pointer,
                trx_sys,
            }),
            frames,
            wal,
            imaged: Mutex::new(HashSet::new()),
            flush: Mutex::new(opts.flush),
            mtr_lock: Mutex::new(()),
            gate: RwLock::new(()),
            latches: Mutex::new(HashMap::new()),
            txns: Mutex::new(TxnSys::default()),
            locks: LockSys::default(),
            purge_lock: Mutex::new(()),
            checkpoint_bytes: opts.checkpoint_bytes,
        }
    }

    /// Open step 4: bootstraps an all-zero header page, or validates it;
    /// then makes sure `next_txn_id` is above `max_txn`.
    fn finish_header(&self, max_txn: u64) -> Result<()> {
        let (zero, magic, version, count, free, next, sys) = {
            let h = self.fetch_read(PageId::HEADER)?;
            (
                h[..PAGE_USABLE].iter().all(|&b| b == 0),
                h[0..8] == MAGIC,
                read_u32(&h[..], HDR_VERSION),
                read_u64(&h[..], HDR_PAGE_COUNT),
                read_u64(&h[..], HDR_FREE_HEAD),
                read_u64(&h[..], HDR_NEXT_TXN),
                read_u64(&h[..], HDR_TRX_SYS),
            )
        };
        if zero {
            // Pages already in the file (a crash during an earlier bootstrap
            // can leave zero pages after the header) are counted, so the
            // length check of later opens holds; they stay unused (leaked).
            let len = self.lock_inner().disk.len()?;
            let pages = len.div_ceil(PAGE_SIZE as u64).max(1);
            return self.bootstrap(max_txn + 1, pages);
        }
        if !magic || version != FORMAT_VERSION {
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
        let len = self.lock_inner().disk.len()?;
        if len > count * PAGE_SIZE as u64 {
            return Err(Error::Corrupt(format!(
                "data file of {len} bytes is longer than its {count} pages"
            )));
        }
        if next <= max_txn {
            let mtr = self.mtr();
            mtr.fetch_write(PageId::HEADER)?[HDR_NEXT_TXN..HDR_NEXT_TXN + 8]
                .copy_from_slice(&(max_txn + 1).to_le_bytes());
            mtr.commit()?;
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

    /// A sharp checkpoint: makes the log durable, writes and syncs every
    /// dirty page, then empties the log (its `base_lsn` becomes the end
    /// LSN) and clears the `imaged` set, so each page's next change is
    /// logged in full. It takes the checkpoint gate exclusively, so it
    /// waits for every mtr in progress and none starts until it is done.
    /// Open transactions don't matter: their undo is in pages, which the
    /// checkpoint writes like any other. The calling thread must hold no
    /// page guard or open mtr.
    pub fn checkpoint(&self) -> Result<()> {
        let _gate = self.gate.write().unwrap_or_else(PoisonError::into_inner);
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
    pub fn tree_latch(&self, meta: PageId) -> Arc<RwLock<()>> {
        let mut map = self.latches.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(latch) = map.get(&meta).and_then(Weak::upgrade) {
            return latch;
        }
        map.retain(|_, w| w.strong_count() > 0);
        let latch = Arc::new(RwLock::new(()));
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
        let guard = self.frames[frame]
            .read()
            .unwrap_or_else(PoisonError::into_inner);
        Ok(PageReadGuard { guard, pin })
    }

    /// Writes every dirty frame to disk (the log first, through each page's
    /// LSN), then syncs the data file. Pages with changes of an open mtr are
    /// skipped: their records are not in the log yet.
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
            {
                let mut inner = self.lock_inner();
                let m = &mut inner.meta[frame];
                if m.page != Some(id) || !m.dirty || m.mtr_pins > 0 {
                    continue; // evicted, changed or flushed meanwhile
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
            let result = self
                .wal
                .flush_to(page_lsn(&buf).saturating_add(1))
                .and_then(|()| {
                    let mut lock = self.lock_inner();
                    let inner = &mut *lock;
                    if inner.meta[frame].mtr_pins > 0 {
                        return Ok(()); // an mtr changed it before we locked it
                    }
                    let r = inner.disk.write_page(id, &buf);
                    if r.is_ok() {
                        // A writer pinned after this point re-marks dirty.
                        inner.meta[frame].dirty = false;
                    }
                    r
                });
            drop(buf);
            drop(pin);
            result?;
        }
        self.lock_inner().disk.sync()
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
            let mut g = self.frames[frame]
                .write()
                .unwrap_or_else(PoisonError::into_inner);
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
            let mut g = self.frames[frame]
                .write()
                .unwrap_or_else(PoisonError::into_inner);
            set_page_lsn(&mut g, end);
            drop(g);
            drop(pin);
        }
        Ok(())
    }

    fn lock_inner(&self) -> MutexGuard<'_, Inner> {
        self.inner.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub(crate) fn frame(&self, f: usize) -> &Frame {
        &self.frames[f]
    }

    /// Updates the header mirror from header page bytes `buf`. Called with
    /// the header's frame lock held (frame lock, then mutex).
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
        let m = &mut inner.meta[frame];
        m.pin_count = m.pin_count.saturating_sub(1);
    }

    /// An mtr guard on `frame` changed its page: marks it dirty, and hands
    /// the guard's pin to the mtr, or drops it if the mtr already holds one.
    /// Called with the frame lock held, so `flush_all` cannot slip in between
    /// the change and this mark.
    pub(crate) fn mtr_keep(&self, frame: usize, already_held: bool) {
        let mut inner = self.lock_inner();
        let m = &mut inner.meta[frame];
        m.dirty = true;
        if already_held {
            m.pin_count = m.pin_count.saturating_sub(1);
        } else {
            m.mtr_pins += 1;
        }
    }

    /// Releases an mtr's pins: `(frame, page, grown)` each. A page the mtr
    /// grew the file by that now lies past `page_count` (rolled back) is
    /// unmapped once unpinned.
    pub(crate) fn mtr_release(&self, pages: &[(usize, PageId, bool)]) {
        let mut lock = self.lock_inner();
        let inner = &mut *lock;
        for &(f, id, grown) in pages {
            let m = &mut inner.meta[f];
            m.pin_count = m.pin_count.saturating_sub(1);
            m.mtr_pins = m.mtr_pins.saturating_sub(1);
            if grown && m.pin_count == 0 && m.page == Some(id) && id.0 >= inner.page_count {
                inner.page_table.remove(&id);
                inner.meta[f] = FrameMeta::default();
            }
        }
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
        let mut g = self.frames[frame]
            .write()
            .unwrap_or_else(PoisonError::into_inner);
        **g = *buf;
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
    pub(crate) fn pin_page(&self, id: PageId, checked: bool) -> Result<usize> {
        let mut lock = self.lock_inner();
        let inner = &mut *lock;
        if let Some(&f) = inner.page_table.get(&id) {
            let m = &mut inner.meta[f];
            m.pin_count += 1;
            m.ref_bit = true;
            return Ok(f);
        }
        // Reject bad ids before evicting anything for them.
        if checked && id != PageId::HEADER && id.0 >= inner.page_count {
            return Err(Error::PageOutOfBounds(id));
        }
        let (f, mut buf) = self.claim_victim(inner)?;
        if let Some(old) = inner.meta[f].page {
            inner.page_table.remove(&old);
        }
        // The victim is clean now; if the read fails the frame stays empty.
        inner.meta[f] = FrameMeta::default();
        inner.disk.read_page(id, &mut buf)?;
        if id == PageId::HEADER {
            // Only reached when the header is not cached, so the disk copy
            // is the newest one.
            inner.page_count = read_u64(&buf[..], HDR_PAGE_COUNT);
            inner.root_pointer = read_u64(&buf[..], HDR_ROOT);
        }
        drop(buf);
        inner.page_table.insert(id, f);
        inner.meta[f] = FrameMeta {
            page: Some(id),
            pin_count: 1,
            dirty: false,
            ref_bit: true,
            mtr_pins: 0,
        };
        Ok(f)
    }

    /// Runs the clock to find an unpinned frame, writes it back if dirty
    /// (making the log durable past its LSN first) and returns it
    /// write-locked. Its old page stays mapped (and is now clean) so the
    /// caller decides when to unmap it. Called with the mutex held; never
    /// blocks on a frame lock.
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
                    // WAL rule: the log is durable past the page's last
                    // record before the page reaches the data file.
                    self.wal.flush_to(page_lsn(&buf).saturating_add(1))?;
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::io::SimDisk;
    use crate::page::{PAGE_USABLE, page_lsn};
    use crate::test_util::{os_pool, sim_pool, tmp};
    use std::sync::Arc;
    use std::thread;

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
            h.join().unwrap();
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
            h.join().unwrap();
        }
        pool.flush_all().unwrap();
    }
}
