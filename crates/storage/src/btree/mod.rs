//! A persistent B+tree over the buffer pool, InnoDB style: all entries live in
//! the leaves, which are chained left to right through their `aux` field;
//! internal nodes hold separator keys and child pointers.
//!
//! # On-disk shape
//!
//! - A meta page whose bytes 0..8 hold the root `PageId` (u64 LE) and bytes
//!   8..16 the tag `RQLBTMT1`, checked by `open`. Its id is the tree's stable
//!   handle (`meta_page`); the root moves when it splits.
//! - Internal node: `aux` is the leftmost child, holding keys `< key_0`; cell
//!   `i` is `(key_i, child_i)` and `child_i` holds keys in `[key_i, key_i+1)`.
//! - Leaf: sorted `(key, value)` cells; `aux` is the next leaf (0 = none).
//!
//! # Mini-transactions
//!
//! `create`, `insert` and `delete` each change the tree inside exactly one
//! mtr and commit at the end, so each change is atomic in the log (and on
//! recovery); an optimistic attempt that restarts pessimistically (see
//! "Concurrency") drops its mtr having changed nothing. On error the `?`
//! drops the mtr, which restores every page it changed: a failed
//! operation (an I/O error, a pool exhausted mid-split) leaves the tree
//! exactly as it was. `destroy` frees pages in mtrs of at
//! most `DESTROY_BATCH` frees each, the meta page last. Given a
//! transaction (`crate::txn`), a write first logs the change's undo record
//! in an undo mtr of its own (`Txn::log_undo`), then makes the change in
//! its index mtr (`create` logs its `CreateTree` record after creating the
//! tree, which nothing reaches yet); with `None` it is redo-only. A crash
//! or error between the two leaves an undo record whose change is absent,
//! which rollback skips. Rollback applies inverses inside its own mtrs
//! through `put_in`/`delete_in`. Reads use plain read guards; every write
//! goes through the mtr passed to the private helpers.
//!
//! # Versioned records
//!
//! A table's clustered tree holds versioned records (`crate::mvcc`):
//! `put_version` and `delete_mark` write them, with `Version` undo
//! records; `get_row` and `rows` return the row bytes of the version a
//! `ReadMode` sees. Locking reads use `latest` and `latest_range`, which
//! return the latest record decoded (writer, delete mark, row), delete-
//! marked ones included, and `key_after`, the key a range's closing lock
//! goes on (`crate::lock`). Unversioned trees (the catalog, secondary indexes)
//! use the raw `insert`/`delete`/`get`/`range`. The two families must not
//! be mixed on one tree.
//! Node pages use their first `PAGE_USABLE` bytes (the rest is the page LSN).
//!
//! # Guard discipline
//!
//! An optimistic write X-latches only its leaf through its mtr (see
//! "Concurrency"). A pessimistic write (`put_in`, `delete_in`) X-latches
//! every node on its root-to-leaf path through its mtr, whose memo keeps
//! the latches (and pins) until it commits (`crate::mtr`): InnoDB's
//! pessimistic descent. Splits and merges then re-fetch path nodes
//! through the mtr without locking again. All
//! tree pages are at `Level::Page`, so the checker does not see the order
//! among them; under the tree's exclusive latch no other thread latches
//! them, which is what keeps the paths below deadlock-free, not the global
//! order. Two of them break "parent before child, left before right": a
//! merge latches a left sibling after the right node, and `set_root`
//! latches the meta page after the path.
//!
//! The header (the allocator, `Level::Alloc`) comes after every page in the
//! latch order, so an mtr latches all its tree pages before it allocates or
//! frees: `put_in` X-latches the meta page before the descent (a root split
//! changes it after allocating; it is handed back if the root did not
//! split), splits touch only path nodes and fresh pages after allocating,
//! and `delete_in` frees the pages that merges and the root collapse
//! emptied only at its end. Otherwise the meta page is read through the mtr
//! and handed back at once unless the mtr already held it. Reading a page
//! the mtr holds through the pool instead would wait for itself (debug
//! builds panic if the mtr holds it X; an S re-read waits silently if an X
//! request is queued behind it).
//!
//! A guard is one access to a page's bytes, and no guard is held across
//! recursion into a child: a node is read, its child id computed and the
//! guard dropped before descending. At most three guards are held at once: a
//! split holds the node plus its freshly allocated right sibling, a merge
//! holds the parent plus the two children being merged. The mtr pins every
//! page it latched until it commits (`buffer::MIN_CAPACITY` is 32). A page is
//! freed (`free_page`) only after every guard on it has been dropped, and
//! `RangeIter` holds no guard between `next` calls.
//!
//! # Delete
//!
//! After removing from a child, if the child's `used_bytes < PAGE_SIZE / 4`
//! it is merged with an adjacent sibling if the result fits in one page: the
//! right sibling first, else the left one; there is no redistribution. The
//! right node of the pair is always folded into the left one and freed, so
//! the leaf chain only needs `left.aux = right.aux`. An internal root left
//! with zero keys is replaced by its `aux` child.
//!
//! Merging is optional. A transient failure (`PoolExhausted`, I/O) before the
//! merge has changed any page just skips it, so a delete whose removal took
//! effect is not reported as failed. Corruption, and any error once the merge
//! has begun installing pages, still propagates.
//!
//! # Scans and concurrent mutation
//!
//! A `RangeIter` (or `RowIter`) does not borrow the tree, so the tree may be
//! modified while a scan is open (from another thread, or even from inside
//! the scan loop). The iterator never trusts a page id across `next` calls.
//! Each time its buffer of copied entries runs dry it takes the tree latch
//! shared, re-seeks from the root to the key just past the last one it
//! copied, fills the buffer from the leaf there (latching the leaf `aux`
//! names before releasing one with no entry to copy; seeking again from
//! the root past a batch with no visible row), and drops the latch. So it
//! never follows a link into a page that has since been freed or reused,
//! and never holds the latch while the caller runs. The output stays
//! strictly ascending, never repeats a key, and never goes back below the
//! last copied key. Keys strictly after it reflect the tree
//! as it is when each batch is filled: entries already copied are returned
//! even if deleted meanwhile, and inserts behind the cursor are not seen.
//! A `RowIter` resolves each copied record to the version its `ReadMode`
//! sees while it still holds the latch (see `crate::mvcc` for why that
//! matters), so its output is exactly the snapshot's rows, whatever
//! writers and rollbacks do meanwhile.
//!
//! # Concurrency
//!
//! Each tree has one latch (`BufferPool::tree_latch`: an `RwLock<()>` by
//! meta page, with the tree's height hint), fetched once by
//! `create`/`open`, so every handle on a tree shares it. Every read
//! (`get`, `get_row`, each `RangeIter`/`RowIter` batch,
//! `check_invariants`) holds it shared for that one operation.
//!
//! Every write first tries **optimistically**, also under the shared
//! latch: `insert`, `delete`, `put_version`, `delete_mark`,
//! `try_insert_version` and `try_insert_entry` open their index mtr,
//! descend latch-coupled to the leaf, X-latch it in the mtr
//! (`descend_x`), and make the change there if it fits: an upsert that
//! needs no split, a removal that leaves the leaf non-empty and at least
//! `UNDERFULL` (the merge threshold: a node the pessimistic delete would
//! not merge), or any removal from a root leaf. Otherwise the mtr is
//! dropped unchanged, everything is released, and the write restarts
//! **pessimistically** under the exclusive latch, with the algorithms
//! below (splits, merges, root growth and collapse). A transaction's undo
//! record is logged once, before the index mtr, with only the tree latch
//! held; the restart reuses it. `destroy`, each rollback step on the tree
//! (`crate::txn::undo_to`, around `put_in`/`delete_in`, which take no
//! latch themselves) and purge's removals hold the latch exclusively.
//!
//! So every change of a tree's shape (a split, a merge, a root change, a
//! page freed or unlinked) is made under its exclusive latch; under the
//! shared one only leaf contents change. `walk` (one guard at a time,
//! uncoupled) and `RangeIter`'s re-seeks rely on that. The latch comes
//! before the checkpoint gate in the lock order, so it is taken before
//! the operation's mtr. It is not reentrant, so no operation calls
//! another public one on the same tree. Every latch guard is a
//! `crate::lock::Latched`, counted per thread, so a row-lock wait with a
//! latch held is caught in debug builds.
//!
//! Page latches go top-down and left to right only. Readers descend with
//! S **latch coupling** (`seek_leaf`): from the meta page down, each child
//! is latched before its parent is released, so a reader holds at most
//! two page latches, a parent and its child, never two pages that aren't
//! adjacent on its path. Moving along the leaf chain is coupled the same
//! way, left before right (`next_leaf`). A reader reads the leaf under its
//! S latch (`with_leaf`: `Txn::holder` also converts an implicit lock
//! there, the lock-system mutex under the page latch, never waiting) and
//! releases every page latch before it returns; iterators hold nothing
//! between batches.
//!
//! An optimistic writer descends the same way and X-latches the leaf
//! directly in its mtr while still holding the parent, at the depth the
//! height hint (`TreeLatch::height`) names. Every pessimistic write
//! stores the height it found under the exclusive latch (`set_height`),
//! root splits and collapses included; a hint still wrong (unknown
//! before the tree's first pessimistic write, say) is corrected without
//! a latch upgrade (`descend_x`). Holding the leaf X it may S-latch leaves to its right
//! (`successor_in`, `prefixed_in`), never one to its left and never a
//! parent: a coupled reader holds a parent while it waits for the child,
//! so a writer latching child then parent could deadlock with it. A write
//! that would need its leaf's predecessor runs pessimistically instead:
//! a unique check whose prefix may reach into the left neighbour
//! (`try_insert_entry`); removals that move row locks to the next record
//! (rollback, purge) stay under the exclusive latch anyway.
//!
//! MVCC versions are resolved with no page latch held but still under the
//! tree latch, so a rollback (tree exclusive across its pop) never frees
//! an undo page a reader is about to follow; optimistic writers free no
//! page at all.
//!
//! # Checked inserts
//!
//! `try_insert_version` (a clustered tree) and `try_insert_entry` (a
//! secondary index) make an insert's duplicate check, its insert-intention
//! check (`LockSys::insert_blocked`, which never waits), the write and the
//! gap-lock inheritance (`LockSys::on_insert`) as one atomic unit: under
//! the leaf's X latch, in the index mtr (the next key's leaf, if it is to
//! the right, S-latched until the mtr commits), or, on the pessimistic
//! restart, under the tree's exclusive latch. So two inserters can't both
//! find a key free. The checks are made once beforehand with no page
//! latched, so a blocked insert logs no undo record. When a check fails
//! nothing is written and the caller, with no latch held, takes the lock
//! it names and tries again from the start (`TryInsert`).
//!
//! # Two trees
//!
//! The full lock order is in `crate::buffer` ("Lock order"); for trees it
//! is: tree latches (clustered before secondary), the checkpoint gate,
//! then page latches (parent before child, left before right, a fresh
//! split page as a right sibling), all before undo, transaction-system
//! and allocator pages. An operation that latches two trees takes a
//! table's clustered tree's latch before its secondary index's, and the
//! lock-system mutex only under them. The paths that touch two trees:
//!
//! - `try_insert_entry` with a `UniqueCheck`: the clustered tree shared,
//!   then the index shared (optimistic) or exclusive (the restart), held
//!   together;
//! - `Txn::lock` reading an `Implicit::Clustered` holder: the clustered
//!   tree shared, then the index shared, held together;
//! - purge's `LeftEntry`: the table tree shared to read the row's
//!   versions, released; then, to delete the entry, the table tree shared
//!   (to check the row's latest record has not changed) and the index
//!   exclusive, held together;
//! - rollback (`crate::txn::undo_to`): one tree's exclusive latch per
//!   undo record, never two.
//!
//! Every other operation latches one tree.
//!
//! Page latches across two trees go one way only: from a secondary index
//! to its clustered tree. The optimistic unique check reads clustered
//! records (S, coupled) while it holds the index leaf X; nothing latches
//! an index page while it holds a clustered page (`Txn::holder` releases
//! the index leaf before it latches the clustered one). And a secondary
//! index's entries are removed only pessimistically, under the index's
//! exclusive latch (rollback and purge through `delete_in`; `delete` is
//! not for indexes): `holder`'s `Implicit::Clustered` case converts a lock
//! for an entry whose existence only that guarantees.

pub(crate) mod node;
mod stats;

pub use stats::LeafSample;

use std::collections::{HashSet, VecDeque};
use std::ops::{Bound, ControlFlow};
use std::sync::atomic::Ordering;
use std::sync::{Arc, PoisonError, RwLockReadGuard, RwLockWriteGuard};

use crate::buffer::{BufferPool, HEIGHT_UNKNOWN, PageReadGuard, TreeLatch};
use crate::error::{Error, Result};
use crate::latch::Level;
use crate::lock::{Latched, LockKey};
use crate::mtr::Mtr;
use crate::mvcc::{self, LatestVersion, ReadMode};
use crate::page::{PAGE_SIZE, PAGE_USABLE, PageBuf, PageId};
use crate::txn::Txn;
use crate::undo::{RollPtr, UndoOp};
use node::{MAX_ENTRY, MAX_KEY, NodeKind};

/// Bytes 8..16 of a meta page: marks it as a B+tree meta page.
const META_TAG: [u8; 8] = *b"RQLBTMT1";

/// Descent deeper than this means a cycle in a corrupt file (a real tree of
/// 16 KiB pages is never more than a handful of levels deep).
const MAX_DEPTH: usize = 32;

/// What a child reports to its parent after an insert: the separator key and
/// the new right sibling to link in, if the child split.
type Split = Option<(Vec<u8>, PageId)>;

/// A node lighter than this after losing an entry tries to merge.
const UNDERFULL: usize = PAGE_USABLE / 4;

/// `destroy` frees at most this many pages per mtr.
const DESTROY_BATCH: usize = 16;

/// What `delete_from` saw in a node while holding only a read guard.
enum Step {
    /// A leaf without the key: nothing to change.
    Missing,
    /// A leaf holding the key.
    Leaf,
    /// An internal node: the child position (0 = `aux`) and its id.
    Child(usize, PageId),
}

/// What a checked insert (`BTree::try_insert_version`,
/// `BTree::try_insert_entry`) did. Only `Inserted` wrote anything. The
/// other two name the lock to take before trying again: the call returns
/// with no latch held, the caller takes that lock (it may wait), then
/// calls `try_insert_*` again from the start. Always: after any lock
/// wait, whatever it returned, the caller loops back to `try_insert_*`
/// and never treats a granted lock as permission to write. In particular
/// an insert-intention request may return `Granted` because its record
/// was removed while it waited (`Txn::lock`), which leaves it holding
/// nothing where the key now goes; only the retry finds that gap.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TryInsert {
    /// The record was written.
    Inserted,
    /// A record is in the way: the key itself (live, or delete-marked and
    /// not X-locked by the inserter), or for a unique index the entry of
    /// a possibly live duplicate. The caller locks it (S next-key, with
    /// its implicit holder) and checks it again: still live is a
    /// duplicate-key error. If a clustered record is delete-marked once
    /// the S lock is granted, the caller must also take an X lock on it
    /// (record-only suffices) before retrying: `try_insert_version` only
    /// writes over a delete-marked record its inserter X-locks (InnoDB's
    /// insert-by-modify), so retrying under S alone returns `Exists`
    /// forever.
    Exists(Vec<u8>),
    /// Another owner's gap or next-key lock on this record blocks the
    /// insert into the gap before it: the caller requests an X
    /// insert-intention lock on it.
    GapLocked(LockKey),
}

/// What a checked insert's checks found (`BTree::version_check`,
/// `BTree::entry_check`): `Break` with the outcome if the insert can't go
/// ahead, else `Continue` with the record at the key, if any, and (if
/// there is none) the next key.
type Checked = ControlFlow<TryInsert, (Option<Vec<u8>>, Option<LockKey>)>;

/// The duplicate check of a unique secondary index, for
/// `BTree::try_insert_entry`.
#[derive(Clone, Copy)]
pub struct UniqueCheck<'a> {
    /// The length of the key prefix holding the index values: entries
    /// sharing it are duplicates if their row is live.
    pub prefix_len: usize,
    /// The index's clustered tree, which entries' values are keys of.
    pub clustered: &'a BTree,
    /// `live(clustered_key, latest)`: whether that row's latest version
    /// (`None`: no record) still has these index values and is not
    /// deleted. Called under the clustered tree's shared latch and the
    /// index's latch (shared, with the index leaf X-latched, or
    /// exclusive): it must take no latch.
    pub live: &'a dyn Fn(&[u8], Option<&LatestVersion>) -> bool,
}

/// A B+tree mapping byte-string keys to byte-string values.
pub struct BTree {
    pool: Arc<BufferPool>,
    meta: PageId,
    /// The tree's latch, shared with every other handle on it.
    latch: Arc<TreeLatch>,
}

impl BTree {
    /// Allocates a meta page and an empty leaf root in one mtr. With a
    /// transaction, its `CreateTree` undo record is logged next, in an
    /// undo mtr of its own: the tree is unreachable until the caller links
    /// it, so a crash between the two leaks its pages (unreachable, not
    /// corrupt), and a failed undo mtr destroys it again.
    pub fn create(pool: Arc<BufferPool>, txn: Option<&Txn>) -> Result<BTree> {
        let meta_id = {
            let mtr = pool.mtr();
            let mut meta = mtr.new_page()?;
            let root = {
                let mut g = mtr.new_page()?;
                node::init(&mut g, NodeKind::Leaf);
                g.page_id()
            };
            meta[0..8].copy_from_slice(&root.0.to_le_bytes());
            meta[8..16].copy_from_slice(&META_TAG);
            let meta_id = meta.page_id();
            drop(meta);
            mtr.commit()?;
            meta_id
        };
        if let Some(t) = txn
            && let Err(e) = t.log_undo(meta_id, UndoOp::CreateTree)
        {
            // Best effort: the undo error is what the caller gets, and a
            // failed cleanup only leaks the unreachable tree's pages.
            let _ = BTree::open(Arc::clone(&pool), meta_id).and_then(BTree::destroy);
            return Err(e);
        }
        let latch = pool.tree_latch(meta_id);
        Ok(BTree {
            pool,
            meta: meta_id,
            latch,
        })
    }

    /// Opens an existing tree by its meta page. Fails with `Corrupt` if the
    /// page does not carry the meta tag or names an invalid root.
    pub fn open(pool: Arc<BufferPool>, meta: PageId) -> Result<BTree> {
        {
            let g = pool.fetch_read(meta)?;
            if g[8..16] != META_TAG {
                return Err(Error::Corrupt(format!(
                    "page {meta:?} is not a B+tree meta page"
                )));
            }
        }
        let latch = pool.tree_latch(meta);
        let tree = BTree { pool, meta, latch };
        tree.root()?;
        Ok(tree)
    }

    /// The tree's meta page id, to pass to `open` later.
    pub fn meta_page(&self) -> PageId {
        self.meta
    }

    /// Takes the tree's latch shared (also for purge, around `lookup`).
    pub(crate) fn shared(&self) -> Latched<RwLockReadGuard<'_, ()>> {
        Latched::new(Level::Tree, "tree latch", || {
            self.latch.read().unwrap_or_else(PoisonError::into_inner)
        })
    }

    /// Takes the tree's latch exclusively (also for purge, around
    /// `lookup` and `delete_in`).
    pub(crate) fn exclusive(&self) -> Latched<RwLockWriteGuard<'_, ()>> {
        Latched::new(Level::Tree, "tree latch", || {
            self.latch.write().unwrap_or_else(PoisonError::into_inner)
        })
    }

    /// `shared`, for a secondary index whose table's clustered tree is
    /// (or may be) latched by this thread: checked at
    /// `Level::TreeSecondary`, after the clustered tree's.
    pub(crate) fn shared_secondary(&self) -> Latched<RwLockReadGuard<'_, ()>> {
        Latched::new(Level::TreeSecondary, "secondary-index latch", || {
            self.latch.read().unwrap_or_else(PoisonError::into_inner)
        })
    }

    /// `exclusive`, for a secondary index (see `shared_secondary`).
    pub(crate) fn exclusive_secondary(&self) -> Latched<RwLockWriteGuard<'_, ()>> {
        Latched::new(Level::TreeSecondary, "secondary-index latch", || {
            self.latch.write().unwrap_or_else(PoisonError::into_inner)
        })
    }

    /// Frees every page of the tree, the meta page included. All page ids
    /// are collected first (one guard at a time), then freed with no guard
    /// held, in mtrs of at most `DESTROY_BATCH` frees, the meta page last.
    /// Fails with `Corrupt` on a cycle or a page reached twice, before
    /// anything is freed. A failure partway leaks the pages not yet freed.
    pub fn destroy(self) -> Result<()> {
        let _x = self.exclusive();
        let mut seen = HashSet::from([self.meta]);
        let mut order = Vec::new();
        let mut stack = vec![(self.root()?, 0usize)];
        while let Some((page, depth)) = stack.pop() {
            if depth >= MAX_DEPTH {
                return Err(too_deep());
            }
            if !seen.insert(page) {
                return Err(Error::Corrupt(format!("page {page:?} is reachable twice")));
            }
            order.push(page);
            let g = self.pool.fetch_read(page)?;
            node::validate(&g)?;
            if node::kind(&g)? == NodeKind::Internal {
                for pos in 0..=node::len(&g) {
                    stack.push((child_at_pos(&g, pos)?, depth + 1));
                }
            }
        }
        order.push(self.meta);
        for batch in order.chunks(DESTROY_BATCH) {
            let mtr = self.pool.mtr();
            for &page in batch {
                mtr.free_page(page)?;
            }
            mtr.commit()?;
        }
        Ok(())
    }

    /// Looks up `key` (the raw value: for a versioned tree, the latest
    /// record with its header).
    pub fn get(&self, key: &[u8]) -> Result<Option<Vec<u8>>> {
        let _s = self.shared();
        self.lookup(key)
    }

    /// `get` without the latch: the caller holds it.
    pub(crate) fn lookup(&self, key: &[u8]) -> Result<Option<Vec<u8>>> {
        self.with_leaf(key, |value| Ok(value.map(<[u8]>::to_vec)))
    }

    /// Runs `f` on the value stored at `key` (`None` if there is none)
    /// while still holding the S latch of the leaf it was read from,
    /// reached by latch coupling (see "Concurrency" in the module docs);
    /// everything is released before it returns. The caller holds the
    /// tree latch. `f` must not wait (it may take the lock-system mutex:
    /// `Txn::holder`'s conversion).
    pub(crate) fn with_leaf<R>(
        &self,
        key: &[u8],
        f: impl FnOnce(Option<&[u8]>) -> Result<R>,
    ) -> Result<R> {
        let g = seek_leaf(&self.pool, self.meta, Bound::Included(key))?;
        f(node::search(&g, key).ok().map(|i| node::value_at(&g, i)))
    }

    /// Inserts or replaces `key`, returning the previous value if any. With
    /// a transaction, the `Put` undo record is logged first, in its own
    /// undo mtr (`Txn::log_undo`), then the change is made in the index
    /// mtr; with `None` the change is redo-only. Optimistic first (see
    /// "Concurrency" in the module docs): a change that needs a split
    /// restarts under the exclusive latch, reusing the undo record.
    ///
    /// With a transaction, the caller must hold, until the transaction
    /// ends, a lock that excludes every other transaction's write of `key`
    /// (the schema lock X, or the row lock of the clustered row `key`
    /// embeds): rollback's `Put` inverse relies on it (see "Rollback" in
    /// `crate::txn`), and so does the index mtr's check that the key still
    /// holds the record the undo record was made from, read under the
    /// shared latch only.
    pub fn insert(
        &mut self,
        txn: Option<&Txn>,
        key: &[u8],
        value: &[u8],
    ) -> Result<Option<Vec<u8>>> {
        check_entry(key, value.len())?;
        let s = self.shared();
        let logged = match txn {
            None => None,
            Some(t) => {
                let old = self.lookup(key)?;
                t.log_undo(
                    self.meta,
                    UndoOp::Put {
                        key: key.to_vec(),
                        old: old.clone(),
                    },
                )?;
                after_undo()?;
                Some(old)
            }
        };
        if let Some(old) = self.try_put(key, value, logged.as_ref())? {
            return Ok(old);
        }
        drop(s);
        let _x = self.exclusive();
        self.put_pessimistic(key, value, logged.as_ref())
    }

    /// The optimistic upsert of `key` -> `value` (the caller holds the
    /// shared latch): the previous value once written, `None` (nothing
    /// changed, nothing held) if the leaf needs a split. With `logged`,
    /// first checks the key still holds that record (see `unchanged`).
    fn try_put(
        &self,
        key: &[u8],
        value: &[u8],
        logged: Option<&Option<Vec<u8>>>,
    ) -> Result<Option<Option<Vec<u8>>>> {
        self.optimistic(key, |mtr, leaf| {
            let mut g = mtr.fetch_write(leaf.page)?;
            if let Some(l) = logged {
                unchanged(current(&g, key), l)?;
            }
            leaf_put(&mut g, leaf.page, key, value)
        })
    }

    /// The pessimistic upsert (the caller holds the exclusive latch): one
    /// mtr, `put_in`, checked against `logged` as `try_put` does.
    fn put_pessimistic(
        &self,
        key: &[u8],
        value: &[u8],
        logged: Option<&Option<Vec<u8>>>,
    ) -> Result<Option<Vec<u8>>> {
        let mtr = self.pool.mtr();
        let old = self.put_in(&mtr, key, value)?;
        if let Some(l) = logged {
            unchanged(old.clone(), l)?;
        }
        mtr.commit()?;
        Ok(old)
    }

    /// The change `insert` makes, inside the caller's `mtr`, logging no
    /// undo (also rollback's inverse of a removal). The caller holds the
    /// tree's exclusive latch.
    pub(crate) fn put_in(
        &self,
        mtr: &Mtr<'_>,
        key: &[u8],
        value: &[u8],
    ) -> Result<Option<Vec<u8>>> {
        // Validate before touching any page: inside the tree a failed node
        // insert means "split needed", never "too large".
        check_entry(key, value.len())?;
        // The meta page is X-latched before the descent: a root split
        // changes it after allocating (the header, `Level::Alloc`), when a
        // page can no longer be latched. It is handed back unless the root
        // split, or the mtr held it already.
        let held = mtr.holds(self.meta);
        let root = parse_root(&*mtr.fetch_write(self.meta)?, self.meta)?;
        let mut height = 0;
        let (old, split) = self.insert_into(mtr, root, key, value, 0, &mut height)?;
        match split {
            Some((sep, right)) => {
                self.grow_root(mtr, root, &sep, right)?;
                height += 1;
            }
            None if !held => mtr.release_early(self.meta),
            None => {}
        }
        // Under the exclusive latch, so no optimistic write races the
        // store: after a root split, they find the new height at once
        // instead of X-latching the root until one corrects the hint.
        self.set_height(height);
        Ok(old)
    }

    /// Removes `key`, returning its value if it was present. Optimistic
    /// first: a removal that leaves its leaf non-empty and at least
    /// `UNDERFULL` (the merge threshold), or any removal from a root leaf, is
    /// made under the shared latch with only the leaf X-latched; any other
    /// restarts under the exclusive latch, where underfull nodes on the
    /// path are merged with a sibling when the result fits a page. With a
    /// transaction, a key that is present gets its `Del` undo record logged
    /// first, in its own undo mtr, then is removed in the index mtr;
    /// deleting a missing key logs nothing.
    ///
    /// Not for a secondary index: its entries are removed only
    /// pessimistically, under its exclusive latch (rollback and purge,
    /// through `delete_in`), which `Txn::holder`'s `Implicit::Clustered`
    /// case relies on (see "Two trees" in the module docs). The engine
    /// calls `delete` only on the catalog.
    ///
    /// With a transaction, the caller must hold, until the transaction
    /// ends, a lock that excludes every other transaction's write of `key`
    /// (the schema lock X, or the row lock of the clustered row `key`
    /// embeds): rollback's `Del` inverse relies on it (see "Rollback" in
    /// `crate::txn`), as does the check `insert` describes.
    pub fn delete(&mut self, txn: Option<&Txn>, key: &[u8]) -> Result<Option<Vec<u8>>> {
        #[cfg(debug_assertions)]
        debug_assert!(
            !self.latch.secondary.load(Ordering::Relaxed),
            "BTree::delete on a secondary index"
        );
        // A key that is too long can never have been inserted.
        if key.len() > MAX_KEY {
            return Ok(None);
        }
        let s = self.shared();
        let logged = match txn {
            None => None,
            Some(t) => {
                let Some(old) = self.lookup(key)? else {
                    return Ok(None);
                };
                t.log_undo(
                    self.meta,
                    UndoOp::Del {
                        key: key.to_vec(),
                        old: old.clone(),
                    },
                )?;
                after_undo()?;
                Some(Some(old))
            }
        };
        let done = self.optimistic(key, |mtr, leaf| {
            let mut g = mtr.fetch_write(leaf.page)?;
            let found = node::search(&g, key).ok();
            if let Some(l) = &logged {
                unchanged(found.map(|i| node::value_at(&g, i).to_vec()), l)?;
            }
            match found {
                None => Ok(Some(None)),
                Some(i) if removal_fits(&g, i, leaf.root) => {
                    let old = node::value_at(&g, i).to_vec();
                    node::remove_at(&mut g, i);
                    // Checked on the leaf as left, independently of
                    // `removal_fits`' arithmetic: never a node the
                    // pessimistic delete would have merged. A threshold bug
                    // trips this in any test that deletes, concurrent ones
                    // included; `check_invariants` sees only empty leaves
                    // (an underfull leaf can be legal there).
                    debug_assert!(
                        leaf.root || (node::len(&g) > 0 && node::used_bytes(&g) >= UNDERFULL),
                        "an optimistic delete left leaf {:?} below the merge threshold",
                        leaf.page
                    );
                    Ok(Some(Some(old)))
                }
                Some(_) => Ok(None),
            }
        })?;
        if let Some(old) = done {
            return Ok(old);
        }
        drop(s);
        let _x = self.exclusive();
        let mtr = self.pool.mtr();
        let old = self.delete_in(&mtr, key)?;
        if let Some(l) = &logged {
            unchanged(old.clone(), l)?;
        }
        mtr.commit()?;
        Ok(old)
    }

    /// The change `delete` makes, inside the caller's `mtr`, logging no
    /// undo (also rollback's inverse of an insert). The caller holds the
    /// tree's exclusive latch.
    pub(crate) fn delete_in(&self, mtr: &Mtr<'_>, key: &[u8]) -> Result<Option<Vec<u8>>> {
        // A key that is too long can never have been inserted.
        if key.len() > MAX_KEY {
            return Ok(None);
        }
        let root = self.root_in(mtr)?;
        // Pages emptied by merges and the root collapse are freed last:
        // freeing latches the header (`Level::Alloc`), after which no
        // other page (a sibling at a level above, the meta page) could be
        // latched any more.
        let mut emptied = Vec::new();
        let mut height = 0;
        let old = self
            .delete_from(mtr, root, key, 0, &mut height, &mut emptied)?
            .0;
        if old.is_some() {
            height = height.saturating_sub(self.collapse_root(mtr, root, &mut emptied)?);
        }
        // Under the exclusive latch, as in `put_in`.
        self.set_height(height);
        for page in emptied {
            mtr.free_page(page)?;
        }
        Ok(old)
    }

    /// Iterates the entries with keys within `start..end` in ascending order.
    /// Empty or inverted ranges yield nothing (they never panic). The bounds
    /// are copied, so the iterator borrows neither them nor the tree; see the
    /// module docs for what a scan sees if the tree changes meanwhile.
    pub fn range(&self, start: Bound<&[u8]>, end: Bound<&[u8]>) -> Result<RangeIter> {
        self.scan(start, end, None)
    }

    /// `range`, resolving each record through `mode` when it is `Some`.
    fn scan(
        &self,
        start: Bound<&[u8]>,
        end: Bound<&[u8]>,
        mode: Option<ReadMode>,
    ) -> Result<RangeIter> {
        let start = start.map(<[u8]>::to_vec);
        let end = end.map(<[u8]>::to_vec);
        let empty = match (&start, &end) {
            (Bound::Included(s), Bound::Included(e)) => s > e,
            (Bound::Included(s) | Bound::Excluded(s), Bound::Included(e) | Bound::Excluded(e)) => {
                s >= e
            }
            _ => false,
        };
        if !empty {
            self.root()?; // report a bad meta page now rather than on `next`
        }
        Ok(RangeIter {
            pool: Arc::clone(&self.pool),
            meta: self.meta,
            latch: Arc::clone(&self.latch),
            mode,
            lower: start,
            end,
            buf: VecDeque::new(),
            done: empty,
        })
    }

    /// Iterates every entry in ascending key order.
    pub fn iter(&self) -> Result<RangeIter> {
        self.range(Bound::Unbounded, Bound::Unbounded)
    }

    /// Versioned tree: writes `row` as the new latest version of `key`, by
    /// `txn`. The `Version { old }` undo record (`old`: the previous latest
    /// record, if any) is logged first, in its own undo mtr; then the index
    /// mtr writes the record, whose roll pointer names that undo record
    /// (`RollPtr::NONE` if there was no previous record), optimistically
    /// if it fits its leaf. Fails with `EntryTooLarge` if the key, or key
    /// + header + row, is too large; nothing changes then.
    ///
    /// `old` is read under the shared latch only, so the caller must keep
    /// every other transaction from writing `key` meanwhile (the engine
    /// holds the row's X lock; it inserts new rows with
    /// `try_insert_version`); the index mtr checks it (`unchanged`) and
    /// fails with `Corrupt` if another write got in between.
    pub fn put_version(&mut self, txn: &Txn, key: &[u8], row: &[u8]) -> Result<()> {
        if key.len() > MAX_KEY {
            return Err(Error::EntryTooLarge {
                size: key.len(),
                max: MAX_KEY,
            });
        }
        let s = self.shared();
        let old = self.lookup(key)?;
        if let Some(old) = &old {
            mvcc::decode_version(old)?;
        }
        let rec = self.log_version(txn, key, &old, row, false)?;
        if self.try_put(key, &rec, Some(&old))?.is_some() {
            return Ok(());
        }
        drop(s);
        let _x = self.exclusive();
        self.put_pessimistic(key, &rec, Some(&old))?;
        Ok(())
    }

    /// Versioned tree: inserts `row` as `key`'s record by `txn`, with the
    /// duplicate and insert-intention checks made atomically with the
    /// write: under the X latch of the record's leaf, in the index mtr
    /// (optimistic), or under the exclusive tree latch (pessimistic, when
    /// the leaf must split). See `TryInsert` for the caller's loop:
    ///
    /// - a record at `key`, live or delete-marked: `Exists(key)`, unless it
    ///   is delete-marked and `txn` holds an X lock on it (explicit,
    ///   record-only or next-key, or implicit: it wrote the delete mark);
    ///   then the new version is written over it as `put_version` does
    ///   (nothing inherits: the key already existed);
    /// - no record: with N the next key (`successor`), `GapLocked(N)` if
    ///   another owner's lock on N blocks an insert into its gap
    ///   (`LockSys::insert_blocked`); otherwise the record is written as
    ///   `put_version` does, the gap locks `txn` holds on N are copied to
    ///   it (`LockSys::on_insert`), and the new record is locked only
    ///   implicitly.
    ///
    /// The checks are made first with no page latched (`version_check`),
    /// so a blocked insert logs nothing; then the undo record is logged,
    /// and the index mtr makes them again under the leaf's X latch (a
    /// right sibling S-latched for N, see `successor_in`), where they
    /// count. A race between the two (another insert of `key`, a new gap
    /// lock) leaves an undo record whose change never happens: rollback
    /// skips it (a `Version` inverse needs this transaction's record
    /// naming it), purge finds nothing to do.
    ///
    /// Another transaction's implicit lock on the record is not converted
    /// here: `Exists` sends the caller to `Txn::lock`, which does it. An S
    /// lock lets the caller check the record. If the record is still live
    /// once the S lock is granted, that is a duplicate-key error (ERROR
    /// 1062). To write over a delete-marked one it must take X
    /// (record-only suffices) before retrying, or the retry returns
    /// `Exists` again. Fails with `EntryTooLarge` as `put_version` does.
    pub fn try_insert_version(&mut self, txn: &Txn, key: &[u8], row: &[u8]) -> Result<TryInsert> {
        if key.len() > MAX_KEY {
            return Err(Error::EntryTooLarge {
                size: key.len(),
                max: MAX_KEY,
            });
        }
        let s = self.shared();
        let old = match self.version_check(txn, key)? {
            ControlFlow::Break(outcome) => return Ok(outcome),
            ControlFlow::Continue((old, _)) => old,
        };
        let rec = self.log_version(txn, key, &old, row, false)?;
        let done = self.optimistic(key, |mtr, leaf| {
            let mut g = mtr.fetch_write(leaf.page)?;
            if current(&g, key) != old {
                return Ok(None); // raced: the pessimistic run checks again
            }
            let next = match old {
                Some(_) => None,
                None => {
                    let next = self.successor_in(mtr, &g, leaf.page, key)?;
                    if self
                        .pool
                        .locks
                        .insert_blocked(txn.owner(), self.meta, &next)
                    {
                        return Ok(Some(TryInsert::GapLocked(next)));
                    }
                    Some(next)
                }
            };
            if leaf_put(&mut g, leaf.page, key, &rec)?.is_none() {
                return Ok(None);
            }
            if let Some(next) = next {
                self.pool.locks.on_insert(self.meta, key, &next);
            }
            Ok(Some(TryInsert::Inserted))
        })?;
        if let Some(outcome) = done {
            return Ok(outcome);
        }
        drop(s);
        let _x = self.exclusive();
        let next = match self.version_check(txn, key)? {
            ControlFlow::Break(outcome) => return Ok(outcome),
            ControlFlow::Continue((now, next)) => {
                unchanged(now, &old)?;
                next
            }
        };
        self.put_pessimistic(key, &rec, Some(&old))?;
        if let Some(next) = next {
            self.pool.locks.on_insert(self.meta, key, &next);
        }
        Ok(TryInsert::Inserted)
    }

    /// `try_insert_version`'s checks, read with no page latch held (the
    /// caller holds the tree latch): `Break` with the outcome if the insert
    /// can't go ahead, else `Continue` with the record it writes over (a
    /// delete-marked one `txn` X-locks) or, if there is none, the next key.
    fn version_check(&self, txn: &Txn, key: &[u8]) -> Result<Checked> {
        if let Some(old) = self.lookup(key)? {
            let v = mvcc::decode_version(&old)?;
            if !(v.deleted && txn.x_locks_record(self, key, v.trx)) {
                return Ok(ControlFlow::Break(TryInsert::Exists(key.to_vec())));
            }
            return Ok(ControlFlow::Continue((Some(old), None)));
        }
        let next = self.successor(Bound::Included(key))?;
        if self
            .pool
            .locks
            .insert_blocked(txn.owner(), self.meta, &next)
        {
            return Ok(ControlFlow::Break(TryInsert::GapLocked(next)));
        }
        Ok(ControlFlow::Continue((None, Some(next))))
    }

    /// Secondary (unversioned) tree: inserts the entry `key` -> `value`
    /// (its row's clustered key) by `txn`, with the `Put` undo record as
    /// `insert`, the checks made atomically with the write as in
    /// `try_insert_version` (first with no page latched, then again under
    /// the leaf's X latch or the exclusive tree latch; see `TryInsert` for
    /// the caller's loop). With `unique`, the clustered tree's shared latch
    /// is taken first (clustered before secondary), then:
    ///
    /// - every entry sharing `key`'s first `prefix_len` bytes, other than
    ///   `key` itself (its own row's, from an earlier version), is a
    ///   duplicate if `live` holds for its row's latest version, or if
    ///   that version's writer is an active transaction other than `txn`
    ///   (it may yet roll back to a live one: the caller locks the entry
    ///   and checks again). The first duplicate gives `Exists(entry)`.
    ///
    /// Under the leaf's X latch the entries are read from the leaf and the
    /// leaves to its right, never its left: if one sharing the prefix
    /// could lie in a leaf to the left (the leaf is not the leftmost and
    /// its first key is not below the prefix), the insert runs
    /// pessimistically instead. The clustered records are read under the
    /// clustered tree's shared latch and its leaves' S latches, while the
    /// index leaf stays X-latched: page latches go from a secondary index
    /// to its clustered tree, never the other way (module docs).
    ///
    /// Then, unless `key` is already there (it is rewritten in place,
    /// inheriting nothing), the insert-intention check as in
    /// `try_insert_version` (`GapLocked(N)`), and after the insert the gap
    /// locks `txn` holds on N are copied to it.
    ///
    /// The caller must hold, until `txn` ends, a lock that excludes every
    /// other transaction's write of `key`: the row lock of the clustered
    /// row whose key `key` embeds. Rollback's `Put` inverse relies on it
    /// (see "Rollback" in `crate::txn`), and makes the undo record of a
    /// check that fails only in the index mtr harmless.
    pub fn try_insert_entry(
        &mut self,
        txn: &Txn,
        key: &[u8],
        value: &[u8],
        unique: Option<UniqueCheck<'_>>,
    ) -> Result<TryInsert> {
        if key.len() > MAX_KEY {
            return Err(Error::EntryTooLarge {
                size: key.len(),
                max: MAX_KEY,
            });
        }
        #[cfg(debug_assertions)]
        self.latch.secondary.store(true, Ordering::Relaxed);
        let _c = unique.map(|u| u.clustered.shared());
        let s = self.shared_secondary();
        let old = match self.entry_check(txn, key, unique.as_ref())? {
            ControlFlow::Break(outcome) => return Ok(outcome),
            ControlFlow::Continue((old, _)) => old,
        };
        check_entry(key, value.len())?;
        txn.log_undo(
            self.meta,
            UndoOp::Put {
                key: key.to_vec(),
                old: old.clone(),
            },
        )?;
        after_undo()?;
        let done = self.optimistic(key, |mtr, leaf| {
            let mut g = mtr.fetch_write(leaf.page)?;
            if current(&g, key) != old {
                return Ok(None); // raced: the pessimistic run checks again
            }
            if let Some(u) = &unique {
                let prefix = &key[..u.prefix_len.min(key.len())];
                // No predecessor access under a leaf X latch: an entry
                // sharing the prefix might lie in a leaf to the left, so
                // the pessimistic run makes the check. A first key below
                // the prefix bounds every key to the left below it too.
                let left_clear =
                    leaf.leftmost || (node::len(&g) > 0 && node::key_at(&g, 0) < prefix);
                if !left_clear {
                    return Ok(None);
                }
                let entries = self.prefixed_in(&g, leaf.page, prefix)?;
                if let Some(dup) = self.first_duplicate(txn, key, u, entries)? {
                    return Ok(Some(TryInsert::Exists(dup)));
                }
            }
            let next = match old {
                Some(_) => None,
                None => {
                    let next = self.successor_in(mtr, &g, leaf.page, key)?;
                    if self
                        .pool
                        .locks
                        .insert_blocked(txn.owner(), self.meta, &next)
                    {
                        return Ok(Some(TryInsert::GapLocked(next)));
                    }
                    Some(next)
                }
            };
            if leaf_put(&mut g, leaf.page, key, value)?.is_none() {
                return Ok(None);
            }
            if let Some(next) = next {
                self.pool.locks.on_insert(self.meta, key, &next);
            }
            Ok(Some(TryInsert::Inserted))
        })?;
        if let Some(outcome) = done {
            return Ok(outcome);
        }
        drop(s);
        let _x = self.exclusive_secondary();
        let next = match self.entry_check(txn, key, unique.as_ref())? {
            ControlFlow::Break(outcome) => return Ok(outcome),
            ControlFlow::Continue((now, next)) => {
                unchanged(now, &old)?;
                next
            }
        };
        self.put_pessimistic(key, value, Some(&old))?;
        if let Some(next) = next {
            self.pool.locks.on_insert(self.meta, key, &next);
        }
        Ok(TryInsert::Inserted)
    }

    /// `try_insert_entry`'s checks, read with no page latch held (the
    /// caller holds the tree latches): `Break` with the outcome if the
    /// insert can't go ahead, else `Continue` with the entry already at
    /// `key`, or, if there is none, the next key.
    fn entry_check(
        &self,
        txn: &Txn,
        key: &[u8],
        unique: Option<&UniqueCheck<'_>>,
    ) -> Result<Checked> {
        if let Some(u) = unique
            && let Some(dup) = self.duplicate(txn, key, u)?
        {
            return Ok(ControlFlow::Break(TryInsert::Exists(dup)));
        }
        if let Some(old) = self.lookup(key)? {
            return Ok(ControlFlow::Continue((Some(old), None)));
        }
        let next = self.successor(Bound::Included(key))?;
        if self
            .pool
            .locks
            .insert_blocked(txn.owner(), self.meta, &next)
        {
            return Ok(ControlFlow::Break(TryInsert::GapLocked(next)));
        }
        Ok(ControlFlow::Continue((None, Some(next))))
    }

    /// `try_insert_entry`'s duplicate search (see there) with no page
    /// latch held: the first entry sharing `key`'s prefix whose row may be
    /// live. The caller holds the clustered tree's shared latch and this
    /// tree's latch.
    fn duplicate(&self, txn: &Txn, key: &[u8], u: &UniqueCheck<'_>) -> Result<Option<Vec<u8>>> {
        let prefix = &key[..u.prefix_len.min(key.len())];
        let entries = self.prefixed(prefix)?;
        self.first_duplicate(txn, key, u, entries)
    }

    /// The first of `entries` (index entry, clustered key), other than
    /// `key` itself, whose row may be live (see `try_insert_entry`). The
    /// clustered records are read latch-coupled under the clustered tree's
    /// shared latch, which the caller holds (`try_insert_entry` takes it
    /// before this tree's): taking it here again could wait behind a
    /// queued exclusive request forever.
    fn first_duplicate(
        &self,
        txn: &Txn,
        key: &[u8],
        u: &UniqueCheck<'_>,
        entries: Vec<(Vec<u8>, Vec<u8>)>,
    ) -> Result<Option<Vec<u8>>> {
        // This thread holds a clustered tree's latch (its own record: a
        // failed `try_write` alone would pass if any thread held it), and
        // the clustered tree's latch is held.
        debug_assert!(
            crate::latch::holds(Level::Tree) && u.clustered.latch.try_write().is_err(),
            "the unique check runs under the clustered tree's latch"
        );
        for (entry, clustered_key) in entries {
            if entry == key {
                continue;
            }
            let latest = u
                .clustered
                .lookup(&clustered_key)?
                .map(|rec| LatestVersion::decode(&rec))
                .transpose()?;
            let pending = latest.as_ref().is_some_and(|l| {
                txn.id() != Some(l.trx) && self.pool.active_owner(l.trx).is_some()
            });
            if pending || (u.live)(&clustered_key, latest.as_ref()) {
                return Ok(Some(entry));
            }
        }
        Ok(None)
    }

    /// The entries whose keys start with `prefix`, ascending, copied leaf
    /// by leaf, latch-coupled. The caller holds the latch and no page.
    fn prefixed(&self, prefix: &[u8]) -> Result<Vec<(Vec<u8>, Vec<u8>)>> {
        let mut out = Vec::new();
        let mut g = seek_leaf(&self.pool, self.meta, Bound::Included(prefix))?;
        for _ in 0..self.pool.page_count() {
            if !copy_prefixed(&g, prefix, &mut out) {
                return Ok(out);
            }
            match next_leaf(&self.pool, g)? {
                Some(next) => g = next,
                None => return Ok(out),
            }
        }
        Err(cycle())
    }

    /// `prefixed` from leaf `g` (page `page`), X-latched by an optimistic
    /// write, rightward only: the entries in `g` from `prefix` on, then
    /// those of the leaves to its right, each S-latched (left before
    /// right) before the previous one is released. The caller has made
    /// sure none lies to the left.
    fn prefixed_in(
        &self,
        g: &PageBuf,
        page: PageId,
        prefix: &[u8],
    ) -> Result<Vec<(Vec<u8>, Vec<u8>)>> {
        let mut out = Vec::new();
        if !copy_prefixed(g, prefix, &mut out) {
            return Ok(out);
        }
        let mut next = node::aux(g);
        let mut right: Option<PageReadGuard<'_>> = None;
        for _ in 0..self.pool.page_count() {
            if next == PageId::HEADER {
                return Ok(out);
            }
            if next == page || right.as_ref().is_some_and(|r| r.page_id() == next) {
                return Err(cycle()); // re-latching a held page would hang
            }
            // The next leaf first, then the previous one goes.
            let r = self.pool.fetch_read(next)?;
            right = Some(r);
            let r = right.as_ref().expect("just set");
            node::validate(r)?;
            if node::kind(r)? != NodeKind::Leaf {
                return Err(Error::Corrupt(format!(
                    "leaf chain reaches non-leaf page {next:?}"
                )));
            }
            if !copy_prefixed(r, prefix, &mut out) {
                return Ok(out);
            }
            next = node::aux(r);
        }
        Err(cycle())
    }

    /// Versioned tree: delete-marks the latest version of `key`, by `txn`:
    /// a new version with the same row bytes and the delete mark, written
    /// as `put_version` does (it always fits its leaf: the same size as
    /// the record it replaces). Returns false, changing nothing, if `key`
    /// has no record or its latest version is already delete-marked. The
    /// caller excludes other writers of `key` as for `put_version`.
    pub fn delete_mark(&mut self, txn: &Txn, key: &[u8]) -> Result<bool> {
        if key.len() > MAX_KEY {
            return Ok(false);
        }
        let s = self.shared();
        let Some(old) = self.lookup(key)? else {
            return Ok(false);
        };
        let v = mvcc::decode_version(&old)?;
        if v.deleted {
            return Ok(false);
        }
        let row = v.row.to_vec();
        let old = Some(old);
        let rec = self.log_version(txn, key, &old, &row, true)?;
        if self.try_put(key, &rec, Some(&old))?.is_none() {
            drop(s);
            let _x = self.exclusive();
            self.put_pessimistic(key, &rec, Some(&old))?;
        }
        Ok(true)
    }

    /// The undo half of `put_version`, `delete_mark` and
    /// `try_insert_version`: logs the `Version` undo record of replacing
    /// `old` (the key's latest record, if any) in its own undo mtr, and
    /// returns the record to write, whose roll pointer names that undo
    /// record (`RollPtr::NONE` if there was no previous record).
    fn log_version(
        &self,
        txn: &Txn,
        key: &[u8],
        old: &Option<Vec<u8>>,
        row: &[u8],
        deleted: bool,
    ) -> Result<Vec<u8>> {
        check_entry(key, mvcc::VERSION_HDR + row.len())?;
        let step = txn.log_undo(
            self.meta,
            UndoOp::Version {
                key: key.to_vec(),
                old: old.clone(),
            },
        )?;
        after_undo()?;
        let roll_ptr = if old.is_some() {
            step.roll_ptr()
        } else {
            RollPtr::NONE
        };
        Ok(mvcc::encode_version(step.txn_id(), roll_ptr, deleted, row))
    }

    /// An optimistic write's attempt (see "Concurrency" in the module
    /// docs): the caller holds the tree latch shared. Opens the index mtr,
    /// X-latches the leaf for `key` in it (`descend_x`) and runs `f` on
    /// it: `Some` commits the mtr (whether `f` changed the leaf or not)
    /// and returns the result; `None`, which `f` returns only with nothing
    /// changed, drops the mtr, releasing everything, for the caller to
    /// restart pessimistically.
    fn optimistic<R>(
        &self,
        key: &[u8],
        f: impl FnOnce(&Mtr<'_>, &OptLeaf) -> Result<Option<R>>,
    ) -> Result<Option<R>> {
        #[cfg(test)]
        WRITE_RUNS.with(|c| c.set((c.get().0 + 1, c.get().1)));
        let mtr = self.pool.mtr();
        let leaf = self.descend_x(&mtr, key)?;
        #[cfg(test)]
        if let Some(hook) = OPTIMISTIC_LEAF_HOOK.with(|h| h.borrow_mut().take()) {
            hook();
        }
        match f(&mtr, &leaf)? {
            Some(r) => {
                mtr.commit()?;
                Ok(Some(r))
            }
            None => {
                drop(mtr);
                #[cfg(test)]
                WRITE_RUNS.with(|c| c.set((c.get().0, c.get().1 + 1)));
                Ok(None)
            }
        }
    }

    /// The optimistic descent to the leaf for `key`: from the meta page,
    /// internal pages are S-latched with coupling (each child latched
    /// before its parent is released, top-down only) and the leaf is
    /// X-latched in `mtr` directly, while its parent is still held, at the
    /// depth the tree's height hint names (`TreeLatch::height`). Under the
    /// shared tree latch the tree's shape can't change, and pessimistic
    /// writes store the height they leave (`set_height`), so the hint is
    /// rarely wrong (unknown before the first such write, say): a page
    /// X-latched at that depth that turns out internal is handed back
    /// (unchanged) and read shared like the others, and a leaf reached
    /// above it is released and taken X while its parent is still held;
    /// both correct the hint. Neither is a latch upgrade. Holds only the
    /// leaf (in `mtr`) on return.
    fn descend_x(&self, mtr: &Mtr<'_>, key: &[u8]) -> Result<OptLeaf> {
        let height = &self.latch.height;
        let mut hint = height.load(Ordering::Relaxed);
        let mut parent = self.pool.fetch_read(self.meta)?;
        let mut page = parse_root(&parent, self.meta)?;
        let mut leftmost = true;
        for depth in 0..MAX_DEPTH {
            let leaf = OptLeaf {
                page,
                leftmost,
                root: depth == 0,
            };
            if depth == hint {
                let g = mtr.fetch_write(page)?;
                node::validate(&g)?;
                if node::kind(&g)? == NodeKind::Leaf {
                    return Ok(leaf);
                }
                // The tree grew past the hint: the page is unchanged.
                drop(g);
                mtr.release_early(page);
                hint = HEIGHT_UNKNOWN;
                height.store(HEIGHT_UNKNOWN, Ordering::Relaxed);
            }
            // The child first, then the parent goes (the assignment
            // drops it).
            let g = self.pool.fetch_read(page)?;
            node::validate(&g)?;
            if node::kind(&g)? == NodeKind::Leaf {
                drop(g);
                height.store(depth, Ordering::Relaxed);
                let g = mtr.fetch_write(page)?;
                if node::kind(&g)? != NodeKind::Leaf {
                    return Err(Error::Corrupt(format!(
                        "leaf {page:?} changed kind under the tree latch"
                    )));
                }
                return Ok(leaf);
            }
            let pos = child_pos(&g, key);
            let child = child_at_pos(&g, pos)?;
            if child == page || child == self.meta {
                return Err(Error::Corrupt(format!(
                    "internal node {page:?} points at {child:?}"
                )));
            }
            leftmost &= pos == 0;
            parent = g;
            page = child;
        }
        drop(parent);
        Err(too_deep())
    }

    /// The first key after `key` as an optimistic write sees it from leaf
    /// `g` (page `page`, X-latched in `mtr`): in `g`, else the first key
    /// of the leaves to its right, each S-latched through `mtr` (left
    /// before right) and kept until it commits, so nothing can be inserted
    /// between `key` and that key before the write and its `on_insert`
    /// are done; `Supremum` past the last leaf.
    fn successor_in(
        &self,
        mtr: &Mtr<'_>,
        g: &PageBuf,
        page: PageId,
        key: &[u8],
    ) -> Result<LockKey> {
        let from = node::search(g, key).map_or_else(|i| i, |i| i + 1);
        if from < node::len(g) {
            return Ok(LockKey::Key(node::key_at(g, from).to_vec()));
        }
        let mut next = node::aux(g);
        for _ in 0..self.pool.page_count() {
            if next == PageId::HEADER {
                return Ok(LockKey::Supremum);
            }
            if next == page {
                return Err(cycle()); // its bytes are borrowed as `g`
            }
            let r = mtr.fetch_read(next)?;
            node::validate(&r)?;
            if node::kind(&r)? != NodeKind::Leaf {
                return Err(Error::Corrupt(format!(
                    "leaf chain reaches non-leaf page {next:?}"
                )));
            }
            if node::len(&r) > 0 {
                return Ok(LockKey::Key(node::key_at(&r, 0).to_vec()));
            }
            next = node::aux(&r);
        }
        Err(cycle())
    }

    /// Versioned tree: the row bytes of the version of `key` that `mode`
    /// sees, `None` if there is none or it is delete-marked. The version
    /// is resolved under the shared latch.
    pub fn get_row(&self, key: &[u8], mode: &ReadMode) -> Result<Option<Vec<u8>>> {
        let _s = self.shared();
        match self.lookup(key)? {
            Some(latest) => mvcc::visible(&self.pool, &latest, mode),
            None => Ok(None),
        }
    }

    /// Versioned tree: iterates `(key, row bytes)` of the rows `mode` sees
    /// with keys within `start..end`, ascending, as `range` does. Each
    /// batch's versions are resolved before the latch is dropped (see the
    /// module docs).
    pub fn rows(&self, start: Bound<&[u8]>, end: Bound<&[u8]>, mode: ReadMode) -> Result<RowIter> {
        Ok(RowIter {
            inner: self.scan(start, end, Some(mode))?,
        })
    }

    /// Versioned tree: the latest record of `key`, decoded (writer, delete
    /// mark, row), delete-marked or not; `None` if there is no record.
    /// Read under the shared latch. What a locking read reads once its
    /// lock is granted, and where an implicit lock's holder is found.
    pub fn latest(&self, key: &[u8]) -> Result<Option<LatestVersion>> {
        let _s = self.shared();
        self.lookup(key)?
            .map(|rec| LatestVersion::decode(&rec))
            .transpose()
    }

    /// Versioned tree: iterates `(key, latest record decoded)` of every
    /// record with keys within `start..end`, delete-marked ones included,
    /// ascending. Batched as `range` (no latch between `next` calls).
    pub fn latest_range(&self, start: Bound<&[u8]>, end: Bound<&[u8]>) -> Result<LatestIter> {
        Ok(LatestIter {
            inner: self.scan(start, end, None)?,
        })
    }

    /// The first key after `bound` read as a range's end (`Included(k)`:
    /// the first key above `k`; `Excluded(k)`: the first key at or above
    /// `k`), or `Supremum` if there is none (always for `Unbounded`). Read
    /// under the shared latch. Where a range's closing lock goes, and the
    /// gap a key falls into.
    pub fn key_after(&self, bound: Bound<&[u8]>) -> Result<LockKey> {
        let _s = self.shared();
        self.successor(bound)
    }

    /// `key_after` without the latch: the caller holds it.
    pub(crate) fn successor(&self, bound: Bound<&[u8]>) -> Result<LockKey> {
        let lower = match bound {
            Bound::Unbounded => return Ok(LockKey::Supremum),
            Bound::Included(k) => Bound::Excluded(k.to_vec()),
            Bound::Excluded(k) => Bound::Included(k.to_vec()),
        };
        let mut g = seek_leaf(&self.pool, self.meta, as_slices(&lower))?;
        // Past the seek leaf only when it has nothing after the bound
        // (emptied by deletes, or ending below it): coupled, left to right.
        for _ in 0..self.pool.page_count() {
            let from = match &lower {
                Bound::Included(k) => node::search(&g, k).unwrap_or_else(|i| i),
                Bound::Excluded(k) => node::search(&g, k).map_or_else(|i| i, |i| i + 1),
                Bound::Unbounded => 0,
            };
            if from < node::len(&g) {
                return Ok(LockKey::Key(node::key_at(&g, from).to_vec()));
            }
            match next_leaf(&self.pool, g)? {
                Some(next) => g = next,
                None => return Ok(LockKey::Supremum),
            }
        }
        Err(cycle())
    }

    /// Testing aid, not part of the stable API: walks the whole tree and
    /// checks its structural invariants, returning `Corrupt` describing the
    /// first violation. Checks that keys are strictly sorted in every node,
    /// every key lies within the bounds its parent's separators give it, all
    /// leaves are at the same depth, each leaf's `aux` is its in-order
    /// successor (0 for the last), no leaf but the root is empty, and no page
    /// is reachable twice. Reads every page, holding one guard at a time: not
    /// coupled, as the tree latch (shared) keeps out every change to the
    /// tree's shape.
    #[doc(hidden)]
    pub fn check_invariants(&self) -> Result<()> {
        self.walk().map(|_| ())
    }

    /// Testing aid, not part of the stable API: the number of pages reachable
    /// from the meta page, the meta page included, after the same checks as
    /// `check_invariants`. Useful to detect leaked or double-used pages.
    #[doc(hidden)]
    pub fn reachable_pages(&self) -> Result<u64> {
        Ok(self.walk()?.len() as u64)
    }

    /// The leaf whose range holds `key`, for tests that latch it.
    #[cfg(test)]
    pub(crate) fn leaf_page(&self, key: &[u8]) -> Result<PageId> {
        let _s = self.shared();
        Ok(seek_leaf(&self.pool, self.meta, Bound::Included(key))?.page_id())
    }

    /// Testing aid, not part of the stable API: the pages
    /// `reachable_pages` counts, for tests that check page accounting
    /// (with `BufferPool::free_pages`).
    #[doc(hidden)]
    pub fn page_set(&self) -> Result<HashSet<PageId>> {
        self.walk()
    }

    /// Depth-first, left-to-right walk behind `check_invariants`, under
    /// the shared latch. Returns every page reached, the meta page
    /// included.
    fn walk(&self) -> Result<HashSet<PageId>> {
        let _s = self.shared();
        /// A node to visit and the key range `[lo, hi)` its parent allows
        /// (`None` = unbounded on that side).
        struct Visit {
            page: PageId,
            depth: usize,
            lo: Option<Vec<u8>>,
            hi: Option<Vec<u8>>,
        }
        let mut seen = HashSet::from([self.meta]);
        let mut stack = vec![Visit {
            page: self.root()?,
            depth: 0,
            lo: None,
            hi: None,
        }];
        let mut leaves: Vec<PageId> = Vec::new();
        let mut leaf_depth = None;
        while let Some(v) = stack.pop() {
            if !seen.insert(v.page) {
                return Err(Error::Corrupt(format!(
                    "page {:?} is reachable twice",
                    v.page
                )));
            }
            if v.depth >= MAX_DEPTH {
                return Err(too_deep());
            }
            let g = self.pool.fetch_read(v.page)?;
            node::validate(&g)?;
            let n = node::len(&g);
            let keys: Vec<Vec<u8>> = (0..n).map(|i| node::key_at(&g, i).to_vec()).collect();
            for (i, key) in keys.iter().enumerate() {
                if i > 0 && keys[i - 1] >= *key {
                    return Err(Error::Corrupt(format!(
                        "node {:?} keys not strictly sorted at {i}",
                        v.page
                    )));
                }
                let below = v.lo.as_ref().is_some_and(|lo| key < lo);
                let above = v.hi.as_ref().is_some_and(|hi| key >= hi);
                if below || above {
                    return Err(Error::Corrupt(format!(
                        "node {:?} key {i} lies outside its parent's separator bounds",
                        v.page
                    )));
                }
            }
            match node::kind(&g)? {
                NodeKind::Leaf => {
                    // An empty leaf always fits with a sibling, so the
                    // pessimistic delete that emptied it merged it away; an
                    // empty non-root leaf means a delete (an optimistic one
                    // whose `removal_fits` let the last entry go) skipped a
                    // merge it owed. Only "empty" is checked, not "below
                    // `UNDERFULL`": an underfull leaf is legal when neither
                    // sibling pair fits, stays legal when a sibling later
                    // shrinks by optimistic deletes (nothing re-merges it),
                    // and a split can leave a small half. Exception not
                    // covered: a merge skipped on a transient error
                    // (`PoolExhausted`, I/O; see "Merging is optional")
                    // can leave an empty leaf too, so a test that empties a
                    // leaf with the pool exhausted must not call this.
                    if n == 0 && v.depth > 0 {
                        return Err(Error::Corrupt(format!(
                            "non-root leaf {:?} is empty",
                            v.page
                        )));
                    }
                    let depth = *leaf_depth.get_or_insert(v.depth);
                    if depth != v.depth {
                        return Err(Error::Corrupt(format!(
                            "leaf {:?} at depth {} but others at {depth}",
                            v.page, v.depth
                        )));
                    }
                    leaves.push(v.page);
                }
                NodeKind::Internal => {
                    let children = (0..=n)
                        .map(|pos| child_at_pos(&g, pos))
                        .collect::<Result<Vec<_>>>()?;
                    drop(g);
                    // Pushed right to left so the leftmost child pops first.
                    for pos in (0..=n).rev() {
                        let lo = match pos {
                            0 => v.lo.clone(),
                            _ => Some(keys[pos - 1].clone()),
                        };
                        let hi = if pos == n {
                            v.hi.clone()
                        } else {
                            Some(keys[pos].clone())
                        };
                        stack.push(Visit {
                            page: children[pos],
                            depth: v.depth + 1,
                            lo,
                            hi,
                        });
                    }
                }
            }
        }
        for (i, &leaf) in leaves.iter().enumerate() {
            let next = node::aux(&*self.pool.fetch_read(leaf)?);
            let want = leaves.get(i + 1).copied().unwrap_or(PageId::HEADER);
            if next != want {
                return Err(Error::Corrupt(format!(
                    "leaf {leaf:?} links to {next:?}, but its in-order successor is {want:?}"
                )));
            }
        }
        Ok(seen)
    }

    fn root(&self) -> Result<PageId> {
        read_root(&self.pool, self.meta)
    }

    /// `root`, read through `mtr`: the meta page's latch is handed back at
    /// once unless the mtr already held it (it may have changed the root).
    fn root_in(&self, mtr: &Mtr<'_>) -> Result<PageId> {
        let held = mtr.holds(self.meta);
        let root = parse_root(&*mtr.fetch_read(self.meta)?, self.meta);
        if !held {
            mtr.release_early(self.meta);
        }
        root
    }

    /// Recursive insert into the subtree rooted at `page`, `depth` levels
    /// below the root; sets `height` to the leaf's depth. X-latches `page`
    /// in `mtr` (kept until commit); holds no guard across the recursive
    /// call.
    fn insert_into(
        &self,
        mtr: &Mtr<'_>,
        page: PageId,
        key: &[u8],
        value: &[u8],
        depth: usize,
        height: &mut usize,
    ) -> Result<(Option<Vec<u8>>, Split)> {
        if depth >= MAX_DEPTH {
            return Err(too_deep());
        }
        let child = {
            let g = mtr.fetch_write(page)?;
            node::validate(&g)?;
            match node::kind(&g)? {
                NodeKind::Leaf => None,
                NodeKind::Internal => Some(child_for(&g, key)?),
            }
        };
        match child {
            None => {
                *height = depth;
                self.insert_leaf(mtr, page, key, value)
            }
            Some(child) => {
                let (old, split) = self.insert_into(mtr, child, key, value, depth + 1, height)?;
                let split = match split {
                    Some((sep, right)) => self.insert_internal(mtr, page, sep, right)?,
                    None => None,
                };
                Ok((old, split))
            }
        }
    }

    /// Upserts into leaf `page` (already validated by the caller), splitting
    /// it if the entry does not fit. Holds at most two guards: the leaf and
    /// the new right sibling.
    fn insert_leaf(
        &self,
        mtr: &Mtr<'_>,
        page: PageId,
        key: &[u8],
        value: &[u8],
    ) -> Result<(Option<Vec<u8>>, Split)> {
        let mut g = mtr.fetch_write(page)?;
        if let Some(old) = leaf_put(&mut g, page, key, value)? {
            return Ok((old, None));
        }
        let (pos, old) = match node::search(&g, key) {
            Ok(i) => (i, Some(node::value_at(&g, i).to_vec())),
            Err(i) => (i, None),
        };

        // Split. Gather every entry with the new one in place, then build
        // both halves in scratch buffers; the leaf is only overwritten once
        // every fallible step has succeeded.
        let mut entries: Vec<(Vec<u8>, Vec<u8>)> = (0..node::len(&g))
            .map(|i| (node::key_at(&g, i).to_vec(), node::value_at(&g, i).to_vec()))
            .collect();
        let new_entry = (key.to_vec(), value.to_vec());
        if old.is_some() {
            entries[pos] = new_entry;
        } else {
            entries.insert(pos, new_entry);
        }
        if entries.len() < 2 {
            return Err(Error::Corrupt(format!(
                "leaf {page:?} overflowed with one entry"
            )));
        }
        let sizes: Vec<usize> = entries
            .iter()
            .map(|(k, v)| node::leaf_cell_need(k.len(), v.len()))
            .collect();
        let m = split_point(&sizes, 1, entries.len() - 1);
        let mut left = build_leaf(&entries[..m])?;
        let mut right_buf = build_leaf(&entries[m..])?;
        node::set_aux(&mut right_buf, node::aux(&g));

        let mut right = mtr.new_page()?;
        let right_id = right.page_id();
        *right = right_buf;
        drop(right);
        node::set_aux(&mut left, right_id);
        *g = left;
        Ok((old, Some((entries[m].0.clone(), right_id))))
    }

    /// Links the new child `right` (holding keys `>= sep`) into internal node
    /// `page`, splitting it if needed. Holds at most two guards.
    fn insert_internal(
        &self,
        mtr: &Mtr<'_>,
        page: PageId,
        sep: Vec<u8>,
        right: PageId,
    ) -> Result<Split> {
        let mut g = mtr.fetch_write(page)?;
        let pos = match node::search(&g, &sep) {
            Ok(_) => {
                return Err(Error::Corrupt(format!(
                    "internal node {page:?} already holds the new separator"
                )));
            }
            Err(i) => i,
        };
        if node::internal_cell_need(sep.len()) <= node::free_bytes(&g) {
            if !node::internal_insert_at(&mut g, pos, &sep, right) {
                return Err(Error::Corrupt(format!(
                    "internal node {page:?} rejected an entry that fits"
                )));
            }
            return Ok(None);
        }

        // Split: entry m moves up; its child becomes the right node's aux.
        let mut entries: Vec<(Vec<u8>, PageId)> = (0..node::len(&g))
            .map(|i| (node::key_at(&g, i).to_vec(), node::child_at(&g, i)))
            .collect();
        entries.insert(pos, (sep, right));
        if entries.len() < 3 {
            return Err(Error::Corrupt(format!(
                "internal node {page:?} overflowed with fewer than three entries"
            )));
        }
        let sizes: Vec<usize> = entries
            .iter()
            .map(|(k, _)| node::internal_cell_need(k.len()))
            .collect();
        let m = split_point(&sizes, 1, entries.len() - 2);
        let (up_key, up_child) = entries[m].clone();
        let left = build_internal(node::aux(&g), &entries[..m])?;
        let right_buf = build_internal(up_child, &entries[m + 1..])?;

        let mut new = mtr.new_page()?;
        let new_id = new.page_id();
        *new = right_buf;
        drop(new);
        *g = left;
        Ok(Some((up_key, new_id)))
    }

    /// The root split: a new internal root over the old root and its new
    /// right sibling, recorded in the meta page.
    fn grow_root(&self, mtr: &Mtr<'_>, old_root: PageId, sep: &[u8], right: PageId) -> Result<()> {
        let new_root = {
            let mut g = mtr.new_page()?;
            node::init(&mut g, NodeKind::Internal);
            node::set_aux(&mut g, old_root);
            if !node::internal_insert_at(&mut g, 0, sep, right) {
                return Err(Error::Corrupt(
                    "separator does not fit an empty root".to_string(),
                ));
            }
            g.page_id()
        };
        self.set_root(mtr, new_root)
    }

    /// Records the tree's height (`TreeLatch::height`), as a pessimistic
    /// write found it under the exclusive latch.
    fn set_height(&self, height: usize) {
        // This thread holds a tree latch (its own record), and this tree's
        // is held exclusively (a failed `try_read`; readers alone allow it).
        debug_assert!(
            (crate::latch::holds(Level::Tree) || crate::latch::holds(Level::TreeSecondary))
                && self.latch.try_read().is_err(),
            "the height is stored under the exclusive tree latch"
        );
        self.latch.height.store(height, Ordering::Relaxed);
    }

    fn set_root(&self, mtr: &Mtr<'_>, root: PageId) -> Result<()> {
        let mut meta = mtr.fetch_write(self.meta)?;
        meta[0..8].copy_from_slice(&root.0.to_le_bytes());
        Ok(())
    }

    /// Recursive delete from the subtree rooted at `page`, `depth` levels
    /// below the root; sets `height` to the leaf's depth. Returns the old
    /// value and whether `page` lost an entry and is now underfull (so the
    /// caller should try to merge it). X-latches `page` in `mtr` (kept until
    /// commit); holds no guard across the recursion.
    fn delete_from(
        &self,
        mtr: &Mtr<'_>,
        page: PageId,
        key: &[u8],
        depth: usize,
        height: &mut usize,
        emptied: &mut Vec<PageId>,
    ) -> Result<(Option<Vec<u8>>, bool)> {
        if depth >= MAX_DEPTH {
            return Err(too_deep());
        }
        let step = {
            let g = mtr.fetch_write(page)?;
            node::validate(&g)?;
            match node::kind(&g)? {
                NodeKind::Leaf if node::search(&g, key).is_ok() => Step::Leaf,
                NodeKind::Leaf => Step::Missing,
                NodeKind::Internal => {
                    let pos = child_pos(&g, key);
                    Step::Child(pos, child_at_pos(&g, pos)?)
                }
            }
        };
        if !matches!(step, Step::Child(..)) {
            *height = depth;
        }
        match step {
            Step::Missing => Ok((None, false)),
            Step::Leaf => {
                let mut g = mtr.fetch_write(page)?;
                match node::search(&g, key) {
                    Ok(i) => {
                        let old = node::value_at(&g, i).to_vec();
                        node::remove_at(&mut g, i);
                        Ok((Some(old), node::used_bytes(&g) < UNDERFULL))
                    }
                    Err(_) => Ok((None, false)),
                }
            }
            Step::Child(pos, child) => {
                let (old, child_underfull) =
                    self.delete_from(mtr, child, key, depth + 1, height, emptied)?;
                let underfull = child_underfull && self.merge_child(mtr, page, pos, emptied)?;
                Ok((old, underfull))
            }
        }
    }

    /// Tries to merge the child at position `pos` (0 = `aux`) of internal
    /// node `parent` with its right sibling, else (if that does not fit, or
    /// it is the rightmost child) with its left one. The right node of the
    /// pair is folded into the left one, its separator and pointer leave the
    /// parent, and its page is added to `emptied` (`delete_in` frees it
    /// last). Returns whether a merge happened and left the parent
    /// underfull.
    ///
    /// Holds at most three guards (parent, left, right): the two children are
    /// dropped before the other pair is tried. A transient error (`PoolExhausted`,
    /// I/O) before any page changes means "no merge", not failure.
    fn merge_child(
        &self,
        mtr: &Mtr<'_>,
        parent: PageId,
        pos: usize,
        emptied: &mut Vec<PageId>,
    ) -> Result<bool> {
        /// Unwraps a fallible step taken before anything is modified: a
        /// transient failure abandons the (optional) merge.
        macro_rules! or_skip {
            ($e:expr) => {
                match $e {
                    Ok(v) => v,
                    Err(Error::PoolExhausted | Error::Io(_)) => return Ok(false),
                    Err(e) => return Err(e),
                }
            };
        }
        let mut pg = or_skip!(mtr.fetch_write(parent));
        node::validate(&pg)?;
        let n = node::len(&pg);
        if n == 0 {
            return Ok(false); // only `aux`: no sibling to merge with
        }
        let pos = pos.min(n);
        // Each candidate is the left position `l` of a pair: left child at
        // `l`, right child at `l + 1` = cell `l`, whose key separates them.
        let right_pair = (pos < n).then_some(pos);
        let left_pair = pos.checked_sub(1);
        for l in [right_pair, left_pair].into_iter().flatten() {
            let left_id = child_at_pos(&pg, l)?;
            let right_id = child_at_pos(&pg, l + 1)?;
            if left_id == right_id || left_id == parent || right_id == parent {
                // Fetching either would clash with the parent's live guard.
                return Err(Error::Corrupt(format!(
                    "internal node {parent:?} has a repeated or self child pointer"
                )));
            }
            let sep = node::key_at(&pg, l).to_vec();
            let mut lg = or_skip!(mtr.fetch_write(left_id));
            node::validate(&lg)?;
            let rg = or_skip!(mtr.fetch_write(right_id));
            node::validate(&rg)?;
            let kind = node::kind(&lg)?;
            if node::kind(&rg)? != kind {
                return Err(Error::Corrupt(format!(
                    "siblings {left_id:?} and {right_id:?} are of different kinds"
                )));
            }
            if kind == NodeKind::Leaf && node::aux(&lg) != right_id {
                // Merging would unlink every leaf chained between them.
                return Err(Error::Corrupt(format!(
                    "leaf {left_id:?} is not chained to its sibling {right_id:?}"
                )));
            }
            // Both nodes' slots and cells plus one header (plus the pulled-down
            // separator for internal nodes) must fit one page.
            let mut need = node::used_bytes(&lg) + node::used_bytes(&rg) - node::HEADER;
            if kind == NodeKind::Internal {
                need += node::internal_cell_need(sep.len());
            }
            if need > PAGE_USABLE {
                continue; // drops `lg` and `rg`; try the other pair
            }
            let merged = match kind {
                NodeKind::Leaf => {
                    let entries: Vec<(Vec<u8>, Vec<u8>)> = [&*lg, &*rg]
                        .into_iter()
                        .flat_map(|b| {
                            (0..node::len(b)).map(move |i| {
                                (node::key_at(b, i).to_vec(), node::value_at(b, i).to_vec())
                            })
                        })
                        .collect();
                    let mut buf = build_leaf(&entries)?;
                    node::set_aux(&mut buf, node::aux(&rg));
                    buf
                }
                NodeKind::Internal => {
                    let cells = |b: &PageBuf| -> Vec<(Vec<u8>, PageId)> {
                        (0..node::len(b))
                            .map(|i| (node::key_at(b, i).to_vec(), node::child_at(b, i)))
                            .collect()
                    };
                    let mut entries = cells(&lg);
                    entries.push((sep, node::aux(&rg)));
                    entries.extend(cells(&rg));
                    build_internal(node::aux(&lg), &entries)?
                }
            };
            // Every fallible step is done: install. From here on errors
            // propagate.
            *lg = merged;
            node::remove_at(&mut pg, l);
            let parent_underfull = node::used_bytes(&pg) < UNDERFULL;
            emptied.push(right_id);
            return Ok(parent_underfull);
        }
        Ok(false)
    }

    /// While the root (`root`, as the delete found it) is an internal node
    /// with zero keys, makes its only child the root and adds the old root
    /// page to `emptied` (`delete_in` frees it). Returns how many levels
    /// the tree lost. The roots it reads are on the delete's path,
    /// X-latched already: the meta page is latched only to change the
    /// root.
    fn collapse_root(
        &self,
        mtr: &Mtr<'_>,
        mut root: PageId,
        emptied: &mut Vec<PageId>,
    ) -> Result<usize> {
        for lost in 0..MAX_DEPTH {
            let child = {
                let g = mtr.fetch_write(root)?;
                node::validate(&g)?;
                if node::kind(&g)? == NodeKind::Leaf || node::len(&g) > 0 {
                    return Ok(lost);
                }
                child_at_pos(&g, 0)?
            };
            if child == root || child == self.meta {
                return Err(Error::Corrupt(format!(
                    "empty root {root:?} points at {child:?}"
                )));
            }
            self.set_root(mtr, child)?;
            emptied.push(root);
            root = child;
        }
        Err(too_deep())
    }
}

/// Iterator returned by `BTree::range` and `BTree::iter`, yielding
/// `(key, value)` pairs in ascending key order.
///
/// It copies out one leaf's matching entries at a time, under the tree's
/// shared latch, and holds no latch or page guard between `next` calls.
/// When the copied entries run out it re-seeks from the root to the first
/// key after the last one copied, rather than following the leaf's `aux`
/// link across calls, so it is safe to modify the tree during the scan (see
/// the module docs for what the scan then sees).
/// An error is yielded once, after which the iterator ends.
pub struct RangeIter {
    pool: Arc<BufferPool>,
    meta: PageId,
    latch: Arc<TreeLatch>,
    /// For a `RowIter`: how each record is resolved to a row.
    mode: Option<ReadMode>,
    /// Where the next refill starts: the range's start bound until the
    /// first entry has been copied, then `Excluded(last copied key)`.
    lower: Bound<Vec<u8>>,
    end: Bound<Vec<u8>>,
    buf: VecDeque<(Vec<u8>, Vec<u8>)>,
    /// Set once the end bound or the last leaf has been reached, or after an
    /// error: nothing is left to load.
    done: bool,
}

impl RangeIter {
    /// Under the shared latch: seeks from the root to the leaf where `lower`
    /// falls (latch-coupled) and copies its qualifying entries into `buf`
    /// (resolved through `mode`, if set, after the leaf's latch is
    /// released). A leaf with no entry to copy (emptied by deletes, or
    /// ending just before `lower`) is skipped by latching the next one
    /// through `aux` before releasing it, at most `page_count` hops; a leaf
    /// whose copied entries hold no visible row by seeking again from the
    /// root past them. Sets `done` on reaching the end bound or the last
    /// leaf.
    fn refill(&mut self) -> Result<()> {
        // Separate handles, so a guard can be held while `self` is mutated.
        let pool = Arc::clone(&self.pool);
        let latch = Arc::clone(&self.latch);
        let _s = Latched::new(Level::Tree, "tree latch", || {
            latch.read().unwrap_or_else(PoisonError::into_inner)
        });
        let mut g = seek_leaf(&pool, self.meta, as_slices(&self.lower))?;
        let max_hops = pool.page_count();
        let mut hops = 0;
        loop {
            let next = node::aux(&g);
            let batch = self.copy_entries(g.page_id(), &g)?;
            if next == PageId::HEADER {
                // The last leaf covers every key above it.
                self.done = true;
            }
            if batch.is_empty() {
                if self.done {
                    return Ok(());
                }
                // Nothing here: on to the next leaf, coupled.
                hops += 1;
                if hops >= max_hops {
                    return Err(cycle());
                }
                g = next_leaf(&pool, g)?.ok_or_else(cycle)?;
                continue;
            }
            drop(g);
            if let Some((last, _)) = batch.last() {
                self.lower = Bound::Excluded(last.clone());
            }
            // Resolved with no page guard held, but still under the latch.
            for (key, value) in batch {
                match &self.mode {
                    None => self.buf.push_back((key, value)),
                    Some(mode) => {
                        if let Some(row) = mvcc::visible(&pool, &value, mode)? {
                            self.buf.push_back((key, row));
                        }
                    }
                }
            }
            if self.done || !self.buf.is_empty() {
                return Ok(());
            }
            // No copied record was visible. The leaf's latch is gone, so
            // seek again past the last one rather than follow `next`.
            g = seek_leaf(&pool, self.meta, as_slices(&self.lower))?;
        }
    }

    /// Copies out the entries of leaf `g` (page `page`) that are above
    /// `lower` and within `end`, setting `done` at the first one past `end`.
    /// Fails if they are not strictly ascending from `lower`, so the scan's
    /// output is strictly ascending (and finite) even over a corrupt file.
    fn copy_entries(&mut self, page: PageId, g: &PageBuf) -> Result<Vec<(Vec<u8>, Vec<u8>)>> {
        let mut out = Vec::new();
        let from = match &self.lower {
            Bound::Unbounded => 0,
            Bound::Included(k) => node::search(g, k).unwrap_or_else(|i| i),
            Bound::Excluded(k) => node::search(g, k).map_or_else(|i| i, |i| i + 1),
        };
        let mut prev: Option<&[u8]> = None;
        for i in from..node::len(g) {
            let key = node::key_at(g, i);
            let ascending = match prev {
                Some(p) => p < key,
                None => match &self.lower {
                    Bound::Unbounded => true,
                    Bound::Included(k) => key >= k.as_slice(),
                    Bound::Excluded(k) => key > k.as_slice(),
                },
            };
            if !ascending {
                return Err(Error::Corrupt(format!(
                    "leaf {page:?} keys are out of order"
                )));
            }
            let past_end = match &self.end {
                Bound::Unbounded => false,
                Bound::Included(e) => key > e.as_slice(),
                Bound::Excluded(e) => key >= e.as_slice(),
            };
            if past_end {
                self.done = true;
                break;
            }
            out.push((key.to_vec(), node::value_at(g, i).to_vec()));
            prev = Some(key);
        }
        Ok(out)
    }
}

impl Iterator for RangeIter {
    type Item = Result<(Vec<u8>, Vec<u8>)>;

    fn next(&mut self) -> Option<Self::Item> {
        loop {
            if let Some(entry) = self.buf.pop_front() {
                return Some(Ok(entry));
            }
            if self.done {
                return None;
            }
            if let Err(e) = self.refill() {
                self.done = true;
                self.buf.clear();
                return Some(Err(e));
            }
        }
    }
}

impl RangeIter {
    /// Hands up to `max` entries to `f`, in key order, refilling as `next`
    /// does, and returns how many it handed over. 0 means the end (or
    /// `max == 0`). A storage error is returned once, as `next` yields it,
    /// after which the iterator ends. An error from `f` is returned as is;
    /// the entry it failed on is consumed.
    pub fn next_batch<E: From<Error>>(
        &mut self,
        max: usize,
        mut f: impl FnMut(&[u8], &[u8]) -> std::result::Result<(), E>,
    ) -> std::result::Result<usize, E> {
        let mut n = 0;
        while n < max {
            if let Some((key, value)) = self.buf.pop_front() {
                f(&key, &value)?;
                n += 1;
                continue;
            }
            if self.done {
                break;
            }
            if let Err(e) = self.refill() {
                self.done = true;
                self.buf.clear();
                return Err(e.into());
            }
        }
        Ok(n)
    }
}

impl std::iter::FusedIterator for RangeIter {}

/// Iterator returned by `BTree::rows`: `(key, row bytes)` of the rows its
/// `ReadMode` sees, in ascending key order. Behaves as `RangeIter` does
/// (see the module docs), resolving versions as it fills each batch.
pub struct RowIter {
    inner: RangeIter,
}

impl Iterator for RowIter {
    type Item = Result<(Vec<u8>, Vec<u8>)>;

    fn next(&mut self) -> Option<Self::Item> {
        self.inner.next()
    }
}

impl RowIter {
    /// As `RangeIter::next_batch`, over the rows the `ReadMode` sees.
    pub fn next_batch<E: From<Error>>(
        &mut self,
        max: usize,
        f: impl FnMut(&[u8], &[u8]) -> std::result::Result<(), E>,
    ) -> std::result::Result<usize, E> {
        self.inner.next_batch(max, f)
    }
}

impl std::iter::FusedIterator for RowIter {}

/// Iterator returned by `BTree::latest_range`: `(key, latest record
/// decoded)` of every record, delete-marked ones included, in ascending
/// key order. Behaves as `RangeIter` does (see the module docs). An error
/// is yielded once, after which it ends.
pub struct LatestIter {
    inner: RangeIter,
}

impl Iterator for LatestIter {
    type Item = Result<(Vec<u8>, LatestVersion)>;

    fn next(&mut self) -> Option<Self::Item> {
        let r = self
            .inner
            .next()?
            .and_then(|(key, rec)| Ok((key, LatestVersion::decode(&rec)?)));
        if r.is_err() {
            self.inner.done = true;
            self.inner.buf.clear();
        }
        Some(r)
    }
}

impl std::iter::FusedIterator for LatestIter {}

#[cfg(test)]
thread_local! {
    /// Test hook: when set, the next write with a transaction fails (as if
    /// the process died there) right after its undo mtr has committed,
    /// before its index mtr. Cleared as it fires.
    pub(crate) static FAIL_AFTER_UNDO: std::cell::Cell<bool> =
        const { std::cell::Cell::new(false) };
}

#[cfg(test)]
thread_local! {
    /// Test counter: `(optimistic attempts, pessimistic restarts)` of this
    /// thread's writes (`BTree::optimistic`).
    pub(crate) static WRITE_RUNS: std::cell::Cell<(usize, usize)> =
        const { std::cell::Cell::new((0, 0)) };

    /// Test hook: run (once) by the next optimistic write on this thread
    /// while it holds its leaf X-latched, before it changes anything.
    pub(crate) static OPTIMISTIC_LEAF_HOOK: std::cell::RefCell<Option<Box<dyn FnOnce()>>> =
        const { std::cell::RefCell::new(None) };
}

/// Called between a write's undo mtr and its index mtr (see
/// `FAIL_AFTER_UNDO`).
fn after_undo() -> Result<()> {
    #[cfg(test)]
    if FAIL_AFTER_UNDO.with(|f| f.replace(false)) {
        return Err(Error::Io(std::io::Error::other(
            "injected crash after the undo mtr",
        )));
    }
    Ok(())
}

/// Fails with `EntryTooLarge` if `key` with a value of `value_len` bytes
/// can't be stored. Checked before a write logs its undo record, so a
/// write refused for size changes nothing.
fn check_entry(key: &[u8], value_len: usize) -> Result<()> {
    if key.len() > MAX_KEY {
        return Err(Error::EntryTooLarge {
            size: key.len(),
            max: MAX_KEY,
        });
    }
    let size = key.len() + value_len;
    if size > MAX_ENTRY {
        return Err(Error::EntryTooLarge {
            size,
            max: MAX_ENTRY,
        });
    }
    Ok(())
}

/// The index mtr's check that the record it changed, `found`, is still
/// `logged`, the one its undo record was made from (read under the same
/// exclusive tree latch, so it can't differ).
fn unchanged(found: Option<Vec<u8>>, logged: &Option<Vec<u8>>) -> Result<()> {
    if found != *logged {
        return Err(Error::Corrupt(
            "record changed between its undo record and its change".to_string(),
        ));
    }
    Ok(())
}

/// The leaf an optimistic write X-latched in its mtr (`BTree::descend_x`).
struct OptLeaf {
    page: PageId,
    /// The descent took the leftmost child at every level: no leaf lies to
    /// its left.
    leftmost: bool,
    /// The leaf is the root: it has no sibling to merge with.
    root: bool,
}

/// The value stored at `key` in leaf `g`, if any.
fn current(g: &PageBuf, key: &[u8]) -> Option<Vec<u8>> {
    node::search(g, key)
        .ok()
        .map(|i| node::value_at(g, i).to_vec())
}

/// Upserts `key` -> `value` into leaf `g` (page `page`) if it fits without
/// a split: `Some(previous value)` once written, `None` (`g` unchanged) if
/// the leaf must split.
fn leaf_put(
    g: &mut PageBuf,
    page: PageId,
    key: &[u8],
    value: &[u8],
) -> Result<Option<Option<Vec<u8>>>> {
    let (pos, old) = match node::search(g, key) {
        Ok(i) => (i, Some(node::value_at(g, i).to_vec())),
        Err(i) => (i, None),
    };
    let need = node::leaf_cell_need(key.len(), value.len());
    let reclaimed = old
        .as_ref()
        .map_or(0, |v| node::leaf_cell_need(key.len(), v.len()));
    if need > node::free_bytes(g) + reclaimed {
        return Ok(None);
    }
    if old.is_some() {
        node::remove_at(g, pos);
    }
    if !node::leaf_insert_at(g, pos, key, value) {
        return Err(Error::Corrupt(format!(
            "leaf {page:?} rejected an entry that fits"
        )));
    }
    Ok(Some(old))
}

/// Whether removing entry `i` from leaf `g` leaves a node the pessimistic
/// delete would not try to merge (`delete_from` merges a node left below
/// `UNDERFULL`, the merge threshold): non-empty and at least `UNDERFULL`,
/// or the root, which has no sibling.
fn removal_fits(g: &PageBuf, i: usize, root: bool) -> bool {
    if root {
        return true;
    }
    let cell = node::leaf_cell_need(node::key_at(g, i).len(), node::value_at(g, i).len());
    node::len(g) > 1 && node::used_bytes(g) - cell >= UNDERFULL
}

/// Appends to `out` the entries of leaf `g` that start with `prefix`, from
/// the first at or above it; false once one does not (no later leaf can
/// hold any), true if the next leaf may.
fn copy_prefixed(g: &PageBuf, prefix: &[u8], out: &mut Vec<(Vec<u8>, Vec<u8>)>) -> bool {
    let from = node::search(g, prefix).unwrap_or_else(|i| i);
    for i in from..node::len(g) {
        let key = node::key_at(g, i);
        if !key.starts_with(prefix) {
            return false;
        }
        out.push((key.to_vec(), node::value_at(g, i).to_vec()));
    }
    true
}

/// Reads the root id from meta page `meta`.
fn read_root(pool: &BufferPool, meta: PageId) -> Result<PageId> {
    parse_root(&*pool.fetch_read(meta)?, meta)
}

/// The root id held in the bytes `g` of meta page `meta`.
fn parse_root(g: &PageBuf, meta: PageId) -> Result<PageId> {
    let mut b = [0u8; 8];
    b.copy_from_slice(&g[0..8]);
    let root = PageId(u64::from_le_bytes(b));
    if root == PageId::HEADER || root == meta {
        return Err(Error::Corrupt(format!(
            "meta page {meta:?} has invalid root {root:?}"
        )));
    }
    Ok(root)
}

/// Descends from the meta page `meta` to the leaf whose range contains
/// the first key admitted by `lower` (the leftmost leaf for `Unbounded`),
/// and returns that leaf, validated, still S-latched. Latch coupling: each
/// child is latched before its parent is released, so at most two page
/// latches are held, a parent and its child, and the path can't change
/// between them (see "Concurrency" in the module docs).
fn seek_leaf<'p>(
    pool: &'p BufferPool,
    meta: PageId,
    lower: Bound<&[u8]>,
) -> Result<PageReadGuard<'p>> {
    let mut g = pool.fetch_read(meta)?;
    let mut page = parse_root(&g, meta)?;
    for _ in 0..MAX_DEPTH {
        // The child first, then the parent goes (the assignment drops it).
        g = pool.fetch_read(page)?;
        node::validate(&g)?;
        match node::kind(&g)? {
            NodeKind::Leaf => return Ok(g),
            NodeKind::Internal => {
                page = match lower {
                    Bound::Unbounded => child_at_pos(&g, 0)?,
                    Bound::Included(k) | Bound::Excluded(k) => child_for(&g, k)?,
                };
                // S-latching the held page again would hang behind a
                // queued X request.
                if page == g.page_id() || page == meta {
                    return Err(Error::Corrupt(format!(
                        "internal node {:?} points at {page:?}",
                        g.page_id()
                    )));
                }
            }
        }
    }
    Err(too_deep())
}

/// The leaf after leaf `g` in the chain, validated and S-latched before
/// `g` is released (left before right), or `None` (and `g` released) if
/// `g` is the last leaf.
fn next_leaf<'p>(pool: &'p BufferPool, g: PageReadGuard<'p>) -> Result<Option<PageReadGuard<'p>>> {
    let page = node::aux(&g);
    if page == PageId::HEADER {
        return Ok(None);
    }
    if page == g.page_id() {
        // S-latching the held page again would hang behind a queued X.
        return Err(cycle());
    }
    let next = pool.fetch_read(page)?;
    drop(g);
    node::validate(&next)?;
    if node::kind(&next)? != NodeKind::Leaf {
        return Err(Error::Corrupt(format!(
            "leaf chain reaches non-leaf page {page:?}"
        )));
    }
    Ok(Some(next))
}

/// `bound` with its key borrowed.
fn as_slices(bound: &Bound<Vec<u8>>) -> Bound<&[u8]> {
    bound.as_ref().map(Vec::as_slice)
}

fn cycle() -> Error {
    Error::Corrupt("cycle in the B+tree leaf chain".to_string())
}

/// The position (0 = `aux`, `i + 1` = `child_at(i)`) of the child of
/// internal node `buf` whose range contains `key`.
fn child_pos(buf: &PageBuf, key: &[u8]) -> usize {
    match node::search(buf, key) {
        Ok(i) => i + 1,
        Err(i) => i,
    }
}

/// The child at position `pos` (see `child_pos`) of internal node `buf`.
fn child_at_pos(buf: &PageBuf, pos: usize) -> Result<PageId> {
    let child = match pos {
        0 => node::aux(buf),
        _ => node::child_at(buf, pos - 1),
    };
    if child == PageId::HEADER {
        return Err(Error::Corrupt(
            "internal node points at the header page".to_string(),
        ));
    }
    Ok(child)
}

/// The child of internal node `buf` whose range contains `key`.
fn child_for(buf: &PageBuf, key: &[u8]) -> Result<PageId> {
    child_at_pos(buf, child_pos(buf, key))
}

/// Splits by bytes: the smallest `m` with `sum(sizes[..m]) >= total / 2`,
/// clamped to `lo..=hi` (callers guarantee `lo <= hi`).
fn split_point(sizes: &[usize], lo: usize, hi: usize) -> usize {
    let total: usize = sizes.iter().sum();
    let (mut acc, mut m) = (0, 0);
    while m < sizes.len() && acc * 2 < total {
        acc += sizes[m];
        m += 1;
    }
    m.max(lo).min(hi)
}

/// A fresh leaf holding `entries` in order, with `aux` 0.
fn build_leaf(entries: &[(Vec<u8>, Vec<u8>)]) -> Result<PageBuf> {
    let mut buf = [0u8; PAGE_SIZE];
    node::init(&mut buf, NodeKind::Leaf);
    for (i, (k, v)) in entries.iter().enumerate() {
        if !node::leaf_insert_at(&mut buf, i, k, v) {
            return Err(split_overflow());
        }
    }
    Ok(buf)
}

/// A fresh internal node with leftmost child `aux` and `entries` in order.
fn build_internal(aux: PageId, entries: &[(Vec<u8>, PageId)]) -> Result<PageBuf> {
    let mut buf = [0u8; PAGE_SIZE];
    node::init(&mut buf, NodeKind::Internal);
    node::set_aux(&mut buf, aux);
    for (i, (k, child)) in entries.iter().enumerate() {
        if !node::internal_insert_at(&mut buf, i, k, *child) {
            return Err(split_overflow());
        }
    }
    Ok(buf)
}

fn split_overflow() -> Error {
    Error::Corrupt("a split half does not fit in a page".to_string())
}

fn too_deep() -> Error {
    Error::Corrupt(format!("B+tree deeper than {MAX_DEPTH} levels (cycle?)"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::io::SimDisk;
    use crate::test_util::{os_pool, sim_pool, tmp};

    fn tree(path: &std::path::Path, capacity: usize) -> BTree {
        let pool = os_pool(path, capacity);
        BTree::create(pool, None).unwrap()
    }

    /// Tiny 64-bit LCG (Knuth's MMIX constants); returns the high bits.
    struct Lcg(u64);

    impl Lcg {
        fn next(&mut self) -> u64 {
            self.0 = self
                .0
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            self.0 >> 33
        }
    }

    #[test]
    fn empty_tree_get_none() {
        let (_g, p) = tmp();
        let t = tree(&p, 16);
        assert_eq!(t.get(b"anything").unwrap(), None);
        assert_eq!(t.get(b"").unwrap(), None);
    }

    #[test]
    fn insert_then_get() {
        let (_g, p) = tmp();
        let mut t = tree(&p, 16);
        assert_eq!(t.insert(None, b"b", b"2").unwrap(), None);
        assert_eq!(t.insert(None, b"a", b"1").unwrap(), None);
        assert_eq!(t.get(b"a").unwrap(), Some(b"1".to_vec()));
        assert_eq!(t.get(b"b").unwrap(), Some(b"2".to_vec()));
        assert_eq!(t.get(b"c").unwrap(), None);
    }

    #[test]
    fn upsert_returns_old_value() {
        let (_g, p) = tmp();
        let mut t = tree(&p, 16);
        assert_eq!(t.insert(None, b"k", b"v1").unwrap(), None);
        assert_eq!(t.insert(None, b"k", b"v2").unwrap(), Some(b"v1".to_vec()));
        assert_eq!(t.get(b"k").unwrap(), Some(b"v2".to_vec()));
    }

    #[test]
    fn empty_key_and_value_allowed() {
        let (_g, p) = tmp();
        let mut t = tree(&p, 16);
        assert_eq!(t.insert(None, b"", b"").unwrap(), None);
        assert_eq!(t.get(b"").unwrap(), Some(Vec::new()));
        assert_eq!(t.insert(None, b"", b"x").unwrap(), Some(Vec::new()));
        assert_eq!(t.get(b"").unwrap(), Some(b"x".to_vec()));
    }

    #[test]
    fn many_sequential_inserts_split_and_evict() {
        let (_g, p) = tmp();
        let mut t = tree(&p, 16);
        let value = |i: u32| {
            let mut v = vec![(i % 251) as u8; 100];
            v[..4].copy_from_slice(&i.to_le_bytes());
            v
        };
        for i in 0..20_000u32 {
            let key = format!("key{i:08}");
            assert_eq!(t.insert(None, key.as_bytes(), &value(i)).unwrap(), None);
        }
        for i in 0..20_000u32 {
            let key = format!("key{i:08}");
            assert_eq!(t.get(key.as_bytes()).unwrap(), Some(value(i)), "{key}");
        }
        let root = t.root().unwrap();
        let g = t.pool.fetch_read(root).unwrap();
        assert_eq!(node::kind(&g).unwrap(), NodeKind::Internal);
    }

    #[test]
    fn random_order_inserts() {
        let (_g, p) = tmp();
        let mut t = tree(&p, 16);
        let mut order: Vec<u32> = (0..5_000).collect();
        let mut rng = Lcg(42);
        for i in (1..order.len()).rev() {
            let j = (rng.next() % (i as u64 + 1)) as usize;
            order.swap(i, j);
        }
        let value = |i: u32| format!("value-{i}-").repeat(5).into_bytes();
        for &i in &order {
            let key = format!("rand{i:06}");
            assert_eq!(t.insert(None, key.as_bytes(), &value(i)).unwrap(), None);
        }
        for i in 0..5_000u32 {
            let key = format!("rand{i:06}");
            assert_eq!(t.get(key.as_bytes()).unwrap(), Some(value(i)), "{key}");
        }
        assert_eq!(t.get(b"rand999999").unwrap(), None);
    }

    #[test]
    fn upsert_with_growing_values_splits() {
        let (_g, p) = tmp();
        let mut t = tree(&p, 16);
        for i in 0..300u32 {
            t.insert(None, format!("k{i:04}").as_bytes(), b"small")
                .unwrap();
        }
        for i in 0..300u32 {
            let big = vec![(i % 256) as u8; 1000];
            let old = t.insert(None, format!("k{i:04}").as_bytes(), &big).unwrap();
            assert_eq!(old, Some(b"small".to_vec()));
        }
        for i in 0..300u32 {
            let got = t.get(format!("k{i:04}").as_bytes()).unwrap();
            assert_eq!(got, Some(vec![(i % 256) as u8; 1000]));
        }
    }

    #[test]
    fn rejects_oversized_entries() {
        let (_g, p) = tmp();
        let mut t = tree(&p, 16);
        t.insert(None, b"a", b"1").unwrap();
        assert!(matches!(
            t.insert(None, &[0u8; 1025], b""),
            Err(Error::EntryTooLarge {
                size: 1025,
                max: 1024
            })
        ));
        assert!(matches!(
            t.insert(None, &[0u8; 10], &[0u8; 4008]),
            Err(Error::EntryTooLarge {
                size: 4018,
                max: 4017
            })
        ));
        assert_eq!(t.get(b"a").unwrap(), Some(b"1".to_vec()));
    }

    fn keys(it: RangeIter) -> Vec<Vec<u8>> {
        it.map(|r| r.unwrap().0).collect()
    }

    fn k(s: &str) -> Bound<&[u8]> {
        Bound::Included(s.as_bytes())
    }

    fn x(s: &str) -> Bound<&[u8]> {
        Bound::Excluded(s.as_bytes())
    }

    fn big_value(i: u32) -> Vec<u8> {
        let mut v = vec![(i % 251) as u8; 100];
        v[..4].copy_from_slice(&i.to_le_bytes());
        v
    }

    fn root_kind(t: &BTree) -> NodeKind {
        let g = t.pool.fetch_read(t.root().unwrap()).unwrap();
        node::kind(&g).unwrap()
    }

    #[test]
    fn delete_returns_old_value_and_removes() {
        let (_g, p) = tmp();
        let mut t = tree(&p, 16);
        t.insert(None, b"a", b"1").unwrap();
        t.insert(None, b"b", b"2").unwrap();
        t.insert(None, b"c", b"3").unwrap();
        assert_eq!(t.delete(None, b"b").unwrap(), Some(b"2".to_vec()));
        assert_eq!(t.get(b"b").unwrap(), None);
        assert_eq!(t.delete(None, b"b").unwrap(), None);
        assert_eq!(t.get(b"a").unwrap(), Some(b"1".to_vec()));
        assert_eq!(t.get(b"c").unwrap(), Some(b"3".to_vec()));
        assert_eq!(keys(t.iter().unwrap()), vec![b"a".to_vec(), b"c".to_vec()]);

        // Multi-level: delete every even key, then every odd one, so leaves
        // and internal nodes merge and the root collapses back to a leaf.
        for i in 0..5_000u32 {
            t.insert(None, format!("key{i:08}").as_bytes(), &big_value(i))
                .unwrap();
        }
        assert_eq!(root_kind(&t), NodeKind::Internal);
        for i in (0..5_000u32).step_by(2) {
            let key = format!("key{i:08}");
            assert_eq!(
                t.delete(None, key.as_bytes()).unwrap(),
                Some(big_value(i)),
                "{key}"
            );
        }
        for i in 0..5_000u32 {
            let key = format!("key{i:08}");
            let want = (i % 2 == 1).then(|| big_value(i));
            assert_eq!(t.get(key.as_bytes()).unwrap(), want, "{key}");
        }
        for i in (1..5_000u32).step_by(2) {
            let key = format!("key{i:08}");
            assert_eq!(
                t.delete(None, key.as_bytes()).unwrap(),
                Some(big_value(i)),
                "{key}"
            );
        }
        assert_eq!(root_kind(&t), NodeKind::Leaf);
        assert_eq!(keys(t.iter().unwrap()), vec![b"a".to_vec(), b"c".to_vec()]);
    }

    /// 1000-byte keys make internal nodes hold ~16 cells, so 2000 keys build
    /// a tree at least three levels deep and random deletes merge internal
    /// nodes (both right and left merges). A 4-frame pool proves no more
    /// than three guards are ever held at once.
    #[test]
    fn random_deletes_merge_internal_nodes() {
        let (_g, p) = tmp();
        let mut t = tree(&p, 4);
        let long_key = |i: u32| {
            let mut key = vec![b'.'; 1000];
            key[..6].copy_from_slice(format!("{i:06}").as_bytes());
            key
        };
        for i in 0..2_000u32 {
            t.insert(None, &long_key(i), &i.to_le_bytes()).unwrap();
        }
        let depth = {
            let (mut page, mut depth) = (t.root().unwrap(), 1);
            loop {
                let g = t.pool.fetch_read(page).unwrap();
                if node::kind(&g).unwrap() == NodeKind::Leaf {
                    break depth;
                }
                page = node::aux(&g);
                depth += 1;
            }
        };
        assert!(depth >= 3, "depth {depth}");
        let mut order: Vec<u32> = (0..2_000).collect();
        let mut rng = Lcg(7);
        for i in (1..order.len()).rev() {
            let j = (rng.next() % (i as u64 + 1)) as usize;
            order.swap(i, j);
        }
        let (gone, kept) = order.split_at(1_500);
        for &i in gone {
            assert_eq!(
                t.delete(None, &long_key(i)).unwrap(),
                Some(i.to_le_bytes().to_vec())
            );
        }
        let mut want: Vec<u32> = kept.to_vec();
        want.sort_unstable();
        let got: Vec<Vec<u8>> = keys(t.iter().unwrap());
        assert_eq!(got, want.iter().map(|&i| long_key(i)).collect::<Vec<_>>());
        for &i in gone {
            assert_eq!(t.get(&long_key(i)).unwrap(), None);
        }
        for &i in kept {
            assert_eq!(
                t.delete(None, &long_key(i)).unwrap(),
                Some(i.to_le_bytes().to_vec())
            );
        }
        assert_eq!(t.iter().unwrap().count(), 0);
        // Still usable afterwards.
        t.insert(None, b"again", b"1").unwrap();
        assert_eq!(keys(t.iter().unwrap()), vec![b"again".to_vec()]);
    }

    #[test]
    fn delete_missing_is_none() {
        let (_g, p) = tmp();
        let mut t = tree(&p, 16);
        assert_eq!(t.delete(None, b"nope").unwrap(), None);
        t.insert(None, b"a", b"1").unwrap();
        assert_eq!(t.delete(None, b"b").unwrap(), None);
        assert_eq!(t.delete(None, b"").unwrap(), None);
        assert_eq!(t.delete(None, &[0u8; 2000]).unwrap(), None);
        assert_eq!(t.get(b"a").unwrap(), Some(b"1".to_vec()));
    }

    #[test]
    fn range_bounds() {
        let (_g, p) = tmp();
        let mut t = tree(&p, 16);
        for i in 0..100u32 {
            t.insert(None, format!("k{i:02}").as_bytes(), &i.to_le_bytes())
                .unwrap();
        }
        let names = |r: std::ops::Range<u32>| -> Vec<Vec<u8>> {
            r.map(|i| format!("k{i:02}").into_bytes()).collect()
        };
        let got: Vec<(Vec<u8>, Vec<u8>)> = t
            .range(k("k10"), x("k20"))
            .unwrap()
            .collect::<Result<_>>()
            .unwrap();
        let want: Vec<(Vec<u8>, Vec<u8>)> = (10..20u32)
            .map(|i| (format!("k{i:02}").into_bytes(), i.to_le_bytes().to_vec()))
            .collect();
        assert_eq!(got, want);
        assert_eq!(
            keys(t.range(Bound::Unbounded, k("k05")).unwrap()),
            names(0..6)
        );
        assert_eq!(
            keys(t.range(x("k97"), Bound::Unbounded).unwrap()),
            names(98..100)
        );
    }

    #[test]
    fn next_batch_matches_next() {
        let (_g, p) = tmp();
        let mut t = tree(&p, 16);
        for i in 0..1000u32 {
            t.insert(None, format!("k{i:04}").as_bytes(), &[i as u8; 40])
                .unwrap();
        }
        let want: Vec<(Vec<u8>, Vec<u8>)> = t
            .range(Bound::Unbounded, Bound::Unbounded)
            .unwrap()
            .collect::<Result<_>>()
            .unwrap();
        assert_eq!(want.len(), 1000);
        let mut it = t.range(Bound::Unbounded, Bound::Unbounded).unwrap();
        let mut got = Vec::new();
        loop {
            let n = it
                .next_batch::<Error>(7, |k, v| {
                    got.push((k.to_vec(), v.to_vec()));
                    Ok(())
                })
                .unwrap();
            if n == 0 {
                break;
            }
            assert!(n <= 7);
        }
        assert_eq!(got, want);
        let n = it.next_batch::<Error>(7, |_, _| Ok(())).unwrap();
        assert_eq!(n, 0);
    }

    #[test]
    fn iter_spans_many_leaves() {
        let (_g, p) = tmp();
        let mut t = tree(&p, 16);
        for i in 0..20_000u32 {
            t.insert(None, format!("key{i:08}").as_bytes(), &big_value(i))
                .unwrap();
        }
        let mut n = 0u32;
        let mut prev: Option<Vec<u8>> = None;
        for entry in t.iter().unwrap() {
            let (key, value) = entry.unwrap();
            assert_eq!(key, format!("key{n:08}").into_bytes());
            assert_eq!(value, big_value(n));
            if let Some(p) = &prev {
                assert!(p < &key, "not strictly ascending at {n}");
            }
            prev = Some(key);
            n += 1;
        }
        assert_eq!(n, 20_000);
    }

    #[test]
    fn degenerate_ranges_are_empty() {
        let (_g, p) = tmp();
        let mut t = tree(&p, 16);
        let count = |it: RangeIter| it.collect::<Result<Vec<_>>>().unwrap().len();
        assert_eq!(count(t.iter().unwrap()), 0);
        assert_eq!(count(t.range(k("a"), k("z")).unwrap()), 0);
        for i in 0..100u32 {
            t.insert(None, format!("k{i:02}").as_bytes(), b"v").unwrap();
        }
        assert_eq!(count(t.range(k("k50"), k("k10")).unwrap()), 0);
        assert_eq!(count(t.range(x("k50"), x("k10")).unwrap()), 0);
        assert_eq!(count(t.range(x("k50"), x("k50")).unwrap()), 0);
        assert_eq!(count(t.range(k("k50"), x("k50")).unwrap()), 0);
        assert_eq!(count(t.range(x("k50"), k("k50")).unwrap()), 0);
        // Not degenerate: a single key.
        assert_eq!(count(t.range(k("k50"), k("k50")).unwrap()), 1);
    }

    #[test]
    fn delete_all_then_reinsert_reuses_pages() {
        let (_g, p) = tmp();
        let mut t = tree(&p, 16);
        for i in 0..20_000u32 {
            t.insert(None, format!("key{i:08}").as_bytes(), &big_value(i))
                .unwrap();
        }
        for i in 0..20_000u32 {
            let key = format!("key{i:08}");
            assert_eq!(
                t.delete(None, key.as_bytes()).unwrap(),
                Some(big_value(i)),
                "{key}"
            );
        }
        assert_eq!(t.iter().unwrap().count(), 0);
        assert_eq!(root_kind(&t), NodeKind::Leaf);
        // Freed pages stay in the file, so this is the first peak.
        let peak = t.pool.page_count();
        for i in 0..20_000u32 {
            t.insert(None, format!("key{i:08}").as_bytes(), &big_value(i))
                .unwrap();
        }
        t.pool.flush_all().unwrap();
        let after = t.pool.page_count();
        assert!(
            after <= peak + peak / 10,
            "grew from {peak} to {after} pages"
        );
        for i in 0..20_000u32 {
            let key = format!("key{i:08}");
            assert_eq!(t.get(key.as_bytes()).unwrap(), Some(big_value(i)), "{key}");
        }
    }

    /// Deleting every key as the scan yields it frees and merges the very
    /// leaves the scan is walking; re-seeking keeps it on live pages.
    #[test]
    fn delete_during_scan_sees_every_key_once() {
        let (_g, p) = tmp();
        let mut t = tree(&p, 16);
        for i in 0..20_000u32 {
            t.insert(None, format!("key{i:08}").as_bytes(), &big_value(i))
                .unwrap();
        }
        let mut n = 0u32;
        for entry in t.iter().unwrap() {
            let (key, value) = entry.unwrap();
            assert_eq!(key, format!("key{n:08}").into_bytes(), "entry {n}");
            assert_eq!(value, big_value(n));
            assert_eq!(t.delete(None, &key).unwrap(), Some(value), "delete {n}");
            n += 1;
        }
        assert_eq!(n, 20_000);
        assert_eq!(t.iter().unwrap().count(), 0);
        assert_eq!(root_kind(&t), NodeKind::Leaf);
        t.check_invariants().unwrap();
        assert_eq!(t.reachable_pages().unwrap(), 2, "meta + empty root leaf");
    }

    /// Frees pages ahead of an open scan, reuses them for keys below its
    /// cursor, then finishes the scan: it must neither error, nor go
    /// backwards, nor see the new keys.
    #[test]
    fn insert_reusing_freed_pages_during_scan() {
        let (_g, p) = tmp();
        let mut t = tree(&p, 16);
        let a = |i: u32| format!("a{i:06}").into_bytes();
        let low = |i: u32| format!("0{i:06}").into_bytes();
        for i in 0..10_000u32 {
            t.insert(None, &a(i), &big_value(i)).unwrap();
        }
        let mut it = t.iter().unwrap();
        let mut got: Vec<Vec<u8>> = (0..100).map(|_| it.next().unwrap().unwrap().0).collect();
        assert_eq!(got.last(), Some(&a(99)));
        for i in 5_000..10_000u32 {
            assert_eq!(t.delete(None, &a(i)).unwrap(), Some(big_value(i)));
        }
        let before = t.pool.page_count();
        for i in 0..1_000u32 {
            t.insert(None, &low(i), &big_value(i)).unwrap();
        }
        let after = t.pool.page_count();
        assert!(
            after <= before + 2,
            "freed pages not reused: {before} -> {after}"
        );
        for entry in it {
            let (key, _) = entry.unwrap();
            assert!(got.last().is_some_and(|prev| *prev < key), "not ascending");
            assert!(
                !key.starts_with(b"0"),
                "saw a key inserted behind the cursor"
            );
            got.push(key);
        }
        assert_eq!(got, (0..5_000u32).map(a).collect::<Vec<_>>());
        t.check_invariants().unwrap();
    }

    #[test]
    fn destroy_frees_all_pages() {
        let (_g, p) = tmp();
        let pool = os_pool(&p, 16);
        let mut a = BTree::create(Arc::clone(&pool), None).unwrap();
        for i in 0..2_000u32 {
            a.insert(None, format!("key{i:08}").as_bytes(), &big_value(i))
                .unwrap();
        }
        let before = pool.page_count();
        a.destroy().unwrap();
        let mut b = BTree::create(Arc::clone(&pool), None).unwrap();
        for i in 0..2_000u32 {
            b.insert(None, format!("key{i:08}").as_bytes(), &big_value(i))
                .unwrap();
        }
        assert_eq!(pool.page_count(), before, "freed pages were not reused");
    }

    #[test]
    fn open_checks_meta_tag() {
        let (_g, p) = tmp();
        let pool = os_pool(&p, 16);
        let mut t = BTree::create(Arc::clone(&pool), None).unwrap();
        t.insert(None, b"a", b"1").unwrap();
        let root = t.root().unwrap();
        let reopened = BTree::open(Arc::clone(&pool), t.meta_page()).unwrap();
        assert_eq!(reopened.get(b"a").unwrap(), Some(b"1".to_vec()));
        // A leaf's bytes 8..16 are its `aux` (0 here), not the tag.
        assert!(matches!(
            BTree::open(Arc::clone(&pool), root),
            Err(Error::Corrupt(_))
        ));
        assert!(matches!(
            BTree::open(pool, PageId(999)),
            Err(Error::PageOutOfBounds(_))
        ));
    }

    /// Three leaves under the root: A = k00..k08 (9 entries), B = k09..k17
    /// (9) and C = k18..k30 (13). Each entry takes 1009 bytes with its slot,
    /// so a leaf holds 16, B is underfull at 4 entries, B + C never fit one
    /// page, and A + B (9 + 4) do.
    fn three_leaf_tree(capacity: usize, path: &std::path::Path) -> BTree {
        let mut t = tree(path, capacity);
        for i in 0..31u32 {
            t.insert(None, format!("k{i:02}").as_bytes(), &[i as u8; 1000])
                .unwrap();
        }
        assert_eq!(t.reachable_pages().unwrap(), 5, "meta, root, A, B, C");
        t
    }

    fn remaining(t: &BTree) -> Vec<Vec<u8>> {
        keys(t.iter().unwrap())
    }

    /// B drops to 4 entries; its right sibling C is too full, so it must
    /// merge into its left sibling A instead.
    #[test]
    fn merge_falls_back_to_left_sibling() {
        let (_g, p) = tmp();
        let mut t = three_leaf_tree(16, &p);
        for i in 9..14u32 {
            let key = format!("k{i:02}");
            assert_eq!(
                t.delete(None, key.as_bytes()).unwrap(),
                Some(vec![i as u8; 1000])
            );
        }
        assert_eq!(t.reachable_pages().unwrap(), 4, "B merged into A");
        t.check_invariants().unwrap();
        let want: Vec<Vec<u8>> = (0..9u32)
            .chain(14..31)
            .map(|i| format!("k{i:02}").into_bytes())
            .collect();
        assert_eq!(remaining(&t), want);
    }

    /// With only two free frames a merge (three guards) cannot run: the
    /// delete must still succeed, merely skipping the merge.
    #[test]
    fn merge_skipped_when_pool_exhausted() {
        let (_g, p) = tmp();
        let cap = crate::buffer::MIN_CAPACITY;
        let mut t = three_leaf_tree(cap, &p);
        let pool = Arc::clone(&t.pool);
        // Pin all but two frames with read guards on spare pages.
        let spare: Vec<PageId> = {
            let mtr = pool.mtr();
            let ids = (0..cap - 2)
                .map(|_| {
                    let mut g = mtr.new_page().unwrap();
                    g[0] = 1;
                    g.page_id()
                })
                .collect();
            mtr.commit().unwrap();
            ids
        };
        let held = crate::test_util::hold_pages(&pool, &spare);
        for i in 9..14u32 {
            let key = format!("k{i:02}");
            assert_eq!(
                t.delete(None, key.as_bytes()).unwrap(),
                Some(vec![i as u8; 1000])
            );
        }
        assert_eq!(t.reachable_pages().unwrap(), 5, "merge skipped");
        t.check_invariants().unwrap();
        drop(held);
        let mtr = pool.mtr();
        for &id in &spare {
            mtr.free_page(id).unwrap();
        }
        mtr.commit().unwrap();
        // With frames free again, the next underfull delete merges (B at 3
        // entries now fits with C, so the right pair is taken).
        assert_eq!(t.delete(None, b"k14").unwrap(), Some(vec![14u8; 1000]));
        assert_eq!(t.reachable_pages().unwrap(), 4, "B merged with a sibling");
        t.check_invariants().unwrap();
        let want: Vec<Vec<u8>> = (0..9u32)
            .chain(15..31)
            .map(|i| format!("k{i:02}").into_bytes())
            .collect();
        assert_eq!(remaining(&t), want);
    }

    /// A non-root leaf left empty (a merge the delete owed and skipped) is
    /// reported, so a merge-threshold bug in the optimistic delete shows.
    #[test]
    fn check_invariants_detects_empty_non_root_leaf() {
        let (_g, p) = tmp();
        let t = three_leaf_tree(16, &p);
        t.check_invariants().unwrap();
        let b = t.leaf_page(b"k10").unwrap();
        {
            let mtr = t.pool.mtr();
            let mut g = mtr.fetch_write(b).unwrap();
            while node::len(&g) > 0 {
                node::remove_at(&mut g, 0);
            }
            drop(g);
            mtr.commit().unwrap();
        }
        assert!(matches!(t.check_invariants(), Err(Error::Corrupt(_))));
    }

    #[test]
    fn check_invariants_detects_unsorted_leaf() {
        let (_g, p) = tmp();
        let mut t = tree(&p, 16);
        t.insert(None, b"a", b"1").unwrap();
        t.insert(None, b"b", b"2").unwrap();
        t.check_invariants().unwrap();
        let root = t.root().unwrap();
        {
            // Swap the two slots so the keys read "b", "a".
            let mtr = t.pool.mtr();
            let mut g = mtr.fetch_write(root).unwrap();
            let (s0, s1) = (node::HEADER, node::HEADER + 2);
            let slot0 = [g[s0], g[s0 + 1]];
            g.copy_within(s1..s1 + 2, s0);
            g[s1..s1 + 2].copy_from_slice(&slot0);
            drop(g);
            mtr.commit().unwrap();
        }
        assert!(matches!(t.check_invariants(), Err(Error::Corrupt(_))));
        // The scan refuses to go backwards on the corrupt leaf.
        let items: Vec<Result<(Vec<u8>, Vec<u8>)>> = t.iter().unwrap().collect();
        assert!(matches!(items.last(), Some(Err(Error::Corrupt(_)))));
    }

    #[test]
    fn max_row_still_fits() {
        let d = SimDisk::new(11);
        let pool = sim_pool(&d, 64);
        let mut t = BTree::create(Arc::clone(&pool), None).unwrap();
        let txn = pool.begin();
        // The engine's limit: key + row = 4000 bytes, plus the header.
        let key = vec![b'k'; 1000];
        let row = vec![7u8; 3000];
        t.put_version(&txn, &key, &row).unwrap();
        t.put_version(&txn, &key, &row).unwrap(); // over an old version
        for i in 0..20u8 {
            t.put_version(&txn, &[i; 1000], &row).unwrap(); // splits
        }
        txn.commit().unwrap();
        assert_eq!(t.get_row(&key, &ReadMode::Latest).unwrap(), Some(row));
        assert!(matches!(
            t.put_version(&pool.begin(), &key, &[0u8; 3001]),
            Err(Error::EntryTooLarge { .. })
        ));
        t.check_invariants().unwrap();
    }

    /// Review Focus 1: a snapshot scan while a writer splits the leaves
    /// it walks (inserting between every pair of keys), updates rows the
    /// scan must read through their undo, then rolls everything back
    /// (merging the leaves again and freeing those undo records). The
    /// scan sees exactly the original rows, in order, once each.
    #[test]
    fn scan_during_writer_splits_and_rollback() {
        use std::sync::atomic::{AtomicBool, Ordering};
        const ROWS: u32 = 2000;
        const REPS: u32 = 8;
        let d = SimDisk::new(12);
        let pool = sim_pool(&d, 256);
        let mut t = BTree::create(Arc::clone(&pool), None).unwrap();
        let key = |i: u32| format!("k{i:06}").into_bytes();
        let orig = |i: u32| big_value(i);
        let setup = pool.begin();
        for i in 0..ROWS {
            t.put_version(&setup, &key(2 * i), &orig(i)).unwrap();
        }
        setup.commit().unwrap();
        let want: Vec<(Vec<u8>, Vec<u8>)> = (0..ROWS).map(|i| (key(2 * i), orig(i))).collect();
        for rep in 0..REPS {
            let writer = pool.begin();
            if rep % 2 == 1 {
                // The writer is active (and listed) when the view is made.
                t.put_version(&writer, &key(1), b"early").unwrap();
            }
            let mode = ReadMode::Snapshot(pool.begin().snapshot(pool.read_view()));
            let done = AtomicBool::new(false);
            let reader_tree = BTree::open(Arc::clone(&pool), t.meta_page()).unwrap();
            std::thread::scope(|s| {
                let reader = s.spawn(|| {
                    let mut scans = 0;
                    loop {
                        let finished = done.load(Ordering::Acquire);
                        let got: Vec<(Vec<u8>, Vec<u8>)> = reader_tree
                            .rows(Bound::Unbounded, Bound::Unbounded, mode.clone())
                            .unwrap()
                            .map(|r| r.unwrap())
                            .collect();
                        assert!(got == want, "rep {rep} scan {scans} saw other rows");
                        scans += 1;
                        if finished {
                            return scans;
                        }
                    }
                });
                for i in 0..ROWS {
                    t.put_version(&writer, &key(2 * i + 1), &big_value(i + 7))
                        .unwrap();
                    if i % 10 == 0 {
                        t.put_version(&writer, &key(2 * i), b"changed").unwrap();
                    }
                    if i % 50 == 0 {
                        assert!(t.delete_mark(&writer, &key(2 * i + 2)).unwrap());
                    }
                }
                writer.rollback().unwrap();
                done.store(true, Ordering::Release);
                assert!(crate::test_util::join_within(reader) >= 1);
            });
            t.check_invariants().unwrap();
            let latest: Vec<(Vec<u8>, Vec<u8>)> = t
                .rows(Bound::Unbounded, Bound::Unbounded, ReadMode::Latest)
                .unwrap()
                .map(|r| r.unwrap())
                .collect();
            assert!(latest == want, "rep {rep}: the rollback restored every row");
        }
    }

    /// Raw reads take the latch shared, so they run alongside each other
    /// and wait for a writer.
    #[test]
    fn tree_latch_is_shared_by_handles() {
        let d = SimDisk::new(13);
        let pool = sim_pool(&d, 64);
        let t = BTree::create(Arc::clone(&pool), None).unwrap();
        let u = BTree::open(Arc::clone(&pool), t.meta_page()).unwrap();
        assert!(Arc::ptr_eq(&t.latch, &u.latch));
        assert!(Arc::ptr_eq(&t.latch, &pool.tree_latch(t.meta_page())));
        let other = BTree::create(Arc::clone(&pool), None).unwrap();
        assert!(!Arc::ptr_eq(&t.latch, &other.latch));
        let held = t.latch.write().unwrap();
        std::thread::scope(|s| {
            let r = s.spawn(|| u.get(b"a").unwrap());
            std::thread::sleep(std::time::Duration::from_millis(50));
            assert!(!r.is_finished(), "a read waits for the exclusive latch");
            drop(held);
            assert_eq!(r.join().unwrap(), None);
        });
    }

    /// Every latch guard counts into the thread's `LATCHES_HELD`, and no
    /// operation leaves one held: a range scan holds it only per batch.
    #[test]
    fn latch_guards_are_counted() {
        use crate::lock::latches_held;
        let d = SimDisk::new(14);
        let pool = sim_pool(&d, 64);
        let mut t = BTree::create(Arc::clone(&pool), None).unwrap();
        for i in 0..50u32 {
            t.insert(None, format!("k{i:03}").as_bytes(), b"v").unwrap();
        }
        {
            let _s = t.shared();
            assert_eq!(latches_held(), 1);
        }
        {
            let _x = t.exclusive();
            assert_eq!(latches_held(), 1);
        }
        let mut it = t.iter().unwrap();
        it.next().unwrap().unwrap();
        assert_eq!(latches_held(), 0, "no latch between next() calls");
        assert_eq!(it.count(), 49);
        assert_eq!(t.get(b"k001").unwrap(), Some(b"v".to_vec()));
        assert_eq!(latches_held(), 0);
    }

    #[test]
    fn latest_returns_trx_and_deleted_flag() {
        let d = SimDisk::new(15);
        let pool = sim_pool(&d, 64);
        let mut t = BTree::create(Arc::clone(&pool), None).unwrap();
        let txn = pool.begin();
        assert_eq!(t.latest(b"k").unwrap(), None);
        t.put_version(&txn, b"k", b"row1").unwrap();
        let id = txn.id().unwrap();
        let want = |deleted, row: &[u8]| LatestVersion {
            trx: id,
            deleted,
            row: row.to_vec(),
        };
        assert_eq!(t.latest(b"k").unwrap(), Some(want(false, b"row1")));
        txn.commit().unwrap();
        let txn = pool.begin();
        assert!(t.delete_mark(&txn, b"k").unwrap());
        let id2 = txn.id().unwrap();
        let got = t.latest(b"k").unwrap().unwrap();
        assert_eq!(
            (got.trx, got.deleted, &got.row[..]),
            (id2, true, &b"row1"[..])
        );
        assert_eq!(crate::lock::latches_held(), 0);
        txn.rollback().unwrap();
        assert_eq!(t.latest(b"k").unwrap(), Some(want(false, b"row1")));
        // A raw (unversioned) record is reported as corrupt.
        let mut raw = BTree::create(Arc::clone(&pool), None).unwrap();
        raw.insert(None, b"k", b"x").unwrap();
        assert!(matches!(raw.latest(b"k"), Err(Error::Corrupt(_))));
    }

    #[test]
    fn latest_range_includes_delete_marked() {
        let d = SimDisk::new(16);
        let pool = sim_pool(&d, 64);
        let mut t = BTree::create(Arc::clone(&pool), None).unwrap();
        let txn = pool.begin();
        let key = |i: u32| format!("k{i:04}").into_bytes();
        for i in 0..400u32 {
            t.put_version(&txn, &key(i), &big_value(i)).unwrap();
        }
        for i in (0..400u32).step_by(3) {
            assert!(t.delete_mark(&txn, &key(i)).unwrap());
        }
        let id = txn.id().unwrap();
        let mut it = t
            .latest_range(Bound::Included(&key(10)), Bound::Excluded(&key(390)))
            .unwrap();
        let first = it.next().unwrap().unwrap();
        assert_eq!(crate::lock::latches_held(), 0, "no latch between next()");
        let mut got = vec![first];
        got.extend(it.map(|r| r.unwrap()));
        assert_eq!(got.len(), 380, "spans many leaves");
        for (n, (k, v)) in got.iter().enumerate() {
            let i = n as u32 + 10;
            assert_eq!(k, &key(i));
            assert_eq!(v.trx, id);
            assert_eq!(v.deleted, i.is_multiple_of(3), "key {i}");
            assert_eq!(v.row, big_value(i));
        }
        // Rows hides the delete-marked ones the latest range shows.
        let rows = t
            .rows(Bound::Unbounded, Bound::Unbounded, ReadMode::Latest)
            .unwrap()
            .count();
        assert_eq!(rows, 400 - 134);
        txn.commit().unwrap();
    }

    #[test]
    fn key_after_gives_next_or_supremum() {
        let (_g, p) = tmp();
        let mut t = tree(&p, 64);
        assert_eq!(
            t.key_after(Bound::Included(b"a")).unwrap(),
            LockKey::Supremum
        );
        let key = |i: u32| format!("k{i:04}").into_bytes();
        for i in (0..1000u32).map(|i| i * 2) {
            t.insert(None, &key(i), &big_value(i)).unwrap();
        }
        assert!(matches!(root_kind(&t), NodeKind::Internal), "many leaves");
        let lk = |i: u32| LockKey::Key(key(i));
        for i in 0..1000u32 {
            let k = key(2 * i);
            let next = if i == 999 {
                LockKey::Supremum
            } else {
                lk(2 * i + 2)
            };
            assert_eq!(t.key_after(Bound::Included(&k)).unwrap(), next, "{i}");
            // Excluded: the key itself is the first at or above it.
            assert_eq!(t.key_after(Bound::Excluded(&k)).unwrap(), lk(2 * i));
            // A missing key: the next present one.
            let odd = key(2 * i + 1);
            assert_eq!(t.key_after(Bound::Included(&odd)).unwrap(), next);
            assert_eq!(t.key_after(Bound::Excluded(&odd)).unwrap(), next);
        }
        assert_eq!(t.key_after(Bound::Included(b"a")).unwrap(), lk(0));
        assert_eq!(t.key_after(Bound::Unbounded).unwrap(), LockKey::Supremum);
        // Past leaves emptied by deletes.
        for i in 100..700u32 {
            t.delete(None, &key(2 * i)).unwrap();
        }
        assert_eq!(t.key_after(Bound::Included(&key(198))).unwrap(), lk(1400));
        assert_eq!(crate::lock::latches_held(), 0);
    }

    /// A write failure while a split evicts a page makes the insert fail as a
    /// whole: the mtr rolls back, so the tree is exactly as before.
    #[test]
    fn insert_failure_midsplit_leaves_tree_intact() {
        let d = SimDisk::new(3);
        let pool = sim_pool(&d, crate::buffer::MIN_CAPACITY);
        let mut t = BTree::create(Arc::clone(&pool), None).unwrap();
        let key = |i: u32| format!("key{i:08}").into_bytes();
        let mut n = 0u32;
        while n < 3_000 {
            t.insert(None, &key(n), &big_value(n)).unwrap();
            n += 1;
        }
        // From now on every disk write fails: the next insert that needs a
        // fresh frame for a dirty victim fails. Sequential keys keep the
        // descent path cached, so that is a split's `new_page`.
        d.set_fail_after(Some(0));
        let failed = loop {
            match t.insert(None, &key(n), &big_value(n)) {
                Ok(_) => n += 1,
                Err(Error::Io(_)) => break n,
                Err(e) => panic!("unexpected error {e}"),
            }
            assert!(n < 10_000, "no insert ever failed");
        };
        d.set_fail_after(None);
        t.check_invariants().unwrap();
        assert_eq!(t.get(&key(failed)).unwrap(), None);
        for i in 0..failed {
            assert_eq!(t.get(&key(i)).unwrap(), Some(big_value(i)), "key {i}");
        }
        // The failed insert was a split: retried, it adds pages.
        let pages = t.reachable_pages().unwrap();
        t.insert(None, &key(failed), &big_value(failed)).unwrap();
        assert!(
            t.reachable_pages().unwrap() > pages,
            "the failed insert split"
        );
        t.check_invariants().unwrap();
    }

    /// A tree whose `IndexKeys` are never asked for: the tests below log
    /// no `LeftEntry` records.
    struct NoIndexes;

    impl crate::IndexKeys for NoIndexes {
        fn entry_key(&mut self, _index: PageId, _row: &[u8], _key: &[u8]) -> Result<Vec<u8>> {
            unreachable!("no secondary index in this test")
        }
    }

    /// Four threads split their own trees at once, so their allocating
    /// mtrs run concurrently (serialized only on the header latch): every
    /// page ends up in exactly one tree or on the free list.
    #[test]
    fn concurrent_splits_in_different_trees_allocate_distinct_pages() {
        const THREADS: usize = 4;
        const ROWS: u32 = 2000;
        let d = SimDisk::new(80);
        let pool = sim_pool(&d, 256);
        let metas: Vec<PageId> = (0..THREADS)
            .map(|_| BTree::create(Arc::clone(&pool), None).unwrap().meta_page())
            .collect();
        let handles: Vec<_> = metas
            .iter()
            .enumerate()
            .map(|(n, &meta)| {
                let pool = Arc::clone(&pool);
                std::thread::spawn(move || {
                    let mut t = BTree::open(pool, meta).unwrap();
                    let mut rng = Lcg(n as u64 + 1);
                    for i in 0..ROWS {
                        let k = format!("k{:06}", rng.next() % 100_000);
                        let v = vec![n as u8; 100 + (i as usize % 200)];
                        t.insert(None, k.as_bytes(), &v).unwrap();
                        if i % 7 == 0 {
                            let k = format!("k{:06}", rng.next() % 100_000);
                            t.delete(None, k.as_bytes()).unwrap();
                        }
                    }
                })
            })
            .collect();
        for h in handles {
            crate::test_util::join_within(h);
        }
        let trees: Vec<BTree> = metas
            .iter()
            .map(|&m| BTree::open(Arc::clone(&pool), m).unwrap())
            .collect();
        for (n, t) in trees.iter().enumerate() {
            t.check_invariants().unwrap();
            assert!(t.reachable_pages().unwrap() > 10, "tree {n} split");
            for r in t.iter().unwrap() {
                assert!(r.unwrap().1.iter().all(|&b| b == n as u8), "tree {n}");
            }
        }
        let refs: Vec<&BTree> = trees.iter().collect();
        crate::test_util::assert_page_accounting(&pool, &refs);
    }

    /// Writers insert and delete-mark rows of tree A in transactions while
    /// purge removes the delete-marked rows (merging and freeing A's pages)
    /// and frees the committed logs, and another thread splits tree B. At
    /// the end, after a full purge, A holds exactly the live rows and every
    /// page is accounted for.
    #[test]
    fn concurrent_purge_frees_and_splits() {
        use std::sync::atomic::{AtomicBool, Ordering};
        const WRITERS: usize = 2;
        const PRELOAD: u32 = 600;
        const ROUNDS: u32 = 60;
        let d = SimDisk::new(81);
        let pool = sim_pool(&d, 256);
        pool.set_flush_policy(crate::FlushPolicy::NoSync);
        let mut a = BTree::create(Arc::clone(&pool), None).unwrap();
        let b = BTree::create(Arc::clone(&pool), None).unwrap();
        let key = |w: usize, i: u32| format!("w{w}-{i:05}").into_bytes();
        let row = |i: u32| vec![(i % 251) as u8; 300];
        let setup = pool.begin();
        for w in 0..WRITERS {
            for i in 0..PRELOAD {
                a.put_version(&setup, &key(w, i), &row(i)).unwrap();
            }
        }
        setup.commit().unwrap();
        let done = Arc::new(AtomicBool::new(false));
        let (a_meta, b_meta) = (a.meta_page(), b.meta_page());
        let live: Vec<std::collections::BTreeSet<Vec<u8>>> = {
            let writers: Vec<_> = (0..WRITERS)
                .map(|w| {
                    let pool = Arc::clone(&pool);
                    std::thread::spawn(move || {
                        let mut t = BTree::open(Arc::clone(&pool), a_meta).unwrap();
                        let mut live: std::collections::BTreeSet<Vec<u8>> =
                            (0..PRELOAD).map(|i| key(w, i)).collect();
                        let mut next = PRELOAD;
                        for r in 0..ROUNDS {
                            let txn = pool.begin();
                            // Delete-mark a run of rows (purge removes
                            // them, merging A's leaves), insert new ones.
                            for i in (r * 10)..(r * 10 + 8) {
                                if t.delete_mark(&txn, &key(w, i)).unwrap() {
                                    live.remove(&key(w, i));
                                }
                            }
                            for _ in 0..4 {
                                t.put_version(&txn, &key(w, next), &row(next)).unwrap();
                                live.insert(key(w, next));
                                next += 1;
                            }
                            txn.commit().unwrap();
                        }
                        live
                    })
                })
                .collect();
            let splitter = {
                let pool = Arc::clone(&pool);
                std::thread::spawn(move || {
                    let mut t = BTree::open(pool, b_meta).unwrap();
                    for i in 0..1500u32 {
                        t.insert(None, format!("b{i:05}").as_bytes(), &[7u8; 400])
                            .unwrap();
                    }
                })
            };
            let purger = {
                let (pool, done) = (Arc::clone(&pool), Arc::clone(&done));
                std::thread::spawn(move || {
                    let mut purged = 0;
                    while !done.load(Ordering::Acquire) {
                        purged += pool.purge(4, &mut NoIndexes).unwrap();
                        std::thread::yield_now();
                    }
                    purged
                })
            };
            // Bounded joins: a deadlock fails the test instead of hanging.
            let live: Vec<_> = writers
                .into_iter()
                .map(crate::test_util::join_within)
                .collect();
            crate::test_util::join_within(splitter);
            done.store(true, Ordering::Release);
            assert!(
                crate::test_util::join_within(purger) > 0,
                "purge ran alongside"
            );
            live
        };
        pool.purge_all(&mut NoIndexes).unwrap();
        assert_eq!(pool.history_len().unwrap(), 0);
        a.check_invariants().unwrap();
        b.check_invariants().unwrap();
        let want: Vec<Vec<u8>> = live.into_iter().flatten().collect();
        let got: Vec<Vec<u8>> = a.iter().unwrap().map(|r| r.unwrap().0).collect();
        assert!(
            got == want,
            "A holds exactly the live rows, delete-marked ones purged"
        );
        assert_eq!(b.iter().unwrap().count(), 1500);
        crate::test_util::assert_page_accounting(&pool, &[&a, &b]);
        // A still works.
        a.insert(None, b"zz", b"1").unwrap();
    }

    /// Nodes on the path from the root to a leaf (1: the root is a leaf).
    fn height(t: &BTree) -> usize {
        let mut page = t.root().unwrap();
        for h in 1..=MAX_DEPTH {
            let g = t.pool.fetch_read(page).unwrap();
            match node::kind(&g).unwrap() {
                NodeKind::Leaf => return h,
                NodeKind::Internal => page = child_at_pos(&g, 0).unwrap(),
            }
        }
        panic!("too deep");
    }

    /// Every read path latch-couples: it latches a child (or the next
    /// leaf) before releasing the parent (or the previous leaf), so it
    /// holds two page latches at once on the way down, never more, and
    /// none once it returns. Counted by the test-only page-latch counter
    /// in `crate::latch`, on a tree four nodes deep (meta page above).
    #[test]
    fn reader_never_holds_two_non_adjacent_latches() {
        use crate::latch::{page_latches, reset_page_latch_peak};
        let d = SimDisk::new(17);
        // Room for every page, so the counted runs read no page from disk.
        let pool = sim_pool(&d, 4096);
        let mut t = BTree::create(Arc::clone(&pool), None).unwrap();
        // Long keys: a small fan-out, so a few thousand rows make 4 levels.
        let key = |i: u32| format!("{i:06}{}", "k".repeat(900)).into_bytes();
        let txn = pool.begin();
        for i in 0..3000 {
            t.put_version(&txn, &key(i), &big_value(i)).unwrap();
        }
        txn.commit().unwrap();
        assert!(height(&t) >= 4, "height {}", height(&t));
        // `Coupled(n)`: exactly `n` latches taken while another was held.
        // A descent from the meta page takes one per node on its path
        // (`height`), a coupled leaf hop one more: a level that released
        // its parent before latching the child would count one less.
        #[derive(Clone, Copy)]
        enum Expect {
            Coupled(usize),
            /// Iterators: some latch taken while another was held.
            AnyCoupled,
            Uncoupled,
        }
        let h = height(&t);
        let check = |what: &str, f: &dyn Fn(), expect: Expect| {
            assert_eq!(page_latches().held, 0, "{what}: none held before");
            // Once to cache every page it reads: a disk read or an
            // eviction latches frames too, which would count.
            f();
            reset_page_latch_peak();
            f();
            let n = page_latches();
            assert_eq!(n.held, 0, "{what}: all released on return");
            assert!(n.peak <= 2, "{what}: {} page latches held at once", n.peak);
            match expect {
                Expect::Coupled(want) => {
                    assert_eq!(n.peak, 2, "{what}: child latched before parent released");
                    assert_eq!(n.overlaps, want, "{what}: a latch taken with none held");
                }
                Expect::AnyCoupled => assert_eq!(n.peak, 2, "{what}: coupled"),
                Expect::Uncoupled => {}
            }
        };
        let k = key(450);
        let point = Expect::Coupled(h);
        check("get", &|| assert!(t.get(&k).unwrap().is_some()), point);
        check(
            "latest",
            &|| assert!(t.latest(&k).unwrap().is_some()),
            point,
        );
        let mode = ReadMode::Latest;
        check(
            "get_row",
            &|| assert!(t.get_row(&k, &mode).unwrap().is_some()),
            point,
        );
        let after = || t.key_after(Bound::Included(&k)).unwrap();
        let same_leaf = t.leaf_page(&k).unwrap() == t.leaf_page(&key(451)).unwrap();
        check(
            "key_after",
            &|| assert_eq!(after(), LockKey::Key(key(451))),
            Expect::Coupled(if same_leaf { h } else { h + 1 }),
        );
        check(
            "range",
            &|| assert_eq!(t.iter().unwrap().count(), 3000),
            Expect::AnyCoupled,
        );
        let rows = || t.rows(Bound::Unbounded, Bound::Unbounded, ReadMode::Latest);
        check(
            "rows",
            &|| assert_eq!(rows().unwrap().count(), 3000),
            Expect::AnyCoupled,
        );
        let latest = || t.latest_range(Bound::Unbounded, Bound::Unbounded);
        check(
            "latest_range",
            &|| assert_eq!(latest().unwrap().count(), 3000),
            Expect::AnyCoupled,
        );
        check(
            "check_invariants",
            &|| t.check_invariants().unwrap(),
            Expect::Uncoupled,
        );
        // A leaf with nothing after the bound is crossed to the next one
        // coupled too (left before right).
        let last = {
            let mut page = t.root().unwrap();
            loop {
                let g = pool.fetch_read(page).unwrap();
                match node::kind(&g).unwrap() {
                    NodeKind::Leaf => break node::key_at(&g, node::len(&g) - 1).to_vec(),
                    NodeKind::Internal => page = child_at_pos(&g, 0).unwrap(),
                }
            }
        };
        let i = std::str::from_utf8(&last[..6])
            .unwrap()
            .parse::<u32>()
            .unwrap();
        let after = || t.key_after(Bound::Included(&last)).unwrap();
        check(
            "key_after, next leaf",
            &|| assert_eq!(after(), LockKey::Key(key(i + 1))),
            Expect::Coupled(h + 1),
        );
        let from = || t.range(Bound::Excluded(&last), Bound::Unbounded).unwrap();
        check(
            "range, next leaf",
            &|| assert_eq!(from().next().unwrap().unwrap().0, key(i + 1)),
            Expect::Coupled(h + 1),
        );
        t.check_invariants().unwrap();
        assert_eq!(crate::lock::latches_held(), 0);
    }

    mod checked_insert {
        use std::thread;
        use std::time::{Duration, Instant};

        use super::*;
        use crate::lock::{Implicit, LockKind, LockMode, LockWait, Locked, latches_held};

        use LockKind::{GapOnly, InsertIntention, NextKey, RecordOnly};
        use LockMode::{Exclusive, Shared};

        const LONG: LockWait = LockWait::Wait(Duration::from_secs(2));

        fn lk(s: &str) -> LockKey {
            LockKey::Key(s.as_bytes().to_vec())
        }

        /// A pool and a versioned tree holding `keys`, committed.
        fn setup(seed: u64, keys: &[&str]) -> (SimDisk, Arc<BufferPool>, BTree) {
            let d = SimDisk::new(seed);
            let pool = sim_pool(&d, 64);
            let mut t = BTree::create(Arc::clone(&pool), None).unwrap();
            let txn = pool.begin();
            for k in keys {
                t.put_version(&txn, k.as_bytes(), b"old").unwrap();
            }
            txn.commit().unwrap();
            (d, pool, t)
        }

        fn wait_until(f: impl Fn() -> bool) {
            let deadline = Instant::now() + Duration::from_secs(2);
            while !f() {
                assert!(Instant::now() < deadline, "condition not reached");
                thread::sleep(Duration::from_millis(5));
            }
        }

        #[test]
        fn try_insert_version_inserts_into_empty_gap() {
            let (_d, pool, mut t) = setup(40, &["a", "z"]);
            let txn = pool.begin();
            let r = t.try_insert_version(&txn, b"m", b"row").unwrap();
            assert_eq!(r, TryInsert::Inserted);
            assert_eq!(latches_held(), 0);
            let got = t.latest(b"m").unwrap().unwrap();
            assert_eq!((got.trx, got.deleted), (txn.id().unwrap(), false));
            assert_eq!(got.row, b"row");
            // No lock entry: the new record is locked implicitly.
            assert_eq!(pool.lock_count(), 0);
            // Undone like any write.
            txn.rollback().unwrap();
            assert_eq!(t.latest(b"m").unwrap(), None);
            // Into an empty tree, and past the last key.
            let (_d, pool, mut t) = setup(41, &[]);
            let txn = pool.begin();
            assert_eq!(
                t.try_insert_version(&txn, b"k", b"r").unwrap(),
                TryInsert::Inserted
            );
            assert_eq!(
                t.try_insert_version(&txn, b"l", b"r").unwrap(),
                TryInsert::Inserted
            );
            txn.commit().unwrap();
            assert_eq!(
                t.get_row(b"l", &ReadMode::Latest).unwrap(),
                Some(b"r".to_vec())
            );
        }

        #[test]
        fn try_insert_version_exists_live() {
            let (_d, pool, mut t) = setup(42, &["k"]);
            let txn = pool.begin();
            let r = t.try_insert_version(&txn, b"k", b"new").unwrap();
            assert_eq!(r, TryInsert::Exists(b"k".to_vec()));
            assert_eq!(t.latest(b"k").unwrap().unwrap().row, b"old");
            // Even with an X lock on it: the record is live.
            let locked = txn.lock(&t, lk("k"), Exclusive, NextKey, LONG, Implicit::Record);
            assert_eq!(locked.unwrap(), Locked::Granted);
            let r = t.try_insert_version(&txn, b"k", b"new").unwrap();
            assert_eq!(r, TryInsert::Exists(b"k".to_vec()));
            // Its own uncommitted record too.
            assert_eq!(
                t.try_insert_version(&txn, b"j", b"r").unwrap(),
                TryInsert::Inserted
            );
            let r = t.try_insert_version(&txn, b"j", b"r2").unwrap();
            assert_eq!(r, TryInsert::Exists(b"j".to_vec()));
            assert_eq!(latches_held(), 0);
            txn.commit().unwrap();
            assert_eq!(t.latest(b"k").unwrap().unwrap().row, b"old");
        }

        #[test]
        fn try_insert_version_exists_delete_marked_without_lock() {
            let (_d, pool, mut t) = setup(43, &["k"]);
            let del = pool.begin();
            assert!(t.delete_mark(&del, b"k").unwrap());
            del.commit().unwrap();
            // Another owner's X lock on it does not count.
            let other = pool.begin();
            let locked = other.lock(&t, lk("k"), Exclusive, RecordOnly, LONG, Implicit::Record);
            assert_eq!(locked.unwrap(), Locked::Granted);
            let txn = pool.begin();
            let r = t.try_insert_version(&txn, b"k", b"new").unwrap();
            assert_eq!(r, TryInsert::Exists(b"k".to_vec()));
            other.commit().unwrap();
            // An S lock is not enough to write over it.
            let locked = txn.lock(&t, lk("k"), Shared, NextKey, LONG, Implicit::Record);
            assert_eq!(locked.unwrap(), Locked::Granted);
            let r = t.try_insert_version(&txn, b"k", b"new").unwrap();
            assert_eq!(r, TryInsert::Exists(b"k".to_vec()));
            assert_eq!(latches_held(), 0);
            let got = t.latest(b"k").unwrap().unwrap();
            assert!(got.deleted);
            assert_eq!(got.row, b"old");
            txn.commit().unwrap();
        }

        #[test]
        fn try_insert_version_over_delete_marked_with_x_lock() {
            for kind in [RecordOnly, NextKey] {
                let (_d, pool, mut t) = setup(44, &["k"]);
                let del = pool.begin();
                assert!(t.delete_mark(&del, b"k").unwrap());
                del.commit().unwrap();
                let txn = pool.begin();
                let locked = txn.lock(&t, lk("k"), Exclusive, kind, LONG, Implicit::Record);
                assert_eq!(locked.unwrap(), Locked::Granted);
                let before = pool.lock_count();
                let r = t.try_insert_version(&txn, b"k", b"new").unwrap();
                assert_eq!(r, TryInsert::Inserted, "{kind:?}");
                let got = t.latest(b"k").unwrap().unwrap();
                assert_eq!((got.trx, got.deleted), (txn.id().unwrap(), false));
                assert_eq!(got.row, b"new");
                // The key already existed: no gap inheritance.
                assert_eq!(pool.lock_count(), before);
                // Undone back to the delete-marked version.
                txn.rollback().unwrap();
                let got = t.latest(b"k").unwrap().unwrap();
                assert!(got.deleted);
                assert_eq!(got.row, b"old");
            }
            // A record this transaction delete-marked itself is locked by
            // it (implicitly): it may write over it.
            let (_d, pool, mut t) = setup(45, &["k"]);
            let txn = pool.begin();
            assert!(t.delete_mark(&txn, b"k").unwrap());
            let r = t.try_insert_version(&txn, b"k", b"again").unwrap();
            assert_eq!(r, TryInsert::Inserted);
            assert_eq!(pool.lock_count(), 0);
            txn.commit().unwrap();
            assert_eq!(
                t.get_row(b"k", &ReadMode::Latest).unwrap(),
                Some(b"again".to_vec())
            );
        }

        #[test]
        fn gap_locked_by_other_owner() {
            let (_d, pool, mut t) = setup(46, &["a", "n"]);
            let a = pool.begin();
            let locked = a.lock(&t, lk("n"), Shared, GapOnly, LONG, Implicit::None);
            assert_eq!(locked.unwrap(), Locked::Granted);
            let b = pool.begin();
            let r = t.try_insert_version(&b, b"k", b"row").unwrap();
            assert_eq!(r, TryInsert::GapLocked(lk("n")));
            assert_eq!(t.latest(b"k").unwrap(), None, "nothing written");
            assert_eq!(latches_held(), 0);
            // A gap the lock does not cover.
            assert_eq!(
                t.try_insert_version(&b, b"0", b"r").unwrap(),
                TryInsert::Inserted
            );
            // A next-key lock's gap blocks too; on the supremum as well.
            let locked = a.lock(&t, LockKey::Supremum, Shared, NextKey, LONG, Implicit::None);
            assert_eq!(locked.unwrap(), Locked::Granted);
            let r = t.try_insert_version(&b, b"z", b"row").unwrap();
            assert_eq!(r, TryInsert::GapLocked(LockKey::Supremum));
            // A record-only lock blocks no insert.
            let locked = a.lock(&t, lk("a"), Exclusive, RecordOnly, LONG, Implicit::Record);
            assert_eq!(locked.unwrap(), Locked::Granted);
            assert_eq!(
                t.try_insert_version(&b, b"00", b"r").unwrap(),
                TryInsert::Inserted
            );
            a.commit().unwrap();
            assert_eq!(
                t.try_insert_version(&b, b"k", b"r").unwrap(),
                TryInsert::Inserted
            );
            assert_eq!(
                t.try_insert_version(&b, b"z", b"r").unwrap(),
                TryInsert::Inserted
            );
            b.commit().unwrap();
        }

        /// The engine's loop: `GapLocked(n)`, an insert-intention request on
        /// n that waits for the gap lock, then the retry inserts.
        #[test]
        fn own_insert_intention_lets_insert_through() {
            let (_d, pool, mut t) = setup(47, &["a", "n"]);
            let a = pool.begin();
            let locked = a.lock(&t, lk("n"), Shared, GapOnly, LONG, Implicit::None);
            assert_eq!(locked.unwrap(), Locked::Granted);
            let b = pool.begin();
            let r = t.try_insert_version(&b, b"k", b"row").unwrap();
            let TryInsert::GapLocked(n) = r else {
                panic!("{r:?}")
            };
            thread::scope(|s| {
                let w = s.spawn(|| b.lock(&t, n, Exclusive, InsertIntention, LONG, Implicit::None));
                wait_until(|| pool.lock_count() == 2); // A's gap + B's waiting II
                a.commit().unwrap();
                assert_eq!(w.join().unwrap().unwrap(), Locked::Granted);
            });
            assert_eq!(
                t.try_insert_version(&b, b"k", b"row").unwrap(),
                TryInsert::Inserted
            );
            b.commit().unwrap();
            assert_eq!(pool.lock_count(), 0);
            assert_eq!(
                t.get_row(b"k", &ReadMode::Latest).unwrap(),
                Some(b"row".to_vec())
            );
        }

        #[test]
        fn on_insert_copies_own_gap_locks() {
            let (_d, pool, mut t) = setup(48, &["a", "n"]);
            let a = pool.begin();
            let locked = a.lock(&t, lk("n"), Shared, NextKey, LONG, Implicit::Record);
            assert_eq!(locked.unwrap(), Locked::Granted);
            // Its own gap lock does not block its insert.
            assert_eq!(
                t.try_insert_version(&a, b"k", b"row").unwrap(),
                TryInsert::Inserted
            );
            // The new record got a gap-only copy: the gap before k is A's
            // as well, the gap (k, n) still is.
            assert_eq!(pool.lock_count(), 2);
            let b = pool.begin();
            assert_eq!(
                t.try_insert_version(&b, b"c", b"r").unwrap(),
                TryInsert::GapLocked(lk("k"))
            );
            assert_eq!(
                t.try_insert_version(&b, b"m", b"r").unwrap(),
                TryInsert::GapLocked(lk("n"))
            );
            // Only the gap: k itself is not locked explicitly.
            let locked = b.lock(
                &t,
                lk("k"),
                Shared,
                RecordOnly,
                LockWait::NoWait,
                Implicit::None,
            );
            assert_eq!(locked.unwrap(), Locked::Granted);
            a.commit().unwrap();
            assert_eq!(
                t.try_insert_version(&b, b"c", b"r").unwrap(),
                TryInsert::Inserted
            );
            b.commit().unwrap();
            assert_eq!(pool.lock_count(), 0);
        }

        /// An index on the row bytes' first two bytes: entries `v|pk`
        /// (prefix `v|`), valued by the clustered key.
        struct Unique {
            pool: Arc<BufferPool>,
            table: BTree,
            index: BTree,
        }

        impl Unique {
            fn new(seed: u64) -> (SimDisk, Unique) {
                let d = SimDisk::new(seed);
                let pool = sim_pool(&d, 64);
                let table = BTree::create(Arc::clone(&pool), None).unwrap();
                let index = BTree::create(Arc::clone(&pool), None).unwrap();
                (d, Unique { pool, table, index })
            }

            fn entry(v: &str, pk: &str) -> Vec<u8> {
                format!("{v}|{pk}").into_bytes()
            }

            /// Writes row `pk` with value `v` and its entry, by `txn`.
            fn put(&mut self, txn: &Txn, pk: &str, v: &str) {
                self.table
                    .put_version(txn, pk.as_bytes(), v.as_bytes())
                    .unwrap();
                self.index
                    .insert(Some(txn), &Self::entry(v, pk), pk.as_bytes())
                    .unwrap();
            }

            /// `try_insert_entry` of row `pk`'s entry for `v`, unique on `v`.
            fn try_unique(&mut self, txn: &Txn, pk: &str, v: &str) -> TryInsert {
                let live = |_: &[u8], latest: Option<&LatestVersion>| {
                    latest.is_some_and(|l| !l.deleted && l.row == v.as_bytes())
                };
                let check = UniqueCheck {
                    prefix_len: v.len() + 1,
                    clustered: &self.table,
                    live: &live,
                };
                let r = self
                    .index
                    .try_insert_entry(txn, &Self::entry(v, pk), pk.as_bytes(), Some(check))
                    .unwrap();
                assert_eq!(latches_held(), 0);
                r
            }
        }

        #[test]
        fn try_insert_entry_unique_finds_live_duplicate() {
            let (_d, mut u) = Unique::new(50);
            let t0 = u.pool.begin();
            u.put(&t0, "p1", "v1");
            u.put(&t0, "p3", "v2");
            t0.commit().unwrap();
            let txn = u.pool.begin();
            u.table.put_version(&txn, b"p2", b"v1").unwrap();
            assert_eq!(
                u.try_unique(&txn, "p2", "v1"),
                TryInsert::Exists(Unique::entry("v1", "p1"))
            );
            assert_eq!(u.index.get(&Unique::entry("v1", "p2")).unwrap(), None);
            // Another value has no duplicate.
            assert_eq!(u.try_unique(&txn, "p2", "v3"), TryInsert::Inserted);
            assert_eq!(
                u.index.get(&Unique::entry("v3", "p2")).unwrap(),
                Some(b"p2".to_vec())
            );
            // A duplicate this transaction wrote itself is still one.
            u.put(&txn, "p4", "v4");
            u.table.put_version(&txn, b"p5", b"v4").unwrap();
            assert_eq!(
                u.try_unique(&txn, "p5", "v4"),
                TryInsert::Exists(Unique::entry("v4", "p4"))
            );
            // Undone like `insert`.
            txn.rollback().unwrap();
            assert_eq!(u.index.get(&Unique::entry("v3", "p2")).unwrap(), None);
        }

        #[test]
        fn try_insert_entry_unique_ignores_stale_entry() {
            let (_d, mut u) = Unique::new(51);
            let t0 = u.pool.begin();
            u.put(&t0, "p1", "v1");
            u.put(&t0, "p2", "v1x");
            t0.commit().unwrap();
            // p1 now has v2: its entry v1|p1 is stale. p2 is deleted.
            let t1 = u.pool.begin();
            u.put(&t1, "p1", "v2");
            assert!(u.table.delete_mark(&t1, b"p2").unwrap());
            t1.commit().unwrap();
            let txn = u.pool.begin();
            u.table.put_version(&txn, b"p3", b"v1").unwrap();
            // With no duplicate, the gap check follows: v1|p3 goes before
            // v2|p1.
            let a = u.pool.begin();
            let next = LockKey::Key(Unique::entry("v2", "p1"));
            let locked = a.lock(
                &u.index,
                next.clone(),
                Shared,
                GapOnly,
                LONG,
                Implicit::None,
            );
            assert_eq!(locked.unwrap(), Locked::Granted);
            assert_eq!(u.try_unique(&txn, "p3", "v1"), TryInsert::GapLocked(next));
            a.commit().unwrap();
            assert_eq!(u.try_unique(&txn, "p3", "v1"), TryInsert::Inserted);
            u.table.put_version(&txn, b"p4", b"v1x").unwrap();
            assert_eq!(u.try_unique(&txn, "p4", "v1x"), TryInsert::Inserted);
            // The row's own entry, still there from an earlier version, is
            // no duplicate: p1 back to v2 rewrites v2|p1.
            u.table.put_version(&txn, b"p1", b"v2").unwrap();
            assert_eq!(u.try_unique(&txn, "p1", "v2"), TryInsert::Inserted);
            txn.commit().unwrap();
            assert_eq!(
                u.index.get(&Unique::entry("v1", "p3")).unwrap(),
                Some(b"p3".to_vec())
            );
            assert_eq!(
                u.index.get(&Unique::entry("v2", "p1")).unwrap(),
                Some(b"p1".to_vec())
            );
        }

        #[test]
        fn try_insert_entry_unique_conservative_on_active_writer() {
            let (_d, mut u) = Unique::new(52);
            let t0 = u.pool.begin();
            u.put(&t0, "p1", "v1");
            t0.commit().unwrap();
            // An active transaction moved p1 off v1: not live, but its
            // writer may still roll back.
            let t1 = u.pool.begin();
            u.put(&t1, "p1", "v2");
            let txn = u.pool.begin();
            u.table.put_version(&txn, b"p2", b"v1").unwrap();
            assert_eq!(
                u.try_unique(&txn, "p2", "v1"),
                TryInsert::Exists(Unique::entry("v1", "p1"))
            );
            t1.commit().unwrap();
            assert_eq!(u.try_unique(&txn, "p2", "v1"), TryInsert::Inserted);
            txn.commit().unwrap();
            // Its own pending change is not a reason to wait.
            let t2 = u.pool.begin();
            u.put(&t2, "p2", "v3");
            u.table.put_version(&t2, b"p9", b"v1").unwrap();
            assert_eq!(u.try_unique(&t2, "p9", "v1"), TryInsert::Inserted);
            t2.commit().unwrap();
        }

        #[test]
        fn try_insert_entry_non_unique_only_checks_gap() {
            let (_d, mut u) = Unique::new(53);
            let t0 = u.pool.begin();
            u.put(&t0, "p1", "v1");
            u.put(&t0, "p9", "v1");
            t0.commit().unwrap();
            let txn = u.pool.begin();
            u.table.put_version(&txn, b"p2", b"v1").unwrap();
            let e2 = Unique::entry("v1", "p2");
            let r = u.index.try_insert_entry(&txn, &e2, b"p2", None).unwrap();
            assert_eq!(r, TryInsert::Inserted, "a live v1 row is no duplicate");
            // Another owner's gap lock on the next entry blocks.
            let a = u.pool.begin();
            let e9 = LockKey::Key(Unique::entry("v1", "p9"));
            let locked = a.lock(&u.index, e9.clone(), Shared, GapOnly, LONG, Implicit::None);
            assert_eq!(locked.unwrap(), Locked::Granted);
            let e5 = Unique::entry("v1", "p5");
            let r = u.index.try_insert_entry(&txn, &e5, b"p5", None).unwrap();
            assert_eq!(r, TryInsert::GapLocked(e9.clone()));
            assert_eq!(u.index.get(&e5).unwrap(), None);
            assert_eq!(latches_held(), 0);
            a.commit().unwrap();
            let r = u.index.try_insert_entry(&txn, &e5, b"p5", None).unwrap();
            assert_eq!(r, TryInsert::Inserted);
            // An inserted entry inherits nothing here (no gap locks left).
            assert_eq!(u.pool.lock_count(), 0);
            txn.rollback().unwrap();
            assert_eq!(u.index.get(&e5).unwrap(), None);
            assert_eq!(u.index.get(&e2).unwrap(), None);
        }
    }

    /// Optimistic writes: tree latch shared, the leaf X-latched, a
    /// pessimistic restart under the exclusive latch when the change
    /// doesn't fit (see "Concurrency" in the module docs).
    mod optimistic {
        use std::collections::BTreeSet;
        use std::sync::atomic::AtomicBool;
        use std::sync::mpsc;
        use std::thread;

        use super::*;
        use crate::lock::{Implicit, LockKind, LockMode, LockWait, Locked, latches_held};
        use crate::test_util::{GUARD, assert_page_accounting, join_within};

        /// Taken by the heavy tests below (thousands of writes on 4 to 8
        /// threads), so they run one at a time and the test harness's
        /// other threads still get the CPU within their join guards.
        fn heavy() -> std::sync::MutexGuard<'static, ()> {
            static HEAVY: std::sync::Mutex<()> = std::sync::Mutex::new(());
            HEAVY
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
        }

        /// This thread's `(optimistic attempts, pessimistic restarts)`
        /// since the last call.
        fn runs() -> (usize, usize) {
            WRITE_RUNS.with(|c| c.replace((0, 0)))
        }

        fn k(i: u32) -> Vec<u8> {
            format!("k{i:08}").into_bytes()
        }

        /// `v` in an order fixed by `seed`. Threads that insert their keys
        /// in ascending order all crowd the same leaf, a convoy that
        /// crawls on a loaded machine; shuffled, they spread over the tree.
        fn shuffled(mut v: Vec<u32>, seed: u64) -> Vec<u32> {
            let mut rng = Lcg(seed);
            for i in (1..v.len()).rev() {
                v.swap(i, (rng.next() % (i as u64 + 1)) as usize);
            }
            v
        }

        fn num(key: &[u8]) -> u32 {
            std::str::from_utf8(&key[1..9]).unwrap().parse().unwrap()
        }

        /// Makes this thread's next optimistic write, once it holds its
        /// leaf X-latched, signal `held` and wait for `go`.
        fn pause_next_write(held: mpsc::Sender<()>, go: mpsc::Receiver<()>) {
            OPTIMISTIC_LEAF_HOOK.with(|h| {
                *h.borrow_mut() = Some(Box::new(move || {
                    held.send(()).unwrap();
                    go.recv_timeout(GUARD).expect("released");
                }));
            });
        }

        /// Makes this thread's next optimistic write run `f` while it holds
        /// its leaf X-latched.
        fn on_next_write(f: impl FnOnce() + 'static) {
            OPTIMISTIC_LEAF_HOOK.with(|h| *h.borrow_mut() = Some(Box::new(f)));
        }

        /// Every leaf, left to right, with its keys.
        fn leaves(t: &BTree) -> Vec<(PageId, Vec<Vec<u8>>)> {
            let mut out = Vec::new();
            let mut page = t.leaf_page(b"").unwrap();
            while page != PageId::HEADER {
                let g = t.pool.fetch_read(page).unwrap();
                let keys = (0..node::len(&g))
                    .map(|i| node::key_at(&g, i).to_vec())
                    .collect();
                out.push((page, keys));
                page = node::aux(&g);
            }
            out
        }

        /// While one insert holds its leaf X-latched (paused in the hook),
        /// another thread's insert into a different leaf of the same tree
        /// completes: both hold the tree latch shared only.
        #[test]
        fn optimistic_insert_takes_tree_latch_shared() {
            let d = SimDisk::new(100);
            let pool = sim_pool(&d, 256);
            let mut t = BTree::create(Arc::clone(&pool), None).unwrap();
            for i in 0..2000 {
                t.insert(None, &k(i * 2), &[7u8; 100]).unwrap();
            }
            let (a_key, b_key) = (k(1), k(3999));
            assert_ne!(t.leaf_page(&a_key).unwrap(), t.leaf_page(&b_key).unwrap());
            let meta = t.meta_page();
            let (held_tx, held_rx) = mpsc::channel();
            let (go_tx, go_rx) = mpsc::channel();
            let (p, key) = (Arc::clone(&pool), a_key.clone());
            let a = thread::spawn(move || {
                let mut t = BTree::open(p, meta).unwrap();
                runs();
                pause_next_write(held_tx, go_rx);
                t.insert(None, &key, b"a").unwrap();
                runs()
            });
            held_rx.recv_timeout(GUARD).expect("A holds its leaf");
            let (p, key) = (Arc::clone(&pool), b_key.clone());
            let b = thread::spawn(move || {
                let mut t = BTree::open(p, meta).unwrap();
                runs();
                t.insert(None, &key, b"b").unwrap();
                runs()
            });
            assert_eq!(join_within(b), (1, 0), "B finished, optimistically");
            assert_eq!(t.get(&b_key).unwrap(), Some(b"b".to_vec()));
            go_tx.send(()).unwrap();
            assert_eq!(join_within(a), (1, 0));
            assert_eq!(t.get(&a_key).unwrap(), Some(b"a".to_vec()));
            t.check_invariants().unwrap();
            assert_page_accounting(&pool, &[&t]);
        }

        /// The insert that splits the root leaf tries optimistically, finds
        /// no room, and restarts pessimistically once; every insert before
        /// it fits optimistically.
        #[test]
        fn full_leaf_falls_back_to_pessimistic() {
            let d = SimDisk::new(101);
            let pool = sim_pool(&d, 64);
            let mut t = BTree::create(Arc::clone(&pool), None).unwrap();
            runs();
            let mut n = 0;
            loop {
                t.insert(None, &k(n), &[1u8; 1000]).unwrap();
                let r = runs();
                n += 1;
                if root_kind(&t) == NodeKind::Internal {
                    assert_eq!(r, (1, 1), "the split: one attempt, one pessimistic run");
                    break;
                }
                assert_eq!(r, (1, 0), "insert {n} fits the root leaf");
                assert!(n < 100, "the root never split");
            }
            assert!(n > 2);
            for i in 0..n {
                assert_eq!(t.get(&k(i)).unwrap(), Some(vec![1u8; 1000]));
            }
            t.check_invariants().unwrap();
            assert_page_accounting(&pool, &[&t]);
        }

        /// One leaf emptied key by key: each delete that leaves it at or
        /// above the merge threshold (`UNDERFULL`) is optimistic and keeps
        /// the page; the first one that would leave it below restarts
        /// pessimistically, and that run merges the leaf away.
        #[test]
        fn optimistic_delete_stops_at_merge_threshold() {
            let d = SimDisk::new(107);
            let pool = sim_pool(&d, 64);
            let mut t = BTree::create(Arc::clone(&pool), None).unwrap();
            for i in 0..400 {
                t.insert(None, &k(i), &[3u8; 200]).unwrap();
            }
            let leaf = t.leaf_page(&k(200)).unwrap();
            let victims = leaves(&t).into_iter().find(|(p, _)| *p == leaf).unwrap().1;
            let pages = t.reachable_pages().unwrap();
            runs();
            for (n, key) in victims.iter().enumerate() {
                let (used, len) = {
                    let g = pool.fetch_read(leaf).unwrap();
                    (node::used_bytes(&g), node::len(&g))
                };
                let cell = node::leaf_cell_need(key.len(), 200);
                let stays = len > 1 && used - cell >= UNDERFULL;
                assert!(t.delete(None, key).unwrap().is_some());
                if stays {
                    assert_eq!(runs(), (1, 0), "delete {n}: optimistic");
                    assert_eq!(t.leaf_page(key).unwrap(), leaf);
                    continue;
                }
                assert_eq!(runs(), (1, 1), "delete {n}: below the threshold");
                assert_eq!(t.reachable_pages().unwrap(), pages - 1, "merged");
                assert!(n > 0, "the leaf started above the threshold");
                break;
            }
            t.check_invariants().unwrap();
            assert_page_accounting(&pool, &[&t]);
        }

        /// 4 threads delete random keys of a 20,000-key tree (each from its
        /// own residue class, within the first `HOT` keys, so most of their
        /// leaves fall below the merge threshold) while 2 insert new keys
        /// between them; both optimistic deletes and pessimistic restarts
        /// (merges) happen. The tree stays valid and holds exactly the
        /// model's keys.
        #[test]
        fn optimistic_delete_respects_merge_threshold() {
            let _heavy = heavy();
            const KEYS: u32 = 20_000;
            const HOT: u32 = 6000;
            let d = SimDisk::new(102);
            let pool = sim_pool(&d, 512);
            let mut t = BTree::create(Arc::clone(&pool), None).unwrap();
            let val = |i: u32| vec![(i % 251) as u8; 40 + (i as usize * 7) % 160];
            for i in 0..KEYS {
                t.insert(None, &k(i), &val(i)).unwrap();
            }
            let meta = t.meta_page();
            let deleters: Vec<_> = (0..4u32)
                .map(|n| {
                    let pool = Arc::clone(&pool);
                    thread::spawn(move || {
                        let mut t = BTree::open(pool, meta).unwrap();
                        runs();
                        let mut rng = Lcg(u64::from(n) + 7);
                        let mut gone = BTreeSet::new();
                        for _ in 0..2500 {
                            let i = (rng.next() % u64::from(HOT / 4)) as u32 * 4 + n;
                            let had = t.delete(None, &k(i)).unwrap();
                            assert_eq!(had.is_some(), gone.insert(k(i)), "key {i}");
                            if let Some(v) = had {
                                assert_eq!(v, val(i), "key {i}");
                            }
                        }
                        (gone, runs())
                    })
                })
                .collect();
            let inserters: Vec<_> = (0..2u32)
                .map(|n| {
                    let pool = Arc::clone(&pool);
                    thread::spawn(move || {
                        let mut t = BTree::open(pool, meta).unwrap();
                        runs();
                        let mut added = BTreeSet::new();
                        for j in shuffled((0..1000).collect(), u64::from(n) + 20) {
                            let i = (j * 2 + n) * 3;
                            let mut key = k(i);
                            key.push(b'+');
                            assert_eq!(t.insert(None, &key, &val(i)).unwrap(), None);
                            added.insert(key);
                        }
                        (added, runs())
                    })
                })
                .collect();
            let mut model: BTreeSet<Vec<u8>> = (0..KEYS).map(k).collect();
            let (mut tries, mut restarts) = (0, 0);
            for h in deleters {
                let (gone, (a, r)) = join_within(h);
                model.retain(|key| !gone.contains(key));
                tries += a;
                restarts += r;
            }
            for h in inserters {
                let (added, _) = join_within(h);
                model.extend(added);
            }
            assert!(
                restarts > 0 && tries > restarts,
                "both paths ran: {tries} attempts, {restarts} restarts"
            );
            t.check_invariants().unwrap();
            let want: Vec<Vec<u8>> = model.into_iter().collect();
            assert_eq!(keys(t.iter().unwrap()), want);
            assert_page_accounting(&pool, &[&t]);
        }

        /// Sets its flag when dropped, so a thread polling it stops even
        /// when the test fails (unwinds) before setting it.
        struct SetOnDrop(Arc<AtomicBool>);

        impl Drop for SetOnDrop {
            fn drop(&mut self) {
                self.0.store(true, Ordering::SeqCst);
            }
        }

        /// A scanner runs full scans while 4 threads insert the odd keys
        /// of the lower half between 5,000 preloaded even ones, splitting
        /// leaves, and 2 threads delete the preloaded odd keys of the upper
        /// half, whose large values leave their leaves underfull: those
        /// deletes restart pessimistically and merge. Every scan returns
        /// every even key exactly once, in order, and nothing out of order
        /// or twice.
        #[test]
        fn range_scan_during_concurrent_splits_sees_each_key_once() {
            let _heavy = heavy();
            const N: u32 = 10_000;
            let d = SimDisk::new(103);
            let pool = sim_pool(&d, 512);
            let mut t = BTree::create(Arc::clone(&pool), None).unwrap();
            for i in (0..N).step_by(2) {
                t.insert(None, &k(i), &[0u8; 16]).unwrap();
            }
            for i in (N / 2 + 1..N).step_by(2) {
                t.insert(None, &k(i), &[3u8; 400]).unwrap();
            }
            let meta = t.meta_page();
            let done = Arc::new(AtomicBool::new(false));
            // Stops the scanner however the test ends.
            let stop_scanner = SetOnDrop(Arc::clone(&done));
            let (p, stop) = (Arc::clone(&pool), Arc::clone(&done));
            let scanner = thread::spawn(move || {
                let t = BTree::open(p, meta).unwrap();
                let evens: Vec<u32> = (0..N).step_by(2).collect();
                let mut scans = 0;
                loop {
                    let last = stop.load(Ordering::SeqCst);
                    let got: Vec<u32> = keys(t.iter().unwrap()).iter().map(|k| num(k)).collect();
                    assert!(
                        got.windows(2).all(|w| w[0] < w[1]),
                        "scan {scans} ascending"
                    );
                    let seen: Vec<u32> = got.into_iter().filter(|i| i % 2 == 0).collect();
                    assert_eq!(seen, evens, "scan {scans}: every even key once");
                    scans += 1;
                    if last && scans >= 2 {
                        return scans;
                    }
                }
            });
            let inserters: Vec<_> = (0..4u32)
                .map(|n| {
                    let pool = Arc::clone(&pool);
                    thread::spawn(move || {
                        let mut t = BTree::open(pool, meta).unwrap();
                        runs();
                        let mine = (1..N / 2).step_by(2).filter(|i| (i / 2) % 4 == n);
                        for i in shuffled(mine.collect(), u64::from(n) + 30) {
                            t.insert(None, &k(i), &[1u8; 400]).unwrap();
                        }
                        runs().1
                    })
                })
                .collect();
            let deleters: Vec<_> = (0..2u32)
                .map(|n| {
                    let pool = Arc::clone(&pool);
                    thread::spawn(move || {
                        let mut t = BTree::open(pool, meta).unwrap();
                        runs();
                        let mine = (N / 2 + 1..N).step_by(2).filter(|i| (i / 2) % 2 == n);
                        for i in shuffled(mine.collect(), u64::from(n) + 50) {
                            assert!(t.delete(None, &k(i)).unwrap().is_some());
                        }
                        runs().1
                    })
                })
                .collect();
            let splits: usize = inserters.into_iter().map(join_within).sum();
            let merges: usize = deleters.into_iter().map(join_within).sum();
            assert!(splits > 0, "some inserts ran pessimistically (splits)");
            assert!(merges > 0, "some deletes ran pessimistically");
            // Nothing else here frees a page (no transaction, no undo).
            assert!(
                !crate::test_util::free_list(&pool).is_empty(),
                "merges freed pages"
            );
            drop(stop_scanner);
            assert!(join_within(scanner) >= 2);
            let all: Vec<u32> = keys(t.iter().unwrap()).iter().map(|k| num(k)).collect();
            let want: Vec<u32> = (0..N).filter(|i| i % 2 == 0 || *i < N / 2).collect();
            assert_eq!(all, want);
            t.check_invariants().unwrap();
            assert_page_accounting(&pool, &[&t]);
        }

        /// R2 as a check: `delete` on a tree that took a secondary-index
        /// entry trips a debug assertion.
        #[cfg(debug_assertions)]
        #[test]
        #[should_panic(expected = "BTree::delete on a secondary index")]
        fn delete_on_secondary_index_asserts() {
            let d = SimDisk::new(110);
            let pool = sim_pool(&d, 64);
            let mut ix = BTree::create(Arc::clone(&pool), None).unwrap();
            let txn = pool.begin();
            let r = ix.try_insert_entry(&txn, b"a1", b"1", None).unwrap();
            assert_eq!(r, TryInsert::Inserted);
            txn.commit().unwrap();
            let _ = ix.delete(None, b"a1");
        }

        /// The tree's height hint (`TreeLatch::height`).
        fn hint(t: &BTree) -> usize {
            t.latch.height.load(Ordering::Relaxed)
        }

        /// Pessimistic writes store the height they leave, root splits and
        /// collapses included; an optimistic write corrects a hint that is
        /// too low (the page at its depth is internal) or too high (a leaf
        /// is reached above it), without a restart, and leaves no latch
        /// held.
        #[test]
        fn height_hint_is_kept_and_corrected() {
            use crate::latch::page_latches;
            let d = SimDisk::new(109);
            let pool = sim_pool(&d, 256);
            let mut t = BTree::create(Arc::clone(&pool), None).unwrap();
            // Root splits: the hint follows each one.
            let mut i = 0;
            while height(&t) < 3 {
                t.insert(None, &k(i * 2), &[5u8; 900]).unwrap();
                i += 1;
                assert_eq!(hint(&t), height(&t) - 1, "after insert {i}");
            }
            let levels = height(&t) - 1;
            runs();
            for (n, wrong) in [(0, 0), (1, levels + 2), (2, HEIGHT_UNKNOWN)] {
                t.latch.height.store(wrong, Ordering::Relaxed);
                // A small upsert of an existing key: fits its leaf.
                let key = k(2 * n);
                assert!(t.insert(None, &key, b"small").unwrap().is_some());
                assert_eq!(runs(), (1, 0), "hint {wrong}: optimistic, no restart");
                assert_eq!(t.get(&key).unwrap().as_deref(), Some(&b"small"[..]));
                assert_eq!(hint(&t), levels, "hint {wrong} corrected");
                assert_eq!(latches_held(), 0);
                assert_eq!(page_latches().held, 0);
            }
            // Root collapses: the hint follows them down.
            for j in (0..i).rev() {
                t.delete(None, &k(j * 2)).unwrap();
                assert_eq!(hint(&t), height(&t) - 1, "after delete {j}");
            }
            assert_eq!(height(&t), 1, "collapsed to a root leaf");
            t.insert(None, b"x", b"y").unwrap();
            assert_eq!(hint(&t), 0, "a root leaf");
            t.check_invariants().unwrap();
            assert_page_accounting(&pool, &[&t]);
        }

        /// 8 threads insert 5,000 keys each into one tree, interleaved (and
        /// in shuffled order) so they share leaves and split them: all
        /// 40,000 are there.
        #[test]
        fn concurrent_inserts_same_tree_all_present() {
            let _heavy = heavy();
            const THREADS: u32 = 8;
            const EACH: u32 = 5000;
            let d = SimDisk::new(108);
            let pool = sim_pool(&d, 512);
            let t = BTree::create(Arc::clone(&pool), None).unwrap();
            let meta = t.meta_page();
            let handles: Vec<_> = (0..THREADS)
                .map(|n| {
                    let pool = Arc::clone(&pool);
                    thread::spawn(move || {
                        let mut t = BTree::open(pool, meta).unwrap();
                        runs();
                        for j in shuffled((0..EACH).collect(), u64::from(n) + 40) {
                            let i = j * THREADS + n;
                            assert_eq!(t.insert(None, &k(i), &[n as u8; 60]).unwrap(), None);
                        }
                        runs()
                    })
                })
                .collect();
            let (mut tries, mut restarts) = (0, 0);
            for h in handles {
                let (a, r) = join_within(h);
                tries += a;
                restarts += r;
            }
            assert_eq!(
                tries,
                (THREADS * EACH) as usize,
                "every insert tried optimistically"
            );
            assert!(restarts > 0, "some split");
            let mut i = 0;
            for r in t.iter().unwrap() {
                let (key, value) = r.unwrap();
                assert_eq!(key, k(i));
                assert_eq!(value, vec![(i % THREADS) as u8; 60], "key {i}");
                i += 1;
            }
            assert_eq!(i, THREADS * EACH);
            t.check_invariants().unwrap();
            assert_page_accounting(&pool, &[&t]);
        }

        /// A gap lock on the next key blocks an insert into the gap: found
        /// before anything is logged or latched if it is already there,
        /// and under the leaf's X latch if it arrives meanwhile. Either way
        /// the insert returns `GapLocked` holding no latch, and succeeds
        /// once the lock is gone.
        #[test]
        fn optimistic_insert_vs_gap_lock_same_leaf() {
            let d = SimDisk::new(104);
            let pool = sim_pool(&d, 64);
            let mut t = BTree::create(Arc::clone(&pool), None).unwrap();
            let t0 = pool.begin();
            t.put_version(&t0, b"a", b"old").unwrap();
            t.put_version(&t0, b"z", b"old").unwrap();
            t0.commit().unwrap();
            let z = LockKey::Key(b"z".to_vec());
            let (s, gap, nw) = (LockMode::Shared, LockKind::GapOnly, LockWait::NoWait);
            // 1. Already there.
            let t1 = pool.begin();
            let r = t1.lock(&t, z.clone(), s, gap, nw, Implicit::None);
            assert_eq!(r.unwrap(), Locked::Granted);
            let t2 = pool.begin();
            runs();
            let r = t.try_insert_version(&t2, b"m", b"row").unwrap();
            assert_eq!(r, TryInsert::GapLocked(z.clone()));
            assert_eq!(runs(), (0, 0), "found before the index mtr");
            assert_eq!(latches_held(), 0);
            assert!(!t2.has_writes(), "nothing logged");
            t1.commit().unwrap();
            assert_eq!(
                t.try_insert_version(&t2, b"m", b"row").unwrap(),
                TryInsert::Inserted
            );
            t2.rollback().unwrap();
            // 2. Granted while the insert holds the leaf X-latched.
            let meta = t.meta_page();
            let (held_tx, held_rx) = mpsc::channel();
            let (go_tx, go_rx) = mpsc::channel();
            let (res_tx, res_rx) = mpsc::channel();
            let (retry_tx, retry_rx) = mpsc::channel::<()>();
            let p = Arc::clone(&pool);
            let ins = thread::spawn(move || {
                let mut t = BTree::open(Arc::clone(&p), meta).unwrap();
                let t2 = p.begin();
                runs();
                pause_next_write(held_tx, go_rx);
                let first = t.try_insert_version(&t2, b"m", b"row").unwrap();
                res_tx.send((first, runs(), latches_held())).unwrap();
                retry_rx.recv_timeout(GUARD).expect("retry");
                let second = t.try_insert_version(&t2, b"m", b"row").unwrap();
                t2.commit().unwrap();
                second
            });
            held_rx
                .recv_timeout(GUARD)
                .expect("the insert holds its leaf");
            let t3 = pool.begin();
            let r = t3.lock(&t, z.clone(), s, gap, nw, Implicit::None);
            assert_eq!(r.unwrap(), Locked::Granted);
            go_tx.send(()).unwrap();
            let (first, r, latches) = res_rx.recv_timeout(GUARD).unwrap();
            assert_eq!(first, TryInsert::GapLocked(z.clone()));
            assert_eq!(r, (1, 0), "seen under the leaf latch, not by a restart");
            assert_eq!(latches, 0);
            assert_eq!(t.get(b"m").unwrap(), None);
            t3.commit().unwrap();
            retry_tx.send(()).unwrap();
            assert_eq!(join_within(ins), TryInsert::Inserted);
            assert_eq!(
                t.get_row(b"m", &ReadMode::Latest).unwrap(),
                Some(b"row".to_vec())
            );
            assert_eq!(pool.lock_count(), 0);
            t.check_invariants().unwrap();
        }

        /// One thread writes row r in transaction after transaction (some
        /// rolled back) while another keeps converting r's implicit lock
        /// and requesting it: each conversion reads the writer under the
        /// leaf latch that the write needs X, so no lock is ever made for
        /// a writer that has already released, and none is left at the end.
        #[test]
        fn implicit_conversion_races_optimistic_update() {
            let d = SimDisk::new(105);
            let pool = sim_pool(&d, 128);
            let mut t = BTree::create(Arc::clone(&pool), None).unwrap();
            let t0 = pool.begin();
            t.put_version(&t0, b"r", b"v").unwrap();
            t0.commit().unwrap();
            let meta = t.meta_page();
            let stop = Arc::new(AtomicBool::new(false));
            let (p, done) = (Arc::clone(&pool), Arc::clone(&stop));
            let writer = thread::spawn(move || {
                let mut t = BTree::open(Arc::clone(&p), meta).unwrap();
                for i in 0..300 {
                    let txn = p.begin();
                    t.put_version(&txn, b"r", format!("v{i}").as_bytes())
                        .unwrap();
                    if i % 3 == 0 {
                        txn.rollback().unwrap();
                    } else {
                        txn.commit().unwrap();
                    }
                }
                done.store(true, Ordering::SeqCst);
            });
            let (p, done) = (Arc::clone(&pool), Arc::clone(&stop));
            let locker = thread::spawn(move || {
                let t = BTree::open(Arc::clone(&p), meta).unwrap();
                let (x, ro) = (LockMode::Exclusive, LockKind::RecordOnly);
                let r = LockKey::Key(b"r".to_vec());
                let (mut granted, mut busy) = (0, 0);
                while !done.load(Ordering::SeqCst) || granted == 0 {
                    let tb = p.begin();
                    match tb.lock(&t, r.clone(), x, ro, LockWait::NoWait, Implicit::Record) {
                        Ok(Locked::Granted) => granted += 1,
                        Err(Error::LockNotAvailable) => busy += 1,
                        other => panic!("{other:?}"),
                    }
                    assert_eq!(latches_held(), 0);
                    tb.rollback().unwrap();
                }
                (granted, busy)
            });
            join_within(writer);
            let (granted, _busy) = join_within(locker);
            assert!(granted > 0);
            assert_eq!(pool.lock_count(), 0, "no orphan lock");
            assert_eq!(
                t.get_row(b"r", &ReadMode::Latest).unwrap(),
                Some(b"v299".to_vec())
            );
            t.check_invariants().unwrap();
        }

        /// A unique insert whose leaf could have an entry sharing the
        /// prefix to its left runs the duplicate check pessimistically,
        /// which finds that entry: when the leaf's first key shares the
        /// prefix, and when it is past the prefix but the leaf's range
        /// starts inside it (its prefix entries deleted). The duplicate is
        /// made live only once the insert holds its leaf (hook), so only
        /// the check made there or later can see it.
        #[test]
        fn unique_check_near_left_boundary_goes_pessimistic() {
            let d = SimDisk::new(106);
            let pool = sim_pool(&d, 128);
            let c = BTree::create(Arc::clone(&pool), None).unwrap();
            let mut ix = BTree::create(Arc::clone(&pool), None).unwrap();
            let pad = "x".repeat(900);
            for i in 0..300u32 {
                let entry = format!("k{i:05}{pad}");
                ix.insert(None, entry.as_bytes(), format!("c{i:05}").as_bytes())
                    .unwrap();
            }
            // Adjacent leaves whose boundary splits the keys sharing a
            // 5-byte prefix (k0012 covers k00120..k00129), the right one
            // keeping at least 6 other keys (above the merge threshold).
            const PREFIX: usize = 5;
            let all = leaves(&ix);
            let (left, right) = all
                .windows(2)
                .map(|w| (&w[0].1, &w[1]))
                .find(|(l, (_, r))| {
                    let (last, first) = (l.last().unwrap(), &r[0]);
                    let shared = r.iter().filter(|k| k[..PREFIX] == first[..PREFIX]).count();
                    last[..PREFIX] == first[..PREFIX] && r.len() >= shared + 6
                })
                .expect("a boundary inside a prefix");
            let dup = left.last().unwrap().clone();
            let (right_page, right_keys) = (right.0, right.1.clone());
            let prefix = right_keys[0][..PREFIX].to_vec();
            let target = ix.get(&dup).unwrap().unwrap();
            let live = Arc::new(AtomicBool::new(false));
            let flag = Arc::clone(&live);
            let live_fn = move |ck: &[u8], _: Option<&LatestVersion>| {
                flag.load(Ordering::SeqCst) && ck == target.as_slice()
            };
            let u = UniqueCheck {
                prefix_len: PREFIX,
                clustered: &c,
                live: &live_fn,
            };
            // Sorts right after the right leaf's first key: it goes there.
            let mut new_key = right_keys[0].clone();
            new_key.push(b'y');
            let txn = pool.begin();
            let arm = |live: &Arc<AtomicBool>| {
                live.store(false, Ordering::SeqCst);
                let flag = Arc::clone(live);
                on_next_write(move || flag.store(true, Ordering::SeqCst));
            };
            // 1. The leaf's first key shares the prefix.
            arm(&live);
            runs();
            let r = ix
                .try_insert_entry(&txn, &new_key, b"cnew", Some(u))
                .unwrap();
            assert_eq!(r, TryInsert::Exists(dup.clone()));
            assert_eq!(runs(), (1, 1), "restarted pessimistically");
            assert_eq!(ix.get(&new_key).unwrap(), None);
            // 2. The leaf's first key is past the prefix (redo-only
            // deletes, single-threaded: a test may delete from a tree it
            // treats as an index, once it lifts the R2 check).
            live.store(false, Ordering::SeqCst);
            #[cfg(debug_assertions)]
            ix.latch.secondary.store(false, Ordering::Relaxed);
            for key in right_keys.iter().filter(|k| k[..PREFIX] == prefix[..]) {
                assert!(ix.delete(None, key).unwrap().is_some());
                assert_eq!(runs(), (1, 0), "no merge");
            }
            assert_eq!(ix.leaf_page(&new_key).unwrap(), right_page);
            let first = leaves(&ix)
                .into_iter()
                .find(|(p, _)| *p == right_page)
                .unwrap()
                .1[0]
                .clone();
            assert!(first[..] > prefix[..] && !first.starts_with(&prefix));
            arm(&live);
            let r = ix
                .try_insert_entry(&txn, &new_key, b"cnew", Some(u))
                .unwrap();
            assert_eq!(r, TryInsert::Exists(dup.clone()));
            assert_eq!(runs(), (1, 1), "restarted pessimistically");
            txn.rollback().unwrap();
            assert_eq!(pool.lock_count(), 0);
            assert_eq!(latches_held(), 0);
            ix.check_invariants().unwrap();
            c.check_invariants().unwrap();
        }
    }
}
