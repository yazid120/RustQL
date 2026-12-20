//! Mini-transactions: InnoDB's unit of atomic, logged page change.
//!
//! Every page change happens inside an [`Mtr`]: `fetch_write`, `new_page`,
//! `free_page` and `set_root_pointer` are the only write paths.
//!
//! # How changes are recorded
//!
//! - `fetch_write` pins the page, takes its frame write lock and copies the
//!   page as the guard's *start* bytes. The first copy taken of a page in
//!   this mtr is also kept as its *before* snapshot, for rollback.
//! - When an [`MtrGuard`] drops, its start bytes are diffed against the page
//!   over `0..PAGE_USABLE` (never the LSN trailer). Changed runs separated by
//!   16 bytes or less merge into one range. A change queues a `PageDiff`, or a
//!   `PageImage` if the page is not in the pool's `imaged` set (which it then
//!   joins). A fresh page from `new_page` always gets a `PageImage`: its bytes
//!   on disk are not what it starts from. The guard's pin then passes to the
//!   mtr (one pin per changed page), so the page cannot be evicted before its
//!   records are in the log. An unchanged guard just unpins.
//! - `commit` appends the optional transaction record, the queued page
//!   records and `MtrEnd` as one group, stamps the LSN of that `MtrEnd` (the
//!   returned "end LSN") into every changed page's trailer, then unpins.
//!   Recovery's redo applies a group's diffs to a page whose LSN is below the
//!   group's `MtrEnd`, so a later group's records (all above it) are never
//!   mistaken for applied.
//! - Dropping an mtr without `commit` restores every changed page's before
//!   snapshot (header and free-list pages included), un-marks the pages it
//!   added to `imaged`, appends nothing and unpins. A page it grew the file
//!   by is unmapped again.
//!
//! An mtr belongs to one thread (single writer). Lock order is the pool's:
//! a guard drop holds its frame lock, then takes the `imaged` and pool
//! mutexes; `commit` takes the WAL mutex alone (inside `append`), then frame
//! locks one at a time, then the pool mutex.
//!
//! An mtr holds the pool's mtr mutex from creation until it commits or
//! drops, so mtrs run one at a time, pool-wide: a thread never opens an
//! mtr while it has one open (debug builds check it). Inside it, the mtr
//! holds the pool's checkpoint gate shared from creation until it
//! commits or drops, so a checkpoint (which takes the gate exclusively)
//! waits for every mtr in progress. The gate is not reentrant against a
//! waiting checkpoint: a thread never opens an mtr while it holds one, nor
//! checkpoints while it holds one. The gate guard counts in the thread's
//! latch count (`crate::lock`), so a row-lock request that may wait, made
//! inside an mtr, trips the debug check.

use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::ops::{Deref, DerefMut};
use std::sync::{MutexGuard, PoisonError, RwLockReadGuard, RwLockWriteGuard};

use crate::buffer::BufferPool;
use crate::disk::{HDR_FREE_HEAD, HDR_PAGE_COUNT, HDR_ROOT, read_u64};
use crate::error::{Error, Result};
use crate::lock::Latched;
use crate::page::{PAGE_USABLE, PageBuf, PageId, set_page_lsn};
use crate::wal::{Lsn, Record};

/// Changed runs closer than this many bytes merge into one diff range.
const MERGE_GAP: usize = 16;

/// A page this mtr has fetched for writing.
struct Entry {
    frame: usize,
    /// The page as it was when this mtr first fetched it.
    before: Box<PageBuf>,
    /// The mtr holds one pin on the page: it changed it.
    pinned: bool,
    /// The page was appended to the file by this mtr's `new_page`.
    grown: bool,
}

#[derive(Default)]
struct State {
    pages: HashMap<PageId, Entry>,
    records: Vec<Record>,
    txn: Option<Record>,
    /// Pages this mtr added to the pool's `imaged` set.
    newly_imaged: Vec<PageId>,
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
    /// The pool's mtr mutex, held for the mtr's life (taken before the
    /// gate, released after it): mtrs run one at a time.
    _serial: Serial<'a>,
}

thread_local! {
    /// Whether this thread has an mtr open (see `Serial`).
    static MTR_OPEN: Cell<bool> = const { Cell::new(false) };
}

/// The pool's mtr mutex guard, marking this thread as having an mtr open
/// for its life. Opening a second mtr on the thread would wait for the
/// first forever: debug builds panic instead.
struct Serial<'a> {
    _guard: MutexGuard<'a, ()>,
}

impl<'a> Serial<'a> {
    fn new(pool: &'a BufferPool) -> Serial<'a> {
        debug_assert!(
            !MTR_OPEN.with(Cell::get),
            "an mtr is opened while this thread has one open"
        );
        let guard = pool.mtr_lock.lock().unwrap_or_else(PoisonError::into_inner);
        MTR_OPEN.with(|o| o.set(true));
        Serial { _guard: guard }
    }
}

impl Drop for Serial<'_> {
    fn drop(&mut self) {
        MTR_OPEN.with(|o| o.set(false));
    }
}

impl<'a> Mtr<'a> {
    pub(crate) fn new(pool: &'a BufferPool) -> Mtr<'a> {
        let serial = Serial::new(pool);
        Mtr {
            pool,
            state: RefCell::new(State::default()),
            committed: Cell::new(false),
            _gate: Latched::new(pool.gate.read().unwrap_or_else(PoisonError::into_inner)),
            _serial: serial,
        }
    }

    /// The pool this mtr changes.
    pub(crate) fn pool(&self) -> &'a BufferPool {
        self.pool
    }

    /// Pins page `id` and returns an exclusive, logged guard on its bytes.
    pub fn fetch_write(&self, id: PageId) -> Result<MtrGuard<'_>> {
        self.fetch(id, false)
    }

    fn fetch(&self, id: PageId, fresh: bool) -> Result<MtrGuard<'_>> {
        let frame = self.pool.pin_page(id, true)?;
        let guard = self
            .pool
            .frame(frame)
            .write()
            .unwrap_or_else(PoisonError::into_inner);
        let start = Box::new(**guard);
        let created = {
            let mut st = self.state.borrow_mut();
            let created = !st.pages.contains_key(&id);
            if created {
                st.pages.insert(
                    id,
                    Entry {
                        frame,
                        before: start.clone(),
                        pinned: false,
                        grown: false,
                    },
                );
            }
            created
        };
        Ok(MtrGuard {
            mtr: self,
            id,
            frame,
            start,
            fresh,
            created,
            guard: Some(guard),
        })
    }

    /// Allocates a page: pops the free list, else grows `page_count`. The
    /// page starts as zeros (bytes `0..PAGE_USABLE`) and is logged as a
    /// `PageImage`. The header change is logged too.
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
            // (a live guard of ours, another holder) means a corrupt free
            // list, and fetching it could self-deadlock.
            let ours = self
                .state
                .borrow()
                .pages
                .get(&PageId(head))
                .is_some_and(|e| e.pinned);
            if self.pool.pin_count(PageId(head)) > usize::from(ours) {
                return Err(Error::Corrupt(format!("free page {head} is in use")));
            }
            let mut g = self.fetch(PageId(head), true)?;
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
        let mut g = self.fetch(id, true)?;
        if let Some(e) = self.state.borrow_mut().pages.get_mut(&id) {
            e.grown = true;
        }
        g[..PAGE_USABLE].fill(0);
        Ok(g)
    }

    /// Pushes page `id` onto the free list: its bytes `0..8` get the old
    /// head, and the header's `free_list_head` becomes `id`. Fails with
    /// `PagePinned` if anyone else holds the page.
    pub fn free_page(&self, id: PageId) -> Result<()> {
        if id == PageId::HEADER {
            return Err(Error::PageOutOfBounds(id));
        }
        let mut h = self.fetch_write(PageId::HEADER)?;
        if id.0 >= read_u64(&h[..], HDR_PAGE_COUNT) {
            return Err(Error::PageOutOfBounds(id));
        }
        let ours = self.state.borrow().pages.get(&id).is_some_and(|e| e.pinned);
        if self.pool.pin_count(id) > usize::from(ours) {
            return Err(Error::PagePinned(id));
        }
        let head = read_u64(&h[..], HDR_FREE_HEAD);
        self.fetch_write(id)?[0..8].copy_from_slice(&head.to_le_bytes());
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

    /// Appends the group (transaction record, page records, `MtrEnd`) to the
    /// log buffer, stamps the `MtrEnd`'s LSN into every changed page and
    /// unpins them. Returns that LSN, the group's end LSN. An mtr that
    /// changed nothing and has no transaction record appends nothing and
    /// returns `wal.end_lsn()`: the LSN the *next* record will get, not an
    /// `MtrEnd`'s LSN (no page was stamped with it). If the append fails the
    /// mtr rolls back.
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
            // Nothing changed, so nothing is pinned.
            self.committed.set(true);
            return Ok((None, self.pool.wal().end_lsn()));
        }
        recs.push(Record::MtrEnd);
        // On error `self` drops here and rolls back.
        let lsns = self.pool.wal().append(&recs)?;
        let end = *lsns.last().expect("one lsn per record");
        self.committed.set(true);
        let st = self.state.take();
        let mut release = Vec::with_capacity(st.pages.len());
        for (&id, e) in &st.pages {
            debug_assert!(e.pinned, "no guard outlives the mtr");
            let mut g = self
                .pool
                .frame(e.frame)
                .write()
                .unwrap_or_else(PoisonError::into_inner);
            set_page_lsn(&mut g, end);
            drop(g);
            release.push((e.frame, id, false));
        }
        self.pool.mtr_release(&release);
        Ok((has_txn.then_some(lsns[0]), end))
    }
}

impl Drop for Mtr<'_> {
    /// Rollback: restores every changed page, appends nothing, unpins.
    fn drop(&mut self) {
        if self.committed.get() {
            return;
        }
        let st = self.state.take();
        let mut release = Vec::with_capacity(st.pages.len());
        for (&id, e) in &st.pages {
            let mut g = self
                .pool
                .frame(e.frame)
                .write()
                .unwrap_or_else(PoisonError::into_inner);
            **g = *e.before;
            if id == PageId::HEADER {
                self.pool.refresh_header(&g);
            }
            drop(g);
            release.push((e.frame, id, e.grown));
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
        self.pool.mtr_release(&release);
    }
}

/// Exclusive access to a page inside an mtr. Dropping it logs the change
/// (see the module docs) and releases the frame lock.
pub struct MtrGuard<'m> {
    mtr: &'m Mtr<'m>,
    id: PageId,
    frame: usize,
    /// The page as it was when this guard was taken.
    start: Box<PageBuf>,
    /// A fresh page from `new_page`: always logged as a `PageImage`.
    fresh: bool,
    /// This guard created the mtr's entry for the page.
    created: bool,
    guard: Option<RwLockWriteGuard<'m, Box<PageBuf>>>,
}

impl MtrGuard<'_> {
    pub fn page_id(&self) -> PageId {
        self.id
    }
}

impl Deref for MtrGuard<'_> {
    type Target = PageBuf;

    fn deref(&self) -> &PageBuf {
        self.guard.as_ref().expect("guard held until drop")
    }
}

impl DerefMut for MtrGuard<'_> {
    fn deref_mut(&mut self) -> &mut PageBuf {
        self.guard.as_mut().expect("guard held until drop")
    }
}

impl Drop for MtrGuard<'_> {
    fn drop(&mut self) {
        let guard = self.guard.take().expect("guard held until drop");
        let pool = self.mtr.pool;
        let ranges = diff_ranges(&self.start[..PAGE_USABLE], &guard[..PAGE_USABLE]);
        let mut st = self.mtr.state.borrow_mut();
        if !self.fresh && ranges.is_empty() {
            drop(guard);
            pool.unpin(self.frame);
            if self.created && st.pages.get(&self.id).is_some_and(|e| !e.pinned) {
                st.pages.remove(&self.id);
            }
            return;
        }
        let first_image = pool
            .imaged
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(self.id);
        if first_image {
            st.newly_imaged.push(self.id);
        }
        let rec = if first_image || self.fresh {
            let bytes: Box<[u8; PAGE_USABLE]> = guard[..PAGE_USABLE]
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
            pool.refresh_header(&guard);
        }
        let entry = st.pages.get_mut(&self.id).expect("entry made by fetch");
        // Still under the frame lock: the page is marked as held by an mtr
        // before anyone else can see the change.
        pool.mtr_keep(self.frame, entry.pinned);
        entry.pinned = true;
        drop(guard);
    }
}

/// The changed runs of `new` against `old` (same length, at most 64 KiB),
/// as `(offset, new bytes)`. Runs separated by `MERGE_GAP` bytes or less
/// are merged, carrying the unchanged bytes between them.
pub(crate) fn diff_ranges(old: &[u8], new: &[u8]) -> Vec<(u16, Vec<u8>)> {
    debug_assert_eq!(old.len(), new.len());
    let mut runs: Vec<(usize, usize)> = Vec::new();
    let mut i = 0;
    while i < old.len() {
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
    use crate::test_util::sim_pool;
    use crate::wal::{Lsn, Record, Wal};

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

    #[test]
    fn bootstrap_writes_header_through_log() {
        let d = SimDisk::new(1);
        let pool = sim_pool(&d, 32);
        // The header and the transaction-system page.
        assert_eq!(pool.page_count(), 2);
        assert_eq!(pool.root_pointer(), 0);
        let h = page(&pool, PageId::HEADER);
        assert_eq!(&h[0..8], b"RUSTQL\0\x01");
        assert_eq!(u32::from_le_bytes(h[8..12].try_into().unwrap()), 3);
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

    /// A second mtr on the same thread would wait for the first's mutex
    /// forever: debug builds panic instead.
    #[test]
    #[cfg(debug_assertions)]
    #[should_panic(expected = "while this thread has one open")]
    fn nested_mtr_panics_in_debug() {
        let d = SimDisk::new(1);
        let pool = sim_pool(&d, 32);
        let _outer = pool.mtr();
        let _inner = pool.mtr();
    }

    /// Mtrs on other threads wait for the open one, then run.
    #[test]
    fn mtrs_are_serialized() {
        let d = SimDisk::new(2);
        let pool = sim_pool(&d, 32);
        let id = alloc(&pool, 1, 3)[0];
        let mtr = pool.mtr();
        mtr.fetch_write(id).unwrap()[0] = 1;
        std::thread::scope(|s| {
            let other = s.spawn(|| {
                let mtr = pool.mtr();
                let seen = mtr.fetch_write(id).unwrap()[0];
                mtr.commit().unwrap();
                seen
            });
            std::thread::sleep(std::time::Duration::from_millis(50));
            assert!(!other.is_finished(), "waits for the open mtr");
            mtr.commit().unwrap();
            assert_eq!(other.join().unwrap(), 1);
        });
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
            for _ in 0..3 {
                x ^= x << 13;
                x ^= x >> 7;
                x ^= x << 17;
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
        let held = pool.fetch_read(id).unwrap();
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
