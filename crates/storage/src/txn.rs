//! Transactions: the explicit `Txn` handle, undo through undo-log pages
//! (`crate::undo`), savepoints, and the queue of trees to drop at commit.
//!
//! # The handle
//!
//! `BufferPool::begin` returns a `Txn` and does no I/O. A transaction that
//! never writes stays in memory, as in InnoDB: it has no id, no slot in the
//! transaction-system page and no undo log, and its commit or rollback
//! writes nothing.
//!
//! # Writes
//!
//! B+tree writes take the transaction explicitly (`Option<&Txn>`; `None`
//! is redo-only). With a transaction, a write first calls `log_undo`,
//! which appends the undo record in an mtr of its own (the *undo mtr*) and
//! commits it; only then does the write open its *index mtr* and change
//! the tree. The undo record is therefore always in the log before the
//! change it describes, as in InnoDB:
//!
//! - at the transaction's first write, the undo mtr X-latches the
//!   transaction-system page and finds a free slot, takes the id from the
//!   pool's in-memory counter (`BufferPool::alloc_txn_id`; see "The
//!   transaction system" below), creates the log's first page, names it in
//!   the slot, and appends the record;
//! - every later write's undo mtr appends the record and stores the log's
//!   new end in the log's first page (`crate::undo`): the
//!   transaction-system page is not touched again until the transaction
//!   ends.
//!
//! `log_undo` stores the new state in the handle once its mtr has
//! committed; a failed undo mtr restores its pages and leaves the handle
//! as it was. A write whose index mtr then fails (an I/O error, a crash)
//! leaves an undo record whose change never happened: rollback skips it
//! (see below).
//!
//! The write computes the undo record from the record it is about to
//! change, read under the tree latch it holds (shared, as B+tree writes
//! are optimistic first: see `crate::btree`); once its index mtr has the
//! leaf, it checks the record is still that one. The caller's row lock
//! keeps it so, as the shared latch does not; a checked insert of a key
//! that is absent repeats its checks under the leaf latch instead, and a
//! race there leaves an undo record whose change never happens.
//!
//! # Commit
//!
//! One mtr appends the log to the tail of the history list and frees the
//! slot, carrying `Record::Commit { txn }`. Making the log durable through
//! it (per the `FlushPolicy`) is the commit's durability point. The trees
//! queued for dropping are then destroyed, and the pool checkpoints if its
//! log has grown too large.
//!
//! # Rollback
//!
//! `undo_to` walks the log backwards, two mtrs per record, InnoDB's order:
//! it reads the last record, applies its inverse to its tree in an index
//! mtr, logging no undo, and commits; only then does an undo mtr pop the
//! record (`undo::pop`, which frees a page the pop empties). No undo page
//! is latched while tree pages are. The inverses:
//!
//! - `Put { old: None }` deletes the key; `Version { old: None }` deletes
//!   it if its record is still the one the write made (this transaction's,
//!   with no roll pointer); once the index mtr has committed, still under
//!   the latch, the key's row locks move to the gap it leaves
//!   (`LockSys::on_remove`);
//! - `Version { old: Some(v) }` puts `v` back if the key's record points
//!   at this undo record (its roll pointer);
//! - `Put { old: Some(v) }` and `Del { old: v }` put `v` back;
//! - `CreateTree` queues the tree to be destroyed after the rollback (no
//!   undo step frees a tree's pages itself);
//! - `LeftEntry` (bookkeeping for purge) does nothing.
//!
//! **A record whose change is absent is skipped**, and that counts as
//! success: the key is absent for an insert, the record does not point at
//! the undo record for a version write (see the lock contract below for
//! the unversioned `Put` and `Del`). This covers a write whose index mtr
//! failed or never ran (a crash between the two mtrs), and a rollback step
//! that crashed between its index mtr and its pop: run again, it skips the
//! inverse and pops.
//!
//! **Unversioned trees: the caller's lock contract.** An unversioned
//! record carries no transaction id, so the `Put` and `Del` rules rest on
//! the key alone: `Put { old: None }` deletes the key if it is there, and
//! `Put { old: Some(v) }` and `Del { old: v }` put `v` back. That is right
//! only if no other transaction can write the key between the write and
//! its rollback. A failed index mtr (an I/O error, `PoolExhausted`) is an
//! ordinary state that leaves the transaction open with an undo record
//! whose change is absent, and the tree latch is released meanwhile; if
//! another transaction then wrote and committed the key, the rollback would
//! delete its key, overwrite its value, or bring back a key it deleted.
//! So a caller of the transactional `BTree::insert`, `BTree::delete` and
//! `BTree::try_insert_entry` must hold, until its transaction ends, a lock
//! that excludes every other transaction's write of the key: the schema
//! lock X (the catalog), or the row lock of the clustered row the key
//! embeds (a secondary-index entry). With it, a `Put { old: Some }` or
//! `Del` whose change is absent finds `v` there already, and putting it
//! back changes nothing.
//!
//! A rollback interrupted at any point (an I/O error, a crash) leaves a
//! shorter but consistent log, so it can simply be run again: this
//! replaces M4's compensation log records. A full rollback ends with
//! one mtr that frees the slot and the log's first page (the only page an
//! emptied log keeps), then flushes the log, then destroys the trees whose
//! creation it undid. A crash before they are destroyed leaks their pages;
//! they are unreachable, not corrupt.
//!
//! # Savepoints and the drop queue
//!
//! A `Savepoint` is the transaction's undo record count when it was taken;
//! `rollback_to(sp)` pops records until the count is back to it.
//! `drop_tree_at_commit` queues a tree, tagged with the record count; a
//! full rollback discards the queue (the drops never happened), and
//! `rollback_to(sp)` discards the entries tagged after `sp`.
//!
//! # Recovery
//!
//! After redo, every slot still taken belongs to a transaction that never
//! ended: `crate::recovery` reads its log's end from the log's first page
//! and rolls it back with `undo_to` and `finish_rollback`, as a full
//! rollback would.
//!
//! # The transaction system
//!
//! The pool keeps, under one mutex (`TxnSys`, a leaf lock, taken inside
//! the lock-system mutex at most), the ids of the active writing
//! transactions with their lock owners, the next id to be assigned, and a
//! `Weak` to every read view it made (for purge). The invariant, relative to view
//! creation: **an id is in `active` from the moment it is allocated**, so
//! any view whose `high` exceeds it lists it as active until it commits or
//! rolls back. `log_undo` allocates the id (bumping `next`) and inserts it
//! into `active` in one hold of the mutex, then arms an `ActiveId` guard.
//! The id leaves `active` once the commit mtr has committed or a full
//! rollback has finished. If the first write's undo mtr fails at any
//! later point, the guard takes the id back out of `active`; the id stays
//! burned (`next` never goes back, though the failed mtr restores the
//! header's copy), so
//! no later transaction gets it while views that count it as committed
//! exist. After a reopen a burned id may be reused: no version carries it
//! and no view survives a restart. A rollback that
//! fails (or `abandon`) leaves its id active: its versions stay in the
//! trees until the next open rolls them back. Its locks are released all
//! the same, its owner marked `NO_OWNER` first, so no implicit lock is
//! ever made in its name (see `crate::lock`).
//!
//! Ids are allocated in memory; the header's `next_txn_id` is only a
//! persisted upper bound, written a `TXN_ID_MARGIN` ahead. `TxnSys` keeps
//! `persisted`, a lower bound on the header's committed value. An id below
//! it is handed out with no page access. An id at or past it makes the
//! allocating mtr latch the header (before the mutex, as the latch order
//! requires; then the bound is checked again) and write `id +
//! TXN_ID_MARGIN` there. `persisted` is raised to that value only when the
//! mtr commits: a rolled-back mtr undoes the write, and `persisted` never
//! claims it. A checkpoint writes the exact `next` into the header and
//! lowers `persisted` to it (lowering is always safe). Open starts `next`
//! past both the header's value and every id committed in the log, so no
//! id that a version, the history list or a slot can carry is handed out
//! again: each one is below the header (the write covering it was logged
//! before the id's own first write, or the checkpoint flushed it) or in the
//! log's `Commit` records.
//!
//! A committing id leaves `active` before the commit is made durable
//! (`make_durable`, the log fsync under `FlushPolicy::Sync`), so a view
//! made in between counts the transaction as committed and reads its
//! versions although a crash could still lose it: visible before durable,
//! as in InnoDB. A transaction that acted on what it read commits later in
//! the log, so a crash that loses the first loses it too; only a client
//! outside the database can see the difference.
//!
//! # Locking
//!
//! A `Txn`'s state mutex is a leaf: nothing else is locked while it is
//! held, and it is never held across an mtr, B+tree or log call. The id
//! lives in an `Arc<AtomicU64>` (0 until the first write) so that a
//! `Snapshot` can share it. Each rollback step takes the exclusive latch
//! of the record's tree before its mtr (latch, then checkpoint gate), so
//! no reader is walking a version chain through the record it removes.
//!
//! # Row locks
//!
//! Every `Txn` takes a lock-owner id at `begin` (`crate::lock`); its row
//! locks (`lock`) are held until it ends. Commit releases them once its id
//! has left `active`; rollback, `abandon` and `Drop` once the last undo
//! step is done (or has failed: a handle that is gone must not keep its
//! locks). `rollback_to` keeps them, as InnoDB does. Its undo record
//! count (`undo`, the savepoint position) is shared with the lock system
//! as part of its deadlock weight. A `lock` that returns `Deadlock` leaves
//! the transaction open with its locks: the caller must roll it back.

use std::collections::BTreeMap;
use std::ops::Bound;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError, Weak};

use crate::btree::BTree;
use crate::buffer::BufferPool;
use crate::disk::{HDR_NEXT_TXN, read_u64};
use crate::error::{Error, Result};
use crate::latch::Level;
use crate::lock::{Implicit, Latched, LockKey, LockKind, LockMode, LockWait, Locked};
use crate::mtr::Mtr;
use crate::mvcc::{LatestVersion, ReadView, Snapshot, decode_version};
use crate::page::PageId;
use crate::undo::{self, RollPtr, UndoLog, UndoOp, UndoRec};
use crate::wal::{Lsn, Record};

/// A point inside a transaction to roll back to: its undo record count
/// when the savepoint was taken.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Savepoint(pub(crate) u64);

/// How `commit` makes its `Commit` record last.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum FlushPolicy {
    /// Write and sync the log through the `Commit` record.
    #[default]
    Sync,
    /// Write the log to the file but skip the sync: a commit survives a
    /// process crash, not a power loss.
    NoSync,
}

#[derive(Default)]
struct State {
    /// The transaction-table slot, from the first write on.
    slot: Option<usize>,
    /// The undo log, from the first write on.
    log: Option<UndoLog>,
    /// Trees to destroy at commit, each tagged with the undo record count
    /// when queued.
    drops: Vec<(u64, PageId)>,
    /// Committed, rolled back or abandoned: `Drop` does nothing.
    done: bool,
}

/// A transaction (see the module docs). `Send`; finish it with `commit` or
/// `rollback`. Dropping an unfinished `Txn` rolls it back as well as it
/// can, ignoring errors.
pub struct Txn {
    pool: Arc<BufferPool>,
    /// The transaction id, 0 until the first write.
    id: Arc<AtomicU64>,
    /// The lock-owner id, from `begin` on (see `crate::lock`).
    owner: u64,
    /// The undo record count (the savepoint position), shared with the
    /// lock system as this owner's deadlock weight.
    undo: Arc<AtomicU64>,
    state: Mutex<State>,
}

/// The pool's in-memory transaction system (see the module docs). Behind
/// `BufferPool::txns`, a leaf mutex.
#[derive(Default)]
pub(crate) struct TxnSys {
    /// The transactions that have written and not yet ended: id to lock
    /// owner (`NO_OWNER` once the transaction has released its locks
    /// without leaving: abandoned, or its rollback failed).
    active: BTreeMap<u64, u64>,
    /// The next id to be assigned: above every id handed out, burned ones
    /// included. Never decreases.
    next: u64,
    /// A lower bound on the header's `next_txn_id` as committed (in the
    /// log, or on disk since a checkpoint): ids below it may be handed out
    /// without writing the header. Raised only once the mtr that wrote the
    /// header has committed; lowered by `checkpoint`. 0 until open sets it.
    persisted: u64,
    /// Every read view made, for purge; dead ones are pruned as views are
    /// made.
    views: Vec<Weak<ReadView>>,
}

/// How far ahead of the next id the header's `next_txn_id` is written when
/// the in-memory counter reaches it (see "The transaction system" in the
/// module docs): one header write per this many ids.
pub(crate) const TXN_ID_MARGIN: u64 = 256;

/// The lock owner `TxnSys::active` names for a transaction whose locks
/// are released (lock-owner ids start at 1): no implicit lock is ever made
/// in its name.
const NO_OWNER: u64 = 0;

/// The undo record `Txn::log_undo` appended (its undo mtr committed).
pub(crate) struct UndoStep {
    id: u64,
    roll_ptr: RollPtr,
}

/// A freshly allocated id in the active set, taken back out on drop
/// unless `keep` was called (the first write committed).
struct ActiveId {
    pool: Option<Arc<BufferPool>>,
    id: u64,
}

impl ActiveId {
    fn keep(mut self) {
        self.pool = None;
    }
}

impl Drop for ActiveId {
    fn drop(&mut self) {
        if let Some(pool) = self.pool.take() {
            pool.txns().active.remove(&self.id);
        }
    }
}

/// The test hook's type.
#[cfg(test)]
pub(crate) type FirstWriteHook = std::cell::RefCell<Option<Box<dyn Fn(u64)>>>;

#[cfg(test)]
thread_local! {
    /// Test hook: called with the new id at points of a first write
    /// between the id's allocation and the end of `log_undo`.
    pub(crate) static FIRST_WRITE_HOOK: FirstWriteHook =
        std::cell::RefCell::new(None);
}

#[cfg(test)]
thread_local! {
    /// Test hook: run once by `Txn::lock` after the holder was read (and
    /// converted) and its latches released, before the request.
    pub(crate) static AFTER_CONVERT_HOOK: std::cell::RefCell<Option<Box<dyn FnOnce()>>> =
        std::cell::RefCell::new(None);
}

#[cfg(test)]
thread_local! {
    /// Test hook: run once by `Txn::holder`, with conversion asked for,
    /// after the holder was read and before `convert_implicit`.
    pub(crate) static BEFORE_CONVERT_HOOK: std::cell::RefCell<Option<Box<dyn FnOnce()>>> =
        std::cell::RefCell::new(None);
}

#[cfg(test)]
thread_local! {
    /// Test hook: when set, the next rollback step of `undo_to` fails (as
    /// if the process died there) right after its index mtr committed,
    /// before the undo mtr that pops its record. One-shot.
    pub(crate) static FAIL_BEFORE_POP: std::cell::Cell<bool> =
        const { std::cell::Cell::new(false) };
}

#[cfg(test)]
fn first_write_hook(id: u64) {
    FIRST_WRITE_HOOK.with(|h| {
        if let Some(f) = &*h.borrow() {
            f(id);
        }
    });
}

impl UndoStep {
    /// The transaction id the record was written under.
    pub(crate) fn txn_id(&self) -> u64 {
        self.id
    }

    /// Where the record just appended is.
    pub(crate) fn roll_ptr(&self) -> RollPtr {
        self.roll_ptr
    }
}

impl BufferPool {
    /// Sets how `commit` makes its record durable (default `Sync`).
    pub fn set_flush_policy(&self, policy: FlushPolicy) {
        *self.flush.lock().unwrap_or_else(PoisonError::into_inner) = policy;
    }

    /// Starts a transaction. Does no I/O: the transaction gets its id, slot
    /// and undo log at its first write. It gets its lock-owner id now, so a
    /// transaction that never writes can still take row locks.
    pub fn begin(self: &Arc<Self>) -> Txn {
        let owner = self.locks.new_owner();
        let undo = Arc::new(AtomicU64::new(0));
        self.locks.set_weight_source(owner, Arc::clone(&undo));
        Txn {
            pool: Arc::clone(self),
            id: Arc::new(AtomicU64::new(0)),
            owner,
            undo,
            state: Mutex::new(State::default()),
        }
    }

    pub(crate) fn txns(&self) -> MutexGuard<'_, TxnSys> {
        self.txns.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Starts the in-memory transaction system once recovery is done (open
    /// step 5): the next id is past both the header's `next_txn_id` and
    /// `max_txn`, the highest id committed in the log; the header's value
    /// is what is persisted.
    pub(crate) fn init_txn_sys(&self, max_txn: u64) -> Result<()> {
        let stored = read_u64(&self.fetch_read(PageId::HEADER)?[..], HDR_NEXT_TXN);
        let mut sys = self.txns();
        sys.next = sys.next.max(stored).max(max_txn + 1);
        sys.persisted = stored;
        Ok(())
    }

    /// Allocates a transaction id inside `mtr` and adds it to the active
    /// set under `owner`, in one hold of the transaction-system mutex (see
    /// the module docs). Ids come from memory. Only when the id reaches the
    /// persisted bound does `mtr` write the header's `next_txn_id`, a
    /// `TXN_ID_MARGIN` ahead; the bound follows once `mtr` commits
    /// (`Mtr::commit_lsns` calls `next_txn_persisted`), so a rollback,
    /// which undoes the write, leaves it as it was.
    pub(crate) fn alloc_txn_id(&self, mtr: &Mtr<'_>, owner: u64) -> Result<u64> {
        {
            let mut sys = self.txns();
            if sys.next < sys.persisted {
                let id = sys.next;
                sys.next = id + 1;
                sys.active.insert(id, owner);
                return Ok(id);
            }
        }
        // The header is latched before the mutex (page latch, then leaf
        // mutex), then the bound checked again: another mtr may have
        // persisted past it meanwhile. Then the header, unchanged, goes
        // back (unless this mtr held it already).
        let held = mtr.holds(PageId::HEADER);
        let mut h = mtr.fetch_write(PageId::HEADER)?;
        let (id, wrote) = {
            let mut sys = self.txns();
            let id = sys.next;
            sys.next = id + 1;
            sys.active.insert(id, owner);
            let wrote = id >= sys.persisted;
            if wrote {
                let v = read_u64(&h[..], HDR_NEXT_TXN).max(id + TXN_ID_MARGIN);
                h[HDR_NEXT_TXN..HDR_NEXT_TXN + 8].copy_from_slice(&v.to_le_bytes());
                mtr.set_next_txn_persisted(v);
            }
            (id, wrote)
        };
        drop(h);
        if !wrote && !held {
            mtr.release_early(PageId::HEADER);
        }
        Ok(id)
    }

    /// The mtr that wrote `v` into the header's `next_txn_id` has
    /// committed: ids below `v` need no header write. Called with the
    /// header still latched and the checkpoint gate held, so no other
    /// header write or checkpoint comes in between.
    pub(crate) fn next_txn_persisted(&self, v: u64) {
        let mut sys = self.txns();
        sys.persisted = sys.persisted.max(v);
    }

    /// Checkpoint: the exact counter, to be written into the header (which
    /// the checkpoint then flushes), and the new persisted bound. `None`
    /// before open has started the transaction system.
    pub(crate) fn next_txn_for_checkpoint(&self) -> Option<u64> {
        let mut sys = self.txns();
        if sys.next == 0 {
            return None;
        }
        sys.persisted = sys.next;
        Some(sys.next)
    }

    /// A read view of the transactions committed now, registered with the
    /// pool (weakly: dropping the last `Arc` unregisters it).
    pub fn read_view(&self) -> Arc<ReadView> {
        let mut sys = self.txns();
        let active: Vec<u64> = sys.active.keys().copied().collect();
        let high = sys.next;
        let view = Arc::new(ReadView {
            low: active.first().copied().unwrap_or(high),
            high,
            active,
        });
        sys.views.retain(|w| w.strong_count() > 0);
        sys.views.push(Arc::downgrade(&view));
        view
    }

    /// The read views still alive.
    pub(crate) fn live_views(&self) -> Vec<Arc<ReadView>> {
        self.txns().views.iter().filter_map(Weak::upgrade).collect()
    }

    /// Purge's horizon: whether the changes of transaction `trx`, which has
    /// committed (its log is in the history list), are visible to every
    /// live read view, so none needs anything older than them. A view made
    /// after this returns true sees `trx` too: `trx` is no longer active,
    /// and `high` only grows. An id still in `active` is never purgeable:
    /// a commit running alongside purge has pushed its log onto the
    /// history list (its commit mtr) but not yet left `active`.
    pub(crate) fn purgeable(&self, trx: u64) -> bool {
        if self.txns().active.contains_key(&trx) {
            return false;
        }
        self.live_views().iter().all(|v| v.sees(trx, 0))
    }

    /// The lock owner of transaction `trx` if it is active and still holds
    /// its locks: the holder of its records' implicit locks.
    pub(crate) fn active_owner(&self, trx: u64) -> Option<u64> {
        self.txns()
            .active
            .get(&trx)
            .copied()
            .filter(|&o| o != NO_OWNER)
    }

    /// The purge mutex, held by the history readers below: a log page they
    /// pin could not be freed by a purge running alongside
    /// (`Mtr::free_page` refuses a pinned page).
    fn no_purge(&self) -> MutexGuard<'_, ()> {
        self.purge_lock
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }

    /// The number of committed logs in the history list, awaiting purge.
    /// Waits for a running purge to finish.
    pub fn history_len(&self) -> Result<usize> {
        let _p = self.no_purge();
        undo::history_len(self, self.trx_sys())
    }

    /// Whether the history list holds any committed log (it reads only the
    /// list's head, unlike `history_len`, which walks the list). Waits for
    /// a running purge to finish.
    pub fn has_history(&self) -> Result<bool> {
        let _p = self.no_purge();
        Ok(undo::history_head(self, self.trx_sys())?.is_some())
    }

    /// Testing aid, not part of the stable API: the pages held by the undo
    /// logs of committed transactions in the history list, which stay
    /// allocated until purge frees them. Waits for a running purge to
    /// finish.
    #[doc(hidden)]
    pub fn history_pages(&self) -> Result<u64> {
        let _p = self.no_purge();
        undo::history_pages(self, self.trx_sys())
    }

    /// Makes the log last through `lsn` per the flush policy.
    pub(crate) fn make_durable(&self, lsn: Lsn) -> Result<()> {
        let policy = *self.flush.lock().unwrap_or_else(PoisonError::into_inner);
        match policy {
            FlushPolicy::Sync => self.wal().flush_to(lsn),
            FlushPolicy::NoSync => self.wal().write_to(lsn),
        }
    }

    /// Destroys every tree in `trees`, trying all of them; returns the first
    /// error.
    pub(crate) fn destroy_trees(
        self: &Arc<Self>,
        trees: impl IntoIterator<Item = PageId>,
    ) -> Result<()> {
        let mut first = Ok(());
        for meta in trees {
            let r = BTree::open(Arc::clone(self), meta).and_then(BTree::destroy);
            if first.is_ok() {
                first = r;
            }
        }
        first
    }
}

/// A lock entry one request newly created (`Txn::lock_new`), which
/// `Txn::release_new` can give back early.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NewLock {
    tree: PageId,
    key: LockKey,
    id: u64,
}

impl Txn {
    fn st(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// The transaction id: `None` until the first write.
    pub fn id(&self) -> Option<u64> {
        match self.id.load(Ordering::Acquire) {
            0 => None,
            id => Some(id),
        }
    }

    /// The lock-owner id (see `crate::lock`).
    pub(crate) fn owner(&self) -> u64 {
        self.owner
    }

    /// A snapshot of `view` for this transaction: besides what `view`
    /// sees, it sees this transaction's own writes, even if the first of
    /// them comes after the view was made.
    pub fn snapshot(&self, view: Arc<ReadView>) -> Snapshot {
        Snapshot {
            view,
            own: Arc::clone(&self.id),
        }
    }

    /// Requests a row lock on `key` of `tree` (see `crate::lock`):
    /// granted at once if this transaction already holds a lock covering
    /// it or nobody else's lock conflicts; otherwise `wait` decides
    /// (`LockWaitTimeout`, `LockNotAvailable` or `Locked::Skipped`). A
    /// wait that would close a deadlock fails with `Deadlock` if this
    /// transaction is the victim: roll it back. The lock is held until the
    /// transaction ends. Call it with no tree latch or mtr held: it may
    /// wait.
    ///
    /// `implicit` says where the record's implicit lock holder is read: an
    /// active transaction other than this one is given an explicit X
    /// record-only lock, under the same shared latch the holder was read
    /// under (so the record cannot be removed in between); the latch is
    /// released before the request. After a grant the holder is read
    /// again, and the request is made again if it is now another active
    /// transaction. If the record is physically removed while the request
    /// waits and is still gone, it returns `Granted` and the caller
    /// re-reads; if it is back, the request is made again from the start.
    /// A record or gap request then holds the inherited gap lock on the
    /// next record, the lock at the record's new position. An
    /// insert-intention request inherits nothing: its `Granted` means only
    /// that the gap changed, and the caller must re-run its insert attempt
    /// (which finds the new next record and requests its gap).
    pub fn lock(
        &self,
        tree: &BTree,
        key: LockKey,
        mode: LockMode,
        kind: LockKind,
        wait: LockWait,
        implicit: Implicit<'_>,
    ) -> Result<Locked> {
        Ok(self.lock_new(tree, key, mode, kind, wait, implicit)?.0)
    }

    /// `lock`, also returning the lock the request newly created, if it
    /// did: `None` when a lock this transaction already held covered it
    /// (from an earlier statement, or earlier in this one), for an
    /// insert-intention request, and when the record was removed while the
    /// request waited. Only a new lock may be given back early
    /// (`release_new`): READ COMMITTED's release of a row the WHERE clause
    /// rejected, InnoDB's `new_rec_locks`.
    pub fn lock_new(
        &self,
        tree: &BTree,
        key: LockKey,
        mode: LockMode,
        kind: LockKind,
        wait: LockWait,
        implicit: Implicit<'_>,
    ) -> Result<(Locked, Option<NewLock>)> {
        debug_assert!(!self.st().done, "lock in a finished transaction");
        // A round re-run because the holder changed finds the entry an
        // earlier round created, and creates none.
        let mut created = None;
        loop {
            let trx = self.holder(tree, &key, implicit, true)?;
            #[cfg(test)]
            AFTER_CONVERT_HOOK.with(|h| {
                if let Some(f) = h.borrow_mut().take() {
                    f();
                }
            });
            let requested = self.pool.locks.request_entry(
                self.owner,
                tree.meta_page(),
                key.clone(),
                mode,
                kind,
                wait,
            )?;
            let Some((r, id)) = requested else {
                // Moved: the record was removed while we waited, and its
                // gap lock on the next record is ours now. If the record
                // is gone, that is the lock at its position; if it is back
                // (re-inserted), request it again.
                let gone = match &key {
                    LockKey::Key(k) => tree.get(k)?.is_none(),
                    LockKey::Supremum => false,
                };
                // Whatever was on the record moved off it.
                created = None;
                if gone {
                    return Ok((Locked::Granted, None));
                }
                continue;
            };
            created = id.or(created);
            if r == Locked::Granted && trx.is_some() {
                let now = self.holder(tree, &key, implicit, false)?;
                if now != trx
                    && now
                        .and_then(|t| self.pool.active_owner(t))
                        .is_some_and(|o| o != self.owner)
                {
                    continue;
                }
            }
            let new = created.map(|id| NewLock {
                tree: tree.meta_page(),
                key,
                id,
            });
            return Ok((r, new));
        }
    }

    /// The transaction holding `key` of `tree` implicitly, per `implicit`:
    /// the writer of the latest record it names, read under the shared
    /// latch of the tree holding that record (for `Clustered`, the
    /// clustered tree's, then `tree`'s: clustered first) and the S latch
    /// of the leaf holding it. With `convert`, still under those latches,
    /// an active holder other than this transaction gets its explicit lock
    /// (`LockSys::convert_implicit`: the lock-system mutex under a page
    /// latch, which never waits). `None` for the supremum or a missing
    /// record (for `Clustered`, also when the entry `key` itself is gone
    /// from `tree`).
    fn holder(
        &self,
        tree: &BTree,
        key: &LockKey,
        implicit: Implicit<'_>,
        convert: bool,
    ) -> Result<Option<u64>> {
        let LockKey::Key(k) = key else {
            return Ok(None);
        };
        // Under the record's leaf latch: read its writer and convert.
        let read = |rec: Option<&[u8]>| -> Result<Option<u64>> {
            let trx = match rec {
                Some(rec) => Some(LatestVersion::decode(rec)?.trx),
                None => None,
            };
            #[cfg(test)]
            if convert {
                BEFORE_CONVERT_HOOK.with(|h| {
                    if let Some(f) = h.borrow_mut().take() {
                        f();
                    }
                });
            }
            if convert && let Some(trx) = trx {
                let holder = || self.pool.active_owner(trx);
                self.pool
                    .locks
                    .convert_implicit(self.owner, tree.meta_page(), k, &holder);
            }
            Ok(trx)
        };
        match implicit {
            Implicit::None => Ok(None),
            Implicit::Record => {
                let _s = tree.shared();
                tree.with_leaf(k, read)
            }
            Implicit::Clustered { tree: c, key: ck } => {
                let _cs = c.shared();
                let _s = tree.shared_secondary();
                // The entry itself must still be there: it is removed
                // (rollback, purge) under the index's exclusive latch,
                // which `_s` holds off until the conversion is made, so
                // only the clustered record's leaf stays latched for it.
                if tree.lookup(k)?.is_none() {
                    return Ok(None);
                }
                c.with_leaf(ck, read)
            }
        }
    }

    /// Releases every row lock as the transaction ends. If its id is still
    /// in `active` (abandoned, or its rollback failed), the id is first
    /// marked as holding no locks, so no implicit lock is made in its name
    /// afterwards (`TxnSys` mutex, then lock-system mutex, in turn).
    fn release_locks(&self) {
        if let Some(id) = self.id()
            && let Some(owner) = self.pool.txns().active.get_mut(&id)
        {
            *owner = NO_OWNER;
        }
        self.pool.locks.release_all(self.owner);
    }

    /// Whether this transaction X-locks the record `key` of `tree`, whose
    /// latest version `writer` wrote: implicitly (it is `writer`) or with a
    /// granted explicit lock covering an X record-only request. Such a
    /// record can be neither changed nor removed (purge needs that X lock
    /// too) by anyone else until this transaction ends. It is what
    /// `BTree::try_insert_version` requires to write over a delete-marked
    /// record.
    pub fn x_locks_record(&self, tree: &BTree, key: &[u8], writer: u64) -> bool {
        self.id() == Some(writer)
            || self.pool.locks.holds(
                self.owner,
                tree.meta_page(),
                &LockKey::Key(key.to_vec()),
                LockMode::Exclusive,
                LockKind::RecordOnly,
            )
    }

    /// Releases `lock`, a lock `lock_new` created for this transaction, if
    /// it is still on its record (READ COMMITTED's release of a row the
    /// WHERE clause rejected). Locks the transaction held before are kept.
    /// Only for a row this transaction did not change: a write's lock must
    /// be kept until the end.
    pub fn release_new(&self, lock: NewLock) {
        self.pool
            .locks
            .release_entry(self.owner, lock.tree, &lock.key, lock.id);
    }

    /// Notes, for purge, that secondary-index entry `entry` of tree `index`
    /// was left in place for the row `row_key` of table `table`: appends a
    /// `LeftEntry` undo record in its own mtr. It counts as a write (the
    /// transaction gets its id, slot and log if it had none); rollback
    /// ignores the record.
    pub fn leave_entry(
        &self,
        index: PageId,
        table: PageId,
        row_key: &[u8],
        entry: &[u8],
    ) -> Result<()> {
        let op = UndoOp::LeftEntry {
            table,
            row_key: row_key.to_vec(),
            entry: entry.to_vec(),
        };
        self.log_undo(index, op)?;
        Ok(())
    }

    /// Whether the transaction has written anything.
    pub fn has_writes(&self) -> bool {
        self.st().slot.is_some()
    }

    /// The transaction's current position, for `rollback_to`.
    pub fn savepoint(&self) -> Savepoint {
        Savepoint(self.st().log.map_or(0, |l| l.count))
    }

    /// Queues the tree with meta page `meta` to be destroyed once the
    /// transaction commits. Its pages stay intact (and readable) until then;
    /// a rollback past this call cancels it. Call it after the undoable
    /// change that unlinks the tree (e.g. the catalog delete), so a
    /// savepoint taken before that change cancels the drop too.
    pub fn drop_tree_at_commit(&self, meta: PageId) {
        let mut st = self.st();
        if !st.drops.iter().any(|&(_, m)| m == meta) {
            let tag = st.log.map_or(0, |l| l.count);
            st.drops.push((tag, meta));
        }
    }

    /// Appends the undo record for `op` on `tree` to this transaction's
    /// log in an undo mtr of its own, and commits it (see "Writes" in the
    /// module docs). At the first write the same mtr X-latches the
    /// transaction-system page and finds a free slot (`Level::TrxSys`),
    /// allocates the id (the header, `Level::Alloc`, if it crosses the
    /// margin), creates the log's first page (from the header held) and
    /// names it in the slot: the transaction-system latch before the
    /// allocator's. Every later write latches only the log's pages. The
    /// handle is updated once the mtr has committed. Call it with no mtr
    /// open, before the index mtr of the change it describes.
    pub(crate) fn log_undo(&self, tree: PageId, op: UndoOp) -> Result<UndoStep> {
        let (slot, log) = {
            let st = self.st();
            debug_assert!(!st.done, "write in a finished transaction");
            (st.slot, st.log)
        };
        let mtr = self.pool.mtr();
        let mut id = self.id.load(Ordering::Acquire);
        let mut fresh = None;
        let (slot, mut log) = match (slot, log) {
            (Some(slot), Some(log)) => (slot, log),
            _ => {
                let sys = self.pool.trx_sys();
                let slot = undo::find_free_slot(&mtr, sys)?;
                // Ids come from the in-memory counter, which never goes
                // back: if this mtr fails, any header write it made is
                // undone but the id stays burned, so no later transaction
                // reuses it. The id joins `active` in the same mutex hold
                // that allocates it, so no view has `high` past it without
                // listing it (see the module docs); the guard takes it
                // back out if anything below fails.
                id = self.pool.alloc_txn_id(&mtr, self.owner)?;
                fresh = Some(ActiveId {
                    pool: Some(Arc::clone(&self.pool)),
                    id,
                });
                #[cfg(test)]
                first_write_hook(id);
                let log = undo::create_log(&mtr, id)?;
                undo::claim_slot(&mtr, sys, slot, id, log.first)?;
                (slot, log)
            }
        };
        let rec = UndoRec {
            txn: id,
            tree,
            prev: RollPtr::NONE,
            op,
        };
        let roll_ptr = undo::append(&mtr, &mut log, &rec)?;
        #[cfg(test)]
        if fresh.is_some() {
            first_write_hook(id);
        }
        mtr.commit()?;
        if let Some(a) = fresh {
            a.keep(); // the id stays active until the end
        }
        let mut st = self.st();
        st.slot = Some(slot);
        st.log = Some(log);
        self.undo.store(log.count, Ordering::Relaxed);
        self.id.store(id, Ordering::Release);
        Ok(UndoStep { id, roll_ptr })
    }

    /// Commits: one mtr moves the undo log to the history list and frees
    /// the slot, carrying `Commit` (the log's first page latched before the
    /// transaction-system page, the list's tail log after it; see
    /// `undo::history_push`); the log is made durable through it
    /// (per the flush policy). Then the trees queued for dropping are
    /// destroyed: the transaction is over once `Commit` is logged, so a
    /// failure there leaks their pages but still reports the error. Finally
    /// it checkpoints if the log has grown past
    /// `StorageOptions::checkpoint_bytes`. A transaction that never wrote
    /// (and dropped nothing) commits with no I/O.
    pub fn commit(self) -> Result<()> {
        let (slot, log, drops) = {
            let st = self.st();
            (st.slot, st.log, st.drops.clone())
        };
        let (Some(slot), Some(log)) = (slot, log) else {
            self.st().done = true;
            self.release_locks();
            if drops.is_empty() {
                return Ok(());
            }
            let destroyed = self.pool.destroy_trees(drops.into_iter().map(|(_, m)| m));
            self.pool.maybe_checkpoint()?;
            return destroyed;
        };
        let id = self.id.load(Ordering::Acquire);
        let sys = self.pool.trx_sys();
        let end = {
            let mtr = self.pool.mtr();
            undo::history_push(&mtr, sys, id, log.first)?;
            undo::free_slot(&mtr, sys, slot)?;
            mtr.set_txn_record(Record::Commit { txn: id });
            mtr.commit()?
        };
        // Logged: from here on the transaction is committed or, if the log
        // never reaches the disk, lost whole. Never roll it back.
        self.st().done = true;
        self.pool.txns().active.remove(&id);
        self.pool.locks.release_all(self.owner);
        self.pool.make_durable(end + 1)?;
        let destroyed = self.pool.destroy_trees(drops.into_iter().map(|(_, m)| m));
        self.pool.maybe_checkpoint()?;
        destroyed
    }

    /// Rolls the transaction back entirely (see the module docs) and
    /// cancels its queued drops. On error the transaction is left partly
    /// rolled back, its slot still taken; the next open finishes the job.
    pub fn rollback(self) -> Result<()> {
        let r = self.rollback_all();
        self.st().done = true;
        self.release_locks();
        r
    }

    fn rollback_all(&self) -> Result<()> {
        let (slot, log) = {
            let mut st = self.st();
            st.drops.clear();
            (st.slot, st.log)
        };
        let (Some(slot), Some(mut log)) = (slot, log) else {
            return Ok(());
        };
        let id = self.id.load(Ordering::Acquire);
        let mut created = Vec::new();
        let r = undo_to(&self.pool, id, &mut log, 0, &mut created);
        self.st().log = Some(log);
        r?;
        finish_rollback(&self.pool, slot, log)?;
        {
            let mut st = self.st();
            st.slot = None;
            st.log = None;
        }
        // No version of this transaction is left in any tree.
        self.pool.txns().active.remove(&id);
        self.pool.destroy_trees(created)
    }

    /// Undoes the changes made after `sp`, keeping the transaction open.
    /// Drops queued after `sp` are cancelled. If it undid the creation of
    /// trees, the log is made durable (per the flush policy) before they
    /// are destroyed. A savepoint at or past the current position undoes
    /// nothing.
    pub fn rollback_to(&self, sp: Savepoint) -> Result<()> {
        let log = self.st().log;
        let mut created = Vec::new();
        if let Some(mut log) = log
            && log.count > sp.0
        {
            let id = self.id.load(Ordering::Acquire);
            let r = undo_to(&self.pool, id, &mut log, sp.0, &mut created);
            self.st().log = Some(log);
            self.undo.store(log.count, Ordering::Relaxed);
            r?;
        }
        self.st().drops.retain(|&(tag, _)| tag <= sp.0);
        if created.is_empty() {
            return Ok(());
        }
        self.pool.make_durable(self.pool.wal().end_lsn())?;
        self.pool.destroy_trees(created)
    }

    /// Forgets the transaction without rolling it back, as a crash would:
    /// its slot stays taken, and the next open rolls it back. For a
    /// database that must not touch its files any more.
    pub fn abandon(self) {
        self.st().done = true;
        self.release_locks();
    }
}

impl Drop for Txn {
    /// Best effort: rolls back an unfinished transaction, ignoring errors.
    fn drop(&mut self) {
        if !self.st().done {
            let _ = self.rollback_all();
            self.st().done = true;
            self.release_locks();
        }
    }
}

/// Undoes the records of transaction `txn`'s `log` until it holds `stop`
/// records (see "Rollback" in the module docs). For each record, last
/// first: read it, then under the exclusive latch of its tree apply its
/// inverse in an index mtr and commit, then pop it in an undo mtr. `log`
/// is updated after each pop, so on error it names what is left; a step
/// whose inverse committed but whose pop did not is skipped when run
/// again. The meta pages of trees whose creation was undone are added to
/// `created` (once each).
pub(crate) fn undo_to(
    pool: &Arc<BufferPool>,
    txn: u64,
    log: &mut UndoLog,
    stop: u64,
    created: &mut Vec<PageId>,
) -> Result<()> {
    while log.count > stop {
        // Read with no latch held: the latch comes before the mtrs (and
        // their checkpoint gate), and only this thread changes the log.
        let ptr = log.last;
        let rec = undo::read(pool, ptr)?;
        if rec.txn != txn {
            return Err(Error::Corrupt(format!(
                "undo log of transaction {txn} holds a record of transaction {}",
                rec.txn
            )));
        }
        let tree = rec.tree;
        let latch = pool.tree_latch(tree);
        let _x = Latched::new(Level::Tree, "tree latch", || {
            latch.write().unwrap_or_else(PoisonError::into_inner)
        });
        let mtr = pool.mtr();
        let undone = apply_inverse(pool, &mtr, txn, ptr, tree, rec.op)?;
        mtr.commit()?;
        match undone {
            Undone::Nothing => {}
            Undone::Created(meta) => {
                if !created.contains(&meta) {
                    created.push(meta);
                }
            }
            // Still under the exclusive latch: the removed key's locks
            // move to the gap it leaves.
            Undone::Removed { key, next } => pool.locks.on_remove(tree, &key, &next),
        }
        #[cfg(test)]
        if FAIL_BEFORE_POP.with(|f| f.replace(false)) {
            return Err(Error::Io(std::io::Error::other(
                "injected crash before the pop",
            )));
        }
        // The inverse is in the log: now the record can go. No tree page
        // is latched any more.
        let mut l = *log;
        let mtr = pool.mtr();
        let popped = undo::pop(&mtr, &mut l)?;
        if popped.tree != tree || popped.txn != txn {
            return Err(Error::Corrupt(
                "undo record changed under its rollback".to_string(),
            ));
        }
        mtr.commit()?;
        *log = l;
    }
    Ok(())
}

/// What `apply_inverse` did, for its caller to finish once the mtr has
/// committed.
enum Undone {
    Nothing,
    /// The tree was created by the undone change: destroy it after the
    /// rollback.
    Created(PageId),
    /// `key` was physically removed; `next` is the record after it (or
    /// the supremum), which inherits its locks.
    Removed {
        key: Vec<u8>,
        next: LockKey,
    },
}

/// Applies the inverse of `op`, transaction `txn`'s undo record at `ptr`,
/// on `tree` inside `mtr`, logging no undo. A change that is absent (the
/// write's index mtr never committed, or this inverse already did) is
/// skipped: see "Rollback" in the module docs.
fn apply_inverse(
    pool: &Arc<BufferPool>,
    mtr: &Mtr<'_>,
    txn: u64,
    ptr: RollPtr,
    tree: PageId,
    op: UndoOp,
) -> Result<Undone> {
    match op {
        UndoOp::CreateTree => return Ok(Undone::Created(tree)),
        // Bookkeeping for purge: nothing to undo.
        UndoOp::LeftEntry { .. } => {}
        UndoOp::Version { key, old } => {
            let t = BTree::open(Arc::clone(pool), tree)?;
            // Read before the mtr latches the tree's pages (a pool read of
            // them would then wait for itself). The write's record is this
            // transaction's and names this undo record, or no older
            // version if there was none.
            let want = if old.is_some() { ptr } else { RollPtr::NONE };
            let present = match t.lookup(&key)? {
                Some(cur) => {
                    let v = decode_version(&cur)?;
                    v.trx == txn && v.roll_ptr == want
                }
                None => false,
            };
            if !present {
                return Ok(Undone::Nothing);
            }
            match old {
                Some(old) => {
                    t.put_in(mtr, &key, &old)?;
                }
                None => return remove(&t, mtr, key),
            }
        }
        UndoOp::Put { key, old: None } => {
            // Absent (never inserted, or already removed): nothing to do.
            // Unversioned: the key alone decides, which is right only under
            // the caller's lock contract (see "Rollback" in the module docs).
            return remove(&BTree::open(Arc::clone(pool), tree)?, mtr, key);
        }
        UndoOp::Put {
            key,
            old: Some(old),
        }
        | UndoOp::Del { key, old } => {
            // Idempotent only under the caller's lock contract (module docs).
            BTree::open(Arc::clone(pool), tree)?.put_in(mtr, &key, &old)?;
        }
    }
    Ok(Undone::Nothing)
}

/// Removes `key` from `t` inside `mtr`, if it is there.
fn remove(t: &BTree, mtr: &Mtr<'_>, key: Vec<u8>) -> Result<Undone> {
    // Read before the delete latches the tree's pages in `mtr` (a pool
    // read of them would then wait for itself). Removing the key, merges
    // included, moves no other key, so the record after it is the same
    // before and after.
    let next = t.successor(Bound::Included(&key))?;
    if t.delete_in(mtr, &key)?.is_some() {
        return Ok(Undone::Removed { key, next });
    }
    Ok(Undone::Nothing)
}

/// Ends a full rollback whose `log` is now empty: one mtr frees slot `slot`
/// and the log's first page (the only page an emptied log keeps), then the
/// log is made durable through it. The first page is latched before the
/// transaction-system page (`Level::Undo`, then `Level::TrxSys`), the
/// header last.
pub(crate) fn finish_rollback(pool: &BufferPool, slot: usize, log: UndoLog) -> Result<()> {
    if log.count != 0 || !log.last.is_none() {
        return Err(Error::Corrupt(format!(
            "undo log at page {} is not empty after its rollback",
            log.first.0
        )));
    }
    let mtr = pool.mtr();
    drop(mtr.fetch_write_at(log.first, Level::Undo)?);
    undo::free_slot(&mtr, pool.trx_sys(), slot)?;
    mtr.free_page(log.first)?;
    let end = mtr.commit()?;
    pool.make_durable(end + 1)
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;
    use std::sync::Arc;

    use super::{TXN_ID_MARGIN, Txn};
    use crate::btree::BTree;
    use crate::buffer::BufferPool;
    use crate::disk::{HDR_NEXT_TXN, read_u64};
    use crate::io::SimDisk;
    use crate::page::{PAGE_USABLE, PageBuf, PageId};
    use crate::test_util::{join_within, sim_pool};
    use crate::txn::FlushPolicy;
    use crate::undo::{self, UndoOp};
    use crate::wal::{Lsn, Record};

    fn setup(seed: u64) -> (SimDisk, Arc<BufferPool>) {
        let disk = SimDisk::new(seed);
        let pool = sim_pool(&disk, 32);
        (disk, pool)
    }

    type Kvs = Vec<(Vec<u8>, Vec<u8>)>;

    fn contents(t: &BTree) -> Kvs {
        t.iter().unwrap().map(|r| r.unwrap()).collect()
    }

    fn kv(k: &str, v: &str) -> (Vec<u8>, Vec<u8>) {
        (k.as_bytes().to_vec(), v.as_bytes().to_vec())
    }

    fn value(i: u32, len: usize) -> Vec<u8> {
        let mut v = format!("{i:08}").into_bytes();
        v.resize(len, b'a' + (i % 26) as u8);
        v
    }

    fn key(i: u32) -> Vec<u8> {
        format!("k{i:05}").into_bytes()
    }

    /// The next id the transaction system will hand out (in memory: the
    /// header's copy is only a persisted upper bound).
    fn next_txn_id(pool: &BufferPool) -> u64 {
        pool.txns().next
    }

    fn slots(pool: &BufferPool) -> Vec<(usize, u64, undo::UndoLog)> {
        undo::active_slots(pool, pool.trx_sys()).unwrap()
    }

    /// The pages on the free list.
    fn free_pages(pool: &BufferPool) -> BTreeSet<PageId> {
        pool.free_pages().unwrap().into_iter().collect()
    }

    /// A versioned-style change: logs a `Version` record whose old record
    /// is `old` (its own undo mtr), then puts at `key` a versioned record
    /// of `value` by `txn`, pointing at that undo record when `old` is set
    /// (as `BTree::put_version` would).
    fn versioned(txn: &Txn, tree: &BTree, key: &[u8], value: &[u8], old: Option<&[u8]>) {
        let op = UndoOp::Version {
            key: key.to_vec(),
            old: old.map(<[u8]>::to_vec),
        };
        let step = txn.log_undo(tree.meta_page(), op).unwrap();
        let roll_ptr = match old {
            Some(_) => step.roll_ptr(),
            None => crate::undo::RollPtr::NONE,
        };
        let rec = crate::mvcc::encode_version(step.txn_id(), roll_ptr, false, value);
        // `put_in`'s contract: the tree's exclusive latch, before the mtr.
        let _x = tree.exclusive();
        let mtr = txn.pool.mtr();
        tree.put_in(&mtr, key, &rec).unwrap();
        mtr.commit().unwrap();
    }

    /// Logs a `LeftEntry` record (no tree change) in its own mtr.
    fn left_entry(txn: &Txn, tree: &BTree) {
        let op = UndoOp::LeftEntry {
            table: PageId(1),
            row_key: b"row".to_vec(),
            entry: b"entry".to_vec(),
        };
        txn.log_undo(tree.meta_page(), op).unwrap();
    }

    /// Power loss: nothing more is written (the pool's `Drop` flush and a
    /// leftover rollback fail), then the disk keeps only synced data plus
    /// a random part of the rest.
    fn power_loss(disk: &SimDisk, pool: Arc<BufferPool>, tree: BTree) {
        disk.set_fail_after(Some(0));
        drop(tree);
        drop(pool);
        disk.crash();
        disk.set_fail_after(None);
    }

    /// Commits one insert of `k` in its own transaction; returns its id.
    fn commit_insert(pool: &Arc<BufferPool>, t: &mut BTree, k: &[u8]) -> u64 {
        let txn = pool.begin();
        t.insert(Some(&txn), k, b"v").unwrap();
        let id = txn.id().unwrap();
        txn.commit().unwrap();
        id
    }

    /// A checkpoint that writes the header (its exact next id, unlogged)
    /// and then dies before `wal.reset`: the header is on disk, synced,
    /// next to the old log. After reopen the next id must be past every id
    /// a committed write used. With `margin_rolled_back`, a first write
    /// whose undo mtr crossed the margin (writing the header) and rolled
    /// back preceded the checkpoint.
    fn checkpoint_crash_after_header_write(seed: u64, margin_rolled_back: bool) {
        use crate::buffer::Io;
        use std::sync::Mutex;
        use std::sync::atomic::{AtomicBool, Ordering};

        let (disk, pool) = setup(seed);
        let mut t = BTree::create(Arc::clone(&pool), None).unwrap();
        let meta = t.meta_page();
        let mut ids: Vec<u64> = (0..5u32)
            .map(|i| commit_insert(&pool, &mut t, &key(i)))
            .collect();
        // The persisted bound is now the exact next id: the next first
        // write crosses the margin.
        pool.checkpoint().unwrap();
        if margin_rolled_back {
            let txn = pool.begin();
            let huge = vec![0u8; PAGE_USABLE];
            let burned = next_txn_id(&pool);
            assert!(txn.leave_entry(meta, meta, b"x", &huge).is_err());
            assert_eq!(next_txn_id(&pool), burned + 1, "the id is burned");
            drop(txn);
        }
        ids.extend((5..10u32).map(|i| commit_insert(&pool, &mut t, &key(i))));
        let seen_header = Arc::new(AtomicBool::new(false));
        let fired = Arc::new(AtomicBool::new(false));
        let data = Mutex::new(disk.file("data"));
        {
            let (seen_header, fired) = (Arc::clone(&seen_header), Arc::clone(&fired));
            pool.set_io_hook(Some(Arc::new(move |io, id| {
                if io != Io::Write || fired.load(Ordering::SeqCst) {
                    return Ok(());
                }
                if id == PageId::HEADER {
                    seen_header.store(true, Ordering::SeqCst);
                    return Ok(());
                }
                if seen_header.load(Ordering::SeqCst) {
                    // The header write is done: make it durable, then die.
                    use crate::io::FileIo;
                    data.lock().unwrap().sync()?;
                    fired.store(true, Ordering::SeqCst);
                    return Err(crate::error::Error::Io(std::io::Error::other(
                        "injected crash inside the checkpoint",
                    )));
                }
                Ok(())
            })));
        }
        assert!(pool.checkpoint().is_err(), "the checkpoint died");
        assert!(
            fired.load(Ordering::SeqCst),
            "the crash struck after the header write"
        );
        pool.set_io_hook(None);
        power_loss(&disk, pool, t);

        let pool = sim_pool(&disk, 32);
        let max = *ids.iter().max().unwrap();
        assert!(
            next_txn_id(&pool) > max,
            "next {} after id {max}",
            next_txn_id(&pool)
        );
        let mut t = BTree::open(Arc::clone(&pool), meta).unwrap();
        t.check_invariants().unwrap();
        assert_eq!(contents(&t).len(), 10);
        assert!(commit_insert(&pool, &mut t, b"after") > max);
        assert!(slots(&pool).is_empty());
    }

    #[test]
    fn checkpoint_crash_after_header_write_keeps_ids_unique() {
        checkpoint_crash_after_header_write(90, false);
    }

    #[test]
    fn checkpoint_crash_after_rolled_back_margin_keeps_ids_unique() {
        checkpoint_crash_after_header_write(91, true);
    }

    /// With `FlushPolicy::NoSync` a power loss drops an unsynced tail of the
    /// log, commits included. The reopened transaction system must still
    /// hand out ids past every id visible in the tree. Each of 8 seeds
    /// syncs the log once at a different point (some before the first
    /// margin write, some after), so the tail is torn at different points.
    /// The pool is large enough that nothing is evicted (an eviction
    /// flushes the log), and the test checks that commits really were lost.
    #[test]
    fn no_sync_crash_keeps_next_id_past_visible_ids() {
        let mut lost = 0;
        for seed in 0..8 {
            let disk = SimDisk::new(100 + seed);
            let pool = sim_pool(&disk, 1024);
            let mut t = BTree::create(Arc::clone(&pool), None).unwrap();
            let meta = t.meta_page();
            pool.checkpoint().unwrap(); // the tree itself survives
            pool.set_flush_policy(FlushPolicy::NoSync);
            let mut last = 0;
            // The log is synced once, part way (before or after the first
            // margin write, depending on the seed); the commits after it
            // are written but not synced, and the power loss tears them.
            let sync_at = 40 + seed as u32 * 45;
            let mut synced = 0;
            for i in 0..(TXN_ID_MARGIN as u32 + 150) {
                let txn = pool.begin();
                t.put_version(&txn, &key(i % 40), &value(i, 30)).unwrap();
                last = txn.id().unwrap();
                txn.commit().unwrap();
                if i == sync_at {
                    pool.wal().flush_to(pool.wal().end_lsn()).unwrap();
                    synced = last;
                }
            }
            power_loss(&disk, pool, t);

            let pool = sim_pool(&disk, 1024);
            let t = BTree::open(Arc::clone(&pool), meta).unwrap();
            t.check_invariants().unwrap();
            let visible = t
                .iter()
                .unwrap()
                .map(|r| crate::mvcc::decode_version(&r.unwrap().1).unwrap().trx)
                .max()
                .unwrap_or(0);
            assert!(synced <= visible && visible <= last, "seed {seed}");
            assert!(
                next_txn_id(&pool) > visible,
                "seed {seed}: next {} but id {visible} is in the tree",
                next_txn_id(&pool)
            );
            if visible < last {
                lost += 1; // the last commit did not survive
            }
        }
        assert!(
            lost > 0,
            "no seed lost a committed transaction: nothing was tested"
        );
    }

    /// A rollback step dies after its inverse's index mtr committed and
    /// before its undo record was popped (`FAIL_BEFORE_POP`). Recovery
    /// runs that record again (an unversioned `Del`: its put-back is
    /// re-applied, idempotently) and the rest, then frees the slot.
    #[test]
    fn crash_between_rollback_step_and_pop_recovers() {
        use super::FAIL_BEFORE_POP;

        let (disk, pool) = setup(70);
        let mut t = BTree::create(Arc::clone(&pool), None).unwrap();
        let meta = t.meta_page();
        t.insert(None, b"a", b"1").unwrap();
        t.insert(None, b"b", b"2").unwrap();
        pool.checkpoint().unwrap();
        let txn = pool.begin();
        t.insert(Some(&txn), b"c", b"3").unwrap();
        t.insert(Some(&txn), b"a", b"9").unwrap();
        assert_eq!(t.delete(Some(&txn), b"b").unwrap(), Some(b"2".to_vec()));
        FAIL_BEFORE_POP.with(|f| f.set(true));
        assert!(txn.rollback().is_err());
        // The last step's inverse is in: `b` is back, but its record and
        // the two before it are still logged.
        assert_eq!(t.get(b"b").unwrap(), Some(b"2".to_vec()));
        assert_eq!(t.get(b"a").unwrap(), Some(b"9".to_vec()));
        let s = slots(&pool);
        assert_eq!((s.len(), s[0].2.count), (1, 3));
        pool.wal().flush_to(pool.wal().end_lsn()).unwrap();
        power_loss(&disk, pool, t);

        let pool = sim_pool(&disk, 32);
        let t = BTree::open(Arc::clone(&pool), meta).unwrap();
        t.check_invariants().unwrap();
        assert_eq!(contents(&t), vec![kv("a", "1"), kv("b", "2")]);
        assert!(slots(&pool).is_empty(), "no transaction slot remains");
    }

    /// The same crash on the version path: the step that died before its
    /// pop restored `a`'s older version, so when recovery runs its
    /// `Version` record again, `a`'s record is no longer this
    /// transaction's (the `present` check) and the step is skipped; the
    /// insert of `c` before it is then undone.
    #[test]
    fn crash_between_version_rollback_step_and_pop_recovers() {
        use super::FAIL_BEFORE_POP;
        use crate::mvcc::ReadMode;

        let (disk, pool) = setup(71);
        let mut t = BTree::create(Arc::clone(&pool), None).unwrap();
        let meta = t.meta_page();
        let setup_txn = pool.begin();
        t.put_version(&setup_txn, b"a", b"1").unwrap();
        let setup_id = setup_txn.id().unwrap();
        setup_txn.commit().unwrap();
        pool.checkpoint().unwrap();
        let txn = pool.begin();
        t.put_version(&txn, b"c", b"3").unwrap();
        t.put_version(&txn, b"a", b"9").unwrap();
        FAIL_BEFORE_POP.with(|f| f.set(true));
        assert!(txn.rollback().is_err());
        let latest = |t: &BTree, k: &[u8]| t.get_row(k, &ReadMode::Latest).unwrap();
        assert_eq!(latest(&t, b"a"), Some(b"1".to_vec()), "a's step is in");
        assert_eq!(latest(&t, b"c"), Some(b"3".to_vec()));
        assert_eq!(slots(&pool)[0].2.count, 2, "both records still logged");
        pool.wal().flush_to(pool.wal().end_lsn()).unwrap();
        power_loss(&disk, pool, t);

        let pool = sim_pool(&disk, 32);
        let t = BTree::open(Arc::clone(&pool), meta).unwrap();
        t.check_invariants().unwrap();
        assert_eq!(latest(&t, b"a"), Some(b"1".to_vec()));
        let rec = t.get(b"a").unwrap().unwrap();
        assert_eq!(crate::mvcc::decode_version(&rec).unwrap().trx, setup_id);
        assert_eq!(t.get(b"c").unwrap(), None, "the insert of c is undone");
        assert!(slots(&pool).is_empty(), "no transaction slot remains");
    }

    #[test]
    fn read_only_txn_does_no_io() {
        let (_disk, pool) = setup(1);
        let mut t = BTree::create(Arc::clone(&pool), None).unwrap();
        t.insert(None, b"a", b"1").unwrap();
        let end = pool.wal().end_lsn();
        let next = next_txn_id(&pool);
        let txn = pool.begin();
        assert_eq!(txn.id(), None);
        assert!(!txn.has_writes());
        assert_eq!(t.get(b"a").unwrap(), Some(b"1".to_vec()));
        // Deleting a missing key is not a write.
        assert_eq!(t.delete(Some(&txn), b"zz").unwrap(), None);
        let sp = txn.savepoint();
        txn.rollback_to(sp).unwrap();
        assert_eq!(txn.id(), None);
        txn.commit().unwrap();
        let txn = pool.begin();
        txn.rollback().unwrap();
        drop(pool.begin());
        assert_eq!(pool.wal().end_lsn(), end, "nothing was logged");
        assert_eq!(next_txn_id(&pool), next, "no id was taken");
        assert!(slots(&pool).is_empty());
    }

    #[test]
    fn first_write_assigns_id_and_slot() {
        let (_disk, pool) = setup(2);
        let mut t = BTree::create(Arc::clone(&pool), None).unwrap();
        let n = next_txn_id(&pool);
        let txn = pool.begin();
        t.insert(Some(&txn), b"a", b"1").unwrap();
        assert_eq!(txn.id(), Some(n));
        assert!(txn.has_writes());
        assert_eq!(next_txn_id(&pool), n + 1);
        let s = slots(&pool);
        assert_eq!(s.len(), 1);
        assert_eq!((s[0].1, s[0].2.count), (n, 1));
        t.insert(Some(&txn), b"b", b"2").unwrap();
        assert_eq!(txn.id(), Some(n), "the id is kept");
        assert_eq!(slots(&pool)[0].2.count, 2, "the slot follows the log");
        // A second writer gets the next id and another slot.
        let txn2 = pool.begin();
        t.insert(Some(&txn2), b"c", b"3").unwrap();
        assert_eq!(txn2.id(), Some(n + 1));
        let ids: Vec<u64> = slots(&pool).iter().map(|s| s.1).collect();
        assert_eq!(ids, vec![n, n + 1]);
        txn2.commit().unwrap();
        txn.commit().unwrap();
        assert!(slots(&pool).is_empty());
        assert_eq!(contents(&t), vec![kv("a", "1"), kv("b", "2"), kv("c", "3")]);
    }

    /// Writers on many threads each get distinct ids, increasing on each
    /// thread.
    #[test]
    fn txn_ids_unique_across_threads() {
        const THREADS: usize = 8;
        const PER_THREAD: u32 = 200;
        let disk = SimDisk::new(40);
        let pool = sim_pool(&disk, 256);
        pool.set_flush_policy(FlushPolicy::NoSync);
        let meta = BTree::create(Arc::clone(&pool), None).unwrap().meta_page();
        let handles: Vec<_> = (0..THREADS)
            .map(|n| {
                let pool = Arc::clone(&pool);
                std::thread::spawn(move || {
                    let mut t = BTree::open(Arc::clone(&pool), meta).unwrap();
                    let mut ids = Vec::new();
                    for i in 0..PER_THREAD {
                        let txn = pool.begin();
                        let k = format!("t{n}-{i:05}");
                        t.insert(Some(&txn), k.as_bytes(), b"v").unwrap();
                        ids.push(txn.id().unwrap());
                        txn.commit().unwrap();
                    }
                    ids
                })
            })
            .collect();
        let mut all = BTreeSet::new();
        for h in handles {
            let ids = join_within(h);
            assert!(ids.windows(2).all(|w| w[0] < w[1]), "increasing: {ids:?}");
            for id in ids {
                assert!(all.insert(id), "id {id} handed out twice");
            }
        }
        assert_eq!(all.len(), THREADS * PER_THREAD as usize);
        assert!(next_txn_id(&pool) > *all.last().unwrap());
        let t = BTree::open(Arc::clone(&pool), meta).unwrap();
        t.check_invariants().unwrap();
        assert_eq!(contents(&t).len(), all.len());
        // Every page is the header, the trx_sys page, the tree's, a
        // history log's or free.
        let used = 2 + t.reachable_pages().unwrap() + pool.history_pages().unwrap();
        assert_eq!(
            pool.page_count(),
            used + free_pages(&pool).len() as u64,
            "page accounting"
        );
    }

    /// The header's `next_txn_id` as each record of the log from `from` on
    /// leaves it, starting from `start` (the header's bytes at `from`):
    /// one entry per header record that changed it.
    fn header_next_txn_writes(pool: &BufferPool, start: PageBuf, from: Lsn) -> Vec<u64> {
        let wal = pool.wal();
        wal.flush_to(wal.end_lsn()).unwrap();
        let mut h = start;
        let mut out = Vec::new();
        for (_, rec) in wal.scan().unwrap().into_iter().filter(|(l, _)| *l >= from) {
            let before = read_u64(&h[..], HDR_NEXT_TXN);
            match rec {
                Record::PageImage { page, bytes } if page == PageId::HEADER => {
                    h[..PAGE_USABLE].copy_from_slice(&bytes[..]);
                }
                Record::PageDiff { page, ranges } if page == PageId::HEADER => {
                    for (off, data) in ranges {
                        let off = off as usize;
                        h[off..off + data.len()].copy_from_slice(&data);
                    }
                }
                _ => continue,
            }
            let after = read_u64(&h[..], HDR_NEXT_TXN);
            if after != before {
                out.push(after);
            }
        }
        out
    }

    /// Ids come from memory: the header's copy is written only when the
    /// counter reaches it, a margin ahead.
    #[test]
    fn next_txn_persisted_with_margin() {
        let (_disk, pool) = setup(41);
        let mut t = BTree::create(Arc::clone(&pool), None).unwrap();
        let start = *pool.fetch_read(PageId::HEADER).unwrap();
        let from = pool.wal().end_lsn();
        let mut ids = Vec::new();
        for i in 0..300 {
            let txn = pool.begin();
            t.insert(Some(&txn), &key(i), b"v").unwrap();
            ids.push(txn.id().unwrap());
            txn.commit().unwrap();
        }
        let max = *ids.iter().max().unwrap();
        let stored = read_u64(&pool.fetch_read(PageId::HEADER).unwrap()[..], HDR_NEXT_TXN);
        assert!(
            stored >= 300 && stored > max,
            "stored {stored}, max id {max}"
        );
        let writes = header_next_txn_writes(&pool, start, from);
        assert!(
            !writes.is_empty() && writes.len() <= 2,
            "header next_txn_id writes: {writes:?}"
        );
        assert!(
            writes.windows(2).all(|w| w[1] >= w[0] + TXN_ID_MARGIN),
            "a margin apart: {writes:?}"
        );
    }

    /// A first write whose undo mtr fails takes no id back, and its margin
    /// write is undone with it: the next writer still persists past its id.
    #[test]
    fn failed_first_write_keeps_margin_conservative() {
        let (_disk, pool) = setup(42);
        let t = BTree::create(Arc::clone(&pool), None).unwrap();
        let stored = || read_u64(&pool.fetch_read(PageId::HEADER).unwrap()[..], HDR_NEXT_TXN);
        let before = stored();
        let n = next_txn_id(&pool);
        let txn = pool.begin();
        // The first write's undo mtr crosses the margin, then fails (its
        // record can't fit an undo page) and rolls back.
        let huge = vec![0u8; PAGE_USABLE];
        let r = txn.leave_entry(t.meta_page(), t.meta_page(), b"a", &huge);
        assert!(
            matches!(r, Err(crate::error::Error::EntryTooLarge { .. })),
            "{r:?}"
        );
        assert_eq!(txn.id(), None);
        assert_eq!(stored(), before, "the margin write was rolled back");
        assert_eq!(next_txn_id(&pool), n + 1, "the id stays burned");
        let txn2 = pool.begin();
        let mut t = t;
        t.insert(Some(&txn2), b"b", b"2").unwrap();
        assert_eq!(txn2.id(), Some(n + 1));
        assert!(stored() > n + 1, "the next writer persisted past its id");
        txn2.commit().unwrap();
        drop(txn);
    }

    /// A version write whose index change never happened (its index mtr
    /// failed after its undo mtr) is skipped by rollback, so the record
    /// another transaction wrote at that key meanwhile is left alone: for
    /// an update (the record does not point at the undo record) and an
    /// insert (the record is not this transaction's).
    #[test]
    fn rollback_skips_version_write_whose_change_is_absent() {
        use crate::btree::FAIL_AFTER_UNDO;

        let (_disk, pool) = setup(60);
        let mut t = BTree::create(Arc::clone(&pool), None).unwrap();
        let first = pool.begin();
        t.put_version(&first, b"u", b"0").unwrap();
        first.commit().unwrap();
        let a = pool.begin();
        FAIL_AFTER_UNDO.with(|f| f.set(true));
        assert!(t.put_version(&a, b"u", b"a").is_err());
        FAIL_AFTER_UNDO.with(|f| f.set(true));
        assert!(t.try_insert_version(&a, b"i", b"a").is_err());
        assert_eq!(a.savepoint().0, 2, "both undo records are logged");
        // Another transaction writes both keys and commits (this test
        // takes no row locks).
        let b = pool.begin();
        t.put_version(&b, b"u", b"b").unwrap();
        t.put_version(&b, b"i", b"b").unwrap();
        b.commit().unwrap();
        let want = contents(&t);
        a.rollback().unwrap();
        assert_eq!(contents(&t), want, "the rollback skipped both records");
        t.check_invariants().unwrap();
        assert!(slots(&pool).is_empty());
    }

    #[test]
    fn commit_moves_log_to_history() {
        let (_disk, pool) = setup(3);
        let mut t = BTree::create(Arc::clone(&pool), None).unwrap();
        let sys = pool.trx_sys();
        assert_eq!(undo::history_head(&pool, sys).unwrap(), None);
        let txn = pool.begin();
        t.insert(Some(&txn), b"a", b"1").unwrap();
        t.insert(Some(&txn), b"a", b"2").unwrap();
        let id = txn.id().unwrap();
        let log = slots(&pool)[0].2;
        txn.commit().unwrap();
        assert!(slots(&pool).is_empty());
        assert_eq!(undo::history_head(&pool, sys).unwrap(), Some((id, log)));
        assert_eq!(pool.history_pages().unwrap(), 1);
        // The Commit record is durable without any further flush.
        let wal = pool.wal();
        let commit = wal
            .scan()
            .unwrap()
            .into_iter()
            .find(|(_, r)| *r == Record::Commit { txn: id })
            .expect("commit record in the file");
        assert!(commit.0 < wal.durable_lsn());
        assert_eq!(contents(&t), vec![kv("a", "2")]);
    }

    #[test]
    fn rollback_restores_every_op() {
        let (_disk, pool) = setup(4);
        let mut t = BTree::create(Arc::clone(&pool), None).unwrap();
        let mut u = BTree::create(Arc::clone(&pool), None).unwrap();
        for k in ["a", "b", "c", "v"] {
            t.insert(None, k.as_bytes(), b"0").unwrap();
        }
        u.insert(None, b"x", b"1").unwrap();
        let (before_t, before_u) = (contents(&t), contents(&u));
        let free_before = free_pages(&pool);
        let size = pool.page_count();

        let txn = pool.begin();
        t.insert(Some(&txn), b"a", b"1").unwrap(); // over an existing key
        t.insert(Some(&txn), b"d", b"1").unwrap(); // fresh
        assert_eq!(t.delete(Some(&txn), b"b").unwrap(), Some(b"0".to_vec()));
        assert_eq!(t.delete(Some(&txn), b"zz").unwrap(), None);
        u.insert(Some(&txn), b"y", b"1").unwrap();
        versioned(&txn, &t, b"v", b"new", Some(b"0"));
        versioned(&txn, &t, b"w", b"new", None);
        left_entry(&txn, &t);
        let mut n = BTree::create(Arc::clone(&pool), Some(&txn)).unwrap();
        for i in 0..600 {
            n.insert(Some(&txn), &key(i), &value(i, 200)).unwrap();
        }
        t.insert(Some(&txn), b"a", b"2").unwrap();
        assert!(t.delete(Some(&txn), b"c").unwrap().is_some());
        let grown = pool.page_count();
        assert!(grown > size + 10, "the new tree and the log span pages");
        drop(n);
        txn.rollback().unwrap();

        assert_eq!(contents(&t), before_t);
        assert_eq!(contents(&u), before_u);
        t.check_invariants().unwrap();
        u.check_invariants().unwrap();
        assert!(slots(&pool).is_empty(), "no slot is in use");
        // Every page the transaction took (the new tree's and the undo
        // log's) is free again.
        let free_after = free_pages(&pool);
        let taken = grown - size;
        assert!(free_before.is_subset(&free_after));
        assert_eq!(free_after.len() as u64, free_before.len() as u64 + taken);
        assert_eq!(pool.page_count(), grown);
    }

    #[test]
    fn rollback_after_splits_and_merges() {
        let (_disk, pool) = setup(5);
        let mut t = BTree::create(Arc::clone(&pool), None).unwrap();
        for i in 0..300u32 {
            t.insert(None, format!("p{i:05}").as_bytes(), &value(i, 100))
                .unwrap();
        }
        let before = contents(&t);
        let txn = pool.begin();
        for i in 0..3000u32 {
            t.insert(Some(&txn), &key(i), &value(i, 200)).unwrap();
        }
        for i in (0..3000u32).step_by(2) {
            assert!(t.delete(Some(&txn), &key(i)).unwrap().is_some());
        }
        for i in (0..300u32).step_by(2) {
            let k = format!("p{i:05}");
            assert!(t.delete(Some(&txn), k.as_bytes()).unwrap().is_some());
        }
        for i in (1..300u32).step_by(4) {
            let k = format!("p{i:05}");
            t.insert(Some(&txn), k.as_bytes(), &value(i + 7, 150))
                .unwrap();
        }
        t.check_invariants().unwrap();
        txn.rollback().unwrap();
        t.check_invariants().unwrap();
        assert_eq!(contents(&t), before);
    }

    #[test]
    fn rollback_to_savepoint_keeps_earlier_work() {
        let (_disk, pool) = setup(6);
        let mut t = BTree::create(Arc::clone(&pool), None).unwrap();
        t.insert(None, b"a", b"0").unwrap();
        let txn = pool.begin();
        let sp0 = txn.savepoint();
        assert_eq!(sp0.0, 0);
        txn.rollback_to(sp0).unwrap(); // nothing to undo
        t.insert(Some(&txn), b"a", b"1").unwrap();
        t.insert(Some(&txn), b"b", b"1").unwrap();
        let sp = txn.savepoint();
        assert_eq!(sp.0, 2, "a savepoint is the record count");
        t.insert(Some(&txn), b"a", b"2").unwrap();
        t.insert(Some(&txn), b"c", b"2").unwrap();
        t.delete(Some(&txn), b"b").unwrap();
        txn.rollback_to(sp).unwrap();
        assert_eq!(txn.savepoint(), sp);
        assert_eq!(slots(&pool)[0].2.count, 2, "the slot follows");
        assert_eq!(contents(&t), vec![kv("a", "1"), kv("b", "1")]);
        // Rolling back to the same savepoint again is a no-op.
        txn.rollback_to(sp).unwrap();
        assert_eq!(contents(&t), vec![kv("a", "1"), kv("b", "1")]);
        t.insert(Some(&txn), b"d", b"3").unwrap();
        let sp2 = txn.savepoint();
        t.delete(Some(&txn), b"a").unwrap();
        txn.rollback_to(sp2).unwrap();
        txn.commit().unwrap();
        assert_eq!(contents(&t), vec![kv("a", "1"), kv("b", "1"), kv("d", "3")]);

        // A full rollback after a partial one undoes the rest.
        let txn = pool.begin();
        t.insert(Some(&txn), b"e", b"4").unwrap();
        let sp = txn.savepoint();
        t.insert(Some(&txn), b"a", b"5").unwrap();
        txn.rollback_to(sp).unwrap();
        t.delete(Some(&txn), b"b").unwrap();
        txn.rollback().unwrap();
        assert_eq!(contents(&t), vec![kv("a", "1"), kv("b", "1"), kv("d", "3")]);
        assert!(slots(&pool).is_empty());
    }

    #[test]
    fn rollback_to_savepoint_frees_tree_created_after_it() {
        let (_disk, pool) = setup(7);
        let mut keep = BTree::create(Arc::clone(&pool), None).unwrap();
        let txn = pool.begin();
        keep.insert(Some(&txn), b"x", b"1").unwrap();
        let sp = txn.savepoint();
        let mut t = BTree::create(Arc::clone(&pool), Some(&txn)).unwrap();
        for i in 0..100u32 {
            t.insert(Some(&txn), &key(i), &value(i, 200)).unwrap();
        }
        let pages = t.reachable_pages().unwrap();
        drop(t);
        let free_before = free_pages(&pool).len() as u64;
        txn.rollback_to(sp).unwrap();
        // The tree's pages and the log's emptied pages are free.
        assert!(free_pages(&pool).len() as u64 >= free_before + pages);
        txn.commit().unwrap();
        assert_eq!(contents(&keep), vec![kv("x", "1")]);
    }

    #[test]
    fn drop_queue_respects_savepoints() {
        let (_disk, pool) = setup(8);
        let mut t = BTree::create(Arc::clone(&pool), None).unwrap();
        for i in 0..200u32 {
            t.insert(None, &key(i), &value(i, 200)).unwrap();
        }
        let meta = t.meta_page();

        // A full rollback cancels the drop.
        let txn = pool.begin();
        txn.drop_tree_at_commit(meta);
        txn.rollback().unwrap();
        assert_eq!(contents(&t).len(), 200);

        // A drop queued after the savepoint is cancelled by rolling back
        // to it.
        let txn = pool.begin();
        t.insert(Some(&txn), b"b", b"2").unwrap();
        let sp = txn.savepoint();
        t.delete(Some(&txn), &key(0)).unwrap();
        txn.drop_tree_at_commit(meta);
        txn.rollback_to(sp).unwrap();
        txn.commit().unwrap();
        assert_eq!(contents(&t).len(), 201);
        t.check_invariants().unwrap();

        // A drop queued at the savepoint's position survives it, and runs
        // only after the commit.
        let txn = pool.begin();
        t.insert(Some(&txn), b"c", b"3").unwrap();
        txn.drop_tree_at_commit(meta);
        let sp = txn.savepoint();
        t.insert(Some(&txn), b"d", b"4").unwrap();
        txn.rollback_to(sp).unwrap();
        assert_eq!(t.get(&key(7)).unwrap(), Some(value(7, 200)));
        assert_eq!(contents(&t).len(), 202, "still readable before commit");
        let pages = t.reachable_pages().unwrap();
        let free_before = free_pages(&pool).len() as u64;
        txn.commit().unwrap();
        drop(t);
        assert_eq!(free_pages(&pool).len() as u64, free_before + pages);

        // A transaction that only drops (no write) still drops at commit.
        let mut t2 = BTree::create(Arc::clone(&pool), None).unwrap();
        t2.insert(None, b"a", b"1").unwrap();
        let free_before = free_pages(&pool).len() as u64;
        let txn = pool.begin();
        txn.drop_tree_at_commit(t2.meta_page());
        txn.drop_tree_at_commit(t2.meta_page()); // queued once
        txn.commit().unwrap();
        assert_eq!(free_pages(&pool).len() as u64, free_before + 2);
    }

    #[test]
    fn dropped_txn_rolls_back() {
        let (_disk, pool) = setup(9);
        let mut t = BTree::create(Arc::clone(&pool), None).unwrap();
        t.insert(None, b"a", b"0").unwrap();
        {
            let txn = pool.begin();
            t.insert(Some(&txn), b"a", b"1").unwrap();
            t.insert(Some(&txn), b"b", b"1").unwrap();
        }
        assert_eq!(contents(&t), vec![kv("a", "0")]);
        assert!(slots(&pool).is_empty());
        // An abandoned one keeps its slot, as after a crash.
        let txn = pool.begin();
        t.insert(Some(&txn), b"c", b"1").unwrap();
        txn.abandon();
        assert_eq!(slots(&pool).len(), 1);
        assert_eq!(contents(&t), vec![kv("a", "0"), kv("c", "1")]);
    }

    #[test]
    fn txn_is_send() {
        fn send<T: Send>() {}
        send::<Txn>();
    }

    #[test]
    fn no_sync_commit_writes_without_sync() {
        let (_disk, pool) = setup(12);
        let mut t = BTree::create(Arc::clone(&pool), None).unwrap();
        pool.set_flush_policy(FlushPolicy::NoSync);
        let durable = pool.wal().durable_lsn();
        let txn = pool.begin();
        t.insert(Some(&txn), b"a", b"1").unwrap();
        let id = txn.id().unwrap();
        txn.commit().unwrap();
        assert_eq!(pool.wal().durable_lsn(), durable, "no sync happened");
        let in_file = pool.wal().scan().unwrap();
        assert!(
            in_file
                .iter()
                .any(|(_, r)| *r == Record::Commit { txn: id }),
            "the commit record was written to the file"
        );
        pool.set_flush_policy(FlushPolicy::Sync);
        let txn = pool.begin();
        t.insert(Some(&txn), b"b", b"1").unwrap();
        txn.commit().unwrap();
        assert!(pool.wal().durable_lsn() > durable);
    }

    fn x_lock(txn: &Txn, t: &BTree, key: &[u8]) -> crate::Result<crate::Locked> {
        use crate::{LockKey, LockKind, LockMode, LockWait};
        txn.lock(
            t,
            LockKey::Key(key.to_vec()),
            LockMode::Exclusive,
            LockKind::NextKey,
            LockWait::NoWait,
            crate::Implicit::None,
        )
    }

    #[test]
    fn commit_releases_locks() {
        let (_disk, pool) = setup(20);
        let mut t = BTree::create(Arc::clone(&pool), None).unwrap();
        let txn = pool.begin();
        t.insert(Some(&txn), b"a", b"1").unwrap();
        x_lock(&txn, &t, b"a").unwrap();
        x_lock(&txn, &t, b"b").unwrap();
        assert_eq!(pool.lock_count(), 2);
        let other = pool.begin();
        assert!(matches!(
            x_lock(&other, &t, b"a"),
            Err(crate::Error::LockNotAvailable)
        ));
        txn.commit().unwrap();
        assert_eq!(pool.lock_count(), 0);
        assert_eq!(x_lock(&other, &t, b"a").unwrap(), crate::Locked::Granted);
        other.commit().unwrap();
        assert_eq!(pool.lock_count(), 0);
    }

    #[test]
    fn rollback_releases_locks() {
        let (_disk, pool) = setup(21);
        let mut t = BTree::create(Arc::clone(&pool), None).unwrap();
        let txn = pool.begin();
        t.insert(Some(&txn), b"a", b"1").unwrap();
        x_lock(&txn, &t, b"a").unwrap();
        // A savepoint rollback keeps the locks.
        let sp = txn.savepoint();
        x_lock(&txn, &t, b"b").unwrap();
        t.insert(Some(&txn), b"b", b"1").unwrap();
        txn.rollback_to(sp).unwrap();
        assert_eq!(pool.lock_count(), 2);
        txn.rollback().unwrap();
        assert_eq!(pool.lock_count(), 0);
        assert_eq!(t.get(b"a").unwrap(), None);
    }

    #[test]
    fn dropped_txn_releases_locks() {
        let (_disk, pool) = setup(22);
        let mut t = BTree::create(Arc::clone(&pool), None).unwrap();
        let txn = pool.begin();
        t.insert(Some(&txn), b"a", b"1").unwrap();
        x_lock(&txn, &t, b"a").unwrap();
        drop(txn);
        assert_eq!(pool.lock_count(), 0);
        assert_eq!(t.get(b"a").unwrap(), None);
        // Without writes, and abandoned.
        let txn = pool.begin();
        x_lock(&txn, &t, b"a").unwrap();
        drop(txn);
        assert_eq!(pool.lock_count(), 0);
        let txn = pool.begin();
        x_lock(&txn, &t, b"a").unwrap();
        txn.abandon();
        assert_eq!(pool.lock_count(), 0);
    }

    #[test]
    fn read_only_txn_can_lock() {
        let (_disk, pool) = setup(23);
        let t = BTree::create(Arc::clone(&pool), None).unwrap();
        let end = pool.wal().end_lsn();
        let txn = pool.begin();
        x_lock(&txn, &t, b"a").unwrap();
        let other = pool.begin();
        assert!(matches!(
            x_lock(&other, &t, b"a"),
            Err(crate::Error::LockNotAvailable)
        ));
        assert_eq!(txn.id(), None, "locking is not a write");
        txn.commit().unwrap();
        assert_eq!(pool.wal().end_lsn(), end, "no I/O");
        assert_eq!(pool.lock_count(), 0);
        assert_eq!(x_lock(&other, &t, b"a").unwrap(), crate::Locked::Granted);
        other.rollback().unwrap();
        assert_eq!(pool.lock_count(), 0);
    }

    #[test]
    #[cfg(debug_assertions)]
    #[should_panic(expected = "tree latch or mtr held")]
    fn waiting_inside_an_mtr_panics_in_debug() {
        use crate::{LockKey, LockKind, LockMode, LockWait};
        let (_disk, pool) = setup(26);
        let t = BTree::create(Arc::clone(&pool), None).unwrap();
        let txn = pool.begin();
        let _mtr = pool.mtr();
        assert_eq!(crate::lock::latches_held(), 1, "the gate counts");
        let wait = LockWait::Wait(std::time::Duration::from_millis(100));
        let _ = txn.lock(
            &t,
            LockKey::Key(b"a".to_vec()),
            LockMode::Exclusive,
            LockKind::RecordOnly,
            wait,
            crate::Implicit::None,
        );
    }

    #[test]
    fn deadlock_weight_counts_undo_records() {
        use std::time::{Duration, Instant};

        use crate::{LockKey, LockKind, LockMode, LockWait};
        let (_disk, pool) = setup(25);
        let mut t = BTree::create(Arc::clone(&pool), None).unwrap();
        let heavy = pool.begin();
        for key in [b"w1", b"w2", b"w3"] {
            t.insert(Some(&heavy), key, b"1").unwrap();
        }
        let light = pool.begin();
        x_lock(&heavy, &t, b"k1").unwrap();
        x_lock(&light, &t, b"k2").unwrap();
        x_lock(&light, &t, b"k3").unwrap();
        // Heavy: 3 undo records + 1 lock. Light: 2 locks, so on locks
        // alone heavy would be the victim.
        let wait = |txn: &Txn, key: &[u8]| {
            let key = LockKey::Key(key.to_vec());
            let wait = LockWait::Wait(Duration::from_secs(2));
            let none = crate::Implicit::None;
            txn.lock(
                &t,
                key,
                LockMode::Exclusive,
                LockKind::RecordOnly,
                wait,
                none,
            )
        };
        std::thread::scope(|s| {
            let heavy_wait = s.spawn(|| wait(&heavy, b"k2"));
            let deadline = Instant::now() + Duration::from_secs(2);
            while pool.lock_count() < 4 {
                assert!(Instant::now() < deadline, "heavy never queued");
                std::thread::sleep(Duration::from_millis(5));
            }
            let r = wait(&light, b"k1");
            assert!(matches!(r, Err(crate::Error::Deadlock)), "{r:?}");
            light.rollback().unwrap();
            let r = heavy_wait.join().unwrap();
            assert_eq!(r.unwrap(), crate::Locked::Granted);
        });
        heavy.rollback().unwrap();
        assert_eq!(pool.lock_count(), 0);
    }

    /// Implicit locks and inheritance on rollback (Task 4).
    mod implicit {
        use std::sync::Arc;
        use std::thread;
        use std::time::{Duration, Instant};

        use super::{Txn, setup};
        use crate::btree::BTree;
        use crate::{Error, Implicit, LockKey, LockKind, LockMode, LockWait, Locked};

        const SHORT: LockWait = LockWait::Wait(Duration::from_millis(200));
        const LONG: LockWait = LockWait::Wait(Duration::from_secs(2));

        fn key(s: &str) -> LockKey {
            LockKey::Key(s.as_bytes().to_vec())
        }

        fn x_record(txn: &Txn, t: &BTree, k: &str, wait: LockWait) -> crate::Result<Locked> {
            let (x, ro) = (LockMode::Exclusive, LockKind::RecordOnly);
            txn.lock(t, key(k), x, ro, wait, Implicit::Record)
        }

        /// Polls `f` until it holds, failing after 2 s.
        fn wait_until(f: impl Fn() -> bool) {
            let deadline = Instant::now() + Duration::from_secs(2);
            while !f() {
                assert!(Instant::now() < deadline, "condition not reached in 2 s");
                thread::sleep(Duration::from_millis(5));
            }
        }

        #[test]
        fn implicit_lock_of_active_writer_blocks() {
            let (_disk, pool) = setup(30);
            let mut t = BTree::create(Arc::clone(&pool), None).unwrap();
            let t1 = pool.begin();
            t.put_version(&t1, b"k", b"row").unwrap();
            assert_eq!(pool.lock_count(), 0, "the write's lock is implicit");
            let t2 = pool.begin();
            let start = Instant::now();
            let r = x_record(&t2, &t, "k", SHORT);
            let took = start.elapsed();
            assert!(matches!(r, Err(Error::LockWaitTimeout)), "{r:?}");
            assert!(took >= Duration::from_millis(200), "{took:?}");
            assert!(took < Duration::from_secs(10), "{took:?}");
            // T1's lock is explicit now; T2's timed-out request is gone.
            assert_eq!(pool.lock_count(), 1);
            // Without the implicit check, nothing is in the way.
            let none = Implicit::None;
            let (x, ro) = (LockMode::Exclusive, LockKind::RecordOnly);
            let r = t2.lock(&t, key("j"), x, ro, LockWait::NoWait, none);
            assert_eq!(r.unwrap(), Locked::Granted);
            t1.rollback().unwrap();
            t2.rollback().unwrap();
            assert_eq!(pool.lock_count(), 0);
        }

        #[test]
        fn implicit_lock_gone_after_commit() {
            let (_disk, pool) = setup(31);
            let mut t = BTree::create(Arc::clone(&pool), None).unwrap();
            let t1 = pool.begin();
            t.put_version(&t1, b"k", b"row").unwrap();
            let t2 = pool.begin();
            let r = x_record(&t2, &t, "k", LockWait::NoWait);
            assert!(matches!(r, Err(Error::LockNotAvailable)), "{r:?}");
            t1.commit().unwrap();
            assert_eq!(pool.lock_count(), 0, "commit released the made lock");
            assert_eq!(
                x_record(&t2, &t, "k", LockWait::NoWait).unwrap(),
                Locked::Granted
            );
            // The writer's commit wakes a waiter. Its wait outlasts the
            // join guard, so a lost wake-up fails the guard instead of
            // ending at the waiter's deadline with the grant already made.
            let t3 = pool.begin();
            t.put_version(&t3, b"j", b"row").unwrap();
            let wake = LockWait::Wait(Duration::from_secs(60));
            thread::scope(|s| {
                let w = s.spawn(|| x_record(&t2, &t, "j", wake));
                wait_until(|| pool.lock_count() == 3);
                t3.commit().unwrap();
                let deadline = Instant::now() + crate::test_util::GUARD;
                while !w.is_finished() {
                    assert!(
                        Instant::now() < deadline,
                        "the commit did not wake the waiter"
                    );
                    thread::sleep(Duration::from_millis(1));
                }
                assert_eq!(w.join().unwrap().unwrap(), Locked::Granted);
            });
            t2.commit().unwrap();
            assert_eq!(pool.lock_count(), 0);
        }

        #[test]
        fn implicit_via_clustered() {
            let (_disk, pool) = setup(32);
            let mut c = BTree::create(Arc::clone(&pool), None).unwrap();
            let mut ix = BTree::create(Arc::clone(&pool), None).unwrap();
            let t1 = pool.begin();
            c.put_version(&t1, b"1", b"a").unwrap();
            ix.insert(Some(&t1), b"a1", b"").unwrap();
            let t2 = pool.begin();
            let via = Implicit::Clustered {
                tree: &c,
                key: b"1",
            };
            let (x, ro) = (LockMode::Exclusive, LockKind::RecordOnly);
            let r = t2.lock(&ix, key("a1"), x, ro, LockWait::NoWait, via);
            assert!(matches!(r, Err(Error::LockNotAvailable)), "{r:?}");
            // The made lock is on the secondary entry.
            let r = t2.lock(&c, key("1"), x, ro, LockWait::NoWait, Implicit::None);
            assert_eq!(r.unwrap(), Locked::Granted);
            t1.commit().unwrap();
            let r = t2.lock(&ix, key("a1"), x, ro, LockWait::NoWait, via);
            assert_eq!(r.unwrap(), Locked::Granted);
            t2.commit().unwrap();
        }

        #[test]
        fn own_implicit_lock_never_blocks() {
            let (_disk, pool) = setup(33);
            let mut t = BTree::create(Arc::clone(&pool), None).unwrap();
            let t1 = pool.begin();
            t.put_version(&t1, b"k", b"row").unwrap();
            assert_eq!(x_record(&t1, &t, "k", SHORT).unwrap(), Locked::Granted);
            assert_eq!(pool.lock_count(), 1, "only the requested lock");
            t1.commit().unwrap();
            assert_eq!(pool.lock_count(), 0);
        }

        /// An abandoned writer's id stays active (its versions are still in
        /// the tree), but it holds no locks: none is made in its name.
        #[test]
        fn abandoned_writer_holds_no_implicit_lock() {
            let (_disk, pool) = setup(34);
            let mut t = BTree::create(Arc::clone(&pool), None).unwrap();
            let t1 = pool.begin();
            t.put_version(&t1, b"k", b"row").unwrap();
            let id = t1.id().unwrap();
            t1.abandon();
            assert!(pool.read_view().active.contains(&id));
            let t2 = pool.begin();
            // NoWait: granted without waiting for anyone.
            let r = x_record(&t2, &t, "k", LockWait::NoWait);
            assert_eq!(r.unwrap(), Locked::Granted);
            assert_eq!(pool.lock_count(), 1);
            t2.commit().unwrap();
            assert_eq!(pool.lock_count(), 0);
        }

        /// The classic insert setup: T1 inserts k, T2 and T3 wait for S on
        /// it, T1 rolls back. Both waiters hold S gap locks on the next key
        /// afterwards, so an insert into that gap waits.
        #[test]
        fn rollback_of_insert_moves_waiters_to_gap() {
            let (_disk, pool) = setup(35);
            let mut t = BTree::create(Arc::clone(&pool), None).unwrap();
            let t0 = pool.begin();
            t.put_version(&t0, b"z", b"row").unwrap();
            t0.commit().unwrap();
            let t1 = pool.begin();
            t.put_version(&t1, b"k", b"row").unwrap();
            let (t2, t3) = (pool.begin(), pool.begin());
            let s_next_key = |txn: &Txn| {
                let (s, nk) = (LockMode::Shared, LockKind::NextKey);
                txn.lock(&t, key("k"), s, nk, LONG, Implicit::Record)
            };
            thread::scope(|s| {
                let w2 = s.spawn(|| s_next_key(&t2));
                wait_until(|| pool.lock_count() == 2); // T1's made X + T2
                let w3 = s.spawn(|| s_next_key(&t3));
                wait_until(|| pool.lock_count() == 3);
                t1.rollback().unwrap();
                assert_eq!(w2.join().unwrap().unwrap(), Locked::Granted);
                assert_eq!(w3.join().unwrap().unwrap(), Locked::Granted);
            });
            assert_eq!(t.get(b"k").unwrap(), None);
            // T2 and T3: an S gap lock on z each (inherited), nothing on
            // k, which is gone.
            assert_eq!(pool.lock_count(), 2);
            let t4 = pool.begin();
            let (x, ii) = (LockMode::Exclusive, LockKind::InsertIntention);
            let r = t4.lock(&t, key("z"), x, ii, SHORT, Implicit::None);
            assert!(matches!(r, Err(Error::LockWaitTimeout)), "{r:?}");
            t2.commit().unwrap();
            let r = t4.lock(&t, key("z"), x, ii, LockWait::NoWait, Implicit::None);
            assert!(matches!(r, Err(Error::LockNotAvailable)), "T3's gap lock");
            t3.commit().unwrap();
            let r = t4.lock(&t, key("z"), x, ii, LockWait::NoWait, Implicit::None);
            assert_eq!(r.unwrap(), Locked::Granted);
            assert_eq!(pool.lock_count(), 0);
        }

        /// The review's race: T2 reads T1 as k's holder, then T1 rolls the
        /// insert back (k removed, T1 still active). The conversion happened
        /// under the latch the holder was read under, before the removal,
        /// so the removal moved T1's made lock to the gap: T2 is not left
        /// waiting behind a lock on a key that no longer exists. The hook
        /// runs the rollback after the read and conversion, before T2's
        /// request.
        #[test]
        fn holder_removed_after_read_is_not_converted_stale() {
            let (_disk, pool) = setup(37);
            let mut t = BTree::create(Arc::clone(&pool), None).unwrap();
            let t1 = Arc::new(pool.begin());
            t.put_version(&t1, b"a", b"row").unwrap(); // keep T1 active
            let sp = t1.savepoint();
            t.put_version(&t1, b"k", b"row").unwrap();
            let t2 = pool.begin();
            let rolled = Arc::clone(&t1);
            super::super::AFTER_CONVERT_HOOK.with(|h| {
                *h.borrow_mut() = Some(Box::new(move || rolled.rollback_to(sp).unwrap()));
            });
            // NoWait: a stale made lock on k would fail this at once.
            let r = x_record(&t2, &t, "k", LockWait::NoWait);
            assert_eq!(r.unwrap(), Locked::Granted);
            assert_eq!(t.get(b"k").unwrap(), None);
            assert!(
                t1.id()
                    .is_some_and(|id| pool.read_view().active.contains(&id))
            );
            // T1's made X became a gap lock on the supremum; T2 holds k.
            assert_eq!(pool.lock_count(), 2);
            let r = t2.lock(
                &t,
                key("k"),
                LockMode::Exclusive,
                LockKind::RecordOnly,
                LockWait::NoWait,
                Implicit::None,
            );
            assert_eq!(r.unwrap(), Locked::Granted);
            t2.commit().unwrap();
            Arc::into_inner(t1).unwrap().rollback().unwrap();
            assert_eq!(pool.lock_count(), 0);
        }

        /// The Clustered variant of the race: a rollback undoes a row's
        /// index entry before its clustered record, so in between the
        /// entry is gone while the clustered record is still the active
        /// T1's. A savepoint rollback of the entry alone holds that state
        /// still (deterministic: no hook needed). T2's request through the
        /// entry must make no lock for T1 on the removed entry.
        #[test]
        fn removed_secondary_entry_is_not_converted() {
            let (_disk, pool) = setup(38);
            let mut c = BTree::create(Arc::clone(&pool), None).unwrap();
            let mut ix = BTree::create(Arc::clone(&pool), None).unwrap();
            let t1 = pool.begin();
            c.put_version(&t1, b"1", b"a").unwrap();
            let sp = t1.savepoint();
            ix.insert(Some(&t1), b"a1", b"").unwrap();
            // Undo only the entry insert: the clustered record stays T1's.
            t1.rollback_to(sp).unwrap();
            assert_eq!(ix.get(b"a1").unwrap(), None);
            assert_eq!(c.latest(b"1").unwrap().unwrap().trx, t1.id().unwrap());
            let t2 = pool.begin();
            let via = Implicit::Clustered {
                tree: &c,
                key: b"1",
            };
            let (x, ro) = (LockMode::Exclusive, LockKind::RecordOnly);
            // NoWait: a lock made for T1 on the entry would fail this.
            let r = t2.lock(&ix, key("a1"), x, ro, LockWait::NoWait, via);
            assert_eq!(r.unwrap(), Locked::Granted);
            assert_eq!(pool.lock_count(), 1, "only T2's; none made for T1");
            t2.commit().unwrap();
            t1.rollback().unwrap();
            assert_eq!(pool.lock_count(), 0);
        }

        /// Whether another thread could X-latch `page` of `pool` now.
        fn x_latchable(pool: &Arc<crate::buffer::BufferPool>, page: crate::PageId) -> bool {
            let pool = Arc::clone(pool);
            crate::test_util::join_within(thread::spawn(move || {
                let frame = pool.frame_of(page).expect("cached");
                let latch = pool.frame(frame);
                let got = latch.try_lock_x(crate::latch::Level::Page);
                if got {
                    latch.unlock_x(crate::latch::Level::Page);
                }
                got
            }))
        }

        /// The holder is read and converted under one hold of the S latch
        /// of the leaf holding the record whose writer is read (for
        /// `Clustered`, the clustered record's leaf): a hook between the
        /// read and the conversion finds that leaf not X-latchable from
        /// another thread, and it is free again once `lock` returns.
        #[test]
        fn holder_converts_under_leaf_latch() {
            let (_disk, pool) = setup(39);
            let mut c = BTree::create(Arc::clone(&pool), None).unwrap();
            let mut ix = BTree::create(Arc::clone(&pool), None).unwrap();
            let t1 = pool.begin();
            c.put_version(&t1, b"1", b"a").unwrap();
            ix.insert(Some(&t1), b"a1", b"").unwrap();
            let leaf = c.leaf_page(b"1").unwrap();
            let (x, ro) = (LockMode::Exclusive, LockKind::RecordOnly);
            let via = Implicit::Clustered {
                tree: &c,
                key: b"1",
            };
            for (made, (t, k, implicit)) in [(&c, "1", Implicit::Record), (&ix, "a1", via)]
                .into_iter()
                .enumerate()
            {
                let t2 = pool.begin();
                let (tx, rx) = std::sync::mpsc::channel();
                let p = Arc::clone(&pool);
                super::super::BEFORE_CONVERT_HOOK.with(|h| {
                    let f = move || tx.send(x_latchable(&p, leaf)).unwrap();
                    *h.borrow_mut() = Some(Box::new(f));
                });
                let r = t2.lock(t, key(k), x, ro, LockWait::NoWait, implicit);
                assert!(matches!(r, Err(Error::LockNotAvailable)), "{k}: {r:?}");
                let latchable = rx.try_recv().expect("the hook ran");
                assert!(
                    !latchable,
                    "{k}: the leaf is S-latched until the conversion"
                );
                // T1's made locks stay until it ends: one per round.
                assert_eq!(pool.lock_count(), made + 1, "{k}: T1's lock was made");
                assert!(x_latchable(&pool, leaf), "{k}: released on return");
                assert_eq!(crate::lock::latches_held(), 0);
                t2.rollback().unwrap();
            }
            t1.rollback().unwrap();
            assert_eq!(pool.lock_count(), 0);
            c.check_invariants().unwrap();
            ix.check_invariants().unwrap();
        }

        /// A savepoint rollback of an insert moves the record's locks too,
        /// the rolling-back transaction's own included.
        #[test]
        fn rollback_to_savepoint_moves_locks() {
            let (_disk, pool) = setup(36);
            let mut t = BTree::create(Arc::clone(&pool), None).unwrap();
            let t1 = pool.begin();
            let sp = t1.savepoint();
            t.put_version(&t1, b"k", b"row").unwrap();
            assert_eq!(x_record(&t1, &t, "k", SHORT).unwrap(), Locked::Granted);
            t1.rollback_to(sp).unwrap();
            // T1's X on k is now an X gap lock on the supremum.
            assert_eq!(pool.lock_count(), 1);
            let t2 = pool.begin();
            let (x, ii) = (LockMode::Exclusive, LockKind::InsertIntention);
            let r = t2.lock(
                &t,
                LockKey::Supremum,
                x,
                ii,
                LockWait::NoWait,
                Implicit::None,
            );
            assert!(matches!(r, Err(Error::LockNotAvailable)), "{r:?}");
            assert_eq!(
                x_record(&t2, &t, "k", LockWait::NoWait).unwrap(),
                Locked::Granted
            );
            t1.commit().unwrap();
            t2.commit().unwrap();
            assert_eq!(pool.lock_count(), 0);
        }
    }
}
