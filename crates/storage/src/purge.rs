//! Purge: removes what no read view can need any more, working from the
//! head (oldest commit) of the history list.
//!
//! # When a log can go
//!
//! The head log, of transaction T, is purgeable once every live read view
//! sees T (`BufferPool::purgeable`): each of them then reads T's version
//! of anything T wrote, or a newer one, never an older one. Purge stops at
//! the first log that isn't purgeable yet.
//!
//! # A log's records, in append order
//!
//! - `Version { key }` whose tree's latest record of `key` is delete-marked
//!   and was written by T: the key is deleted physically. If the latest
//!   record is anyone else's (the key was re-inserted, or updated, later),
//!   or live, nothing is done.
//! - `LeftEntry { table, row_key, entry }` on the secondary index `tree`:
//!   the versions of `row_key` from the latest back to T's newest one
//!   (included) are every version a reader can still reach. If none of
//!   them (delete-marked ones included) has `entry` as its index entry
//!   (`IndexKeys::entry_key`), `entry` is deleted from `tree`. A row that
//!   is gone (purged) needs no entry.
//! - Anything else: nothing.
//!
//! The walk stops at T's version, so it never follows a roll pointer into
//! T's log or an older one (already freed). For the same reason the engine
//! must log a delete's `LeftEntry` records after its delete-mark: then the
//! row is already gone when they are purged. Logged before it, the entry
//! would be kept for the delete-marked version and leak (readers would
//! still skip it, as they skip any stale entry).
//!
//! # Steps and crashes
//!
//! Each physical delete is its own redo-only mtr, under the tree's
//! exclusive latch, taken per record so readers wait at most one B+tree
//! operation. Once it has committed, still under the latch, the removed
//! key's row locks move to the gap it leaves (`LockSys::on_remove`).
//! Then one mtr unlinks the log from the history list
//! (`undo::history_pop`), and only after that has committed are the log's
//! pages freed (`undo::free_log`). So:
//!
//! - a crash before the unlink leaves the log at the head: the next purge
//!   runs its records again, and each is idempotent (its check is made
//!   again against the current trees);
//! - a crash after the unlink leaks the log's pages not yet freed (they
//!   are unreachable, not corrupt); no history entry ever names a freed
//!   page.
//!
//! # Running alongside writers
//!
//! Writers, commits and rollbacks run while purge does; row locks keep
//! them apart:
//!
//! - Only one purge runs at a time (`BufferPool::purge_lock`): `purge`
//!   skips its round if another purge holds it, `purge_all` waits.
//! - Before it checks a `Version` or `LeftEntry` record, purge requests,
//!   for a lock owner of its own (a `Txn` made for that record, which
//!   never writes), an X record-only lock on the row's clustered record
//!   (the row key the record names), its implicit holder included,
//!   *without waiting*. If a writer has the row locked, explicitly or
//!   implicitly, purge stops the round there: the log stays at the head
//!   (records already handled are handled again next time, harmlessly),
//!   and the round returns the count so far. The owner is dropped after
//!   the record's step, on every path, releasing all it holds: the lock,
//!   or the gap lock it became if the step removed the record
//!   (`LockSys::on_remove`). No lock of purge's outlives a record.
//! - Purge's lock conflicts with every record lock (S or X, record-only
//!   or next-key) of another owner, so it never removes a record someone
//!   holds a record lock on, or waits for; only gap and insert-intention
//!   locks on it can be there, and they move to the next record.
//! - So no transaction can change a row while purge checks and acts on it:
//!   every write of an existing row (delete-mark, new version, an insert
//!   over a delete-marked record) needs that X lock. An insert of a key
//!   that is absent takes none on the key itself (only an
//!   insert-intention lock on the next one), so a `LeftEntry` whose row is
//!   gone could see the row inserted again, with the same entry, between
//!   its check and its removal. The removal is therefore made under the
//!   table's shared latch and the index's exclusive one, after checking
//!   that the row's latest record is still the one checked; if not, the
//!   check is made again. (The engine writes a row's clustered record
//!   before its entries, so a re-inserted row is seen there first.) The
//!   table's shared latch does not keep out an optimistic insert of the
//!   clustered record (`crate::btree`), which may land just after the
//!   check; but the row's entry is written after it, and needs the
//!   index's latch, which purge holds exclusively from the check until
//!   the removal: the entry is written again after it is removed.
//! - A `Version` record's check and removal happen under one hold of the
//!   tree's exclusive latch.
//! - A head log whose transaction is still in `active` (its commit mtr
//!   done, `active` not yet left) is not purgeable (`purgeable`).

use std::ops::Bound;
use std::sync::{Arc, PoisonError, TryLockError};

use crate::btree::BTree;
use crate::buffer::BufferPool;
use crate::error::{Error, Result};
use crate::lock::{Implicit, LockKey, LockKind, LockMode, LockWait};
use crate::mvcc::{decode_version, versions_from};
use crate::page::PageId;
use crate::undo::{self, UndoLog, UndoOp, UndoRec};

/// The engine's knowledge of secondary indexes, for purge.
pub trait IndexKeys {
    /// The entry (key) a row version would have in the secondary index
    /// whose meta page is `index`: `row` is the row bytes (no version
    /// header) and `row_key` its clustered key.
    fn entry_key(&mut self, index: PageId, row: &[u8], row_key: &[u8]) -> Result<Vec<u8>>;
}

#[cfg(test)]
thread_local! {
    /// Test hook: with `Some(n)`, purge fails (as if the process died
    /// there) just before its `n + 1`-th mtr, counting the history unlink
    /// and the freeing of a log as one each.
    pub(crate) static FAIL_BEFORE_MTR: std::cell::Cell<Option<u64>> =
        const { std::cell::Cell::new(None) };

    /// Test hook: run (once) by a `LeftEntry` step that found its entry
    /// unneeded, before it latches the trees to remove it.
    pub(crate) static BEFORE_ENTRY_REMOVAL: std::cell::RefCell<Option<Box<dyn FnOnce()>>> =
        const { std::cell::RefCell::new(None) };
}

/// Called before each of purge's mtrs (see `FAIL_BEFORE_MTR`).
fn before_mtr() -> Result<()> {
    #[cfg(test)]
    {
        let fail = FAIL_BEFORE_MTR.with(|c| match c.get() {
            Some(0) => true,
            Some(n) => {
                c.set(Some(n - 1));
                false
            }
            None => false,
        });
        if fail {
            return Err(Error::Io(std::io::Error::other("injected purge crash")));
        }
    }
    Ok(())
}

impl BufferPool {
    /// Purges at most `max_logs` logs from the head of the history list
    /// (see the module docs) and returns how many it purged: 0 if the
    /// history is empty, its head is still needed, or another purge is
    /// running (this one then does nothing). It stops early at a row a
    /// writer has locked. Writers may run alongside.
    pub fn purge(self: &Arc<Self>, max_logs: usize, keys: &mut dyn IndexKeys) -> Result<usize> {
        let _one = match self.purge_lock.try_lock() {
            Ok(g) => g,
            Err(TryLockError::Poisoned(p)) => p.into_inner(),
            Err(TryLockError::WouldBlock) => return Ok(0),
        };
        self.purge_logs(max_logs, keys)
    }

    /// Purges every log no live read view needs (all of them if none is
    /// open), waiting for a purge already running to finish first. It
    /// stops early, as `purge` does, at a row a writer has locked.
    pub fn purge_all(self: &Arc<Self>, keys: &mut dyn IndexKeys) -> Result<()> {
        let _one = self
            .purge_lock
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        self.purge_logs(usize::MAX, keys).map(|_| ())
    }

    /// `purge`'s round, under the purge mutex.
    fn purge_logs(self: &Arc<Self>, max_logs: usize, keys: &mut dyn IndexKeys) -> Result<usize> {
        let sys = self.trx_sys();
        let mut done = 0;
        while done < max_logs {
            let Some((trx, log)) = undo::history_head(self, sys)? else {
                break;
            };
            if !self.purgeable(trx) {
                break;
            }
            for rec in records(self, trx, log)? {
                if !purge_record(self, trx, rec, keys)? {
                    return Ok(done);
                }
            }
            before_mtr()?;
            let mtr = self.mtr();
            undo::history_pop(&mtr, sys)?;
            mtr.commit()?;
            // Unlinked by a committed mtr: freeing may now leak, never
            // leave a history entry naming a freed page.
            before_mtr()?;
            undo::free_log(self, log)?;
            done += 1;
        }
        Ok(done)
    }
}

/// The records of transaction `trx`'s committed `log`, in append order.
fn records(pool: &BufferPool, trx: u64, log: UndoLog) -> Result<Vec<UndoRec>> {
    let mut out = Vec::new();
    let mut ptr = log.last;
    while !ptr.is_none() {
        if out.len() as u64 >= log.count {
            return Err(Error::Corrupt(format!(
                "undo log at page {} holds more than its {} records",
                log.first.0, log.count
            )));
        }
        let rec = undo::read(pool, ptr)?;
        if rec.txn != trx {
            return Err(Error::Corrupt(format!(
                "undo log of transaction {trx} holds a record of transaction {}",
                rec.txn
            )));
        }
        ptr = rec.prev;
        out.push(rec);
    }
    if out.len() as u64 != log.count {
        return Err(Error::Corrupt(format!(
            "undo log at page {} has {} records, not {}",
            log.first.0,
            out.len(),
            log.count
        )));
    }
    out.reverse();
    Ok(out)
}

/// Does what one record of `trx`'s log calls for (see the module docs),
/// under purge's X lock on the row's clustered record. `Ok(false)`: a
/// writer has that row locked, so nothing was done and the round stops.
fn purge_record(
    pool: &Arc<BufferPool>,
    trx: u64,
    rec: UndoRec,
    keys: &mut dyn IndexKeys,
) -> Result<bool> {
    let (table, row_key) = match &rec.op {
        UndoOp::Version { key, .. } => (rec.tree, key),
        UndoOp::LeftEntry { table, row_key, .. } => (*table, row_key),
        UndoOp::Put { .. } | UndoOp::Del { .. } | UndoOp::CreateTree => return Ok(true),
    };
    let table = BTree::open(Arc::clone(pool), table)?;
    // Purge's lock owner for this record. It never writes; dropping it, on
    // every path out of here, releases all it holds.
    let owner = pool.begin();
    let locked = owner.lock(
        &table,
        LockKey::Key(row_key.clone()),
        LockMode::Exclusive,
        LockKind::RecordOnly,
        LockWait::NoWait,
        Implicit::Record,
    );
    match locked {
        Ok(_) => {}
        Err(Error::LockNotAvailable) => return Ok(false),
        Err(e) => return Err(e),
    }
    match &rec.op {
        UndoOp::Version { key, .. } => purge_version(pool, &table, trx, key)?,
        UndoOp::LeftEntry { row_key, entry, .. } => {
            purge_entry(pool, &table, rec.tree, trx, row_key, entry, keys)?;
        }
        UndoOp::Put { .. } | UndoOp::Del { .. } | UndoOp::CreateTree => {}
    }
    owner.commit()?;
    Ok(true)
}

/// A `Version` record: removes `key` from `tree` if its latest record is
/// still `trx`'s delete mark, checked and removed under one hold of the
/// tree's exclusive latch.
fn purge_version(pool: &BufferPool, tree: &BTree, trx: u64, key: &[u8]) -> Result<()> {
    let _x = tree.exclusive();
    let Some(latest) = tree.lookup(key)? else {
        return Ok(());
    };
    let v = decode_version(&latest)?;
    if v.deleted && v.trx == trx {
        remove(pool, tree, key)?;
    }
    Ok(())
}

/// A `LeftEntry` record: removes `entry` from the index `index` unless a
/// version of `row_key` (in `table`) a reader can still reach has it. The
/// removal is made under `table`'s shared latch and the index's exclusive
/// one, once the row's latest record is found unchanged since the check;
/// otherwise the check is made again (see the module docs).
fn purge_entry(
    pool: &Arc<BufferPool>,
    table: &BTree,
    index: PageId,
    trx: u64,
    row_key: &[u8],
    entry: &[u8],
    keys: &mut dyn IndexKeys,
) -> Result<()> {
    let index_tree = BTree::open(Arc::clone(pool), index)?;
    loop {
        let (latest, rows) = reachable_rows(pool, trx, table, row_key)?;
        for row in &rows {
            if keys.entry_key(index, row, row_key)? == entry {
                return Ok(());
            }
        }
        #[cfg(test)]
        if let Some(hook) = BEFORE_ENTRY_REMOVAL.with(|h| h.borrow_mut().take()) {
            hook();
        }
        // Clustered before secondary (see `crate::btree`).
        let _s = table.shared();
        let _x = index_tree.exclusive_secondary();
        if table.lookup(row_key)? == latest {
            return remove(pool, &index_tree, entry);
        }
    }
}

/// Physically deletes `key` from `tree` in its own mtr, then moves the
/// key's row locks to the gap it leaves (`LockSys::on_remove`). The caller
/// holds the tree's exclusive latch.
fn remove(pool: &BufferPool, tree: &BTree, key: &[u8]) -> Result<()> {
    // Read before the mtr latches the tree's pages (a pool read of them
    // would then wait for itself). Removing the key, merges included,
    // moves no other key, so the record after it is the same after.
    let next = tree.successor(Bound::Included(key))?;
    before_mtr()?;
    let mtr = pool.mtr();
    let removed = tree.delete_in(&mtr, key)?.is_some();
    mtr.commit()?;
    if removed {
        pool.locks.on_remove(tree.meta_page(), key, &next);
    }
    Ok(())
}

/// A row's latest record (`None`: the row is gone) and the row bytes of
/// the versions a reader can still reach (`reachable_rows`).
type Reachable = (Option<Vec<u8>>, Vec<Vec<u8>>);

/// The latest record of `row_key` in `table` (`None` if the row is gone),
/// and the row bytes of every version from it back to `trx`'s newest one
/// (included), delete-marked ones too. Read under the table's shared
/// latch, which is released before returning, so `IndexKeys` never runs
/// under a latch.
fn reachable_rows(pool: &BufferPool, trx: u64, table: &BTree, row_key: &[u8]) -> Result<Reachable> {
    let _s = table.shared();
    let Some(latest) = table.lookup(row_key)? else {
        return Ok((None, Vec::new()));
    };
    let mut rows = Vec::new();
    for v in versions_from(pool, &latest) {
        let (t, _, row) = v?;
        rows.push(row);
        if t == trx {
            break;
        }
    }
    Ok((Some(latest), rows))
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use super::*;
    use crate::btree::BTree;
    use crate::buffer::BufferPool;
    use crate::disk::{HDR_FREE_HEAD, read_u64};
    use crate::error::Result;
    use crate::io::SimDisk;
    use crate::mvcc::ReadMode;
    use crate::page::PageId;
    use crate::test_util::sim_pool;
    use crate::txn::Txn;

    /// The test's index: an entry is the row's first byte, then the row key.
    struct FirstByte;

    impl IndexKeys for FirstByte {
        fn entry_key(&mut self, _index: PageId, row: &[u8], row_key: &[u8]) -> Result<Vec<u8>> {
            let mut e = vec![row[0]];
            e.extend_from_slice(row_key);
            Ok(e)
        }
    }

    fn entry(row: &[u8], key: &[u8]) -> Vec<u8> {
        FirstByte.entry_key(PageId(0), row, key).unwrap()
    }

    /// A versioned table and one secondary index on it.
    struct Db {
        pool: Arc<BufferPool>,
        t: BTree,
        ix: BTree,
    }

    fn setup(disk: &SimDisk) -> Db {
        let pool = sim_pool(disk, 64);
        let t = BTree::create(Arc::clone(&pool), None).unwrap();
        let ix = BTree::create(Arc::clone(&pool), None).unwrap();
        Db { pool, t, ix }
    }

    /// Writes `row` as `key`'s new version (`None`: delete-marks it), by
    /// `txn`, keeping the index as the engine does: the new entry is
    /// inserted and the old one left in place, noted with `leave_entry`.
    fn write(db: &mut Db, txn: &Txn, key: &[u8], row: Option<&[u8]>) {
        // The latest record's row, delete-marked or not.
        let old =
            db.t.get(key)
                .unwrap()
                .map(|r| crate::mvcc::decode_version(&r).unwrap().row.to_vec());
        let (t, ix) = (db.t.meta_page(), db.ix.meta_page());
        match row {
            Some(row) => {
                db.t.put_version(txn, key, row).unwrap();
                let new = entry(row, key);
                if let Some(old) = old
                    && entry(&old, key) != new
                {
                    txn.leave_entry(ix, t, key, &entry(&old, key)).unwrap();
                }
                db.ix.insert(Some(txn), &new, b"").unwrap();
            }
            None => {
                if db.t.delete_mark(txn, key).unwrap() {
                    let old = old.expect("a delete-marked row existed");
                    txn.leave_entry(ix, t, key, &entry(&old, key)).unwrap();
                }
            }
        }
    }

    /// `write` in its own committed transaction.
    fn commit_write(db: &mut Db, key: &[u8], row: Option<&[u8]>) {
        let txn = db.pool.begin();
        write(db, &txn, key, row);
        txn.commit().unwrap();
    }

    fn snap(pool: &Arc<BufferPool>) -> ReadMode {
        ReadMode::Snapshot(pool.begin().snapshot(pool.read_view()))
    }

    fn entries(ix: &BTree) -> Vec<Vec<u8>> {
        ix.iter().unwrap().map(|r| r.unwrap().0).collect()
    }

    #[test]
    fn purge_waits_for_views() {
        let disk = SimDisk::new(1);
        let mut db = setup(&disk);
        commit_write(&mut db, b"k", Some(b"a1"));
        db.pool.purge_all(&mut FirstByte).unwrap();
        assert_eq!(db.pool.history_len().unwrap(), 0);
        let v = snap(&db.pool);
        commit_write(&mut db, b"k", None);
        assert_eq!(db.pool.history_len().unwrap(), 1);
        assert_eq!(db.pool.purge(10, &mut FirstByte).unwrap(), 0, "V needs it");
        assert_eq!(db.pool.history_len().unwrap(), 1);
        assert_eq!(db.t.get_row(b"k", &v).unwrap(), Some(b"a1".to_vec()));
        assert!(db.t.get(b"k").unwrap().is_some(), "still delete-marked");
        assert_eq!(entries(&db.ix), vec![entry(b"a1", b"k")]);
        drop(v);
        assert_eq!(db.pool.purge(10, &mut FirstByte).unwrap(), 1);
        assert_eq!(db.t.get(b"k").unwrap(), None, "physically gone");
        assert!(entries(&db.ix).is_empty(), "its entry too");
        assert_eq!(db.pool.history_len().unwrap(), 0);
        assert_eq!(
            db.pool.purge(10, &mut FirstByte).unwrap(),
            0,
            "nothing left"
        );
        db.t.check_invariants().unwrap();
        db.ix.check_invariants().unwrap();
    }

    #[test]
    fn left_entry_removed_only_when_unneeded() {
        let disk = SimDisk::new(2);
        let mut db = setup(&disk);
        commit_write(&mut db, b"k", Some(b"a"));
        commit_write(&mut db, b"k", Some(b"b"));
        commit_write(&mut db, b"k", Some(b"a"));
        assert_eq!(db.pool.history_len().unwrap(), 3);
        assert_eq!(entries(&db.ix), vec![entry(b"a", b"k"), entry(b"b", b"k")]);
        db.pool.purge_all(&mut FirstByte).unwrap();
        assert_eq!(db.pool.history_len().unwrap(), 0);
        assert_eq!(entries(&db.ix), vec![entry(b"a", b"k")]);
        assert_eq!(
            db.t.get_row(b"k", &ReadMode::Latest).unwrap(),
            Some(b"a".to_vec())
        );
    }

    #[test]
    fn left_entry_kept_for_newer_unpurged_version() {
        let disk = SimDisk::new(3);
        let mut db = setup(&disk);
        commit_write(&mut db, b"k", Some(b"a"));
        db.pool.purge_all(&mut FirstByte).unwrap();
        // T1: a -> b, leaving entry a.
        commit_write(&mut db, b"k", Some(b"b"));
        let v = snap(&db.pool);
        // T2: b -> a, leaving entry b; entry a is needed again.
        commit_write(&mut db, b"k", Some(b"a"));
        assert_eq!(db.pool.purge(10, &mut FirstByte).unwrap(), 1, "T1 only");
        assert_eq!(
            entries(&db.ix),
            vec![entry(b"a", b"k"), entry(b"b", b"k")],
            "a is T2's, b is V's"
        );
        assert_eq!(db.t.get_row(b"k", &v).unwrap(), Some(b"b".to_vec()));
        drop(v);
        assert_eq!(db.pool.purge(10, &mut FirstByte).unwrap(), 1);
        assert_eq!(entries(&db.ix), vec![entry(b"a", b"k")]);
    }

    /// Purge looks at every version a view can still reach, not only the
    /// latest: entry `a` is T3's left entry but T2's version, which V
    /// reads, still has it.
    #[test]
    fn left_entry_kept_for_intermediate_version() {
        let disk = SimDisk::new(6);
        let mut db = setup(&disk);
        commit_write(&mut db, b"k", Some(b"a"));
        db.pool.purge_all(&mut FirstByte).unwrap();
        // T1: a -> b, leaving entry a. T2: b -> a, leaving entry b.
        commit_write(&mut db, b"k", Some(b"b"));
        commit_write(&mut db, b"k", Some(b"a"));
        // V sees T2, not T3.
        let v = snap(&db.pool);
        // T3: a -> c, leaving entry a.
        commit_write(&mut db, b"k", Some(b"c"));
        assert_eq!(db.pool.purge(10, &mut FirstByte).unwrap(), 2, "T1 and T2");
        assert_eq!(db.pool.history_len().unwrap(), 1, "V needs T3's log");
        assert_eq!(
            entries(&db.ix),
            vec![entry(b"a", b"k"), entry(b"c", b"k")],
            "a is V's (T2's version), c the latest; b is gone"
        );
        // V finds the row through entry a: the entry's row key, read in V,
        // has the indexed byte a.
        let found: Vec<Vec<u8>> = entries(&db.ix)
            .into_iter()
            .filter(|e| e[0] == b'a')
            .filter_map(|e| db.t.get_row(&e[1..], &v).unwrap())
            .filter(|row| row[0] == b'a')
            .collect();
        assert_eq!(found, vec![b"a".to_vec()]);
        drop(v);
        db.pool.purge_all(&mut FirstByte).unwrap();
        assert_eq!(db.pool.history_len().unwrap(), 0);
        assert_eq!(entries(&db.ix), vec![entry(b"c", b"k")], "one per live row");
        db.ix.check_invariants().unwrap();
    }

    #[test]
    fn reinserted_key_not_removed() {
        let disk = SimDisk::new(4);
        let mut db = setup(&disk);
        commit_write(&mut db, b"k", Some(b"a"));
        db.pool.purge_all(&mut FirstByte).unwrap();
        commit_write(&mut db, b"k", None);
        // Inserted over the delete-marked record, leaving its entry.
        commit_write(&mut db, b"k", Some(b"b"));
        db.pool.purge_all(&mut FirstByte).unwrap();
        assert_eq!(db.pool.history_len().unwrap(), 0);
        assert_eq!(
            db.t.get_row(b"k", &ReadMode::Latest).unwrap(),
            Some(b"b".to_vec())
        );
        assert_eq!(entries(&db.ix), vec![entry(b"b", b"k")]);
        // The same, with the delete and the insert purged one by one.
        commit_write(&mut db, b"j", Some(b"c"));
        db.pool.purge_all(&mut FirstByte).unwrap();
        commit_write(&mut db, b"j", None);
        commit_write(&mut db, b"j", Some(b"c"));
        assert_eq!(db.pool.purge(1, &mut FirstByte).unwrap(), 1);
        assert_eq!(
            db.t.get_row(b"j", &ReadMode::Latest).unwrap(),
            Some(b"c".to_vec())
        );
        assert!(entries(&db.ix).contains(&entry(b"c", b"j")));
        db.pool.purge_all(&mut FirstByte).unwrap();
        assert_eq!(entries(&db.ix), vec![entry(b"b", b"k"), entry(b"c", b"j")]);
        db.t.check_invariants().unwrap();
    }

    /// Purge removing a delete-marked record moves its gap locks to the
    /// next record, and wakes a waiter on it, which, finding the record
    /// gone, returns granted. (A record lock of another owner on it, S or
    /// X, would stop purge instead: purge needs X on the record.)
    #[test]
    fn purge_removal_moves_gap_locks() {
        use std::time::{Duration, Instant};

        use crate::{Error, Implicit, LockKey, LockKind, LockMode, LockWait, Locked};
        let disk = SimDisk::new(7);
        let mut db = setup(&disk);
        commit_write(&mut db, b"k", Some(b"a"));
        commit_write(&mut db, b"m", Some(b"b"));
        commit_write(&mut db, b"k", None);
        let (t2, t3, t4) = (db.pool.begin(), db.pool.begin(), db.pool.begin());
        let k = || LockKey::Key(b"k".to_vec());
        let m = || LockKey::Key(b"m".to_vec());
        let (x, ii) = (LockMode::Exclusive, LockKind::InsertIntention);
        let r = t2.lock(
            &db.t,
            k(),
            LockMode::Shared,
            LockKind::GapOnly,
            LockWait::NoWait,
            Implicit::None,
        );
        assert_eq!(
            r.unwrap(),
            Locked::Granted,
            "a delete-marked record is lockable"
        );
        let (pool, t) = (&db.pool, &db.t);
        std::thread::scope(|s| {
            // An insert into the gap before k waits for T2's gap lock.
            let w = s.spawn(|| {
                let wait = LockWait::Wait(Duration::from_secs(2));
                t3.lock(t, k(), x, ii, wait, Implicit::None)
            });
            let deadline = Instant::now() + Duration::from_secs(2);
            while pool.lock_count() < 2 {
                assert!(Instant::now() < deadline, "T3 never queued");
                std::thread::sleep(Duration::from_millis(5));
            }
            pool.purge_all(&mut FirstByte).unwrap();
            assert_eq!(w.join().unwrap().unwrap(), Locked::Granted);
        });
        assert_eq!(db.t.get(b"k").unwrap(), None, "purged");
        // T2's S is a gap lock on m (T3's insert intention inherits
        // nothing, and purge's own lock is gone); nothing is on k.
        assert_eq!(db.pool.lock_count(), 1);
        let r = t4.lock(&db.t, m(), x, ii, LockWait::NoWait, Implicit::None);
        assert!(matches!(r, Err(Error::LockNotAvailable)), "{r:?}");
        let r = t4.lock(
            &db.t,
            m(),
            x,
            LockKind::RecordOnly,
            LockWait::NoWait,
            Implicit::None,
        );
        assert_eq!(r.unwrap(), Locked::Granted, "the record m is not locked");
        t2.commit().unwrap();
        t3.commit().unwrap();
        let r = t4.lock(&db.t, m(), x, ii, LockWait::NoWait, Implicit::None);
        assert_eq!(r.unwrap(), Locked::Granted);
        t4.commit().unwrap();
        assert_eq!(db.pool.lock_count(), 0);
    }

    fn x_record(txn: &Txn, t: &BTree, key: &[u8]) -> Result<crate::Locked> {
        use crate::{Implicit, LockKey, LockKind, LockMode, LockWait};
        txn.lock(
            t,
            LockKey::Key(key.to_vec()),
            LockMode::Exclusive,
            LockKind::RecordOnly,
            LockWait::NoWait,
            Implicit::Record,
        )
    }

    /// A writer holding a delete-marked row (explicitly, then implicitly)
    /// stops purge at that row's log, which stays at the head; once the
    /// writer has ended, purge removes the row. Purge keeps no lock of its
    /// own after a round, an early stop or an error.
    #[test]
    fn purge_skips_row_held_by_writer() {
        let disk = SimDisk::new(8);
        let mut db = setup(&disk);
        commit_write(&mut db, b"k", Some(b"a"));
        db.pool.purge_all(&mut FirstByte).unwrap();
        commit_write(&mut db, b"k", None);
        // An explicit X lock, as an insert about to write over the record
        // takes.
        let w = db.pool.begin();
        x_record(&w, &db.t, b"k").unwrap();
        assert_eq!(db.pool.purge(10, &mut FirstByte).unwrap(), 0);
        assert_eq!(db.pool.history_len().unwrap(), 1, "the log stays");
        assert!(db.t.get(b"k").unwrap().is_some(), "still delete-marked");
        assert_eq!(entries(&db.ix), vec![entry(b"a", b"k")]);
        assert_eq!(db.pool.lock_count(), 1, "only the writer's lock");
        db.pool.purge_all(&mut FirstByte).unwrap();
        assert_eq!(db.pool.history_len().unwrap(), 1, "purge_all stops too");
        w.commit().unwrap();
        assert_eq!(db.pool.purge(10, &mut FirstByte).unwrap(), 1);
        assert_eq!(db.t.get(b"k").unwrap(), None, "physically gone");
        assert!(entries(&db.ix).is_empty());
        assert_eq!(db.pool.lock_count(), 0);

        // An implicit lock: an active transaction wrote the row's latest
        // version. Purge converts it (the writer now holds an explicit X
        // lock) and stops.
        commit_write(&mut db, b"j", Some(b"b"));
        db.pool.purge_all(&mut FirstByte).unwrap();
        commit_write(&mut db, b"j", None);
        let w = db.pool.begin();
        write(&mut db, &w, b"j", Some(b"c"));
        assert_eq!(db.pool.lock_count(), 0, "implicit only");
        assert_eq!(db.pool.purge(10, &mut FirstByte).unwrap(), 0);
        assert_eq!(db.pool.history_len().unwrap(), 1);
        assert_eq!(db.pool.lock_count(), 1, "the writer's converted lock");
        w.commit().unwrap();
        db.pool.purge_all(&mut FirstByte).unwrap();
        assert_eq!(db.pool.history_len().unwrap(), 0);
        assert_eq!(entries(&db.ix), vec![entry(b"c", b"j")]);
        assert_eq!(db.pool.lock_count(), 0);

        // An error mid-round (a failed removal) leaves no lock behind.
        commit_write(&mut db, b"m", Some(b"d"));
        commit_write(&mut db, b"m", None);
        FAIL_BEFORE_MTR.with(|c| c.set(Some(1)));
        let r = db.pool.purge_all(&mut FirstByte);
        FAIL_BEFORE_MTR.with(|c| c.set(None));
        assert!(r.is_err());
        assert_eq!(db.pool.lock_count(), 0);
        db.pool.purge_all(&mut FirstByte).unwrap();
        assert_eq!(db.t.get(b"m").unwrap(), None);
        assert_eq!(db.pool.lock_count(), 0);
    }

    /// A round stops early at the first locked row: the logs before it are
    /// purged and counted, the locked row's log stays at the head, and the
    /// next round finishes once the writer has ended.
    #[test]
    fn purge_stops_early_at_locked_row() {
        let disk = SimDisk::new(10);
        let mut db = setup(&disk);
        commit_write(&mut db, b"a", Some(b"a"));
        commit_write(&mut db, b"b", Some(b"b"));
        db.pool.purge_all(&mut FirstByte).unwrap();
        // Two history logs: a's delete, then b's.
        commit_write(&mut db, b"a", None);
        commit_write(&mut db, b"b", None);
        assert_eq!(db.pool.history_len().unwrap(), 2);
        let w = db.pool.begin();
        x_record(&w, &db.t, b"b").unwrap();
        assert_eq!(db.pool.purge(10, &mut FirstByte).unwrap(), 1);
        assert_eq!(db.pool.history_len().unwrap(), 1, "b's log stays");
        assert_eq!(db.t.get(b"a").unwrap(), None, "a is gone");
        assert!(db.t.get(b"b").unwrap().is_some(), "b still delete-marked");
        assert_eq!(db.pool.lock_count(), 1, "only the writer's lock");
        w.commit().unwrap();
        assert_eq!(db.pool.purge(10, &mut FirstByte).unwrap(), 1);
        assert_eq!(db.pool.history_len().unwrap(), 0);
        assert_eq!(db.t.get(b"b").unwrap(), None);
        assert!(entries(&db.ix).is_empty());
        assert_eq!(db.pool.lock_count(), 0);
    }

    /// Only one purge runs at a time: `purge` skips while another holds
    /// the purge mutex, `purge_all` waits for it, and purges racing on
    /// threads purge each log exactly once.
    #[test]
    fn concurrent_purge_steps_dont_overlap() {
        use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
        use std::time::{Duration, Instant};

        let want = {
            let disk = SimDisk::new(9);
            let (pool, t, ix) = fifty_logs(&disk);
            pool.purge_all(&mut FirstByte).unwrap();
            state(&pool, t, ix)
        };
        let disk = SimDisk::new(9);
        let (pool, t, ix) = fifty_logs(&disk);
        let busy = pool.purge_lock.lock().unwrap();
        assert_eq!(pool.purge(10, &mut FirstByte).unwrap(), 0, "skipped");
        assert_eq!(undo::history_len(&pool, pool.trx_sys()).unwrap(), 50);
        let finished = AtomicBool::new(false);
        std::thread::scope(|s| {
            let all = s.spawn(|| {
                let r = pool.purge(1, &mut FirstByte);
                assert_eq!(r.unwrap(), 0, "skipped on another thread too");
                pool.purge_all(&mut FirstByte).unwrap();
                finished.store(true, Ordering::SeqCst);
            });
            std::thread::sleep(Duration::from_millis(100));
            assert!(!finished.load(Ordering::SeqCst), "purge_all waits");
            assert_eq!(undo::history_len(&pool, pool.trx_sys()).unwrap(), 50);
            drop(busy);
            all.join().unwrap();
        });
        assert_eq!(pool.history_len().unwrap(), 0);
        assert_eq!(state(&pool, t, ix), want);

        // Four threads purging one log at a time.
        let disk = SimDisk::new(9);
        let (pool, t, ix) = fifty_logs(&disk);
        let purged = AtomicUsize::new(0);
        let deadline = Instant::now() + Duration::from_secs(10);
        std::thread::scope(|s| {
            for _ in 0..4 {
                s.spawn(|| {
                    while pool.history_len().unwrap() > 0 {
                        assert!(Instant::now() < deadline, "purge never finishes");
                        let n = pool.purge(1, &mut FirstByte).unwrap();
                        purged.fetch_add(n, Ordering::SeqCst);
                    }
                });
            }
        });
        assert_eq!(purged.load(Ordering::SeqCst), 50);
        assert_eq!(state(&pool, t, ix), want);
        assert_eq!(pool.lock_count(), 0);
    }

    /// Commits on four threads link their logs after the history tail
    /// while purge pops and frees the logs at the head, on one pool, so the
    /// tail log a commit links after is often the very log purge is
    /// popping. Every log is purged once, nothing leaks, and the trees are
    /// intact.
    #[test]
    fn commits_race_purge_on_the_history_tail() {
        use std::sync::atomic::{AtomicBool, Ordering};
        const THREADS: usize = 4;
        const PER_THREAD: u32 = 150;
        let disk = SimDisk::new(95);
        let pool = sim_pool(&disk, 256);
        pool.set_flush_policy(crate::FlushPolicy::NoSync);
        let metas: Vec<PageId> = (0..THREADS)
            .map(|_| BTree::create(Arc::clone(&pool), None).unwrap().meta_page())
            .collect();
        let done = Arc::new(AtomicBool::new(false));
        let purged = {
            let writers: Vec<_> = metas
                .iter()
                .map(|&meta| {
                    let pool = Arc::clone(&pool);
                    std::thread::spawn(move || {
                        let mut t = BTree::open(Arc::clone(&pool), meta).unwrap();
                        for i in 0..PER_THREAD {
                            let txn = pool.begin();
                            let k = format!("k{:04}", i % 40).into_bytes();
                            if i % 3 == 2 {
                                t.delete_mark(&txn, &k).unwrap();
                            } else {
                                t.put_version(&txn, &k, &[i as u8; 50]).unwrap();
                            }
                            txn.commit().unwrap();
                        }
                    })
                })
                .collect();
            let purger = {
                let (pool, done) = (Arc::clone(&pool), Arc::clone(&done));
                std::thread::spawn(move || {
                    let mut n = 0;
                    while !done.load(Ordering::Acquire) {
                        n += pool.purge(2, &mut FirstByte).unwrap();
                    }
                    n
                })
            };
            // Bounded joins: a deadlock fails the test instead of hanging.
            for w in writers {
                crate::test_util::join_within(w);
            }
            done.store(true, Ordering::Release);
            crate::test_util::join_within(purger)
        };
        assert!(purged > 0, "purge ran alongside the commits");
        pool.purge_all(&mut FirstByte).unwrap();
        assert_eq!(pool.history_len().unwrap(), 0);
        let trees: Vec<BTree> = metas
            .iter()
            .map(|&m| BTree::open(Arc::clone(&pool), m).unwrap())
            .collect();
        for t in &trees {
            t.check_invariants().unwrap();
        }
        let refs: Vec<&BTree> = trees.iter().collect();
        crate::test_util::assert_page_accounting(&pool, &refs);
    }

    /// A page of a log being freed that someone still pins (here a reader;
    /// in practice a thread releasing it just after the unlink) makes the
    /// free batch roll back and try again, rather than fail and leak the
    /// log: once the pin goes, the log is freed.
    #[test]
    fn free_log_retries_a_pinned_page() {
        use std::sync::atomic::Ordering;
        let disk = SimDisk::new(96);
        let mut db = setup(&disk);
        commit_write(&mut db, b"k", Some(b"row"));
        let (_, log) = undo::history_head(&db.pool, db.pool.trx_sys())
            .unwrap()
            .unwrap();
        let held = crate::test_util::hold_pages(&db.pool, &[log.first]);
        let purger = {
            let pool = Arc::clone(&db.pool);
            std::thread::spawn(move || pool.purge_all(&mut FirstByte))
        };
        crate::test_util::wait_for(|| db.pool.free_retries.load(Ordering::SeqCst) > 0);
        drop(held);
        crate::test_util::join_within(purger).unwrap();
        assert_eq!(db.pool.history_len().unwrap(), 0);
        assert!(crate::test_util::free_list(&db.pool).contains(&log.first));
        crate::test_util::assert_page_accounting(&db.pool, &[&db.t, &db.ix]);
    }

    /// A row purged away and then inserted again, with the same index
    /// entry, between purge's check of a `LeftEntry` (the row is gone, so
    /// the entry is not needed) and its removal: the check is made again
    /// under the latches, and the live row keeps its entry. (Inserting a
    /// key that is absent takes no lock on the key itself, so purge's row
    /// lock doesn't keep the insert out.)
    #[test]
    fn left_entry_kept_for_row_reinserted_during_check() {
        let disk = SimDisk::new(10);
        let mut db = setup(&disk);
        commit_write(&mut db, b"k", Some(b"a"));
        db.pool.purge_all(&mut FirstByte).unwrap();
        commit_write(&mut db, b"k", None);
        let (pool, t, ix) = (Arc::clone(&db.pool), db.t.meta_page(), db.ix.meta_page());
        BEFORE_ENTRY_REMOVAL.with(|h| {
            *h.borrow_mut() = Some(Box::new(move || {
                let mut again = Db {
                    t: BTree::open(Arc::clone(&pool), t).unwrap(),
                    ix: BTree::open(Arc::clone(&pool), ix).unwrap(),
                    pool,
                };
                assert_eq!(again.t.get(b"k").unwrap(), None, "purged");
                commit_write(&mut again, b"k", Some(b"a"));
            }));
        });
        assert_eq!(db.pool.purge(1, &mut FirstByte).unwrap(), 1);
        assert!(
            BEFORE_ENTRY_REMOVAL.with(|h| h.borrow().is_none()),
            "the hook ran"
        );
        assert_eq!(
            db.t.get_row(b"k", &ReadMode::Latest).unwrap(),
            Some(b"a".to_vec())
        );
        assert_eq!(entries(&db.ix), vec![entry(b"a", b"k")], "entry kept");
        db.pool.purge_all(&mut FirstByte).unwrap();
        assert_eq!(entries(&db.ix), vec![entry(b"a", b"k")]);
        assert_eq!(db.pool.lock_count(), 0);
    }

    /// Power loss: the pool writes nothing more, then unsynced writes are
    /// partly lost.
    fn crash(disk: &SimDisk, pool: Arc<BufferPool>) {
        assert_eq!(Arc::strong_count(&pool), 1, "drop every tree first");
        disk.set_fail_after(Some(0));
        drop(pool);
        disk.set_fail_after(None);
        disk.crash();
    }

    type Kvs = Vec<(Vec<u8>, Vec<u8>)>;

    /// Fifty committed logs over ten keys (updates that change the indexed
    /// byte, deletes, re-inserts, one empty log); returns the trees' meta
    /// pages.
    fn fifty_logs(disk: &SimDisk) -> (Arc<BufferPool>, PageId, PageId) {
        let mut db = setup(disk);
        for i in 0..50u32 {
            let key = format!("k{}", i % 10).into_bytes();
            let txn = db.pool.begin();
            if i == 25 {
                // Written, then rolled back to its start: a count-0 log.
                let sp = txn.savepoint();
                write(&mut db, &txn, &key, Some(b"zz"));
                txn.rollback_to(sp).unwrap();
            } else if i >= 10 && i % 7 == 3 {
                write(&mut db, &txn, &key, None);
            } else {
                let row = [b'a' + (i % 3) as u8, i as u8];
                write(&mut db, &txn, &key, Some(&row));
            }
            txn.commit().unwrap();
        }
        assert_eq!(db.pool.history_len().unwrap(), 50);
        let Db { pool, t, ix } = db;
        (pool, t.meta_page(), ix.meta_page())
    }

    /// The table's raw records and the index's entries.
    fn state(pool: &Arc<BufferPool>, t: PageId, ix: PageId) -> (Kvs, Kvs) {
        let t = BTree::open(Arc::clone(pool), t).unwrap();
        let ix = BTree::open(Arc::clone(pool), ix).unwrap();
        t.check_invariants().unwrap();
        ix.check_invariants().unwrap();
        // No page was freed twice, and every page is used at most once:
        // free, a tree's, the header or the trx-sys page (leaks allowed).
        let mut free = std::collections::BTreeSet::new();
        let mut id = read_u64(&pool.fetch_read(PageId::HEADER).unwrap()[..], HDR_FREE_HEAD);
        while id != 0 {
            assert!(free.insert(id), "page {id} is on the free list twice");
            id = read_u64(&pool.fetch_read(PageId(id)).unwrap()[..], 0);
        }
        let used = t.reachable_pages().unwrap() + ix.reachable_pages().unwrap() + 2;
        assert!(free.len() as u64 + used <= pool.page_count());
        let all = |b: &BTree| -> Kvs { b.iter().unwrap().map(|r| r.unwrap()).collect() };
        (all(&t), all(&ix))
    }

    #[test]
    fn purge_crash_resumes() {
        let want = {
            let disk = SimDisk::new(5);
            let (pool, t, ix) = fifty_logs(&disk);
            pool.purge_all(&mut FirstByte).unwrap();
            assert_eq!(pool.history_len().unwrap(), 0);
            state(&pool, t, ix)
        };
        assert!(
            want.0.len() < 10 && !want.0.is_empty(),
            "some rows were purged"
        );
        let mut crashed = 0;
        for n in 0.. {
            assert!(n < 10_000, "purge never finishes");
            let disk = SimDisk::new(5);
            let (pool, t, ix) = fifty_logs(&disk);
            FAIL_BEFORE_MTR.with(|c| c.set(Some(n)));
            let r = pool.purge_all(&mut FirstByte);
            FAIL_BEFORE_MTR.with(|c| c.set(None));
            if r.is_ok() {
                assert_eq!(state(&pool, t, ix), want);
                break;
            }
            crashed += 1;
            // Every mtr purge committed survives; nothing after it.
            let wal = Arc::clone(pool.wal());
            wal.flush_to(wal.end_lsn()).unwrap();
            drop(wal);
            crash(&disk, pool);
            let pool = sim_pool(&disk, 64);
            pool.purge_all(&mut FirstByte).unwrap();
            assert_eq!(pool.history_len().unwrap(), 0, "crash before mtr {n}");
            assert_eq!(state(&pool, t, ix), want, "crash before mtr {n}");
        }
        assert!(crashed > 100, "a crash at each of purge's mtrs");
    }
}
