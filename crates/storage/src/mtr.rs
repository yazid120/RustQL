//! Mini-transactions: InnoDB's unit of atomic, logged page change.
//!
//! Every page change happens inside an [`Mtr`]: `fetch_write`, `new_page`,
//! `free_page` and `set_root_pointer` are the only write paths.
//!
//! # The memo: latches held until commit
//!
//! As InnoDB's mtr memo does, an mtr keeps every page latch it takes until
//! it commits or rolls back, whatever happens to its guards:
//!
//! - `fetch_write` pins the page and X-latches it on the mtr's first fetch
//!   of it, and records `(page, X)` in the memo with a copy of the page as
//!   its *before* snapshot, for rollback. `fetch_read` pins the page and
//!   S-latches it, and records `(page, S)`. A later fetch of a page already
//!   in the memo reuses the latch held without locking again (a read of a
//!   page held X included). Asking X for a page the mtr holds S would wait
//!   for itself: it panics.
//! - A guard ([`MtrGuard`], [`MtrReadGuard`]) is one access to the page's
//!   bytes; dropping it releases nothing. Guards on one page must not
//!   overlap if one of them writes (that panics).
//! - `release_early` hands one page's latch and pin back before commit: an
//!   S latch, or an X latch on a page the mtr has not changed. A changed
//!   page can't be released: another thread would see a change whose
//!   records are not in the log (debug builds panic).
//!
//! # How changes are recorded
//!
//! - Each [`MtrGuard`] copies the page as its *start* bytes. When it drops,
//!   they are diffed against the page over `0..PAGE_USABLE` (never the LSN
//!   trailer). Changed runs separated by 16 bytes or less merge into one
//!   range. A change queues a `PageDiff`, or a `PageImage` if the page is
//!   not in the pool's `imaged` set (which it then joins). A fresh page from
//!   `new_page` always gets a `PageImage`: its bytes on disk are not what it
//!   starts from. The page's first change marks it dirty and as holding
//!   changes not yet logged (`BufferPool::mtr_keep`), so it is neither
//!   flushed nor evicted (the memo's pin) before its records are in the log.
//!   An unchanged guard queues nothing.
//! - `commit` appends the optional transaction record, the queued page
//!   records and `MtrEnd` as one group, stamps the LSN of that `MtrEnd` (the
//!   returned "end LSN") into every changed page while still holding its X
//!   latch, then releases every memo latch and unpin, and only then the
//!   checkpoint gate. So another thread that gets a changed page sees it
//!   with its end LSN. Recovery's redo applies a group's diffs to a page
//!   whose LSN is below the group's `MtrEnd`, so a later group's records
//!   (all above it) are never mistaken for applied.
//! - Dropping an mtr without `commit` rolls it back: still holding the
//!   latches, it restores every changed page's before snapshot (header and
//!   free-list pages included) and un-marks the pages it added to `imaged`;
//!   it appends nothing. Then it releases the latches and unpins (a latch
//!   is always released before its pin, as the pool requires). A page it
//!   grew the file by is unmapped once unpinned.
//!
//! # Latch levels
//!
//! Each memo latch is taken at a level of the latch order
//! (`crate::latch`), given at its first fetch: `fetch_write`/`fetch_read`
//! use `Level::Alloc` for the header page and `Level::Page` otherwise;
//! `fetch_write_at`/`fetch_read_at` name it (`Level::Undo` for undo-log
//! pages, `Level::TrxSys` for the transaction-system page). The latch is
//! released at the same level. Once an mtr holds a level, a page of a
//! lower one can't be latched for the first time: an mtr that allocates
//! or frees (header, 80) latches every other page it needs first.
//!
//! # Unreachable pages and the latch order
//!
//! A page `new_page` hands out (popped from the free list, or grown) is
//! latched X while the mtr holds the header page X (`Level::Alloc`).
//! Nothing links to the page until the mtr commits, so no other thread can
//! be waiting for its latch or hold it: it can't be part of a latch cycle.
//! A page `free_page` latches to free it is unreachable as well (the
//! caller unlinked it; nobody else pins it, and a waiter would). Both are
//! latched unchecked, at `Level::Page`, which still records the level so
//! that the release stays balanced. The latch is only tried
//! (`PageLatch::try_lock_x_unchecked`): an mtr holding the header never
//! waits for a page latch, and a page someone does hold is in use after
//! all (`PagePinned`). An mtr releases the header last (see
//! `Mtr::release`), so the next allocator finds no lingering pin of the
//! mtr that freed or allocated a page.
//!
//! # History logs and the latch order
//!
//! Pushing a log onto the history list (`crate::undo::history_push`) and
//! popping its head (`history_pop`) latch the transaction-system page X
//! first and only then the first page of the log at the list's end
//! (`fetch_write_history`/`fetch_read_history`: `Level::Undo` after
//! `Level::TrxSys`, unchecked). Under the transaction-system latch the
//! list's end can't change, and the log can't be freed (purge frees a log
//! only after its pop has committed), so the page latched is the one
//! named. This can't deadlock: such a page is latched only by those two
//! operations, under the transaction-system latch, and by readers (MVCC,
//! purge, the history walks) that wait for nothing while they hold it.
//! The transaction's *own* log pages still come before the
//! transaction-system page, checked.
//!
//! # Threads and lock order
//!
//! An mtr belongs to the thread that opened it: its latches are recorded
//! in that thread's latch-order checker, and released on it. Lock order is
//! the pool's ("Lock order" in `crate::buffer`): tree latches and the
//! checkpoint gate before the mtr's page latches (held in the memo: B+tree
//! pages, then undo-log pages, then the transaction-system page, then the
//! header), then the `imaged` and pool mutexes; `commit` takes the WAL
//! mutexes (inside `append`) with the page latches held, then the pool
//! mutex.
//!
//! Mtrs of different threads run at once; their page latches keep them
//! apart, as InnoDB's do. Two mtrs that need the same page take turns on
//! its latch, and the second sees the first's change only once it has
//! committed (stamped) or rolled back. A thread runs one mtr at a time: it
//! never opens an mtr while it has one open (debug builds check it, with
//! the thread-local `MTR_OPEN`).
//!
//! An mtr holds the pool's checkpoint gate shared from creation until it
//! commits or drops, so a checkpoint (which takes the gate exclusively)
//! waits for every mtr in progress. The gate is not reentrant against a
//! waiting checkpoint: a thread never opens an mtr while it holds one, nor
//! checkpoints while it holds one. The gate guard counts in the thread's
//! latch count (`crate::lock`), so a row-lock request that may wait, made
//! inside an mtr, trips the debug check.

use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::ops::{Deref, DerefMut};
use std::sync::{PoisonError, RwLockReadGuard, RwLockWriteGuard};

use crate::buffer::{BufferPool, MtrPage};
use crate::disk::{HDR_FREE_HEAD, HDR_PAGE_COUNT, HDR_ROOT, read_u64};
use crate::error::{Error, Result};
use crate::latch::Level;
use crate::lock::Latched;
use crate::page::{PAGE_USABLE, PageBuf, PageId, set_page_lsn};
use crate::wal::{Lsn, Record};

/// Changed runs closer than this many bytes merge into one diff range.
const MERGE_GAP: usize = 16;

/// How a page's first fetch in an mtr is checked against the latch order.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Order {
    /// Checked (`crate::latch`).
    Checked,
    /// A page nobody else can reach (fresh from `new_page`, or being
    /// freed): latched X unchecked, and only tried, never waited for.
    Unreachable,
    /// A history log's first page under the transaction-system latch:
    /// unchecked, and may wait (see "History logs and the latch order").
    History,
}

/// How the mtr holds a page's latch.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Mode {
    Shared,
    Exclusive,
}

/// A page latched by this mtr: its memo entry. The mtr holds one pin on
/// the page while the entry exists.
struct Entry {
    frame: usize,
    mode: Mode,
    /// X only: the page as it was when this mtr first fetched it.
    before: Option<Box<PageBuf>>,
    /// Records of a change to the page are queued: it is marked in the
    /// pool (`mtr_keep`), and can't be released early.
    changed: bool,
    /// The page was appended to the file by this mtr's `new_page`.
    grown: bool,
    /// The latch's level in the latch order (released at the same).
    level: Level,
    /// Guards on the page alive now.
    guards: usize,
}

#[derive(Default)]
struct State {
    pages: HashMap<PageId, Entry>,
    records: Vec<Record>,
    txn: Option<Record>,
    /// Pages this mtr added to the pool's `imaged` set.
    newly_imaged: Vec<PageId>,
    /// The header's `next_txn_id` this mtr wrote (`alloc_txn_id`), for the
    /// transaction system's persisted bound once it commits.
    next_txn_persisted: Option<u64>,
}

/// A mini-transaction over a [`BufferPool`]; see the module docs.
pub struct Mtr<'a> {
    pool: &'a BufferPool,
    state: RefCell<State>,
    committed: Cell<bool>,
    /// The pool's checkpoint gate, held shared for the mtr's life: a
    /// checkpoint (which takes it exclusively) never sees an mtr in
    /// progress. Counted as a latch (`crate::lock::Latched`): a row-lock
    /// wait inside an mtr would hold up every checkpoint.
    _gate: Latched<RwLockReadGuard<'a, ()>>,
    /// Marks this thread as having an mtr open, for the mtr's life
    /// (declared after the gate, so it is cleared once the gate is
    /// released).
    _open: OpenMark,
}

thread_local! {
    /// Whether this thread has an mtr open (see `OpenMark`).
    static MTR_OPEN: Cell<bool> = const { Cell::new(false) };
}

/// Marks the calling thread as having an mtr open while it lives. A second
/// mtr on the thread would take the checkpoint gate shared again, which
/// waits forever behind a queued checkpoint, and could ask for a latch the
/// first holds: debug builds panic instead.
struct OpenMark;

impl OpenMark {
    fn new() -> OpenMark {
        debug_assert!(
            !MTR_OPEN.with(Cell::get),
            "an mtr is opened while this thread has one open"
        );
        MTR_OPEN.with(|o| o.set(true));
        OpenMark
    }
}

impl Drop for OpenMark {
    fn drop(&mut self) {
        MTR_OPEN.with(|o| o.set(false));
    }
}

impl<'a> Mtr<'a> {
    pub(crate) fn new(pool: &'a BufferPool) -> Mtr<'a> {
        let open = OpenMark::new();
        Mtr {
            pool,
            state: RefCell::new(State::default()),
            committed: Cell::new(false),
            _gate: Latched::new(Level::Gate, "checkpoint gate", || {
                pool.gate.read().unwrap_or_else(PoisonError::into_inner)
            }),
            _open: open,
        }
    }

    /// Returns an exclusive, logged guard on page `id`'s bytes. The first
    /// fetch of the page in this mtr pins and X-latches it, and the memo
    /// keeps both until commit. The latch is at `Level::Alloc` for the
    /// header page, else at `Level::Page` (see `fetch_write_at`).
    pub fn fetch_write(&self, id: PageId) -> Result<MtrGuard<'_>> {
        self.fetch_write_at(id, default_level(id))
    }

    /// `fetch_write`, latching the page at `level` in the latch order on
    /// its first fetch in this mtr (an undo page at `Level::Undo`, the
    /// transaction-system page at `Level::TrxSys`).
    pub(crate) fn fetch_write_at(&self, id: PageId, level: Level) -> Result<MtrGuard<'_>> {
        self.fetch(id, false, level, Order::Checked)
    }

    /// Returns a shared guard on page `id`'s bytes. A page not yet in the
    /// memo is pinned and S-latched, and the memo keeps both until commit
    /// (or `release_early`); one already held, S or X, is read under the
    /// latch held. Levels as for `fetch_write`.
    pub fn fetch_read(&self, id: PageId) -> Result<MtrReadGuard<'_>> {
        self.fetch_read_at(id, default_level(id))
    }

    /// `fetch_read`, latching the page at `level` (see `fetch_write_at`).
    pub(crate) fn fetch_read_at(&self, id: PageId, level: Level) -> Result<MtrReadGuard<'_>> {
        self.read_guard(id, level, Order::Checked)
    }

    /// X-latches the first page `id` of a log in the history list while
    /// the mtr holds the transaction-system page X: out of the latch order
    /// (`Level::Undo` after `Level::TrxSys`), so unchecked; see "History
    /// logs and the latch order" in the module docs. Then as `fetch_write`.
    pub(crate) fn fetch_write_history(&self, id: PageId) -> Result<MtrGuard<'_>> {
        self.fetch(id, false, Level::Undo, Order::History)
    }

    /// `fetch_write_history`, S-latched (as `fetch_read`).
    pub(crate) fn fetch_read_history(&self, id: PageId) -> Result<MtrReadGuard<'_>> {
        self.read_guard(id, Level::Undo, Order::History)
    }

    /// A shared guard on page `id`, latched at `level` as `order` says on
    /// its first fetch.
    fn read_guard(&self, id: PageId, level: Level, order: Order) -> Result<MtrReadGuard<'_>> {
        let frame = self.latch(id, Mode::Shared, level, order)?;
        let bytes = self.pool.frame(frame).read();
        self.add_guard(id);
        Ok(MtrReadGuard {
            mtr: self,
            id,
            bytes: Some(bytes),
        })
    }

    /// Hands back page `id`'s latch and pin before commit. Only an S latch,
    /// or an X latch on a page this mtr has not changed, may be released:
    /// releasing a changed page (or one with a guard alive) panics in debug
    /// builds, and is ignored in release builds (the latch stays held until
    /// commit).
    pub fn release_early(&self, id: PageId) {
        let mut st = self.state.borrow_mut();
        let refused = match st.pages.get(&id) {
            None => Some("release of a page this mtr does not hold"),
            Some(e) if e.changed => Some("release of modified page"),
            Some(e) if e.guards > 0 => Some("release of a page with a guard alive"),
            Some(_) => None,
        };
        if let Some(why) = refused {
            if cfg!(debug_assertions) {
                panic!("{why} {}", id.0);
            }
            return;
        }
        let e = st.pages.remove(&id).expect("checked above");
        drop(st);
        let latch = self.pool.frame(e.frame);
        match e.mode {
            Mode::Shared => latch.unlock_s(e.level),
            Mode::Exclusive => latch.unlock_x(e.level),
        }
        self.pool.unpin(e.frame);
    }

    /// Whether page `id` is latched in this mtr's memo.
    pub(crate) fn holds(&self, id: PageId) -> bool {
        self.state.borrow().pages.contains_key(&id)
    }

    /// The frame of page `id` latched in `mode` through the memo: the
    /// latch held, or (on the first fetch) a new pin and latch at `level`,
    /// recorded, as `order` says (see `Order`). An `Order::Unreachable`
    /// latch is only tried, never waited for (the mtr holds the header):
    /// if anyone holds it, the page is in use after all, and this fails
    /// with `PagePinned`.
    /// The caller counts the guard (`add_guard`) once it holds the page's
    /// bytes: taking them can panic (a guard on the page is alive), and a
    /// count left raised would then trip `release`'s check while the
    /// thread unwinds, aborting the process.
    fn latch(&self, id: PageId, mode: Mode, level: Level, order: Order) -> Result<usize> {
        if let Some(e) = self.state.borrow().pages.get(&id) {
            assert!(
                !(mode == Mode::Exclusive && e.mode == Mode::Shared),
                "page {} is S-latched in this mtr: taking it X would wait for itself",
                id.0
            );
            return Ok(e.frame);
        }
        let frame = self.pool.pin_page(id, true)?;
        let latch = self.pool.frame(frame);
        let before = match mode {
            Mode::Shared => {
                match order {
                    Order::Checked => latch.lock_s(level),
                    Order::History => latch.lock_s_unchecked(level),
                    Order::Unreachable => unreachable!("unreachable pages are latched X"),
                }
                None
            }
            Mode::Exclusive => {
                match order {
                    Order::Checked => latch.lock_x(level),
                    Order::History => latch.lock_x_unchecked(level),
                    Order::Unreachable => {
                        if !latch.try_lock_x_unchecked(level) {
                            self.pool.unpin(frame);
                            return Err(Error::PagePinned(id));
                        }
                    }
                }
                Some(Box::new(**latch.read()))
            }
        };
        self.state.borrow_mut().pages.insert(
            id,
            Entry {
                frame,
                mode,
                before,
                changed: false,
                grown: false,
                level,
                guards: 0,
            },
        );
        Ok(frame)
    }

    /// Counts one more live guard on page `id` (in the memo).
    fn add_guard(&self, id: PageId) {
        if let Some(e) = self.state.borrow_mut().pages.get_mut(&id) {
            e.guards += 1;
        }
    }

    /// An X guard on page `id` (latched at `level` on its first fetch in
    /// this mtr, as `order` says: see `latch`). `fresh`: a page `new_page` hands
    /// out, logged as a `PageImage`.
    fn fetch(&self, id: PageId, fresh: bool, level: Level, order: Order) -> Result<MtrGuard<'_>> {
        let frame = self.latch(id, Mode::Exclusive, level, order)?;
        let bytes = self.pool.frame(frame).write();
        self.add_guard(id);
        let start = Box::new(**bytes);
        Ok(MtrGuard {
            mtr: self,
            id,
            frame,
            start,
            fresh,
            bytes: Some(bytes),
        })
    }

    /// Allocates a page: pops the free list, else grows `page_count`. The
    /// page starts as zeros (bytes `0..PAGE_USABLE`) and is logged as a
    /// `PageImage`. The header change is logged too.
    ///
    /// The fresh page is X-latched, unchecked, while the header is held X
    /// (`Level::Alloc`). Nothing links to it before this mtr commits, so it
    /// can't be in a latch cycle; see "Unreachable pages and the latch
    /// order" in the module docs.
    pub fn new_page(&self) -> Result<MtrGuard<'_>> {
        let mut h = self.fetch_write(PageId::HEADER)?;
        let count = read_u64(&h[..], HDR_PAGE_COUNT);
        let head = read_u64(&h[..], HDR_FREE_HEAD);
        if count == 0 {
            // An unrecovered, never-initialised header: allocating would
            // hand out page 0 (the header itself).
            return Err(Error::Corrupt("header page count is zero".to_string()));
        }
        if head != 0 {
            if head >= count {
                return Err(Error::Corrupt(format!(
                    "free list head {head} out of range"
                )));
            }
            // A free page is used by nobody. Only this mtr's own pin (from
            // freeing it earlier in the same mtr) is allowed; anything more
            // (another holder) means a corrupt free list, and fetching it
            // could wait forever.
            let ours = self.holds(PageId(head));
            if self.pool.pin_count(PageId(head)) > usize::from(ours) {
                return Err(Error::Corrupt(format!("free page {head} is in use")));
            }
            let mut g = self.fetch(PageId(head), true, Level::Page, Order::Unreachable)?;
            let next = read_u64(&g[..], 0);
            if next >= count || next == head {
                // Unchanged and no longer fresh: dropping `g` logs nothing.
                g.fresh = false;
                return Err(Error::Corrupt(format!(
                    "free list link {next} out of range"
                )));
            }
            g[..PAGE_USABLE].fill(0);
            h[HDR_FREE_HEAD..HDR_FREE_HEAD + 8].copy_from_slice(&next.to_le_bytes());
            drop(h);
            return Ok(g);
        }
        h[HDR_PAGE_COUNT..HDR_PAGE_COUNT + 8].copy_from_slice(&(count + 1).to_le_bytes());
        // Dropping the header guard updates the pool's `page_count`, so the
        // new id passes the bounds check.
        drop(h);
        let id = PageId(count);
        let mut g = self.fetch(id, true, Level::Page, Order::Unreachable)?;
        if let Some(e) = self.state.borrow_mut().pages.get_mut(&id) {
            e.grown = true;
        }
        g[..PAGE_USABLE].fill(0);
        Ok(g)
    }

    /// Pushes page `id` onto the free list: its bytes `0..8` get the old
    /// head, and the header's `free_list_head` becomes `id`. Fails with
    /// `PagePinned` if anyone else holds the page, or if a guard of this
    /// mtr on it is still alive.
    ///
    /// The caller has made the page unreachable. Not yet in the memo, it is
    /// X-latched unchecked after the header (`Level::Alloc`): nobody else
    /// pins it (checked), and a thread can only wait for a latch it has
    /// pinned (see "Unreachable pages and the latch order" in the module
    /// docs).
    pub fn free_page(&self, id: PageId) -> Result<()> {
        if id == PageId::HEADER {
            return Err(Error::PageOutOfBounds(id));
        }
        if self
            .state
            .borrow()
            .pages
            .get(&id)
            .is_some_and(|e| e.guards > 0)
        {
            return Err(Error::PagePinned(id));
        }
        let mut h = self.fetch_write(PageId::HEADER)?;
        if id.0 >= read_u64(&h[..], HDR_PAGE_COUNT) {
            return Err(Error::PageOutOfBounds(id));
        }
        let ours = self.holds(id);
        if self.pool.pin_count(id) > usize::from(ours) {
            return Err(Error::PagePinned(id));
        }
        let head = read_u64(&h[..], HDR_FREE_HEAD);
        self.fetch(id, false, Level::Page, Order::Unreachable)?[0..8]
            .copy_from_slice(&head.to_le_bytes());
        h[HDR_FREE_HEAD..HDR_FREE_HEAD + 8].copy_from_slice(&id.0.to_le_bytes());
        Ok(())
    }

    /// Sets the header's opaque root pointer.
    pub fn set_root_pointer(&self, v: u64) -> Result<()> {
        let mut h = self.fetch_write(PageId::HEADER)?;
        h[HDR_ROOT..HDR_ROOT + 8].copy_from_slice(&v.to_le_bytes());
        Ok(())
    }

    /// Sets the group's transaction record (a `Commit`), appended before
    /// the page records. At most one per mtr: a second call replaces the
    /// first.
    pub fn set_txn_record(&self, rec: Record) {
        self.state.borrow_mut().txn = Some(rec);
    }

    /// Records that this mtr wrote `v` into the header's `next_txn_id`: the
    /// transaction system's persisted bound is raised to it at commit
    /// (`BufferPool::next_txn_persisted`), never if the mtr rolls back.
    pub(crate) fn set_next_txn_persisted(&self, v: u64) {
        self.state.borrow_mut().next_txn_persisted = Some(v);
    }

    /// Appends the group (transaction record, page records, `MtrEnd`) to the
    /// log buffer, stamps the `MtrEnd`'s LSN into every changed page, then
    /// releases every latch and pin of the memo. Returns that LSN, the
    /// group's end LSN. An mtr that changed nothing and has no transaction
    /// record appends nothing and returns `wal.end_lsn()`: the LSN the
    /// *next* record will get, not an `MtrEnd`'s LSN (no page was stamped
    /// with it). If the append fails the mtr rolls back.
    pub fn commit(self) -> Result<Lsn> {
        Ok(self.commit_lsns()?.1)
    }

    /// `commit`, also returning the LSN of the transaction record (the
    /// group's first record) if one was set.
    pub(crate) fn commit_lsns(self) -> Result<(Option<Lsn>, Lsn)> {
        let has_txn = self.state.borrow().txn.is_some();
        let mut recs = {
            let mut st = self.state.borrow_mut();
            let mut recs: Vec<Record> = st.txn.take().into_iter().collect();
            recs.append(&mut st.records);
            recs
        };
        if recs.is_empty() {
            // Nothing changed: the memo's latches are released as they are.
            self.committed.set(true);
            let st = self.state.take();
            // Unreachable: a `next_txn_id` write always changes the header.
            // The stored value is `persisted` whenever an mtr gets the
            // header latch (raised at the writer's commit, under it;
            // restored by a rollback; set equal by open and checkpoint),
            // and `alloc_txn_id` writes `id + TXN_ID_MARGIN` with `id` at or
            // past it. Defensive in release builds: the header holds `v`.
            debug_assert!(
                st.next_txn_persisted.is_none(),
                "a next_txn_id write that changed nothing"
            );
            if let Some(v) = st.next_txn_persisted {
                self.pool.next_txn_persisted(v);
            }
            self.release(st);
            return Ok((None, self.pool.wal().end_lsn()));
        }
        recs.push(Record::MtrEnd);
        // The records were built under the memo's latches, as each guard
        // dropped. On error `self` drops here and rolls back.
        let lsns = self.pool.wal().append(&recs)?;
        let end = *lsns.last().expect("one lsn per record");
        self.committed.set(true);
        let st = self.state.take();
        for e in st.pages.values().filter(|e| e.changed) {
            // Still X-latched: nobody sees the page before its stamp.
            set_page_lsn(&mut self.pool.frame(e.frame).write(), end);
        }
        // Dirty since the change (`mtr_keep`); the header mirror was
        // refreshed as the header's guard dropped. The header's new
        // `next_txn_id` is in the log: the bound follows, still under the
        // header's latch and the gate.
        if let Some(v) = st.next_txn_persisted {
            self.pool.next_txn_persisted(v);
        }
        self.release(st);
        Ok((has_txn.then_some(lsns[0]), end))
    }

    /// Releases every latch of the memo `st`, then its pins: every other
    /// page first, the header (the allocator latch) last. So an mtr that
    /// gets the header next finds no pin of this one on a page it freed or
    /// allocated (and a page it grew the file by, then rolled back, is
    /// already unmapped): `new_page` and `free_page` read a pin as "in
    /// use".
    fn release(&self, st: State) {
        let mut pages = Vec::with_capacity(st.pages.len());
        let mut header = None;
        for (&id, e) in &st.pages {
            debug_assert_eq!(e.guards, 0, "no guard outlives the mtr");
            if id == PageId::HEADER {
                header = Some(e);
                continue;
            }
            self.unlatch(e);
            pages.push(MtrPage {
                frame: e.frame,
                id,
                changed: e.changed,
                grown: e.grown,
            });
        }
        self.pool.mtr_release(&pages);
        if let Some(e) = header {
            self.unlatch(e);
            self.pool.mtr_release(&[MtrPage {
                frame: e.frame,
                id: PageId::HEADER,
                changed: e.changed,
                grown: false,
            }]);
        }
    }

    /// Releases memo entry `e`'s latch (its pin stays).
    fn unlatch(&self, e: &Entry) {
        let latch = self.pool.frame(e.frame);
        match e.mode {
            Mode::Shared => latch.unlock_s(e.level),
            Mode::Exclusive => latch.unlock_x(e.level),
        }
    }
}

impl Drop for Mtr<'_> {
    /// Rollback: restores every changed page under its latch, appends
    /// nothing, then releases the latches and unpins.
    fn drop(&mut self) {
        if self.committed.get() {
            return;
        }
        let st = self.state.take();
        for (&id, e) in &st.pages {
            let Some(before) = e.before.as_ref().filter(|_| e.changed) else {
                continue;
            };
            let mut g = self.pool.frame(e.frame).write();
            **g = **before;
            if id == PageId::HEADER {
                self.pool.refresh_header(&g);
            }
        }
        {
            let mut imaged = self
                .pool
                .imaged
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            for id in &st.newly_imaged {
                imaged.remove(id);
            }
        }
        self.release(st);
    }
}

/// Exclusive access to a page inside an mtr. Dropping it logs the change
/// (see the module docs); the page stays X-latched in the mtr's memo.
pub struct MtrGuard<'m> {
    mtr: &'m Mtr<'m>,
    id: PageId,
    frame: usize,
    /// The page as it was when this guard was taken.
    start: Box<PageBuf>,
    /// A fresh page from `new_page`: always logged as a `PageImage`.
    fresh: bool,
    /// The page bytes, for this guard's life.
    bytes: Option<RwLockWriteGuard<'m, Box<PageBuf>>>,
}

impl MtrGuard<'_> {
    pub fn page_id(&self) -> PageId {
        self.id
    }
}

impl Deref for MtrGuard<'_> {
    type Target = PageBuf;

    fn deref(&self) -> &PageBuf {
        self.bytes.as_ref().expect("guard held until drop")
    }
}

impl DerefMut for MtrGuard<'_> {
    fn deref_mut(&mut self) -> &mut PageBuf {
        self.bytes.as_mut().expect("guard held until drop")
    }
}

impl Drop for MtrGuard<'_> {
    fn drop(&mut self) {
        let bytes = self.bytes.take().expect("guard held until drop");
        let pool = self.mtr.pool;
        let ranges = diff_ranges(&self.start[..PAGE_USABLE], &bytes[..PAGE_USABLE]);
        let mut state = self.mtr.state.borrow_mut();
        let st = &mut *state;
        let entry = st.pages.get_mut(&self.id).expect("entry made by fetch");
        entry.guards -= 1;
        if !self.fresh && ranges.is_empty() {
            return; // nothing to log; the latch stays in the memo
        }
        let first_change = !entry.changed;
        entry.changed = true;
        let first_image = pool
            .imaged
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(self.id);
        if first_image {
            st.newly_imaged.push(self.id);
        }
        let rec = if first_image || self.fresh {
            let bytes: Box<[u8; PAGE_USABLE]> = bytes[..PAGE_USABLE]
                .to_vec()
                .into_boxed_slice()
                .try_into()
                .expect("PAGE_USABLE bytes");
            Record::PageImage {
                page: self.id,
                bytes,
            }
        } else {
            Record::PageDiff {
                page: self.id,
                ranges,
            }
        };
        st.records.push(rec);
        if self.id == PageId::HEADER {
            pool.refresh_header(&bytes);
        }
        if first_change {
            // Under the X latch: the page is marked as holding unlogged
            // changes before anyone else can see it.
            pool.mtr_keep(self.frame);
        }
    }
}

/// Shared access to a page inside an mtr. Dropping it releases nothing:
/// the page stays latched in the mtr's memo.
pub struct MtrReadGuard<'m> {
    mtr: &'m Mtr<'m>,
    id: PageId,
    /// The page bytes, for this guard's life.
    bytes: Option<RwLockReadGuard<'m, Box<PageBuf>>>,
}

impl MtrReadGuard<'_> {
    pub fn page_id(&self) -> PageId {
        self.id
    }
}

impl Deref for MtrReadGuard<'_> {
    type Target = PageBuf;

    fn deref(&self) -> &PageBuf {
        self.bytes.as_ref().expect("guard held until drop")
    }
}

impl Drop for MtrReadGuard<'_> {
    fn drop(&mut self) {
        drop(self.bytes.take());
        if let Some(e) = self.mtr.state.borrow_mut().pages.get_mut(&self.id) {
            e.guards -= 1;
        }
    }
}

/// The level `fetch_write`/`fetch_read` latch page `id` at: the header is
/// the allocator latch.
fn default_level(id: PageId) -> Level {
    if id == PageId::HEADER {
        Level::Alloc
    } else {
        Level::Page
    }
}

/// The changed runs of `new` against `old` (same length, at most 64 KiB),
/// as `(offset, new bytes)`. Runs separated by `MERGE_GAP` bytes or less
/// are merged, carrying the unchanged bytes between them.
pub(crate) fn diff_ranges(old: &[u8], new: &[u8]) -> Vec<(u16, Vec<u8>)> {
    debug_assert_eq!(old.len(), new.len());
    // Equal stretches are skipped a block at a time with one slice
    // comparison (a `memcmp`, fast even in debug builds, where this runs
    // on every guard drop): the runs found are the same.
    const BLOCK: usize = 64;
    if old == new {
        return Vec::new();
    }
    let mut runs: Vec<(usize, usize)> = Vec::new();
    let mut i = 0;
    while i < old.len() {
        if i % BLOCK == 0 && i + BLOCK <= old.len() && old[i..i + BLOCK] == new[i..i + BLOCK] {
            i += BLOCK;
            continue;
        }
        if old[i] == new[i] {
            i += 1;
            continue;
        }
        let start = i;
        while i < old.len() && old[i] != new[i] {
            i += 1;
        }
        match runs.last_mut() {
            Some(last) if start - last.1 <= MERGE_GAP => last.1 = i,
            _ => runs.push((start, i)),
        }
    }
    runs.into_iter()
        .map(|(s, e)| (s as u16, new[s..e].to_vec()))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::buffer::{BufferPool, MIN_CAPACITY};
    use crate::error::Error;
    use crate::io::{FileIo, SimDisk};
    use crate::page::{PAGE_SIZE, PAGE_USABLE, PageBuf, PageId, page_lsn};
    use crate::test_util::{GUARD, join_within, sim_pool};
    use crate::wal::{Lsn, Record, Wal};
    use std::sync::{Arc, mpsc};
    use std::time::Duration;

    /// Every record in the log file from `from` on, after flushing it.
    fn log_from(pool: &BufferPool, from: Lsn) -> Vec<(Lsn, Record)> {
        let wal = pool.wal();
        wal.flush_to(wal.end_lsn()).unwrap();
        wal.scan()
            .unwrap()
            .into_iter()
            .filter(|(l, _)| *l >= from)
            .collect()
    }

    fn page(pool: &BufferPool, id: PageId) -> PageBuf {
        *pool.fetch_read(id).unwrap()
    }

    fn free_head(pool: &BufferPool) -> u64 {
        let g = pool.fetch_read(PageId::HEADER).unwrap();
        u64::from_le_bytes(g[20..28].try_into().unwrap())
    }

    /// Allocates `n` pages in one committed mtr, page `i` filled with `fill + i`.
    fn alloc(pool: &BufferPool, n: usize, fill: u8) -> Vec<PageId> {
        let mtr = pool.mtr();
        let ids = (0..n)
            .map(|i| {
                let mut g = mtr.new_page().unwrap();
                g[..PAGE_USABLE].fill(fill.wrapping_add(i as u8));
                g.page_id()
            })
            .collect();
        mtr.commit().unwrap();
        ids
    }

    /// Page accounting after a test that allocated `ids` (and freed none)
    /// on a fresh pool: the file grew by exactly them, the free list is
    /// empty and no page is left pinned.
    fn assert_accounting(pool: &BufferPool, ids: &[PageId]) {
        assert_eq!(pool.page_count(), 2 + ids.len() as u64, "page count");
        assert_eq!(free_head(pool), 0, "free list");
        for &id in ids.iter().chain(&[PageId::HEADER, PageId(1)]) {
            assert_eq!(pool.pin_count(id), 0, "page {} left pinned", id.0);
        }
    }

    #[test]
    fn bootstrap_writes_header_through_log() {
        let d = SimDisk::new(1);
        let pool = sim_pool(&d, 32);
        // The header and the transaction-system page.
        assert_eq!(pool.page_count(), 2);
        assert_eq!(pool.root_pointer(), 0);
        let h = page(&pool, PageId::HEADER);
        assert_eq!(&h[0..8], b"RUSTQL\0\x01");
        assert_eq!(u32::from_le_bytes(h[8..12].try_into().unwrap()), 4);
        assert_eq!(u64::from_le_bytes(h[36..44].try_into().unwrap()), 1);
        assert_eq!(u64::from_le_bytes(h[44..52].try_into().unwrap()), 1);
        assert_eq!(pool.trx_sys(), PageId(1));
        // The bootstrap mtr stamped the header; the open's checkpoint then
        // emptied the log past it.
        assert!(page_lsn(&h) > 0);
        assert!(log_from(&pool, 0).is_empty());
        assert!(pool.wal().end_lsn() > page_lsn(&h));
    }

    #[test]
    fn mtr_commit_logs_image_then_diff() {
        let d = SimDisk::new(1);
        let pool = sim_pool(&d, 32);
        let start = pool.wal().end_lsn();

        let mtr = pool.mtr();
        let id = {
            let mut g = mtr.new_page().unwrap();
            g[0..4].copy_from_slice(b"abcd");
            g.page_id()
        };
        let l1 = mtr.commit().unwrap();
        let log = log_from(&pool, start);
        let group1: Vec<&(Lsn, Record)> = log.iter().take_while(|(l, _)| *l <= l1).collect();
        assert_eq!(group1.last().unwrap(), &&(l1, Record::MtrEnd));
        let for_page: Vec<&Record> = group1
            .iter()
            .map(|(_, r)| r)
            .filter(|r| match r {
                Record::PageImage { page, .. } | Record::PageDiff { page, .. } => *page == id,
                _ => false,
            })
            .collect();
        assert_eq!(for_page.len(), 1);
        match for_page[0] {
            Record::PageImage { bytes, .. } => {
                assert_eq!(&bytes[0..4], b"abcd");
                assert!(bytes[4..].iter().all(|&b| b == 0));
            }
            other => panic!("expected a page image, got {other:?}"),
        }
        assert_eq!(page_lsn(&page(&pool, id)), l1);

        let mtr = pool.mtr();
        {
            let mut g = mtr.fetch_write(id).unwrap();
            g[100..104].copy_from_slice(&[1, 2, 3, 4]);
            g[110] = 9; // a 6-byte gap: merged into the same range
            g[200] = 5; // far away: its own range
        }
        let l2 = mtr.commit().unwrap();
        let log = log_from(&pool, l1 + 1);
        let run = vec![1, 2, 3, 4, 0, 0, 0, 0, 0, 0, 9];
        assert_eq!(
            log,
            vec![
                (
                    log[0].0,
                    Record::PageDiff {
                        page: id,
                        ranges: vec![(100, run), (200, vec![5])],
                    }
                ),
                (l2, Record::MtrEnd),
            ]
        );
        assert_eq!(page_lsn(&page(&pool, id)), l2);
    }

    #[test]
    fn page_imaged_again_after_imaged_cleared() {
        let d = SimDisk::new(1);
        let pool = sim_pool(&d, 32);
        let id = alloc(&pool, 1, 3)[0];
        pool.imaged.lock().unwrap().clear();
        let start = pool.wal().end_lsn();
        let mtr = pool.mtr();
        mtr.fetch_write(id).unwrap()[7] = 1;
        mtr.commit().unwrap();
        let log = log_from(&pool, start);
        assert!(
            matches!(&log[0].1, Record::PageImage { page, bytes } if *page == id && bytes[7] == 1)
        );
        assert_eq!(log[1].1, Record::MtrEnd);
    }

    /// A dropped (failed) mtr un-marks the pages it imaged, so the next
    /// change to such a page is still logged in full.
    #[test]
    fn dropped_mtr_unmarks_imaged_pages() {
        let d = SimDisk::new(1);
        let pool = sim_pool(&d, 32);
        let id = alloc(&pool, 1, 3)[0];
        pool.checkpoint().unwrap(); // clears `imaged`
        {
            let mtr = pool.mtr();
            mtr.fetch_write(id).unwrap()[7] = 1;
            assert!(pool.imaged.lock().unwrap().contains(&id));
            // dropped without commit
        }
        assert!(!pool.imaged.lock().unwrap().contains(&id));
        assert_eq!(page(&pool, id)[7], 3, "the change was undone");
        let start = pool.wal().end_lsn();
        let mtr = pool.mtr();
        mtr.fetch_write(id).unwrap()[8] = 2;
        mtr.commit().unwrap();
        let log = log_from(&pool, start);
        assert!(
            matches!(&log[0].1, Record::PageImage { page, bytes } if *page == id && bytes[8] == 2),
            "{:?}",
            log[0].1
        );
    }

    #[test]
    fn unchanged_page_logs_nothing() {
        let d = SimDisk::new(1);
        let pool = sim_pool(&d, 32);
        let id = alloc(&pool, 1, 3)[0];
        let end = pool.wal().end_lsn();
        let mtr = pool.mtr();
        drop(mtr.fetch_write(id).unwrap());
        mtr.commit().unwrap();
        assert_eq!(pool.wal().end_lsn(), end);
    }

    /// A second mtr on the same thread could wait for itself (a latch the
    /// first holds, or the gate behind a queued checkpoint): debug builds
    /// panic instead.
    #[test]
    #[cfg(debug_assertions)]
    #[should_panic(expected = "while this thread has one open")]
    fn nested_mtr_panics_in_debug() {
        let d = SimDisk::new(1);
        let pool = sim_pool(&d, 32);
        let _outer = pool.mtr();
        let _inner = pool.mtr();
    }

    /// Mtrs on different trees run at once: both threads reach the barrier
    /// with their mtr open (each holding its tree's meta page X), then
    /// commit. A pool-wide mtr mutex (as before 5c) would leave the second
    /// thread waiting at `mtr()` and the first at the barrier: the bounded
    /// join fails then rather than the test hanging.
    #[test]
    fn mtrs_on_different_trees_overlap() {
        let d = SimDisk::new(2);
        let pool = sim_pool(&d, 32);
        let mut trees: Vec<crate::BTree> = (0..2)
            .map(|_| crate::BTree::create(Arc::clone(&pool), None).unwrap())
            .collect();
        for (i, t) in trees.iter_mut().enumerate() {
            t.insert(None, b"k", &[i as u8]).unwrap();
        }
        let barrier = Arc::new(std::sync::Barrier::new(2));
        let handles: Vec<_> = trees
            .iter()
            .map(|t| {
                let (pool, barrier) = (Arc::clone(&pool), Arc::clone(&barrier));
                let meta = t.meta_page();
                std::thread::spawn(move || {
                    let mtr = pool.mtr();
                    // Held X in the memo until commit.
                    drop(mtr.fetch_write(meta).unwrap());
                    barrier.wait();
                    mtr.commit().unwrap();
                })
            })
            .collect();
        for h in handles {
            join_within(h);
        }
        for (i, t) in trees.iter().enumerate() {
            t.check_invariants().unwrap();
            assert_eq!(t.get(b"k").unwrap(), Some(vec![i as u8]));
        }
    }

    #[test]
    fn txn_record_goes_first_and_alone_is_a_group() {
        let d = SimDisk::new(1);
        let pool = sim_pool(&d, 32);
        let id = alloc(&pool, 1, 3)[0];
        let start = pool.wal().end_lsn();
        let mtr = pool.mtr();
        mtr.set_txn_record(Record::Commit { txn: 8 });
        mtr.fetch_write(id).unwrap()[0] = 0xEE;
        mtr.commit().unwrap();
        let mtr = pool.mtr();
        mtr.set_txn_record(Record::Commit { txn: 9 });
        let end = mtr.commit().unwrap();
        let recs: Vec<Record> = log_from(&pool, start).into_iter().map(|(_, r)| r).collect();
        assert_eq!(recs.len(), 5);
        assert_eq!(recs[0], Record::Commit { txn: 8 });
        assert!(matches!(&recs[1], Record::PageDiff { page, .. } if *page == id));
        assert_eq!(recs[2], Record::MtrEnd);
        assert_eq!(recs[3], Record::Commit { txn: 9 });
        assert_eq!(recs[4], Record::MtrEnd);
        assert_eq!(log_from(&pool, end)[0], (end, Record::MtrEnd));
    }

    #[test]
    fn dropped_mtr_restores_pages() {
        let d = SimDisk::new(1);
        let pool = sim_pool(&d, 32);
        let ids = alloc(&pool, 3, 10);
        let (a, b, c) = (ids[0], ids[1], ids[2]);
        let mtr = pool.mtr();
        mtr.free_page(c).unwrap();
        mtr.commit().unwrap();

        let before: Vec<PageBuf> = [PageId::HEADER, a, b, c]
            .iter()
            .map(|&id| page(&pool, id))
            .collect();
        let count = pool.page_count();
        let head = free_head(&pool);
        assert_eq!(head, c.0);
        let end = pool.wal().end_lsn();
        let imaged = pool.imaged.lock().unwrap().clone();

        let grown = {
            let mtr = pool.mtr();
            mtr.fetch_write(a).unwrap()[0..4].copy_from_slice(b"AAAA");
            mtr.fetch_write(b).unwrap()[500] = 0xBB;
            let popped = mtr.new_page().unwrap();
            assert_eq!(popped.page_id(), c);
            drop(popped);
            let mut g = mtr.new_page().unwrap();
            assert_eq!(g.page_id(), PageId(count));
            g[0] = 1;
            let grown = g.page_id();
            drop(g);
            mtr.fetch_write(a).unwrap()[9] = 0xAA; // a second guard on `a`
            mtr.set_root_pointer(77).unwrap();
            assert_eq!(pool.page_count(), count + 1);
            grown
            // dropped without commit
        };

        let after: Vec<PageBuf> = [PageId::HEADER, a, b, c]
            .iter()
            .map(|&id| page(&pool, id))
            .collect();
        assert!(before == after, "page bytes restored");
        assert_eq!(pool.page_count(), count);
        assert_eq!(pool.root_pointer(), 0);
        assert_eq!(free_head(&pool), head);
        assert_eq!(pool.wal().end_lsn(), end, "nothing appended");
        assert_eq!(*pool.imaged.lock().unwrap(), imaged);
        assert!(!pool.is_cached(grown), "rolled-back growth is unmapped");
        assert!(matches!(
            pool.fetch_read(grown),
            Err(Error::PageOutOfBounds(_))
        ));

        // The free list still works: the next allocation pops `c`.
        let mtr = pool.mtr();
        assert_eq!(mtr.new_page().unwrap().page_id(), c);
        mtr.commit().unwrap();
        assert_eq!(free_head(&pool), 0);
    }

    #[test]
    fn pages_pinned_until_commit() {
        let d = SimDisk::new(1);
        let pool = sim_pool(&d, MIN_CAPACITY);
        assert_eq!(MIN_CAPACITY, 32);
        let mut ids = Vec::new();
        for i in 0..6 {
            ids.extend(alloc(&pool, 10, i * 10));
        }
        pool.flush_all().unwrap();
        let (touched, others) = ids.split_at(20);
        let mtr = pool.mtr();
        for &id in touched {
            mtr.fetch_write(id).unwrap()[1] ^= 0xFF;
        }
        for &id in &others[..40] {
            drop(pool.fetch_read(id).unwrap());
        }
        for &id in touched {
            assert!(pool.is_cached(id), "{id:?} evicted before commit");
        }
        mtr.commit().unwrap();
    }

    #[test]
    fn eviction_flushes_log_first() {
        let d = SimDisk::new(7);
        let pool = sim_pool(&d, MIN_CAPACITY);
        let mut ids = alloc(&pool, 8, 0);
        let mut x: u64 = 12345;
        for round in 0..300u32 {
            let mtr = pool.mtr();
            let mut ops: Vec<u64> = (0..3)
                .map(|_| {
                    x ^= x << 13;
                    x ^= x >> 7;
                    x ^= x << 17;
                    x
                })
                .collect();
            // Writes before allocations: once the mtr holds the header
            // (`Level::Alloc`), no other page may be latched.
            ops.sort_by_key(|x| x.is_multiple_of(4));
            for x in ops {
                if x.is_multiple_of(4) {
                    let mut g = mtr.new_page().unwrap();
                    g[0..4].copy_from_slice(&round.to_le_bytes());
                    ids.push(g.page_id());
                } else {
                    let id = ids[(x as usize / 4) % ids.len()];
                    let mut g = mtr.fetch_write(id).unwrap();
                    let at = (x as usize >> 8) % PAGE_USABLE;
                    g[at] = g[at].wrapping_add(1);
                }
            }
            mtr.commit().unwrap();
        }
        assert!(ids.len() > 2 * MIN_CAPACITY, "the pool must have evicted");

        let check = |data: &mut dyn FileIo, durable: Lsn| {
            let n = data.len().unwrap() / PAGE_SIZE as u64;
            assert!(n > 1, "evictions wrote pages");
            for p in 0..n {
                let mut buf = [0u8; PAGE_SIZE];
                data.read_at(p * PAGE_SIZE as u64, &mut buf).unwrap();
                assert!(
                    page_lsn(&buf) < durable,
                    "page {p} has lsn {} but the log is durable only to {durable}",
                    page_lsn(&buf)
                );
            }
        };
        check(&mut d.file("data"), pool.wal().durable_lsn());
        d.crash();
        let wal = Wal::open(Box::new(d.file("wal"))).unwrap();
        check(&mut d.file("data"), wal.end_lsn());
    }

    #[test]
    fn free_then_alloc_reuses_page() {
        let d = SimDisk::new(1);
        let pool = sim_pool(&d, 32);
        let ids = alloc(&pool, 3, 0x40);
        let count = pool.page_count();
        let mtr = pool.mtr();
        mtr.free_page(ids[1]).unwrap();
        mtr.commit().unwrap();
        assert_eq!(free_head(&pool), ids[1].0);
        let mtr = pool.mtr();
        let g = mtr.new_page().unwrap();
        assert_eq!(g.page_id(), ids[1]);
        assert!(
            g[..PAGE_USABLE].iter().all(|&b| b == 0),
            "fresh page is zeroed"
        );
        drop(g);
        mtr.commit().unwrap();
        assert_eq!(pool.page_count(), count);
        assert_eq!(free_head(&pool), 0);
    }

    #[test]
    fn free_page_rejects_pinned_and_bad_ids() {
        let d = SimDisk::new(1);
        let pool = sim_pool(&d, 32);
        let id = alloc(&pool, 1, 1)[0];
        let held = crate::test_util::hold_pages(&pool, &[id]);
        let mtr = pool.mtr();
        assert!(matches!(mtr.free_page(id), Err(Error::PagePinned(x)) if x == id));
        assert!(matches!(
            mtr.free_page(PageId::HEADER),
            Err(Error::PageOutOfBounds(_))
        ));
        assert!(matches!(
            mtr.free_page(PageId(999)),
            Err(Error::PageOutOfBounds(_))
        ));
        drop(mtr);
        drop(held);
        let mtr = pool.mtr();
        mtr.free_page(id).unwrap();
        mtr.commit().unwrap();
    }

    /// Freeing a page while this mtr's own guard on it is alive is refused,
    /// as freeing a page someone else holds is.
    #[test]
    fn free_page_rejects_own_live_guard() {
        let d = SimDisk::new(1);
        let pool = sim_pool(&d, 32);
        let id = alloc(&pool, 1, 1)[0];
        let mtr = pool.mtr();
        let mut g = mtr.fetch_write(id).unwrap();
        g[0] = 7;
        assert!(matches!(mtr.free_page(id), Err(Error::PagePinned(x)) if x == id));
        drop(g);
        mtr.free_page(id).unwrap();
        mtr.commit().unwrap();
        assert_eq!(free_head(&pool), id.0);
    }

    /// A fetch that panics because a guard on the page is alive leaves the
    /// memo's guard count as it was: the mtr then drops (rolls back)
    /// cleanly instead of tripping its "no guard outlives" check.
    #[test]
    fn panicking_fetch_keeps_guard_count() {
        let d = SimDisk::new(1);
        let pool = sim_pool(&d, 32);
        let p = alloc(&pool, 1, 5)[0];
        let mtr = pool.mtr();
        let mut g = mtr.fetch_write(p).unwrap();
        g[0] = 6;
        let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            drop(mtr.fetch_write(p));
        }));
        let msg = r.expect_err("a second writer on the page panics");
        let msg = msg
            .downcast_ref::<&str>()
            .map(|s| s.to_string())
            .or_else(|| msg.downcast_ref::<String>().cloned())
            .unwrap_or_default();
        assert!(msg.contains("written while in use"), "{msg}");
        drop(g);
        drop(mtr); // rollback: must not panic
        assert_eq!(page(&pool, p)[0], 5, "rolled back");
        assert_accounting(&pool, &[p]);
    }

    /// Spawns a thread that reads page `id` through the pool and, once it
    /// has read it and dropped its guard, sends its first byte and page LSN.
    fn spawn_reader(pool: &Arc<BufferPool>, id: PageId) -> mpsc::Receiver<(u8, Lsn)> {
        let (tx, rx) = mpsc::channel();
        let pool = Arc::clone(pool);
        std::thread::spawn(move || {
            let seen = {
                let g = pool.fetch_read(id).unwrap();
                (g[0], page_lsn(&g))
            };
            let _ = tx.send(seen);
        });
        rx
    }

    /// A dropped guard leaves the page X-latched in the mtr's memo: another
    /// thread's read waits until the mtr commits, then sees the change.
    #[test]
    fn guard_drop_keeps_latch_until_commit() {
        let d = SimDisk::new(1);
        let pool = sim_pool(&d, 32);
        let p = alloc(&pool, 1, 3)[0];
        let mtr = pool.mtr();
        mtr.fetch_write(p).unwrap()[0] = 0xAB; // the guard drops here
        let read = spawn_reader(&pool, p);
        wait_blocked(&pool, p, &read);
        mtr.commit().unwrap();
        let (b, _) = read
            .recv_timeout(GUARD)
            .expect("the reader ran after commit");
        assert_eq!(b, 0xAB, "the reader sees the committed change");
        assert_accounting(&pool, &[p]);
    }

    /// Waits until a thread is blocked on page `id`'s latch, then checks
    /// the reader `read` has not got the page.
    fn wait_blocked(pool: &BufferPool, id: PageId, read: &mpsc::Receiver<(u8, Lsn)>) {
        let frame = pool.frame_of(id).expect("the page is cached");
        crate::test_util::wait_for(|| pool.frame(frame).waiters() > 0);
        assert!(
            matches!(read.try_recv(), Err(mpsc::TryRecvError::Empty)),
            "a reader got the page while the mtr holds it"
        );
    }

    /// A reader blocked on a page changed by an mtr that then rolls back
    /// gets the page's before-image, never the discarded change.
    #[test]
    fn rolled_back_mtr_reader_sees_before_image() {
        let d = SimDisk::new(1);
        let pool = sim_pool(&d, 32);
        let p = alloc(&pool, 1, 3)[0];
        let lsn = page_lsn(&page(&pool, p));
        let mtr = pool.mtr();
        mtr.fetch_write(p).unwrap()[0] = 0xEE;
        let read = spawn_reader(&pool, p);
        wait_blocked(&pool, p, &read);
        drop(mtr); // rollback
        let seen = read
            .recv_timeout(GUARD)
            .expect("the reader ran after the rollback");
        assert_eq!(seen, (3, lsn), "the before-image and its LSN");
        assert_accounting(&pool, &[p]);
    }

    /// By the time another thread can read a changed page, the commit has
    /// stamped the group's end LSN into it.
    #[test]
    fn commit_stamps_lsn_before_release() {
        let d = SimDisk::new(1);
        let pool = sim_pool(&d, 32);
        let p = alloc(&pool, 1, 3)[0];
        let mtr = pool.mtr();
        mtr.fetch_write(p).unwrap()[0] = 0xCD;
        let read = spawn_reader(&pool, p);
        wait_blocked(&pool, p, &read);
        let end = mtr.commit().unwrap();
        let (b, lsn) = read
            .recv_timeout(GUARD)
            .expect("the reader ran after commit");
        assert_eq!((b, lsn), (0xCD, end), "the change and its end LSN");
        assert_accounting(&pool, &[p]);
    }

    /// Concurrent mtrs share a pool too small for both of them: the second
    /// finds every frame pinned by the first, waits for a frame (bounded,
    /// `FRAME_WAIT`) instead of failing at once, and goes on once the first
    /// commits and unpins.
    #[test]
    fn full_pool_waits_for_a_committing_mtr() {
        let d = SimDisk::new(3);
        let pool = sim_pool(&d, MIN_CAPACITY);
        // The wait is a guard here, not a timing assumption.
        pool.set_frame_wait(GUARD);
        let ids: Vec<PageId> = (0..4).flat_map(|i| alloc(&pool, 10, i * 10)).collect();
        pool.flush_all().unwrap();
        let (first, second) = ids.split_at(20);
        let (go_tx, go_rx) = mpsc::channel::<()>();
        let (ready_tx, ready_rx) = mpsc::channel::<()>();
        let a = {
            let (pool, first) = (Arc::clone(&pool), first.to_vec());
            std::thread::spawn(move || {
                let mtr = pool.mtr();
                for &id in &first {
                    mtr.fetch_write(id).unwrap()[0] = 0xA1;
                }
                ready_tx.send(()).unwrap();
                go_rx.recv_timeout(GUARD).unwrap();
                mtr.commit().unwrap();
            })
        };
        ready_rx.recv_timeout(GUARD).unwrap();
        let b = {
            let (pool, second) = (Arc::clone(&pool), second.to_vec());
            std::thread::spawn(move || {
                let mtr = pool.mtr();
                for &id in &second {
                    mtr.fetch_write(id).unwrap()[0] = 0xB2;
                }
                mtr.commit().unwrap();
            })
        };
        crate::test_util::wait_for(|| pool.frame_waiters() > 0);
        go_tx.send(()).unwrap();
        join_within(a);
        join_within(b);
        assert!(first.iter().all(|&id| page(&pool, id)[0] == 0xA1));
        assert!(second.iter().all(|&id| page(&pool, id)[0] == 0xB2));
        assert_accounting(&pool, &ids);
    }

    /// With every frame pinned by the only mtr, nobody can free one: the
    /// fetch fails with `PoolExhausted` once the bounded wait is over, and
    /// the mtr rolls back cleanly.
    #[test]
    fn exhausted_pool_fails_after_bounded_wait() {
        let d = SimDisk::new(4);
        let pool = sim_pool(&d, MIN_CAPACITY);
        pool.set_frame_wait(Duration::from_millis(50));
        let ids: Vec<PageId> = (0..4).flat_map(|i| alloc(&pool, 9, i * 9)).collect();
        pool.flush_all().unwrap();
        let before: Vec<u8> = ids.iter().map(|&id| page(&pool, id)[0]).collect();
        let mtr = pool.mtr();
        let mut failed = None;
        for &id in &ids {
            match mtr.fetch_write(id) {
                Ok(mut g) => g[0] = 0xEE,
                Err(e) => {
                    failed = Some(e);
                    break;
                }
            }
        }
        assert!(matches!(failed, Some(Error::PoolExhausted)), "{failed:?}");
        drop(mtr);
        let after: Vec<u8> = ids.iter().map(|&id| page(&pool, id)[0]).collect();
        assert_eq!(after, before, "rolled back");
        assert_accounting(&pool, &ids);
    }

    /// An X latch on a page the mtr did not change can be released before
    /// commit: a reader then gets the page while the mtr is still open.
    #[test]
    fn release_early_unmodified() {
        let d = SimDisk::new(1);
        let pool = sim_pool(&d, 32);
        let ids = alloc(&pool, 2, 3);
        let (p, q) = (ids[0], ids[1]);
        let mtr = pool.mtr();
        mtr.fetch_write(q).unwrap()[0] = 9; // the mtr does change something
        assert_eq!(mtr.fetch_write(p).unwrap()[0], 3); // read, not changed
        mtr.release_early(p);
        let (b, _) = spawn_reader(&pool, p)
            .recv_timeout(GUARD)
            .expect("the reader runs before commit");
        assert_eq!(b, 3);
        mtr.commit().unwrap();
        assert_eq!(page(&pool, q)[0], 9);
        assert_eq!(pool.pin_count(p), 0, "the early release unpinned it");
        assert_accounting(&pool, &ids);
    }

    /// Releasing a page the mtr changed would publish an unlogged change.
    #[test]
    #[cfg(debug_assertions)]
    #[should_panic(expected = "release of modified page")]
    fn release_early_modified_panics_in_debug() {
        let d = SimDisk::new(1);
        let pool = sim_pool(&d, 32);
        let p = alloc(&pool, 1, 3)[0];
        let mtr = pool.mtr();
        mtr.fetch_write(p).unwrap()[0] = 4;
        mtr.release_early(p);
    }

    /// A page S-latched through the mtr stays latched after its guard
    /// drops (no writer gets it), but other readers share it.
    #[test]
    fn fetch_read_in_mtr_shares_with_readers() {
        let d = SimDisk::new(1);
        let pool = sim_pool(&d, 32);
        let p = alloc(&pool, 1, 3)[0];
        let mtr = pool.mtr();
        assert_eq!(mtr.fetch_read(p).unwrap()[0], 3); // the guard drops here
        let (b, _) = spawn_reader(&pool, p)
            .recv_timeout(GUARD)
            .expect("another reader shares the S latch");
        assert_eq!(b, 3);
        let frame = pool.pin_page(p, true).unwrap();
        let x = {
            let pool = Arc::clone(&pool);
            std::thread::spawn(move || {
                let got = pool.frame(frame).try_lock_x(Level::Page);
                if got {
                    pool.frame(frame).unlock_x(Level::Page);
                }
                got
            })
        };
        assert!(!join_within(x), "the memo still holds S");
        // A second read in the mtr reuses the held latch.
        assert_eq!(mtr.fetch_read(p).unwrap()[0], 3);
        mtr.commit().unwrap();
        let x = {
            let pool = Arc::clone(&pool);
            std::thread::spawn(move || {
                let got = pool.frame(frame).try_lock_x(Level::Page);
                if got {
                    pool.frame(frame).unlock_x(Level::Page);
                }
                got
            })
        };
        assert!(join_within(x), "commit released S");
        pool.unpin(frame);
        assert_eq!(pool.pin_count(p), 0);
        assert_accounting(&pool, &[p]);
    }

    /// An mtr that holds a page S cannot take it X: it would wait for
    /// itself. That is a caller bug, so it panics.
    #[test]
    #[should_panic(expected = "S-latched in this mtr")]
    fn fetch_write_after_fetch_read_panics() {
        let d = SimDisk::new(1);
        let pool = sim_pool(&d, 32);
        let p = alloc(&pool, 1, 3)[0];
        let mtr = pool.mtr();
        drop(mtr.fetch_read(p).unwrap());
        let _ = mtr.fetch_write(p);
    }

    #[test]
    fn diff_merges_runs_within_16_bytes() {
        let old = vec![0u8; 300];
        let mut new = old.clone();
        new[10] = 1;
        new[27] = 2; // gap of 16 bytes (11..27): merged
        new[50] = 3; // gap of 22 bytes: separate
        new[299] = 4;
        assert_eq!(
            diff_ranges(&old, &new),
            vec![
                (10, {
                    let mut v = vec![0u8; 18];
                    v[0] = 1;
                    v[17] = 2;
                    v
                }),
                (50, vec![3]),
                (299, vec![4]),
            ]
        );
        assert!(diff_ranges(&old, &old).is_empty());
    }

    /// One mtr logging two diffs each for a node page and the header.
    /// Returns (page, pre-mtr page and header, group records, end LSN).
    fn two_diff_group(pool: &BufferPool) -> (PageId, PageBuf, PageBuf, Vec<(Lsn, Record)>, Lsn) {
        let id = alloc(pool, 1, 0)[0];
        let (pre, pre_h) = (page(pool, id), page(pool, PageId::HEADER));
        let start = pool.wal().end_lsn();
        let mtr = pool.mtr();
        mtr.fetch_write(id).unwrap()[10] = 1;
        mtr.set_root_pointer(5).unwrap();
        {
            let mut g = mtr.fetch_write(id).unwrap();
            g[10] = 2;
            g[300] = 3;
        }
        mtr.set_root_pointer(6).unwrap();
        let end = mtr.commit().unwrap();
        let group: Vec<(Lsn, Record)> = log_from(pool, start)
            .into_iter()
            .filter(|(l, _)| *l < end)
            .collect();
        let count = |want: PageId| {
            group
                .iter()
                .filter(|(_, r)| matches!(r, Record::PageDiff { page, .. } if *page == want))
                .count()
        };
        assert_eq!(count(id), 2, "two diffs for the page");
        assert_eq!(count(PageId::HEADER), 2, "two diffs for the header");
        (id, pre, pre_h, group, end)
    }

    #[test]
    fn redo_group_applies_every_record_of_a_page() {
        let d = SimDisk::new(1);
        let pool = sim_pool(&d, 32);
        let (id, pre, pre_h, group, end) = two_diff_group(&pool);
        let (post, post_h) = (page(&pool, id), page(&pool, PageId::HEADER));
        pool.overwrite_page(id, &pre);
        pool.overwrite_page(PageId::HEADER, &pre_h);
        assert_eq!(pool.root_pointer(), 0);
        let log_end = pool.wal().end_lsn();

        pool.redo_group(&group, end).unwrap();
        assert!(page(&pool, id) == post, "page bytes after redo");
        assert!(page(&pool, PageId::HEADER) == post_h, "header after redo");
        assert_eq!(page_lsn(&page(&pool, id)), end);
        assert_eq!(pool.root_pointer(), 6);
        assert_eq!(pool.wal().end_lsn(), log_end, "redo logs nothing");
    }

    #[test]
    fn redo_group_twice_is_idempotent() {
        let d = SimDisk::new(1);
        let pool = sim_pool(&d, 32);
        let (id, pre, pre_h, group, end) = two_diff_group(&pool);
        let post = page(&pool, id);
        pool.overwrite_page(id, &pre);
        pool.overwrite_page(PageId::HEADER, &pre_h);
        pool.redo_group(&group, end).unwrap();
        pool.redo_group(&group, end).unwrap();
        assert!(page(&pool, id) == post);
        assert_eq!(pool.root_pointer(), 6);
    }

    #[test]
    fn redo_group_skips_page_already_at_end_lsn() {
        let d = SimDisk::new(1);
        let pool = sim_pool(&d, 32);
        let (id, _, _, group, end) = two_diff_group(&pool);
        let mut marked = [0xC3u8; PAGE_SIZE];
        crate::page::set_page_lsn(&mut marked, end);
        pool.overwrite_page(id, &marked);
        pool.redo_group(&group, end).unwrap();
        assert!(
            page(&pool, id) == marked,
            "a page at the group's end LSN is untouched"
        );
        // A page image is always replayed (a torn page can carry a newer
        // LSN), and the page LSN becomes the group's end.
        let bytes = Box::new([7u8; PAGE_USABLE]);
        pool.redo_group(&[(end - 1, Record::PageImage { page: id, bytes })], end)
            .unwrap();
        let got = page(&pool, id);
        assert!(got[..PAGE_USABLE].iter().all(|&b| b == 7));
        assert_eq!(page_lsn(&got), end);
    }
}
