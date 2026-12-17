//! Transactions: logical undo through the log, savepoints, and the queue of
//! trees to drop at commit.
//!
//! # The ambient transaction
//!
//! There is a single writer, so the pool holds at most one active
//! transaction (`TxnManager`). The B+tree asks the pool for it
//! (`undo_txn`): while one is active every `insert`, every `delete` that
//! removed a key, and `create` put an `Undo` record in their own mtr, so
//! the change and its undo information are atomic in the log. Without a
//! transaction the tree logs redo only (bootstrapping, storage tests).
//!
//! # The `prev` chain
//!
//! `begin` bumps the header's `next_txn_id` in an mtr whose transaction
//! record is `Begin { txn }`; the transaction's `last_lsn` starts at that
//! record's LSN. Every later record of the transaction (`Undo`, `Clr`,
//! `Commit`, `Abort`) carries `prev` = the `last_lsn` before it, and
//! `last_lsn` then becomes its own LSN (the group's first record, not its
//! `MtrEnd`).
//!
//! # The rollback walk (`undo_chain`)
//!
//! Starting at a transaction's last LSN, `cur`, and while `cur > stop`:
//!
//! - `Undo { prev, tree, op }`: apply the inverse of `op` as an ordinary
//!   B+tree operation that logs no `Undo` (undo logging is suppressed for
//!   it) but carries `Clr { prev: last, undo_next: prev }` as its
//!   transaction record, so the undo step and its CLR are one mtr. Then
//!   `cur = prev`. The inverses: `Put { old: None }` deletes the key,
//!   `Put { old: Some(v) }` and `Del { old: v }` put `v` back, and
//!   `CreateTree` queues the tree to be destroyed and logs its CLR in a
//!   page-less group (no undo step frees a tree's pages itself).
//! - `Clr { undo_next }`: already compensated; `cur = undo_next`.
//! - `Begin`: the start of the transaction; the walk ends.
//! - anything else, or a record of another transaction: `Corrupt`.
//!
//! So the walk ends at the first of: `cur <= stop`, or reaching `Begin`.
//! A full rollback (and recovery undoing a loser, given its last LSN) uses
//! `stop = 0` and ends at `Begin`; `rollback_to(sp)` uses `stop = sp.0`.
//! Because the first `Undo`'s `prev` is the `Begin` LSN, a savepoint taken
//! right after `begin` equals that LSN and stops the walk there as well.
//! Every step advances `last_lsn`, so a walk that fails partway can simply
//! be run again: the CLRs written so far make it skip the work already
//! undone.
//!
//! # Dropping trees
//!
//! `drop_tree_at_commit` queues a tree, tagged with the transaction's
//! `last_lsn`; `commit` destroys the queue once `Commit` is durable. A full
//! rollback discards the queue (the drops never happened), and
//! `rollback_to(sp)` discards the entries tagged after `sp`. A tree whose
//! `CreateTree` is undone is destroyed after the `Abort` (full rollback) or
//! the last `Clr` (partial rollback) is flushed. A crash in between leaks
//! the pages; they are unreachable, not corrupt.
//!
//! # Locking
//!
//! The `TxnManager` mutex is a leaf: nothing else is locked while it is
//! held, and it is never held across a B+tree or log call.

use std::sync::{Arc, MutexGuard, PoisonError};

use crate::btree::BTree;
use crate::buffer::BufferPool;
use crate::disk::{HDR_NEXT_TXN, read_u64};
use crate::error::{Error, Result};
use crate::mtr::Mtr;
use crate::page::PageId;
use crate::wal::{Lsn, Record, UndoOp};

/// A point inside the active transaction to roll back to: its last LSN when
/// the savepoint was taken.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Savepoint(pub(crate) Lsn);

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

struct Active {
    id: u64,
    last_lsn: Lsn,
    /// Trees to destroy at commit, each tagged with `last_lsn` when queued.
    drops: Vec<(Lsn, PageId)>,
}

/// The single active transaction, if any, and the flush policy.
#[derive(Default)]
pub(crate) struct TxnManager {
    active: Option<Active>,
    policy: FlushPolicy,
}

fn no_txn() -> Error {
    Error::Transaction("no transaction is active".to_string())
}

pub(crate) fn txn_of(rec: &Record) -> Option<u64> {
    match rec {
        Record::Begin { txn }
        | Record::Undo { txn, .. }
        | Record::Clr { txn, .. }
        | Record::Commit { txn, .. }
        | Record::Abort { txn, .. } => Some(*txn),
        _ => None,
    }
}

impl BufferPool {
    fn txn_state(&self) -> MutexGuard<'_, TxnManager> {
        self.txn.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Sets how `commit` makes its record durable (default `Sync`).
    pub fn set_flush_policy(&self, policy: FlushPolicy) {
        self.txn_state().policy = policy;
    }

    /// Whether a transaction is active.
    pub fn in_txn(&self) -> bool {
        self.txn_state().active.is_some()
    }

    /// Starts a transaction. Fails if one is already active.
    pub fn begin(&self) -> Result<()> {
        if self.in_txn() {
            return Err(Error::Transaction(
                "a transaction is already active".to_string(),
            ));
        }
        let mtr = self.mtr();
        let id = {
            let mut h = mtr.fetch_write(PageId::HEADER)?;
            let id = read_u64(&h[..], HDR_NEXT_TXN);
            h[HDR_NEXT_TXN..HDR_NEXT_TXN + 8].copy_from_slice(&(id + 1).to_le_bytes());
            id
        };
        mtr.set_txn_record(Record::Begin { txn: id });
        let (lsn, _) = mtr.commit_lsns()?;
        self.txn_state().active = Some(Active {
            id,
            last_lsn: lsn.expect("the Begin record was set"),
            drops: Vec::new(),
        });
        Ok(())
    }

    /// The active transaction's current position. Without a transaction it
    /// is `Savepoint(0)`, which `rollback_to` refuses anyway.
    pub fn savepoint(&self) -> Savepoint {
        Savepoint(self.txn_state().active.as_ref().map_or(0, |a| a.last_lsn))
    }

    /// Queues the tree with meta page `meta` to be destroyed once the active
    /// transaction commits. Its pages stay intact (and readable) until then;
    /// a rollback past this call cancels it. Call it after the undoable
    /// change that unlinks the tree (e.g. the catalog delete), so a
    /// savepoint taken before that change cancels the drop too. Without an
    /// active transaction the request is ignored.
    pub fn drop_tree_at_commit(&self, meta: PageId) {
        let mut st = self.txn_state();
        debug_assert!(
            st.active.is_some(),
            "drop_tree_at_commit outside a transaction"
        );
        if let Some(a) = st.active.as_mut()
            && !a.drops.iter().any(|&(_, m)| m == meta)
        {
            let tag = a.last_lsn;
            a.drops.push((tag, meta));
        }
    }

    /// Commits: logs `Commit` and makes it durable (per the flush policy),
    /// ends the transaction, then destroys the trees queued for dropping.
    /// The transaction is over once `Commit` is durable, so a failure while
    /// destroying trees leaks their pages but still reports the error.
    /// Finally, with no transaction active any more, it checkpoints if the
    /// log has grown past `StorageOptions::checkpoint_bytes`.
    pub fn commit(self: &Arc<Self>) -> Result<()> {
        let (id, last) = self.active_ids()?;
        let mtr = self.mtr();
        mtr.set_txn_record(Record::Commit {
            txn: id,
            prev: last,
        });
        let (_, end) = mtr.commit_lsns()?;
        self.make_durable(end + 1)?;
        let drops = self
            .txn_state()
            .active
            .take()
            .map(|a| a.drops)
            .unwrap_or_default();
        let destroyed = self.destroy_trees(drops.into_iter().map(|(_, m)| m));
        self.maybe_checkpoint()?;
        destroyed
    }

    /// Rolls the active transaction back entirely: undoes every change,
    /// logs `Abort` and flushes it, ends the transaction (cancelling its
    /// queued drops), then destroys the trees it created.
    pub fn rollback(self: &Arc<Self>) -> Result<()> {
        let (id, last) = self.active_ids()?;
        let mut created = Vec::new();
        let last = self.undo_chain(id, last, 0, &mut created)?;
        let mtr = self.mtr();
        mtr.set_txn_record(Record::Abort {
            txn: id,
            prev: last,
        });
        let (_, end) = mtr.commit_lsns()?;
        self.make_durable(end + 1)?;
        self.txn_state().active = None;
        self.destroy_trees(created)
    }

    /// Undoes the active transaction's changes made after `sp`, keeping the
    /// transaction open. Drops queued after `sp` are cancelled. The log is
    /// then flushed (per the flush policy) through the last `Clr` before the
    /// trees created after `sp` are destroyed. A savepoint at or past the
    /// transaction's last LSN undoes nothing.
    pub fn rollback_to(self: &Arc<Self>, sp: Savepoint) -> Result<()> {
        let (id, last) = self.active_ids()?;
        if sp.0 >= last {
            return Ok(());
        }
        let mut created = Vec::new();
        self.undo_chain(id, last, sp.0, &mut created)?;
        if let Some(a) = self.txn_state().active.as_mut() {
            a.drops.retain(|&(tag, _)| tag <= sp.0);
        }
        self.make_durable(self.wal().end_lsn())?;
        self.destroy_trees(created)
    }

    /// The active transaction's id and last LSN, for the B+tree's `Undo`
    /// records. `None` without a transaction: the tree then logs no undo.
    pub(crate) fn undo_txn(&self) -> Option<(u64, Lsn)> {
        self.txn_state().active.as_ref().map(|a| (a.id, a.last_lsn))
    }

    /// Commits `mtr` with `rec` (an `Undo` or `Clr`) as its transaction
    /// record, if any, and returns that record's LSN. If `rec` belongs to
    /// the active transaction, its `last_lsn` becomes that LSN.
    pub(crate) fn commit_logged(&self, mtr: Mtr<'_>, rec: Option<Record>) -> Result<Option<Lsn>> {
        let Some(rec) = rec else {
            mtr.commit()?;
            return Ok(None);
        };
        let txn = txn_of(&rec);
        mtr.set_txn_record(rec);
        let (lsn, _) = mtr.commit_lsns()?;
        let lsn = lsn.expect("a transaction record was set");
        if let Some(a) = self.txn_state().active.as_mut()
            && Some(a.id) == txn
        {
            a.last_lsn = lsn;
        }
        Ok(Some(lsn))
    }

    /// The rollback walk (see the module docs): undoes transaction `txn`
    /// backwards from `last` (its last LSN) while the current LSN is above
    /// `stop`, or until its `Begin`. Trees whose creation is undone are
    /// added to `created` (once each). Returns the transaction's new last
    /// LSN (its last `Clr`, or `last` if nothing was undone).
    pub(crate) fn undo_chain(
        self: &Arc<Self>,
        txn: u64,
        mut last: Lsn,
        stop: Lsn,
        created: &mut Vec<PageId>,
    ) -> Result<Lsn> {
        let mut cur = last;
        while cur > stop {
            let rec = self.wal().read_at(cur)?;
            if txn_of(&rec) != Some(txn) {
                return Err(Error::Corrupt(format!(
                    "lsn {cur} in the undo chain of transaction {txn} is not one of its records"
                )));
            }
            match rec {
                Record::Undo { prev, tree, op, .. } => {
                    let clr = Record::Clr {
                        txn,
                        prev: last,
                        undo_next: prev,
                    };
                    last = self.apply_inverse(tree, op, clr, created)?;
                    cur = prev;
                }
                Record::Clr { undo_next, .. } => cur = undo_next,
                Record::Begin { .. } => break,
                _ => {
                    return Err(Error::Corrupt(format!(
                        "lsn {cur} in the undo chain of transaction {txn} is past its end"
                    )));
                }
            }
        }
        Ok(last)
    }

    /// Applies the inverse of `op` on `tree` in one mtr carrying `clr`;
    /// returns the `Clr`'s LSN.
    fn apply_inverse(
        self: &Arc<Self>,
        tree: PageId,
        op: UndoOp,
        clr: Record,
        created: &mut Vec<PageId>,
    ) -> Result<Lsn> {
        let lsn = match op {
            UndoOp::CreateTree => {
                if !created.contains(&tree) {
                    created.push(tree);
                }
                self.commit_logged(self.mtr(), Some(clr))?
            }
            // Bookkeeping for purge: nothing to undo.
            UndoOp::LeftEntry { .. } => self.commit_logged(self.mtr(), Some(clr))?,
            UndoOp::Put { key, old: None } | UndoOp::Version { key, old: None } => {
                BTree::open(Arc::clone(self), tree)?
                    .delete_logged(&key, Some(clr))?
                    .1
            }
            UndoOp::Put {
                key,
                old: Some(old),
            }
            | UndoOp::Version {
                key,
                old: Some(old),
            }
            | UndoOp::Del { key, old } => {
                BTree::open(Arc::clone(self), tree)?
                    .insert_logged(&key, &old, Some(clr))?
                    .1
            }
        };
        Ok(lsn.expect("the Clr was set"))
    }

    fn active_ids(&self) -> Result<(u64, Lsn)> {
        self.undo_txn().ok_or_else(no_txn)
    }

    /// Makes the log last through `lsn` per the flush policy.
    fn make_durable(&self, lsn: Lsn) -> Result<()> {
        let policy = self.txn_state().policy;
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

    /// Testing aid: forgets the active transaction without ending it, as a
    /// crash would; returns its id and last LSN.
    #[cfg(test)]
    pub(crate) fn abandon_txn(&self) -> Option<(u64, Lsn)> {
        self.txn_state().active.take().map(|a| (a.id, a.last_lsn))
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use crate::btree::BTree;
    use crate::buffer::BufferPool;
    use crate::io::SimDisk;
    use crate::page::PageId;
    use crate::test_util::sim_pool;
    use crate::txn::{FlushPolicy, Savepoint};
    use crate::wal::{Lsn, Record, UndoOp};

    fn setup(seed: u64) -> (SimDisk, Arc<BufferPool>) {
        let disk = SimDisk::new(seed);
        let pool = sim_pool(&disk, 32);
        (disk, pool)
    }

    fn contents(t: &BTree) -> Vec<(Vec<u8>, Vec<u8>)> {
        t.iter().unwrap().map(|r| r.unwrap()).collect()
    }

    fn kv(k: &str, v: &str) -> (Vec<u8>, Vec<u8>) {
        (k.as_bytes().to_vec(), v.as_bytes().to_vec())
    }

    /// Every record in the log from `from` on, after flushing it.
    fn log_from(pool: &BufferPool, from: Lsn) -> Vec<(Lsn, Record)> {
        let wal = pool.wal();
        wal.flush_to(wal.end_lsn()).unwrap();
        wal.scan()
            .unwrap()
            .into_iter()
            .filter(|(l, _)| *l >= from)
            .collect()
    }

    fn is_txn_record(r: &Record) -> bool {
        !matches!(
            r,
            Record::PageDiff { .. } | Record::PageImage { .. } | Record::MtrEnd
        )
    }

    fn value(i: u32, len: usize) -> Vec<u8> {
        let mut v = format!("{i:08}").into_bytes();
        v.resize(len, b'a' + (i % 26) as u8);
        v
    }

    #[test]
    fn commit_keeps_changes() {
        let (_disk, pool) = setup(1);
        let mut t = BTree::create(Arc::clone(&pool)).unwrap();
        t.insert(b"a", b"0").unwrap();
        assert!(!pool.in_txn());
        pool.begin().unwrap();
        assert!(pool.in_txn());
        assert!(pool.begin().is_err(), "a second begin is refused");
        t.insert(b"a", b"1").unwrap();
        t.insert(b"b", b"2").unwrap();
        pool.commit().unwrap();
        assert!(!pool.in_txn());
        assert_eq!(contents(&t), vec![kv("a", "1"), kv("b", "2")]);
        // The commit record is durable without any further flush.
        let wal = pool.wal();
        let durable = wal.durable_lsn();
        let commit = wal
            .scan()
            .unwrap()
            .into_iter()
            .find(|(_, r)| matches!(r, Record::Commit { .. }))
            .expect("commit record in the file");
        assert!(commit.0 < durable);
        assert!(pool.commit().is_err(), "no transaction to commit");
        assert!(pool.rollback().is_err(), "no transaction to roll back");
    }

    #[test]
    fn rollback_undoes_insert_update_delete() {
        let (_disk, pool) = setup(2);
        let mut t = BTree::create(Arc::clone(&pool)).unwrap();
        t.insert(b"k1", b"v1").unwrap();
        t.insert(b"k2", b"v2").unwrap();
        let start = pool.wal().end_lsn();
        pool.begin().unwrap();
        t.insert(b"k3", b"v3").unwrap();
        t.insert(b"k1", b"changed").unwrap();
        assert_eq!(t.delete(b"k2").unwrap(), Some(b"v2".to_vec()));
        assert_eq!(t.delete(b"k9").unwrap(), None);
        t.insert(b"k3", b"v3b").unwrap();
        pool.rollback().unwrap();
        assert!(!pool.in_txn());
        assert_eq!(contents(&t), vec![kv("k1", "v1"), kv("k2", "v2")]);
        let recs: Vec<Record> = log_from(&pool, start)
            .into_iter()
            .map(|x| x.1)
            .filter(is_txn_record)
            .collect();
        let undos = recs
            .iter()
            .filter(|r| matches!(r, Record::Undo { .. }))
            .count();
        let clrs = recs
            .iter()
            .filter(|r| matches!(r, Record::Clr { .. }))
            .count();
        assert_eq!(undos, 4, "the missing-key delete logs nothing");
        assert_eq!(clrs, 4);
        assert!(matches!(recs.last(), Some(Record::Abort { .. })));
    }

    #[test]
    fn rollback_after_splits_and_merges() {
        let (_disk, pool) = setup(3);
        let mut t = BTree::create(Arc::clone(&pool)).unwrap();
        for i in 0..300u32 {
            t.insert(format!("p{i:05}").as_bytes(), &value(i, 100))
                .unwrap();
        }
        let before = contents(&t);
        pool.begin().unwrap();
        for i in 0..3000u32 {
            t.insert(format!("k{i:05}").as_bytes(), &value(i, 200))
                .unwrap();
        }
        for i in (0..3000u32).step_by(2) {
            assert!(t.delete(format!("k{i:05}").as_bytes()).unwrap().is_some());
        }
        for i in (0..300u32).step_by(2) {
            assert!(t.delete(format!("p{i:05}").as_bytes()).unwrap().is_some());
        }
        for i in (1..300u32).step_by(4) {
            t.insert(format!("p{i:05}").as_bytes(), &value(i + 7, 150))
                .unwrap();
        }
        t.check_invariants().unwrap();
        pool.rollback().unwrap();
        t.check_invariants().unwrap();
        assert_eq!(contents(&t), before);
    }

    #[test]
    fn rollback_to_savepoint_keeps_earlier_work() {
        let (_disk, pool) = setup(4);
        let mut t = BTree::create(Arc::clone(&pool)).unwrap();
        t.insert(b"a", b"0").unwrap();
        pool.begin().unwrap();
        let sp0 = pool.savepoint();
        pool.rollback_to(sp0).unwrap(); // nothing to undo
        t.insert(b"a", b"1").unwrap();
        t.insert(b"b", b"1").unwrap();
        let sp = pool.savepoint();
        t.insert(b"a", b"2").unwrap();
        t.insert(b"c", b"2").unwrap();
        t.delete(b"b").unwrap();
        pool.rollback_to(sp).unwrap();
        assert!(pool.in_txn());
        assert_eq!(contents(&t), vec![kv("a", "1"), kv("b", "1")]);
        // Rolling back to the same savepoint again is a no-op.
        pool.rollback_to(sp).unwrap();
        assert_eq!(contents(&t), vec![kv("a", "1"), kv("b", "1")]);
        t.insert(b"d", b"3").unwrap();
        pool.commit().unwrap();
        assert_eq!(contents(&t), vec![kv("a", "1"), kv("b", "1"), kv("d", "3")]);
    }

    #[test]
    fn full_rollback_after_partial_skips_compensated_work() {
        let (_disk, pool) = setup(5);
        let mut t = BTree::create(Arc::clone(&pool)).unwrap();
        t.insert(b"a", b"0").unwrap();
        pool.begin().unwrap();
        t.insert(b"a", b"1").unwrap();
        let sp = pool.savepoint();
        t.insert(b"a", b"2").unwrap();
        t.insert(b"b", b"2").unwrap();
        pool.rollback_to(sp).unwrap();
        t.insert(b"c", b"3").unwrap();
        let sp2 = pool.savepoint();
        t.delete(b"a").unwrap();
        pool.rollback_to(sp2).unwrap();
        pool.rollback().unwrap();
        assert_eq!(contents(&t), vec![kv("a", "0")]);
    }

    #[test]
    fn created_tree_rolled_back_is_freed() {
        let (_disk, pool) = setup(6);
        let fill = |t: &mut BTree| {
            for i in 0..400u32 {
                t.insert(format!("k{i:05}").as_bytes(), &value(i, 200))
                    .unwrap();
            }
        };
        pool.begin().unwrap();
        let mut t = BTree::create(Arc::clone(&pool)).unwrap();
        fill(&mut t);
        let grown = pool.page_count();
        assert!(grown > 10, "the tree spans many pages");
        let meta = t.meta_page();
        drop(t);
        pool.rollback().unwrap();
        assert_eq!(pool.page_count(), grown);
        pool.begin().unwrap();
        let mut t2 = BTree::create(Arc::clone(&pool)).unwrap();
        fill(&mut t2);
        pool.commit().unwrap();
        assert_eq!(
            pool.page_count(),
            grown,
            "the rolled-back pages were reused"
        );
        t2.check_invariants().unwrap();
        assert_eq!(contents(&t2).len(), 400);
        let _ = meta;
    }

    #[test]
    fn rollback_to_savepoint_frees_tree_created_after_it() {
        let (_disk, pool) = setup(7);
        let mut keep = BTree::create(Arc::clone(&pool)).unwrap();
        pool.begin().unwrap();
        keep.insert(b"x", b"1").unwrap();
        let sp = pool.savepoint();
        let mut t = BTree::create(Arc::clone(&pool)).unwrap();
        for i in 0..100u32 {
            t.insert(format!("k{i:05}").as_bytes(), &value(i, 200))
                .unwrap();
        }
        drop(t);
        let grown = pool.page_count();
        pool.rollback_to(sp).unwrap();
        let mut t2 = BTree::create(Arc::clone(&pool)).unwrap();
        for i in 0..100u32 {
            t2.insert(format!("k{i:05}").as_bytes(), &value(i, 200))
                .unwrap();
        }
        pool.commit().unwrap();
        assert_eq!(pool.page_count(), grown);
        assert_eq!(contents(&keep), vec![kv("x", "1")]);
    }

    #[test]
    fn drop_queue_runs_only_after_commit() {
        let (_disk, pool) = setup(8);
        let mut t = BTree::create(Arc::clone(&pool)).unwrap();
        for i in 0..200u32 {
            t.insert(format!("k{i:05}").as_bytes(), &value(i, 200))
                .unwrap();
        }
        let size = pool.page_count();
        pool.begin().unwrap();
        pool.drop_tree_at_commit(t.meta_page());
        assert_eq!(t.get(b"k00007").unwrap(), Some(value(7, 200)));
        assert_eq!(contents(&t).len(), 200, "still readable before commit");
        pool.commit().unwrap();
        drop(t);
        // Every page went back to the free list: a same-sized tree fits.
        let mut t2 = BTree::create(Arc::clone(&pool)).unwrap();
        for i in 0..200u32 {
            t2.insert(format!("k{i:05}").as_bytes(), &value(i, 200))
                .unwrap();
        }
        assert_eq!(pool.page_count(), size);
    }

    #[test]
    fn rolled_back_drop_keeps_tree() {
        let (_disk, pool) = setup(9);
        let mut t = BTree::create(Arc::clone(&pool)).unwrap();
        t.insert(b"a", b"1").unwrap();
        let size = pool.page_count();
        pool.begin().unwrap();
        pool.drop_tree_at_commit(t.meta_page());
        pool.rollback().unwrap();
        assert_eq!(contents(&t), vec![kv("a", "1")]);
        let sp_test = {
            pool.begin().unwrap();
            t.insert(b"b", b"2").unwrap();
            let sp = pool.savepoint();
            t.delete(b"a").unwrap();
            pool.drop_tree_at_commit(t.meta_page());
            sp
        };
        pool.rollback_to(sp_test).unwrap(); // cancels the drop too
        pool.commit().unwrap();
        assert_eq!(contents(&t), vec![kv("a", "1"), kv("b", "2")]);
        assert_eq!(pool.page_count(), size);
        t.check_invariants().unwrap();
    }

    #[test]
    fn undo_records_chain_through_prev() {
        let (_disk, pool) = setup(10);
        let start = pool.wal().end_lsn();
        pool.begin().unwrap();
        let mut t = BTree::create(Arc::clone(&pool)).unwrap();
        t.insert(b"a", b"1").unwrap();
        t.insert(b"b", b"2").unwrap();
        t.insert(b"a", b"3").unwrap();
        t.delete(b"b").unwrap();
        t.delete(b"zz").unwrap(); // missing: no record
        pool.commit().unwrap();
        let recs: Vec<(Lsn, Record)> = log_from(&pool, start)
            .into_iter()
            .filter(|(_, r)| is_txn_record(r))
            .collect();
        assert_eq!(recs.len(), 7, "{recs:?}");
        let Record::Begin { txn } = recs[0].1 else {
            panic!("first record is Begin: {:?}", recs[0]);
        };
        let ops: Vec<UndoOp> = recs[1..6]
            .iter()
            .enumerate()
            .map(|(i, (_, r))| match r {
                Record::Undo {
                    txn: t2,
                    prev,
                    tree,
                    op,
                } => {
                    assert_eq!(*t2, txn);
                    assert_eq!(*prev, recs[i].0, "prev is the previous record's LSN");
                    assert_eq!(*tree, t.meta_page());
                    op.clone()
                }
                other => panic!("expected Undo, got {other:?}"),
            })
            .collect();
        assert_eq!(
            ops,
            vec![
                UndoOp::CreateTree,
                UndoOp::Put {
                    key: b"a".to_vec(),
                    old: None
                },
                UndoOp::Put {
                    key: b"b".to_vec(),
                    old: None
                },
                UndoOp::Put {
                    key: b"a".to_vec(),
                    old: Some(b"1".to_vec())
                },
                UndoOp::Del {
                    key: b"b".to_vec(),
                    old: b"2".to_vec()
                },
            ]
        );
        assert_eq!(
            recs[6].1,
            Record::Commit {
                txn,
                prev: recs[5].0
            }
        );
        // The next transaction gets the next id.
        pool.begin().unwrap();
        pool.commit().unwrap();
        let next = log_from(&pool, start)
            .into_iter()
            .filter_map(|(_, r)| match r {
                Record::Begin { txn } => Some(txn),
                _ => None,
            })
            .collect::<Vec<_>>();
        assert_eq!(next, vec![txn, txn + 1]);
    }

    #[test]
    fn clrs_point_past_the_undone_record() {
        let (_disk, pool) = setup(11);
        let mut t = BTree::create(Arc::clone(&pool)).unwrap();
        let start = pool.wal().end_lsn();
        pool.begin().unwrap();
        t.insert(b"a", b"1").unwrap();
        t.insert(b"b", b"2").unwrap();
        pool.rollback().unwrap();
        let recs: Vec<(Lsn, Record)> = log_from(&pool, start)
            .into_iter()
            .filter(|(_, r)| is_txn_record(r))
            .collect();
        // Begin, Undo a, Undo b, Clr(b), Clr(a), Abort.
        assert_eq!(recs.len(), 6, "{recs:?}");
        let (begin, undo_a, undo_b) = (recs[0].0, recs[1].0, recs[2].0);
        match recs[3].1 {
            Record::Clr {
                prev, undo_next, ..
            } => {
                assert_eq!(prev, undo_b);
                assert_eq!(undo_next, undo_a);
            }
            ref r => panic!("{r:?}"),
        }
        match recs[4].1 {
            Record::Clr {
                prev, undo_next, ..
            } => {
                assert_eq!(prev, recs[3].0);
                assert_eq!(undo_next, begin);
            }
            ref r => panic!("{r:?}"),
        }
        assert!(matches!(recs[5].1, Record::Abort { prev, .. } if prev == recs[4].0));
        let _ = Savepoint(0);
    }

    #[test]
    fn no_sync_commit_writes_without_sync() {
        let (_disk, pool) = setup(12);
        let mut t = BTree::create(Arc::clone(&pool)).unwrap();
        pool.set_flush_policy(FlushPolicy::NoSync);
        let durable = pool.wal().durable_lsn();
        pool.begin().unwrap();
        t.insert(b"a", b"1").unwrap();
        pool.commit().unwrap();
        assert_eq!(pool.wal().durable_lsn(), durable, "no sync happened");
        let in_file = pool.wal().scan().unwrap();
        assert!(
            in_file
                .iter()
                .any(|(_, r)| matches!(r, Record::Commit { .. })),
            "the commit record was written to the file"
        );
        pool.set_flush_policy(FlushPolicy::Sync);
        pool.begin().unwrap();
        t.insert(b"b", b"1").unwrap();
        pool.commit().unwrap();
        assert!(pool.wal().durable_lsn() > durable);
    }

    #[test]
    fn read_at_reads_buffer_and_file() {
        let (_disk, pool) = setup(13);
        let wal = pool.wal();
        let recs = [Record::Begin { txn: 5 }, Record::Commit { txn: 5, prev: 3 }];
        let l = wal.append(&recs[..1]).unwrap();
        wal.flush_to(wal.end_lsn()).unwrap();
        let l2 = wal.append(&recs[1..]).unwrap();
        assert_eq!(wal.read_at(l[0]).unwrap(), recs[0]);
        assert_eq!(wal.read_at(l2[0]).unwrap(), recs[1]);
        assert!(wal.read_at(l2[0] + 1).is_err());
        assert!(wal.read_at(wal.end_lsn()).is_err());
        let _ = PageId(0);
    }
}
