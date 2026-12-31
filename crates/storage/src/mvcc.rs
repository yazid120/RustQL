//! Multi-version concurrency control: versioned records, read views and the
//! visible-version walk.
//!
//! # Versioned records
//!
//! The value of a record in a versioned tree (a table's clustered index)
//! starts with a `VERSION_HDR`-byte header:
//!
//! | bytes  | field                                                    |
//! |--------|----------------------------------------------------------|
//! | 0..8   | `trx_id` (u64 LE): the transaction that wrote the version |
//! | 8..16  | `roll_ptr` (u64 LE): the undo record holding the previous |
//! |        | version (`RollPtr::NONE`: the row did not exist before)  |
//! | 16     | flags: bit 0 = delete-marked, no other bit may be set    |
//! | 17..   | the row bytes                                            |
//!
//! `BTree::put_version` writes a new version and `BTree::delete_mark` a
//! delete-marked copy of the latest one; their undo record is
//! `UndoOp::Version { old }`, `old` being the whole previous record, header
//! included, so the previous record's own `roll_ptr` continues the chain.
//! A delete-marked record keeps its row bytes (purge needs them to find
//! the row's secondary entries) and stays in the tree until purge.
//!
//! # Read views
//!
//! A `ReadView` (`BufferPool::read_view`) records which transactions had
//! committed when it was made: `low` (the smallest active id, or `high`),
//! `high` (the next id to be assigned) and the sorted active ids. A
//! `Snapshot` pairs it with the reading transaction's id cell, which is 0
//! until that transaction's first write, so its own later writes are
//! visible to its earlier view (`ReadView::sees`).
//!
//! # The visible version
//!
//! Starting from the latest record, `versions_from` follows each
//! version's roll pointer to its undo record and takes the `old` record
//! there; the first version the view sees is the one read (none if it is
//! delete-marked, or if the chain ends first).
//!
//! **The walk must run under the tree's shared latch.** A rollback step
//! changes the tree and removes the undo record in one mtr, under the
//! tree's exclusive latch. A reader that copied a record and released the
//! latch could follow its roll pointer into an undo record that has since
//! been popped (or overwritten by a later append) and read a wrong version
//! without any error. So `BTree::get_row` and each `RowIter` batch resolve
//! versions before dropping the latch, and roll pointers never leave the
//! storage crate.

use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use crate::buffer::BufferPool;
use crate::disk::read_u64;
use crate::error::{Error, Result};
use crate::page::PAGE_SIZE;
use crate::undo::{self, RollPtr, UndoOp};

/// Bytes of the version header in front of a versioned record's row.
pub(crate) const VERSION_HDR: usize = 17;

const FLAG_DELETED: u8 = 1;

/// Which transactions' changes a consistent read sees: those that had
/// committed when the view was made.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ReadView {
    /// The smallest id active when the view was made (`high` if none).
    pub low: u64,
    /// The next id to be assigned when the view was made.
    pub high: u64,
    /// The ids active when the view was made, sorted.
    pub active: Vec<u64>,
}

impl ReadView {
    /// Whether a version written by transaction `trx` is visible to this
    /// view, read by the transaction whose current id is `own` (0 = it has
    /// not written, so it owns nothing).
    pub fn sees(&self, trx: u64, own: u64) -> bool {
        trx == own && own != 0
            || trx < self.low
            || (trx < self.high && self.active.binary_search(&trx).is_err())
    }
}

/// A read view as seen by one transaction (see the module docs).
#[derive(Clone, Debug)]
pub struct Snapshot {
    pub view: Arc<ReadView>,
    /// The reading transaction's id cell (0 until its first write).
    pub(crate) own: Arc<AtomicU64>,
}

impl Snapshot {
    /// A snapshot of `view` for a reader with no transaction in this
    /// pool (a read from another database): it sees exactly what `view`
    /// sees, owning no writes.
    pub fn reader(view: Arc<ReadView>) -> Snapshot {
        Snapshot {
            view,
            own: Arc::new(AtomicU64::new(0)),
        }
    }
}

/// Which version of a versioned record a read returns.
#[derive(Clone, Debug)]
pub enum ReadMode {
    /// The newest record, skipped if delete-marked (a current read).
    Latest,
    /// The newest version the snapshot sees (a consistent read).
    Snapshot(Snapshot),
}

/// A decoded versioned record.
#[derive(Debug)]
pub(crate) struct Version<'a> {
    pub(crate) trx: u64,
    pub(crate) roll_ptr: RollPtr,
    pub(crate) deleted: bool,
    pub(crate) row: &'a [u8],
}

/// A versioned tree's latest record at a key, decoded: what a locking
/// read sees (`BTree::latest`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LatestVersion {
    /// The transaction that wrote it.
    pub trx: u64,
    /// Whether it is delete-marked.
    pub deleted: bool,
    /// The row bytes (a delete-marked record keeps them).
    pub row: Vec<u8>,
}

impl LatestVersion {
    /// Decodes the versioned record `rec`.
    pub(crate) fn decode(rec: &[u8]) -> Result<LatestVersion> {
        let v = decode_version(rec)?;
        Ok(LatestVersion {
            trx: v.trx,
            deleted: v.deleted,
            row: v.row.to_vec(),
        })
    }
}

/// A versioned record: the header, then `row`.
pub(crate) fn encode_version(trx: u64, roll_ptr: RollPtr, deleted: bool, row: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(VERSION_HDR + row.len());
    out.extend_from_slice(&trx.to_le_bytes());
    out.extend_from_slice(&roll_ptr.0.to_le_bytes());
    out.push(if deleted { FLAG_DELETED } else { 0 });
    out.extend_from_slice(row);
    out
}

/// Splits a versioned record into its header fields and row.
pub(crate) fn decode_version(rec: &[u8]) -> Result<Version<'_>> {
    if rec.len() < VERSION_HDR || rec[16] & !FLAG_DELETED != 0 {
        return Err(Error::Corrupt(
            "malformed versioned record header".to_string(),
        ));
    }
    Ok(Version {
        trx: read_u64(rec, 0),
        roll_ptr: RollPtr(read_u64(rec, 8)),
        deleted: rec[16] & FLAG_DELETED != 0,
        row: &rec[VERSION_HDR..],
    })
}

/// Walks the version chain of the latest record `latest`, newest first:
/// `(trx_id, deleted, row)` per version. Each step back reads one undo
/// record. Call it, and drain it, under the tree's shared (or exclusive)
/// latch: see the module docs. An error is yielded once, then it ends.
pub(crate) fn versions_from<'a>(
    pool: &'a BufferPool,
    latest: &[u8],
) -> impl Iterator<Item = Result<(u64, bool, Vec<u8>)>> + 'a {
    VersionIter {
        pool,
        next: Next::Record(latest.to_vec()),
        // A chain longer than the file has bytes loops.
        hops_left: pool.page_count().saturating_mul(PAGE_SIZE as u64),
    }
}

enum Next {
    /// A record to decode and yield.
    Record(Vec<u8>),
    /// The undo record holding the previous version, written by `trx`.
    Undo(RollPtr, u64),
    Done,
}

struct VersionIter<'a> {
    pool: &'a BufferPool,
    next: Next,
    hops_left: u64,
}

impl VersionIter<'_> {
    fn step(&mut self) -> Result<Option<(u64, bool, Vec<u8>)>> {
        let rec = match std::mem::replace(&mut self.next, Next::Done) {
            Next::Done => return Ok(None),
            Next::Record(r) => r,
            Next::Undo(ptr, trx) => {
                if self.hops_left == 0 {
                    return Err(Error::Corrupt("version chain loops".to_string()));
                }
                self.hops_left -= 1;
                let u = undo::read(self.pool, ptr)?;
                if u.txn != trx {
                    return Err(Error::Corrupt(format!(
                        "roll pointer of a version by transaction {trx} names an undo \
                         record of transaction {}",
                        u.txn
                    )));
                }
                match u.op {
                    UndoOp::Version { old: Some(old), .. } => old,
                    UndoOp::Version { old: None, .. } => return Ok(None),
                    _ => {
                        return Err(Error::Corrupt(format!(
                            "roll pointer {ptr:?} names a non-version undo record"
                        )));
                    }
                }
            }
        };
        let v = decode_version(&rec)?;
        if !v.roll_ptr.is_none() {
            self.next = Next::Undo(v.roll_ptr, v.trx);
        }
        Ok(Some((v.trx, v.deleted, v.row.to_vec())))
    }
}

impl Iterator for VersionIter<'_> {
    type Item = Result<(u64, bool, Vec<u8>)>;

    fn next(&mut self) -> Option<Self::Item> {
        self.step().transpose()
    }
}

/// The row bytes `mode` reads from the latest record `latest`: `None` if
/// the visible version is delete-marked or there is none. For a snapshot
/// this walks the chain: call it under the tree's latch.
pub(crate) fn visible(
    pool: &BufferPool,
    latest: &[u8],
    mode: &ReadMode,
) -> Result<Option<Vec<u8>>> {
    match mode {
        ReadMode::Latest => {
            let v = decode_version(latest)?;
            Ok((!v.deleted).then(|| v.row.to_vec()))
        }
        ReadMode::Snapshot(s) => {
            let own = s.own.load(Ordering::Acquire);
            for v in versions_from(pool, latest) {
                let (trx, deleted, row) = v?;
                if s.view.sees(trx, own) {
                    return Ok((!deleted).then_some(row));
                }
            }
            Ok(None)
        }
    }
}

#[cfg(test)]
mod tests {
    use std::ops::Bound;
    use std::sync::Arc;

    use super::*;
    use crate::btree::BTree;
    use crate::buffer::BufferPool;
    use crate::io::SimDisk;
    use crate::test_util::sim_pool;

    fn setup(seed: u64) -> (SimDisk, Arc<BufferPool>, BTree) {
        let disk = SimDisk::new(seed);
        let pool = sim_pool(&disk, 64);
        let t = BTree::create(Arc::clone(&pool), None).unwrap();
        (disk, pool, t)
    }

    /// Writes `key = row` in its own committed transaction.
    fn commit_put(pool: &Arc<BufferPool>, t: &mut BTree, key: &[u8], row: &[u8]) {
        let txn = pool.begin();
        t.put_version(&txn, key, row).unwrap();
        txn.commit().unwrap();
    }

    /// A snapshot for a reader that never writes.
    fn snap(pool: &Arc<BufferPool>) -> ReadMode {
        let reader = pool.begin();
        ReadMode::Snapshot(reader.snapshot(pool.read_view()))
    }

    fn row(t: &BTree, key: &[u8], mode: &ReadMode) -> Option<Vec<u8>> {
        t.get_row(key, mode).unwrap()
    }

    #[test]
    fn visibility_table() {
        /// (low, high, active, own, trx, expected)
        type Row = (u64, u64, &'static [u64], u64, u64, bool);
        let rows: &[Row] = &[
            // The view's own transaction, whatever the other rules say.
            (5, 10, &[5, 7], 7, 7, true),
            (5, 10, &[5, 7], 12, 12, true), // first write after the view
            (5, 10, &[5, 7], 12, 7, false), // own set, but another active txn
            // Own id 0 (no write yet) never matches trx 0.
            (0, 0, &[], 0, 0, false),
            (1, 1, &[], 0, 0, true), // trx 0 < low
            // Below low: committed before the view.
            (5, 10, &[5, 7], 0, 4, true),
            // Between low and high: visible unless active.
            (5, 10, &[5, 7], 0, 5, false),
            (5, 10, &[5, 7], 0, 6, true),
            (5, 10, &[5, 7], 0, 7, false),
            (5, 10, &[5, 7], 0, 9, true),
            // At or above high: started after the view.
            (5, 10, &[5, 7], 0, 10, false),
            (5, 10, &[5, 7], 0, 11, false),
            // An active id at or above high is still not visible.
            (5, 10, &[5, 12], 0, 12, false),
            (5, 10, &[5, 12], 0, 9, true),
            // No active ids: low == high.
            (8, 8, &[], 0, 7, true),
            (8, 8, &[], 0, 8, false),
        ];
        for &(low, high, active, own, trx, want) in rows {
            let v = ReadView {
                low,
                high,
                active: active.to_vec(),
            };
            assert_eq!(
                v.sees(trx, own),
                want,
                "low {low} high {high} active {active:?} own {own} trx {trx}"
            );
        }
    }

    #[test]
    fn version_header_round_trips() {
        let rec = encode_version(42, RollPtr(7 << 16 | 99), true, b"row");
        assert_eq!(rec.len(), VERSION_HDR + 3);
        let v = decode_version(&rec).unwrap();
        assert_eq!(
            (v.trx, v.roll_ptr, v.deleted, v.row),
            (42, RollPtr(7 << 16 | 99), true, &b"row"[..])
        );
        assert!(decode_version(&rec[..VERSION_HDR - 1]).is_err());
        let mut bad = rec.clone();
        bad[16] = 2; // unknown flag
        assert!(decode_version(&bad).is_err());
    }

    #[test]
    fn snapshot_sees_old_version() {
        let (_d, pool, mut t) = setup(1);
        commit_put(&pool, &mut t, b"k", b"a");
        let v = snap(&pool);
        commit_put(&pool, &mut t, b"k", b"b");
        assert_eq!(row(&t, b"k", &v), Some(b"a".to_vec()));
        assert_eq!(row(&t, b"k", &ReadMode::Latest), Some(b"b".to_vec()));
        // A view made now sees the new version.
        assert_eq!(row(&t, b"k", &snap(&pool)), Some(b"b".to_vec()));
        assert_eq!(row(&t, b"missing", &v), None);
    }

    #[test]
    fn uncommitted_invisible_own_visible() {
        let (_d, pool, mut t) = setup(2);
        commit_put(&pool, &mut t, b"k", b"b");
        let t2 = pool.begin();
        // T2's snapshot is made before its first write.
        let own = ReadMode::Snapshot(t2.snapshot(pool.read_view()));
        assert_eq!(row(&t, b"k", &own), Some(b"b".to_vec()));
        t.put_version(&t2, b"k", b"c").unwrap();
        // A view made while T2 is active lists it as active.
        let other = snap(&pool);
        assert_eq!(row(&t, b"k", &other), Some(b"b".to_vec()));
        assert_eq!(row(&t, b"k", &own), Some(b"c".to_vec()));
        assert_eq!(row(&t, b"k", &ReadMode::Latest), Some(b"c".to_vec()));
        t2.commit().unwrap();
        assert_eq!(row(&t, b"k", &other), Some(b"b".to_vec()));
        assert_eq!(row(&t, b"k", &snap(&pool)), Some(b"c".to_vec()));
    }

    #[test]
    fn delete_mark_hides_row_from_new_views_only() {
        let (_d, pool, mut t) = setup(3);
        commit_put(&pool, &mut t, b"k", b"a");
        commit_put(&pool, &mut t, b"j", b"x");
        let old = snap(&pool);
        let txn = pool.begin();
        assert!(t.delete_mark(&txn, b"k").unwrap());
        assert!(!t.delete_mark(&txn, b"k").unwrap(), "already delete-marked");
        assert!(!t.delete_mark(&txn, b"nope").unwrap(), "no record");
        txn.commit().unwrap();
        let new = snap(&pool);
        assert_eq!(row(&t, b"k", &old), Some(b"a".to_vec()));
        assert_eq!(row(&t, b"k", &new), None);
        assert_eq!(row(&t, b"k", &ReadMode::Latest), None);
        // The record stays in the tree until purge.
        assert!(t.get(b"k").unwrap().is_some());
        let keys = |m: ReadMode| -> Vec<Vec<u8>> {
            t.rows(Bound::Unbounded, Bound::Unbounded, m)
                .unwrap()
                .map(|r| r.unwrap().0)
                .collect()
        };
        assert_eq!(keys(old), vec![b"j".to_vec(), b"k".to_vec()]);
        assert_eq!(keys(new), vec![b"j".to_vec()]);
        assert_eq!(keys(ReadMode::Latest), vec![b"j".to_vec()]);
    }

    #[test]
    fn insert_over_delete_marked_chains_back() {
        let (_d, pool, mut t) = setup(4);
        commit_put(&pool, &mut t, b"k", b"orig");
        let before = snap(&pool);
        let txn = pool.begin();
        assert!(t.delete_mark(&txn, b"k").unwrap());
        txn.commit().unwrap();
        let between = snap(&pool);
        commit_put(&pool, &mut t, b"k", b"again");
        assert_eq!(row(&t, b"k", &before), Some(b"orig".to_vec()));
        assert_eq!(row(&t, b"k", &between), None);
        assert_eq!(row(&t, b"k", &snap(&pool)), Some(b"again".to_vec()));
        assert_eq!(row(&t, b"k", &ReadMode::Latest), Some(b"again".to_vec()));
        // The chain, newest first: again, the delete mark, orig.
        let latest = t.get(b"k").unwrap().unwrap();
        let chain: Vec<(bool, Vec<u8>)> = versions_from(&pool, &latest)
            .map(|v| {
                let (_, deleted, row) = v.unwrap();
                (deleted, row)
            })
            .collect();
        assert_eq!(
            chain,
            vec![
                (false, b"again".to_vec()),
                (true, b"orig".to_vec()),
                (false, b"orig".to_vec()),
            ]
        );
    }

    #[test]
    fn rollback_of_version_restores_record() {
        let (_d, pool, mut t) = setup(5);
        commit_put(&pool, &mut t, b"k", b"a");
        commit_put(&pool, &mut t, b"d", b"x");
        let k_before = t.get(b"k").unwrap().unwrap();
        let d_before = t.get(b"d").unwrap().unwrap();
        let txn = pool.begin();
        t.put_version(&txn, b"k", b"b").unwrap();
        t.put_version(&txn, b"k", b"c").unwrap();
        assert!(t.delete_mark(&txn, b"d").unwrap());
        t.put_version(&txn, b"new", b"n").unwrap();
        txn.rollback().unwrap();
        assert_eq!(t.get(b"k").unwrap(), Some(k_before));
        assert_eq!(t.get(b"d").unwrap(), Some(d_before));
        assert_eq!(t.get(b"new").unwrap(), None);
        assert_eq!(row(&t, b"k", &snap(&pool)), Some(b"a".to_vec()));
    }

    #[test]
    fn long_chain_across_undo_pages() {
        let (_d, pool, mut t) = setup(6);
        let big = |i: u32| {
            let mut v = vec![b'a' + (i % 26) as u8; 900];
            v[..4].copy_from_slice(&i.to_le_bytes());
            v
        };
        let mut view = None;
        for i in 0..60u32 {
            commit_put(&pool, &mut t, b"k", &big(i));
            if i == 2 {
                view = Some(snap(&pool));
            }
        }
        let view = view.unwrap();
        assert!(pool.history_pages().unwrap() >= 60, "the chain spans pages");
        assert_eq!(row(&t, b"k", &view), Some(big(2)));
        assert_eq!(row(&t, b"k", &ReadMode::Latest), Some(big(59)));
        let latest = t.get(b"k").unwrap().unwrap();
        assert_eq!(versions_from(&pool, &latest).count(), 60);
    }

    #[test]
    fn view_registry_tracks_live_views() {
        let (_d, pool, _t) = setup(7);
        let v1 = pool.read_view();
        let v2 = pool.read_view();
        assert_eq!(pool.live_views().len(), 2);
        drop(v1);
        assert_eq!(pool.live_views().len(), 1);
        drop(v2);
        assert!(pool.live_views().is_empty());
    }

    #[test]
    fn failed_first_write_does_not_reuse_id() {
        let (_d, pool, mut t) = setup(9);
        commit_put(&pool, &mut t, b"k", b"old");
        let failed = pool.begin();
        assert!(t.put_version(&failed, b"k2", &[0; 4100]).is_err());
        assert_eq!(failed.id(), None);
        let v = snap(&pool);
        let writer = pool.begin();
        t.put_version(&writer, b"k", b"dirty").unwrap();
        t.put_version(&writer, b"n", b"dirty").unwrap();
        assert_eq!(row(&t, b"k", &v), Some(b"old".to_vec()), "no dirty read");
        assert_eq!(row(&t, b"n", &v), None, "no dirty read");
        writer.rollback().unwrap();
        // Ids keep growing across the failure: the failed one is burned.
        let a = pool.begin();
        t.put_version(&a, b"x", b"1").unwrap();
        let b = pool.begin();
        t.put_version(&b, b"y", b"1").unwrap();
        assert!(b.id().unwrap() > a.id().unwrap());
        a.commit().unwrap();
        b.commit().unwrap();
    }

    /// The invariant, pinned at every point of a first write between the
    /// id's allocation and the end of its undo logging: a view made there
    /// either has `high <= id` or lists the id as active, so it can never
    /// see the write. Also for a first write whose undo mtr then fails
    /// (its record can't fit an undo page), after the id was allocated.
    #[test]
    fn view_during_first_write_lists_the_id() {
        use std::cell::RefCell;
        use std::rc::Rc;

        use crate::txn::FIRST_WRITE_HOOK;

        let (_d, pool, mut t) = setup(10);
        commit_put(&pool, &mut t, b"k", b"old");
        type Seen = Vec<(u64, Arc<ReadView>)>;
        let views: Rc<RefCell<Seen>> = Rc::default();
        {
            let (pool, views) = (Arc::clone(&pool), Rc::clone(&views));
            FIRST_WRITE_HOOK.with(|h| {
                *h.borrow_mut() = Some(Box::new(move |id| {
                    views.borrow_mut().push((id, pool.read_view()));
                }));
            });
        }
        let failed = pool.begin();
        let huge = vec![0u8; crate::page::PAGE_USABLE];
        assert!(
            failed
                .leave_entry(t.meta_page(), t.meta_page(), b"k", &huge)
                .is_err()
        );
        assert_eq!(failed.id(), None);
        let writer = pool.begin();
        t.put_version(&writer, b"k", b"dirty").unwrap();
        let lone = pool.begin();
        lone.leave_entry(t.meta_page(), t.meta_page(), b"k", b"e")
            .unwrap();
        FIRST_WRITE_HOOK.with(|h| *h.borrow_mut() = None);
        let views = views.borrow();
        assert_eq!(
            views.len(),
            5,
            "two hook points per first write, one before the failed one failed"
        );
        for (id, v) in views.iter() {
            assert!(v.high > *id, "the id was allocated");
            assert!(v.active.contains(id), "a view made mid-write lists {id}");
            assert!(!v.sees(*id, 0));
        }
        let mode = |v: &Arc<ReadView>| ReadMode::Snapshot(pool.begin().snapshot(Arc::clone(v)));
        for (_, v) in views.iter() {
            assert_eq!(row(&t, b"k", &mode(v)), Some(b"old".to_vec()));
        }
        // The failed write's id left `active`, burned.
        let failed_id = views[0].0;
        assert!(!pool.read_view().active.contains(&failed_id));
        assert!(writer.id().unwrap() > failed_id);
        writer.rollback().unwrap();
        lone.rollback().unwrap();
    }

    #[test]
    fn active_set_follows_writers() {
        let (_d, pool, mut t) = setup(8);
        let txn = pool.begin();
        assert!(pool.read_view().active.is_empty(), "no write yet");
        t.put_version(&txn, b"k", b"1").unwrap();
        let id = txn.id().unwrap();
        let v = pool.read_view();
        assert_eq!(v.active, vec![id]);
        assert!(v.high > id);
        txn.commit().unwrap();
        assert!(pool.read_view().active.is_empty());
        let txn = pool.begin();
        txn.leave_entry(t.meta_page(), t.meta_page(), b"k", b"e")
            .unwrap();
        let id = txn.id().expect("leave_entry is a write");
        assert_eq!(pool.read_view().active, vec![id]);
        txn.rollback().unwrap();
        assert!(pool.read_view().active.is_empty());
        // A failed first write (the tree change fails after the undo
        // record was appended, in the same mtr) leaves nothing active.
        let txn = pool.begin();
        assert!(t.put_version(&txn, b"k2", &[0; 4100]).is_err());
        assert!(t.put_version(&txn, &[0; 2000], b"").is_err());
        assert_eq!(txn.id(), None);
        assert!(pool.read_view().active.is_empty());
    }
}
