//! Crash recovery, run by `BufferPool::open_with`. The log is redo-only:
//! transaction state lives in pages (`crate::undo`), which redo restores
//! like any other.
//!
//! 1. **Analysis.** `scan` the log file. Every record is inside an mtr group
//!    that ends with `MtrEnd`, so only records of complete groups are
//!    history. The log is cut durably (`truncate_to`) just past the last
//!    `MtrEnd`, dropping a group whose end never reached the file. The
//!    highest transaction id in a complete group's `Commit` is tracked, so
//!    the transaction system can start past it as well as past the
//!    header's `next_txn_id` (see `crate::txn`).
//! 2. **Redo.** Every complete group is replayed in log order through
//!    `BufferPool::redo_group` (no logging). `Commit` records need no
//!    action: the commit's slot and history changes are in its pages.
//! 3. **Rollback** (`rollback_active`, run once the header is validated).
//!    Every slot still taken in the transaction-system page belongs to a
//!    transaction that never ended. Its log's end is read from the log's
//!    first page (the slot names only that page), and it is rolled back
//!    exactly as `Txn::rollback` would (`txn::undo_to`, then
//!    `txn::finish_rollback`), and the trees whose creation it undid are
//!    destroyed. Every step is an ordinary logged mtr (an index mtr
//!    applying an inverse, then an undo mtr shortening the log), so a crash
//!    during this pass is recovered by the next open: it rolls back what
//!    is left. An undo record whose change never happened (a crash between
//!    a write's undo mtr and its index mtr), or was already undone (a crash
//!    between a rollback step's two mtrs), is skipped.
//!
//! The caller then checkpoints.

use std::sync::Arc;

use crate::buffer::BufferPool;
use crate::error::Result;
use crate::page::PageId;
use crate::txn;
use crate::undo;
use crate::wal::{Lsn, Record};

/// What analysis found in the log.
pub(crate) struct Analysis {
    /// Complete mtr groups in log order: their records (without the
    /// `MtrEnd`) and the `MtrEnd`'s LSN.
    pub(crate) groups: Vec<(Vec<(Lsn, Record)>, Lsn)>,
    /// The highest transaction id in a complete group's `Commit` (0 if
    /// none).
    pub(crate) max_txn: u64,
    /// The LSN just past the last complete group.
    pub(crate) keep_end: Lsn,
}

/// Splits the scanned records into complete groups. `log_end` is the LSN
/// just past the last scanned record.
pub(crate) fn analyze(recs: Vec<(Lsn, Record)>, log_end: Lsn) -> Analysis {
    let mut keep_end = recs.first().map_or(log_end, |r| r.0);
    let mut groups = Vec::new();
    let mut cur: Vec<(Lsn, Record)> = Vec::new();
    let mut max_txn = 0;
    let mut it = recs.into_iter().peekable();
    while let Some((lsn, rec)) = it.next() {
        if rec != Record::MtrEnd {
            cur.push((lsn, rec));
            continue;
        }
        keep_end = it.peek().map_or(log_end, |r| r.0);
        for (_, r) in &cur {
            if let Record::Commit { txn } = *r {
                max_txn = max_txn.max(txn);
            }
        }
        groups.push((std::mem::take(&mut cur), lsn));
    }
    Analysis {
        groups,
        max_txn,
        keep_end,
    }
}

/// Analysis and redo (see the module docs). Returns the highest
/// transaction id committed in the log.
pub(crate) fn recover(pool: &Arc<BufferPool>) -> Result<u64> {
    let wal = pool.wal();
    let Analysis {
        groups,
        max_txn,
        keep_end,
    } = analyze(wal.scan()?, wal.end_lsn());
    if keep_end < wal.end_lsn() {
        wal.truncate_to(keep_end)?;
    }
    for (recs, end) in &groups {
        pool.redo_group(recs, *end)?;
    }
    Ok(max_txn)
}

/// Rolls back every transaction still holding a slot (see the module
/// docs), in slot order.
pub(crate) fn rollback_active(pool: &Arc<BufferPool>) -> Result<()> {
    let sys = pool.trx_sys();
    if sys == PageId::HEADER {
        return Ok(()); // not bootstrapped: nothing can be active
    }
    for (slot, id, mut log) in undo::active_slots(pool, sys)? {
        let mut created = Vec::new();
        txn::undo_to(pool, id, &mut log, 0, &mut created)?;
        txn::finish_rollback(pool, slot, log)?;
        pool.destroy_trees(created)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use crate::btree::BTree;
    use crate::buffer::{BufferPool, StorageOptions};
    use crate::disk::{HDR_NEXT_TXN, HDR_PAGE_COUNT, MAGIC, read_u64};
    use crate::error::{Error, Result};
    use crate::io::{FileIo, SimDisk};
    use crate::page::{PAGE_SIZE, PageId, page_lsn};
    use crate::test_util::tmp;
    use crate::txn::Txn;
    use crate::undo;
    use crate::wal::{Lsn, Record, log_path};

    const FRAMES: usize = 32;

    fn opts() -> StorageOptions {
        StorageOptions {
            frames: FRAMES,
            ..StorageOptions::default()
        }
    }

    fn try_open_opts(disk: &SimDisk, o: StorageOptions) -> Result<Arc<BufferPool>> {
        BufferPool::open_with(Box::new(disk.file("data")), Box::new(disk.file("wal")), o)
    }

    fn try_open(disk: &SimDisk) -> Result<Arc<BufferPool>> {
        try_open_opts(disk, opts())
    }

    fn open(disk: &SimDisk) -> Arc<BufferPool> {
        try_open(disk).unwrap()
    }

    /// Power loss: the pool writes nothing more (its `Drop` fails), then
    /// unsynced writes are partly lost.
    fn crash(disk: &SimDisk, pool: Arc<BufferPool>) {
        assert_eq!(
            Arc::strong_count(&pool),
            1,
            "drop every tree and transaction first"
        );
        disk.set_fail_after(Some(0));
        drop(pool);
        disk.set_fail_after(None);
        disk.crash();
    }

    fn key(i: u32) -> Vec<u8> {
        format!("k{i:05}").into_bytes()
    }

    fn value(i: u32, tag: u8, len: usize) -> Vec<u8> {
        let mut v = format!("{i:08}").into_bytes();
        v.resize(len, tag);
        v
    }

    type Kvs = Vec<(Vec<u8>, Vec<u8>)>;

    fn contents(t: &BTree) -> Kvs {
        t.iter().unwrap().map(|r| r.unwrap()).collect()
    }

    /// Creates a tree (redo-only), names it in the root pointer and
    /// commits keys `0..n` into it.
    fn base_tree(pool: &Arc<BufferPool>, n: u32) -> BTree {
        let mut t = BTree::create(Arc::clone(pool), None).unwrap();
        pool.set_root_pointer(t.meta_page().0).unwrap();
        let txn = pool.begin();
        for i in 0..n {
            t.insert(Some(&txn), &key(i), &value(i, b'a', 100)).unwrap();
        }
        txn.commit().unwrap();
        t
    }

    /// `base_tree` with redo-only inserts: no undo history.
    fn plain_tree(pool: &Arc<BufferPool>, n: u32) -> BTree {
        let mut t = BTree::create(Arc::clone(pool), None).unwrap();
        pool.set_root_pointer(t.meta_page().0).unwrap();
        for i in 0..n {
            t.insert(None, &key(i), &value(i, b'a', 100)).unwrap();
        }
        t
    }

    fn root_tree(pool: &Arc<BufferPool>) -> BTree {
        let t = BTree::open(Arc::clone(pool), PageId(pool.root_pointer())).unwrap();
        t.check_invariants().unwrap();
        t
    }

    fn wal_len(disk: &SimDisk) -> u64 {
        disk.file("wal").len().unwrap()
    }

    fn slots(pool: &BufferPool) -> Vec<(usize, u64, undo::UndoLog)> {
        undo::active_slots(pool, pool.trx_sys()).unwrap()
    }

    /// Makes the whole log durable, crashes, then cuts the log file just
    /// before `lsn`, as if nothing from `lsn` on had reached it.
    fn crash_and_cut_log(disk: &SimDisk, pool: Arc<BufferPool>, lsn: Lsn) {
        let wal = pool.wal();
        wal.flush_to(wal.end_lsn()).unwrap();
        let end = wal.end_lsn();
        crash(disk, pool);
        let mut f = disk.file("wal");
        let len = f.len().unwrap();
        f.set_len(len - (end - lsn)).unwrap();
        f.sync().unwrap();
    }

    /// The log's complete groups (records including `MtrEnd`).
    fn groups(pool: &BufferPool) -> Vec<Vec<(Lsn, Record)>> {
        let wal = pool.wal();
        wal.flush_to(wal.end_lsn()).unwrap();
        let mut out = Vec::new();
        let mut cur = Vec::new();
        for (l, r) in wal.scan().unwrap() {
            let end = r == Record::MtrEnd;
            cur.push((l, r));
            if end {
                out.push(std::mem::take(&mut cur));
            }
        }
        out
    }

    /// A big transaction on the root tree (stolen pages, a created tree),
    /// left open.
    fn big_txn(pool: &Arc<BufferPool>, t: &mut BTree, n: u32) -> Txn {
        let txn = pool.begin();
        for i in n..n + 2000 {
            t.insert(Some(&txn), &key(i), &value(i, b'b', 200)).unwrap();
        }
        for i in (0..n).step_by(2) {
            t.delete(Some(&txn), &key(i)).unwrap();
        }
        for i in (1..n).step_by(3) {
            t.insert(Some(&txn), &key(i), &value(i, b'z', 150)).unwrap();
        }
        let mut t2 = BTree::create(Arc::clone(pool), Some(&txn)).unwrap();
        for i in 0..300 {
            t2.insert(Some(&txn), &key(i), &value(i, b'c', 200))
                .unwrap();
        }
        txn
    }

    #[test]
    fn committed_survives_crash() {
        let disk = SimDisk::new(1);
        let pool = open(&disk);
        let t = base_tree(&pool, 1000);
        let want = contents(&t);
        drop(t);
        crash(&disk, pool);
        let pool = open(&disk);
        assert_eq!(contents(&root_tree(&pool)), want);
    }

    #[test]
    fn uncommitted_undone_after_crash() {
        let disk = SimDisk::new(2);
        let pool = open(&disk);
        let mut t = base_tree(&pool, 300);
        let want = contents(&t);
        let size = pool.page_count();
        let txn = big_txn(&pool, &mut t, 300);
        assert!(
            pool.page_count() - size > FRAMES as u64,
            "more pages than frames: some were stolen"
        );
        drop(t);
        txn.abandon();
        crash(&disk, pool);

        let pool = open(&disk);
        assert_eq!(contents(&root_tree(&pool)), want);
        assert!(slots(&pool).is_empty(), "the slot was freed");
        // Every page the loser took is free again: its tree, its undo log.
        let before = pool.page_count();
        let mut t3 = BTree::create(Arc::clone(&pool), None).unwrap();
        for i in 0..300 {
            t3.insert(None, &key(i), &value(i, b'c', 200)).unwrap();
        }
        assert_eq!(pool.page_count(), before);
    }

    #[test]
    fn incomplete_mtr_group_ignored() {
        let disk = SimDisk::new(3);
        let pool = open(&disk);
        let mut t = base_tree(&pool, 20);
        let mut ends = Vec::new(); // LSN just past each insert's group
        for i in 20..400 {
            t.insert(None, &key(i), &value(i, b'b', 100)).unwrap();
            ends.push((i, pool.wal().end_lsn()));
        }
        // The last group with several page records (a split): keep only its
        // first record.
        let g = groups(&pool)
            .into_iter()
            .rev()
            .find(|g| g.len() >= 4)
            .expect("an insert split a page");
        let (first, cut) = (g[0].0, g[1].0);
        let want: Vec<_> = (0..20)
            .map(|i| (key(i), value(i, b'a', 100)))
            .chain(
                ends.iter()
                    .filter(|&&(_, e)| e <= first)
                    .map(|&(i, _)| (key(i), value(i, b'b', 100))),
            )
            .collect();
        assert!(want.len() < 400, "the cut drops some inserts");
        drop(t);
        crash_and_cut_log(&disk, pool, cut);

        let pool = open(&disk);
        assert_eq!(contents(&root_tree(&pool)), want);
        drop(pool);
        let pool = open(&disk);
        assert_eq!(contents(&root_tree(&pool)), want, "and again");
    }

    /// A transaction's last write is an incomplete group: its tree change
    /// and its undo record (one mtr) are both ignored, and the rest is
    /// rolled back.
    #[test]
    fn incomplete_group_of_a_loser_ignored() {
        let disk = SimDisk::new(4);
        let pool = open(&disk);
        let mut t = base_tree(&pool, 20);
        let want = contents(&t);
        let txn = pool.begin();
        for i in 20..400 {
            t.insert(Some(&txn), &key(i), &value(i, b'b', 100)).unwrap();
        }
        let g = groups(&pool)
            .into_iter()
            .rev()
            .find(|g| g.len() >= 5)
            .expect("an insert split a page");
        drop(t);
        txn.abandon();
        crash_and_cut_log(&disk, pool, g[1].0);

        let pool = open(&disk);
        assert_eq!(contents(&root_tree(&pool)), want);
        assert!(slots(&pool).is_empty());
    }

    #[test]
    fn torn_data_page_repaired_from_image() {
        let disk = SimDisk::new(5);
        let pool = open(&disk);
        let mut t = base_tree(&pool, 20);
        pool.checkpoint().unwrap();
        let start = pool.wal().end_lsn();
        let txn = pool.begin();
        for i in 0..20 {
            t.insert(Some(&txn), &key(i), &value(i, b'n', 120)).unwrap();
        }
        txn.commit().unwrap();
        let want = contents(&t);
        // The leaf: the first page imaged by the updates (the tree change
        // comes before the undo record's pages in each mtr).
        let leaf = groups(&pool)
            .into_iter()
            .flatten()
            .find_map(|(l, r)| match r {
                Record::PageImage { page, .. } if l >= start && page != PageId::HEADER => {
                    Some(page)
                }
                _ => None,
            })
            .expect("the leaf was imaged");
        let new = *pool.fetch_read(leaf).unwrap();
        let off = leaf.0 * PAGE_SIZE as u64;
        let mut old = [0u8; PAGE_SIZE];
        disk.file("data").read_at(off, &mut old).unwrap();
        assert!(page_lsn(&new) > page_lsn(&old));
        drop(t);
        crash(&disk, pool);
        // A torn write: the old page with the new last sector (and LSN).
        let mut torn = old;
        torn[PAGE_SIZE - 512..].copy_from_slice(&new[PAGE_SIZE - 512..]);
        let mut f = disk.file("data");
        f.write_at(off, &torn).unwrap();
        f.sync().unwrap();

        let pool = open(&disk);
        assert_eq!(contents(&root_tree(&pool)), want);
    }

    /// A loser with stolen pages and a created tree, crashed.
    fn crashed_loser(seed: u64) -> (SimDisk, Kvs) {
        let disk = SimDisk::new(seed);
        let pool = open(&disk);
        let mut t = base_tree(&pool, 300);
        let want = contents(&t);
        let txn = big_txn(&pool, &mut t, 300);
        drop(t);
        txn.abandon();
        crash(&disk, pool);
        (disk, want)
    }

    /// Recovery's rollback fails partway (an I/O error, then a power loss)
    /// and the next open finishes it.
    #[test]
    fn crash_during_undo_then_reopen() {
        let mut failed = 0;
        for n in (0..600).step_by(20) {
            let (disk, want) = crashed_loser(6);
            disk.set_fail_after(Some(n));
            let r = try_open(&disk);
            disk.set_fail_after(None);
            match r {
                Ok(pool) => crash(&disk, pool),
                Err(_) => {
                    failed += 1;
                    disk.crash();
                }
            }
            for _ in 0..2 {
                let pool = open(&disk);
                assert_eq!(contents(&root_tree(&pool)), want, "fail after {n}");
                assert!(slots(&pool).is_empty(), "fail after {n}");
                crash(&disk, pool);
            }
        }
        assert!(failed > 0, "some opens failed");
    }

    /// `Txn::rollback` fails partway (an injected I/O error); after a power
    /// loss, recovery rolls back the rest.
    #[test]
    fn rollback_resumes_after_failure() {
        let (mut failed, mut midway) = (0, 0);
        for n in (0..400).step_by(40) {
            let disk = SimDisk::new(16);
            let pool = open(&disk);
            let mut t = base_tree(&pool, 300);
            let want = contents(&t);
            let txn = big_txn(&pool, &mut t, 300);
            let total = slots(&pool)[0].2.count;
            disk.set_fail_after(Some(n));
            let r = txn.rollback();
            disk.set_fail_after(None);
            if r.is_err() {
                failed += 1;
                // The slot names what is left to undo.
                if let Ok(s) = undo::active_slots(&pool, pool.trx_sys())
                    && s.len() == 1
                    && s[0].2.count > 0
                    && s[0].2.count < total
                {
                    midway += 1;
                }
            }
            drop(t);
            crash(&disk, pool);
            for _ in 0..2 {
                let pool = open(&disk);
                assert_eq!(contents(&root_tree(&pool)), want, "fail after {n}");
                assert!(slots(&pool).is_empty(), "fail after {n}");
                crash(&disk, pool);
            }
        }
        assert!(failed > 0, "some rollbacks failed");
        assert!(midway > 0, "some failed partway");
    }

    #[test]
    fn checkpoint_truncates_log() {
        let disk = SimDisk::new(8);
        let pool = open(&disk);
        let t = base_tree(&pool, 300);
        let want = contents(&t);
        assert!(wal_len(&disk) > 32);
        pool.checkpoint().unwrap();
        assert_eq!(wal_len(&disk), 32);
        drop(t);
        crash(&disk, pool);
        let pool = open(&disk);
        assert_eq!(contents(&root_tree(&pool)), want);
    }

    /// A checkpoint no longer waits for transactions: their undo is in
    /// pages, which it writes like any other.
    #[test]
    fn checkpoint_during_open_txn_then_crash() {
        let disk = SimDisk::new(9);
        let pool = open(&disk);
        let mut t = plain_tree(&pool, 50);
        let want = contents(&t);
        let txn = pool.begin();
        for i in 50..800 {
            t.insert(Some(&txn), &key(i), &value(i, b'b', 150)).unwrap();
        }
        for i in (0..50).step_by(2) {
            t.delete(Some(&txn), &key(i)).unwrap();
        }
        pool.checkpoint().unwrap();
        assert_eq!(wal_len(&disk), 32, "the log was emptied");
        for i in (1..50).step_by(2) {
            t.insert(Some(&txn), &key(i), &value(i, b'z', 90)).unwrap();
        }
        drop(t);
        txn.abandon();
        crash(&disk, pool);

        let pool = open(&disk);
        assert_eq!(contents(&root_tree(&pool)), want);
        assert!(slots(&pool).is_empty());
        assert_eq!(
            undo::history_head(&pool, pool.trx_sys()).unwrap(),
            None,
            "the history list is empty"
        );
    }

    /// A commit checkpoints once the log is past the threshold.
    #[test]
    fn commit_checkpoints_past_threshold() {
        let disk = SimDisk::new(10);
        let o = StorageOptions {
            checkpoint_bytes: 64 * 1024,
            ..opts()
        };
        let pool = try_open_opts(&disk, o).unwrap();
        let mut t = base_tree(&pool, 10);
        let txn = pool.begin();
        for i in 10..1500 {
            t.insert(Some(&txn), &key(i), &value(i, b'b', 150)).unwrap();
        }
        assert!(pool.wal().size() > 64 * 1024);
        txn.commit().unwrap();
        assert_eq!(pool.wal().size(), 32, "commit checkpointed");
        assert_eq!(wal_len(&disk), 32);
        let want = contents(&t);
        drop(t);
        crash(&disk, pool);
        let pool = open(&disk);
        assert_eq!(contents(&root_tree(&pool)), want);
    }

    /// `close` with a transaction still open (abandoned) checkpoints it as
    /// it is; the next open rolls it back.
    #[test]
    fn open_txn_at_close_rolled_back_on_reopen() {
        let disk = SimDisk::new(11);
        let pool = open(&disk);
        let mut t = base_tree(&pool, 50);
        let want = contents(&t);
        let txn = pool.begin();
        t.insert(Some(&txn), b"zzz", b"1").unwrap();
        drop(t);
        txn.abandon();
        pool.close().unwrap();
        assert_eq!(wal_len(&disk), 32);
        disk.crash();
        let pool = open(&disk);
        assert_eq!(contents(&root_tree(&pool)), want);
        assert!(slots(&pool).is_empty());
    }

    #[test]
    fn missing_wal_treated_as_clean() {
        let (_g, p) = tmp();
        let want = {
            let pool = BufferPool::open(&p, opts()).unwrap();
            let t = base_tree(&pool, 50);
            let want = contents(&t);
            drop(t);
            pool.close().unwrap();
            want
        };
        std::fs::remove_file(log_path(&p)).unwrap();
        let pool = BufferPool::open(&p, opts()).unwrap();
        assert_eq!(contents(&root_tree(&pool)), want);
        assert_eq!(std::fs::metadata(log_path(&p)).unwrap().len(), 32);
    }

    #[test]
    fn refused_v1_file_leaves_no_wal() {
        let (_g, p) = tmp();
        let mut hdr = vec![0u8; PAGE_SIZE];
        hdr[0..8].copy_from_slice(&MAGIC);
        hdr[8..12].copy_from_slice(&1u32.to_le_bytes());
        std::fs::write(&p, &hdr).unwrap();
        let err = BufferPool::open(&p, opts()).err().expect("v1 refused");
        assert!(matches!(err, Error::OldFormat(1)));
        assert!(!log_path(&p).exists(), "no stray log file");
    }

    #[test]
    fn empty_data_file_bootstraps() {
        let disk = SimDisk::new(11);
        let pool = open(&disk);
        // The header and the transaction-system page.
        assert_eq!(pool.page_count(), 2);
        assert_eq!(pool.root_pointer(), 0);
        drop(pool);
        disk.crash();
        // The header is durable.
        let mut raw = [0u8; PAGE_SIZE];
        disk.file("data").read_at(0, &mut raw).unwrap();
        assert_eq!(raw[..8], MAGIC);
        assert_eq!(read_u64(&raw, HDR_PAGE_COUNT), 2);
        assert_eq!(read_u64(&raw, HDR_NEXT_TXN), 1);
        assert_eq!(wal_len(&disk), 32);
        let pool = open(&disk);
        assert_eq!(pool.page_count(), 2);
    }

    #[test]
    fn zero_header_in_non_empty_file_bootstraps() {
        // Two and a half zero pages: the file's pages are counted (and left
        // unused), so every later open's length check passes. The
        // transaction-system page comes after them.
        let disk = SimDisk::new(12);
        let mut f = disk.file("data");
        f.write_at(0, &[0u8; 2 * PAGE_SIZE + PAGE_SIZE / 2])
            .unwrap();
        f.sync().unwrap();
        let pool = open(&disk);
        assert_eq!(pool.page_count(), 4);
        assert_eq!(pool.trx_sys(), PageId(3));
        // Reopen right after the bootstrap: clean close, then a crash.
        pool.close().unwrap();
        let pool = open(&disk);
        assert_eq!(pool.page_count(), 4);
        crash(&disk, pool);
        let pool = open(&disk);
        assert_eq!(pool.page_count(), 4);
        let t = base_tree(&pool, 10);
        let want = contents(&t);
        drop(t);
        crash(&disk, pool);
        let pool = open(&disk);
        assert_eq!(contents(&root_tree(&pool)), want);
    }

    #[test]
    fn crash_during_bootstrap_recovers() {
        let mut failed = 0;
        for n in 0..12 {
            let disk = SimDisk::new(100 + n);
            disk.set_fail_after(Some(n));
            let r = try_open(&disk);
            disk.set_fail_after(None);
            match r {
                Ok(pool) => crash(&disk, pool),
                Err(_) => {
                    failed += 1;
                    disk.crash();
                }
            }
            let pool = open(&disk);
            assert_eq!(pool.page_count(), 2, "fail after {n}");
            let t = base_tree(&pool, 10);
            let want = contents(&t);
            drop(t);
            crash(&disk, pool);
            let pool = open(&disk);
            assert_eq!(contents(&root_tree(&pool)), want);
        }
        assert!(failed > 0);
    }

    #[test]
    fn next_txn_id_passes_every_id_in_the_log() {
        let disk = SimDisk::new(13);
        let pool = open(&disk);
        let mut t = base_tree(&pool, 5);
        // A complete group with a Commit whose transaction's id bump is
        // missing.
        let wal = pool.wal();
        wal.append(&[Record::Commit { txn: 40 }, Record::MtrEnd])
            .unwrap();
        wal.flush_to(wal.end_lsn()).unwrap();
        drop(t);
        crash(&disk, pool);
        let pool = open(&disk);
        t = root_tree(&pool);
        let txn = pool.begin();
        t.insert(Some(&txn), b"x", b"1").unwrap();
        let id = txn.id().unwrap();
        assert!(id > 40, "got {id}");
        txn.commit().unwrap();
    }

    /// Commits `n` one-write transactions into `t`, keys from `from` on,
    /// returning their ids.
    fn commit_each(pool: &Arc<BufferPool>, t: &mut BTree, from: u32, n: u32) -> Vec<u64> {
        (from..from + n)
            .map(|i| {
                let txn = pool.begin();
                t.insert(Some(&txn), &key(i), b"v").unwrap();
                let id = txn.id().unwrap();
                txn.commit().unwrap();
                id
            })
            .collect()
    }

    /// The id a new writer gets after reopening.
    fn first_id_after_reopen(disk: &SimDisk) -> u64 {
        let pool = open(disk);
        let mut t = root_tree(&pool);
        let txn = pool.begin();
        t.insert(Some(&txn), b"after", b"1").unwrap();
        let id = txn.id().unwrap();
        txn.commit().unwrap();
        id
    }

    /// Review Focus 1: a crash between a write's undo mtr and its index mtr
    /// leaves an undo record whose change never happened. Recovery's
    /// rollback skips it (the key is absent, or the record's roll pointer
    /// is not that undo record), rolls back the rest, and the tree holds
    /// only committed rows. For an insert (raw and versioned), an update
    /// and a delete-mark, as the transaction's first write and as a later
    /// one.
    #[test]
    fn crash_between_undo_and_index_change_rolls_back() {
        use crate::btree::FAIL_AFTER_UNDO;

        #[derive(Clone, Copy, Debug, PartialEq)]
        enum Op {
            Insert,
            InsertVersion,
            Update,
            DeleteMark,
        }
        let ops = [Op::Insert, Op::InsertVersion, Op::Update, Op::DeleteMark];
        for (n, op) in ops.into_iter().enumerate() {
            for first in [true, false] {
                let disk = SimDisk::new(700 + 2 * n as u64 + u64::from(first));
                let pool = open(&disk);
                let mut t = BTree::create(Arc::clone(&pool), None).unwrap();
                pool.set_root_pointer(t.meta_page().0).unwrap();
                let versioned = op != Op::Insert;
                let setup = pool.begin();
                for i in 0..50 {
                    let v = value(i, b'a', 100);
                    if versioned {
                        t.put_version(&setup, &key(i), &v).unwrap();
                    } else {
                        t.insert(Some(&setup), &key(i), &v).unwrap();
                    }
                }
                setup.commit().unwrap();
                let want = contents(&t);
                let txn = pool.begin();
                if !first {
                    // An earlier write of the same transaction, which
                    // recovery must undo as well.
                    if versioned {
                        t.put_version(&txn, &key(1), b"earlier").unwrap();
                    } else {
                        t.insert(Some(&txn), &key(1), b"earlier").unwrap();
                    }
                }
                FAIL_AFTER_UNDO.with(|f| f.set(true));
                let r = match op {
                    Op::Insert => t.insert(Some(&txn), &key(200), b"new").map(drop),
                    Op::InsertVersion => t.try_insert_version(&txn, &key(200), b"new").map(drop),
                    Op::Update => t.put_version(&txn, &key(5), b"changed"),
                    Op::DeleteMark => t.delete_mark(&txn, &key(5)).map(drop),
                };
                assert!(r.is_err(), "{op:?}: the index change failed");
                assert!(!FAIL_AFTER_UNDO.with(|f| f.get()), "{op:?}: the hook fired");
                // The undo record is logged (and made durable here); the
                // change it describes is not.
                assert_eq!(txn.savepoint().0, if first { 1 } else { 2 }, "{op:?}");
                let wal = pool.wal();
                wal.flush_to(wal.end_lsn()).unwrap();
                drop(t);
                txn.abandon();
                crash(&disk, pool);

                let pool = open(&disk);
                let t = root_tree(&pool);
                assert_eq!(contents(&t), want, "{op:?} first={first}");
                assert!(slots(&pool).is_empty(), "{op:?}: rolled back");
            }
        }
    }

    /// Ids handed out past the header's last persisted value (a margin
    /// ahead) and committed in the log are never reused after a crash.
    #[test]
    fn next_txn_survives_crash_above_logged_ids() {
        let disk = SimDisk::new(15);
        let pool = open(&disk);
        let mut t = base_tree(&pool, 0);
        // Enough to cross the persisted margin at least once.
        let ids = commit_each(&pool, &mut t, 0, 600);
        drop(t);
        crash(&disk, pool);
        let max = *ids.iter().max().unwrap();
        let id = first_id_after_reopen(&disk);
        assert!(id > max, "got {id}, max seen {max}");
    }

    /// A checkpoint persists the exact counter; ids after it, and a crash
    /// with none after it, still never go back.
    #[test]
    fn next_txn_survives_checkpoint_then_crash() {
        let disk = SimDisk::new(16);
        let pool = open(&disk);
        let mut t = base_tree(&pool, 0);
        let mut ids = commit_each(&pool, &mut t, 0, 10);
        pool.checkpoint().unwrap();
        // Crash right after the checkpoint: nothing in the log.
        drop(t);
        crash(&disk, pool);
        let max = *ids.iter().max().unwrap();
        let id = first_id_after_reopen(&disk);
        assert!(id > max, "got {id}, max seen {max}");
        ids.push(id);
        // Checkpoint, then more commits (crossing the margin again), crash.
        let pool = open(&disk);
        let mut t = root_tree(&pool);
        pool.checkpoint().unwrap();
        ids.extend(commit_each(&pool, &mut t, 100, 300));
        drop(t);
        crash(&disk, pool);
        let max = *ids.iter().max().unwrap();
        let id = first_id_after_reopen(&disk);
        assert!(id > max, "got {id}, max seen {max}");
    }

    /// Ruling R4: after a log I/O failure the pool refuses work until it is
    /// reopened, and the reopen recovers.
    #[test]
    fn failed_commit_flush_needs_reopen() {
        let disk = SimDisk::new(14);
        let pool = open(&disk);
        let mut t = base_tree(&pool, 10);
        let want = contents(&t);
        let txn = pool.begin();
        t.insert(Some(&txn), b"new", b"1").unwrap();
        disk.set_fail_after(Some(0));
        assert!(txn.commit().is_err());
        disk.set_fail_after(None);
        assert!(matches!(
            t.insert(None, b"more", b"2"),
            Err(Error::WalPoisoned)
        ));
        assert!(pool.checkpoint().is_err());
        drop(t);
        crash(&disk, pool);
        let pool = open(&disk);
        assert_eq!(contents(&root_tree(&pool)), want);
    }
}
