//! Crash recovery (ARIES-style, simplified), run by `BufferPool::open_with`
//! between opening the log and the final checkpoint.
//!
//! 1. **Analysis.** `scan` the log file. Every record is inside an mtr group
//!    that ends with `MtrEnd`, so only records of complete groups are
//!    history. The log is cut durably (`truncate_to`) just past the last
//!    `MtrEnd`, dropping a group whose end never reached the file. From the
//!    complete groups only, the transaction table is rebuilt: a transaction
//!    with `Begin` but no `Commit` or `Abort` is a loser, and its last LSN is
//!    its last transaction record. The highest transaction id seen anywhere in
//!    the log is tracked too.
//! 2. **Redo.** Every complete group is replayed in log order through
//!    `BufferPool::redo_group` (no logging).
//! 3. **Undo.** Each loser, newest first, is rolled back with the rollback
//!    walk (`undo_chain`), which logs CLRs, then gets an `Abort`, which is
//!    flushed. Only then are the trees whose `CreateTree` was undone
//!    destroyed. A crash during this pass is recovered by the next open: the
//!    CLRs tell the walk where it got to.
//!
//! The caller then validates or bootstraps the header and checkpoints.

use std::collections::HashMap;
use std::sync::Arc;

use crate::buffer::BufferPool;
use crate::error::Result;
use crate::txn::txn_of;
use crate::wal::{Lsn, Record};

/// What analysis found in the log.
pub(crate) struct Analysis {
    /// Complete mtr groups in log order: their records (without the
    /// `MtrEnd`) and the `MtrEnd`'s LSN.
    pub(crate) groups: Vec<(Vec<(Lsn, Record)>, Lsn)>,
    /// Loser transactions and their last LSN, newest first.
    pub(crate) losers: Vec<(u64, Lsn)>,
    /// The highest transaction id in any record (0 if none).
    pub(crate) max_txn: u64,
    /// The LSN just past the last complete group.
    pub(crate) keep_end: Lsn,
}

/// Splits the scanned records into complete groups and rebuilds the
/// transaction table from them. `log_end` is the LSN just past the last
/// scanned record.
pub(crate) fn analyze(recs: Vec<(Lsn, Record)>, log_end: Lsn) -> Analysis {
    let mut keep_end = recs.first().map_or(log_end, |r| r.0);
    let mut groups = Vec::new();
    let mut cur: Vec<(Lsn, Record)> = Vec::new();
    let mut max_txn = 0;
    let mut table: HashMap<u64, Lsn> = HashMap::new();
    let mut it = recs.into_iter().peekable();
    while let Some((lsn, rec)) = it.next() {
        if let Some(t) = txn_of(&rec) {
            max_txn = max_txn.max(t);
        }
        if rec != Record::MtrEnd {
            cur.push((lsn, rec));
            continue;
        }
        keep_end = it.peek().map_or(log_end, |r| r.0);
        // The group is complete: its transaction record is history.
        for (l, r) in &cur {
            match *r {
                Record::Begin { txn } | Record::Undo { txn, .. } | Record::Clr { txn, .. } => {
                    table.insert(txn, *l);
                }
                Record::Commit { txn, .. } | Record::Abort { txn, .. } => {
                    table.remove(&txn);
                }
                _ => {}
            }
        }
        groups.push((std::mem::take(&mut cur), lsn));
    }
    let mut losers: Vec<(u64, Lsn)> = table.into_iter().collect();
    losers.sort_by_key(|&(_, last)| std::cmp::Reverse(last));
    Analysis {
        groups,
        losers,
        max_txn,
        keep_end,
    }
}

/// Analysis, redo and undo (see the module docs). Returns the highest
/// transaction id seen in the log.
pub(crate) fn recover(pool: &Arc<BufferPool>) -> Result<u64> {
    let wal = pool.wal();
    let Analysis {
        groups,
        losers,
        max_txn,
        keep_end,
    } = analyze(wal.scan()?, wal.end_lsn());
    if keep_end < wal.end_lsn() {
        wal.truncate_to(keep_end)?;
    }
    for (recs, end) in &groups {
        pool.redo_group(recs, *end)?;
    }
    drop(groups);
    undo_losers(pool, &losers)?;
    Ok(max_txn)
}

/// Rolls back each crashed transaction `(id, last LSN)` in turn, without
/// making it the pool's active transaction: CLRs, then a durable `Abort`,
/// then the trees it created are destroyed.
pub(crate) fn undo_losers(pool: &Arc<BufferPool>, losers: &[(u64, Lsn)]) -> Result<()> {
    for &(txn, last) in losers {
        let mut created = Vec::new();
        let last = pool.undo_chain(txn, last, 0, &mut created)?;
        let mtr = pool.mtr();
        mtr.set_txn_record(Record::Abort { txn, prev: last });
        let (_, end) = mtr.commit_lsns()?;
        // The Abort is durable before any undone tree is destroyed: a crash
        // in between leaks its pages rather than undoing on freed pages.
        pool.wal().flush_to(end + 1)?;
        pool.destroy_trees(created)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use super::undo_losers;
    use crate::btree::BTree;
    use crate::buffer::{BufferPool, StorageOptions};
    use crate::disk::{HDR_NEXT_TXN, HDR_PAGE_COUNT, MAGIC, read_u64};
    use crate::error::{Error, Result};
    use crate::io::{FileIo, SimDisk};
    use crate::page::{PAGE_SIZE, PageId, page_lsn};
    use crate::test_util::tmp;
    use crate::wal::{Lsn, Record, Wal, log_path};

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
        assert_eq!(Arc::strong_count(&pool), 1, "drop every tree first");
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

    /// Creates a tree (outside any transaction), names it in the root
    /// pointer and commits keys `0..n` into it.
    fn base_tree(pool: &Arc<BufferPool>, n: u32) -> BTree {
        let mut t = BTree::create(Arc::clone(pool)).unwrap();
        pool.set_root_pointer(t.meta_page().0).unwrap();
        pool.begin().unwrap();
        for i in 0..n {
            t.insert(&key(i), &value(i, b'a', 100)).unwrap();
        }
        pool.commit().unwrap();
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
        pool.begin().unwrap();
        for i in 300..3300 {
            t.insert(&key(i), &value(i, b'b', 200)).unwrap();
        }
        for i in (0..300).step_by(3) {
            t.delete(&key(i)).unwrap();
        }
        for i in (1..300).step_by(3) {
            t.insert(&key(i), &value(i, b'z', 150)).unwrap();
        }
        let mut t2 = BTree::create(Arc::clone(&pool)).unwrap();
        for i in 0..500 {
            t2.insert(&key(i), &value(i, b'c', 200)).unwrap();
        }
        assert!(
            pool.page_count() - size > FRAMES as u64,
            "more pages than frames: some were stolen"
        );
        drop((t, t2));
        crash(&disk, pool);

        let pool = open(&disk);
        assert!(!pool.in_txn());
        assert_eq!(contents(&root_tree(&pool)), want);
        // The tree the loser created was destroyed: a tree of the same
        // size fits in its freed pages.
        let before = pool.page_count();
        let mut t3 = BTree::create(Arc::clone(&pool)).unwrap();
        for i in 0..500 {
            t3.insert(&key(i), &value(i, b'c', 200)).unwrap();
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
            t.insert(&key(i), &value(i, b'b', 100)).unwrap();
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

    /// Review item (b): a loser's last LSN comes from complete groups only.
    #[test]
    fn incomplete_group_not_part_of_a_loser() {
        let disk = SimDisk::new(4);
        let pool = open(&disk);
        let mut t = base_tree(&pool, 20);
        let want = contents(&t);
        pool.begin().unwrap();
        for i in 20..400 {
            t.insert(&key(i), &value(i, b'b', 100)).unwrap();
        }
        // The last split's group starts with the loser's Undo record: keep
        // only that record.
        let g = groups(&pool)
            .into_iter()
            .rev()
            .find(|g| g.len() >= 5)
            .expect("an insert split a page");
        assert!(matches!(g[0].1, Record::Undo { .. }));
        drop(t);
        crash_and_cut_log(&disk, pool, g[1].0);

        let pool = open(&disk);
        assert_eq!(contents(&root_tree(&pool)), want);
    }

    #[test]
    fn torn_data_page_repaired_from_image() {
        let disk = SimDisk::new(5);
        let pool = open(&disk);
        let mut t = base_tree(&pool, 20);
        pool.checkpoint().unwrap();
        let start = pool.wal().end_lsn();
        pool.begin().unwrap();
        for i in 0..20 {
            t.insert(&key(i), &value(i, b'n', 120)).unwrap();
        }
        pool.commit().unwrap();
        let want = contents(&t);
        // The leaf: the page imaged by the updates.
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
        pool.begin().unwrap();
        for i in 300..2300 {
            t.insert(&key(i), &value(i, b'b', 200)).unwrap();
        }
        for i in (0..300).step_by(2) {
            t.delete(&key(i)).unwrap();
        }
        let mut t2 = BTree::create(Arc::clone(&pool)).unwrap();
        for i in 0..300 {
            t2.insert(&key(i), &value(i, b'c', 200)).unwrap();
        }
        drop((t, t2));
        crash(&disk, pool);
        (disk, want)
    }

    #[test]
    fn crash_during_undo_then_reopen() {
        let (mut failed, mut mid_undo) = (0, 0);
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
                    let wal = Wal::open(Box::new(disk.file("wal"))).unwrap();
                    let recs = wal.scan().unwrap();
                    let clr = recs.iter().any(|(_, r)| matches!(r, Record::Clr { .. }));
                    let abort = recs.iter().any(|(_, r)| matches!(r, Record::Abort { .. }));
                    if clr && !abort {
                        mid_undo += 1;
                    }
                }
            }
            for _ in 0..2 {
                let pool = open(&disk);
                assert_eq!(contents(&root_tree(&pool)), want, "fail after {n}");
                crash(&disk, pool);
            }
        }
        assert!(failed > 0, "some opens failed");
        assert!(mid_undo > 0, "some failed between CLRs");
    }

    /// Review item (c): undone `CreateTree`s are destroyed only once the
    /// loser's `Abort` is durable.
    #[test]
    fn created_tree_destroyed_after_durable_abort() {
        let disk = SimDisk::new(7);
        let pool = open(&disk);
        let size = pool.page_count();
        pool.begin().unwrap();
        let mut t = BTree::create(Arc::clone(&pool)).unwrap();
        for i in 0..400 {
            t.insert(&key(i), &value(i, b'c', 200)).unwrap();
        }
        drop(t);
        let grown = pool.page_count();
        let (id, last) = pool.abandon_txn().expect("active");
        let flushed = pool.wal().end_lsn();
        pool.wal().flush_to(flushed).unwrap();
        undo_losers(&pool, &[(id, last)]).unwrap();
        // The file (not the buffer) holds the Abort ...
        let in_file = pool.wal().scan().unwrap();
        let abort = in_file
            .iter()
            .find(|(_, r)| matches!(r, Record::Abort { txn, .. } if *txn == id))
            .map(|x| x.0)
            .expect("the Abort is durable");
        // ... and every page change after it is the destroy (no CLR).
        let after: Vec<_> = groups(&pool)
            .into_iter()
            .flatten()
            .filter(|(l, _)| *l > abort)
            .collect();
        assert!(
            after
                .iter()
                .any(|(_, r)| matches!(r, Record::PageDiff { .. }))
        );
        assert!(after.iter().all(|(_, r)| crate::txn::txn_of(r).is_none()));
        // The pages are free again.
        let mut t = BTree::create(Arc::clone(&pool)).unwrap();
        for i in 0..400 {
            t.insert(&key(i), &value(i, b'c', 200)).unwrap();
        }
        assert_eq!(pool.page_count(), grown);
        assert!(grown > size);
    }

    /// Recovery's undo runs with no active transaction: the inverses log
    /// only CLRs (and then the Abort), never an `Undo`.
    #[test]
    fn recovery_undo_logs_no_undo_records() {
        let disk = SimDisk::new(15);
        let pool = open(&disk);
        let mut t = base_tree(&pool, 200);
        let want = contents(&t);
        pool.begin().unwrap();
        for i in 200..600 {
            t.insert(&key(i), &value(i, b'b', 150)).unwrap();
        }
        for i in (0..200).step_by(2) {
            t.delete(&key(i)).unwrap();
        }
        for i in (1..200).step_by(2) {
            t.insert(&key(i), &value(i, b'z', 90)).unwrap();
        }
        let (id, last) = pool.abandon_txn().expect("active");
        let start = pool.wal().end_lsn();
        undo_losers(&pool, &[(id, last)]).unwrap();
        let txn_recs: Vec<Record> = groups(&pool)
            .into_iter()
            .flatten()
            .filter(|(l, r)| *l >= start && crate::txn::txn_of(r).is_some())
            .map(|x| x.1)
            .collect();
        let clrs = txn_recs
            .iter()
            .filter(|r| matches!(r, Record::Clr { .. }))
            .count();
        assert_eq!(clrs, 400 + 100 + 100, "one CLR per undone change");
        assert_eq!(txn_recs.len(), clrs + 1, "only CLRs and the Abort");
        assert!(matches!(txn_recs.last(), Some(Record::Abort { txn, .. }) if *txn == id));
        assert_eq!(contents(&t), want);
        t.check_invariants().unwrap();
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

    /// Review item (a): no checkpoint (log truncation) while a transaction
    /// is active; commit checkpoints once the log is past the threshold.
    #[test]
    fn checkpoint_waits_for_transaction_end() {
        let disk = SimDisk::new(9);
        let o = StorageOptions {
            checkpoint_bytes: 64 * 1024,
            ..opts()
        };
        let pool = try_open_opts(&disk, o).unwrap();
        let mut t = base_tree(&pool, 10);
        let want = contents(&t);
        pool.begin().unwrap();
        for i in 10..1500 {
            t.insert(&key(i), &value(i, b'b', 150)).unwrap();
        }
        assert!(pool.wal().size() > 64 * 1024);
        assert!(matches!(pool.checkpoint(), Err(Error::Transaction(_))));
        // The Begin is still in the log, so the rollback can reach it.
        pool.rollback().unwrap();
        assert_eq!(contents(&t), want);
        pool.begin().unwrap();
        for i in 10..1500 {
            t.insert(&key(i), &value(i, b'b', 150)).unwrap();
        }
        pool.commit().unwrap();
        assert_eq!(pool.wal().size(), 32, "commit checkpointed");
        assert_eq!(wal_len(&disk), 32);
        let want = contents(&t);
        drop(t);
        crash(&disk, pool);
        let pool = open(&disk);
        assert_eq!(contents(&root_tree(&pool)), want);
    }

    #[test]
    fn close_rolls_back_and_checkpoints() {
        let disk = SimDisk::new(10);
        let pool = open(&disk);
        let mut t = base_tree(&pool, 50);
        let want = contents(&t);
        pool.begin().unwrap();
        t.insert(b"zzz", b"1").unwrap();
        drop(t);
        pool.close().unwrap();
        assert_eq!(wal_len(&disk), 32);
        disk.crash();
        let pool = open(&disk);
        assert_eq!(contents(&root_tree(&pool)), want);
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
        let t = base_tree(&pool, 5);
        // A complete group with a Begin whose header bump is missing.
        let wal = pool.wal();
        wal.append(&[Record::Begin { txn: 40 }, Record::MtrEnd])
            .unwrap();
        wal.flush_to(wal.end_lsn()).unwrap();
        drop(t);
        crash(&disk, pool);
        let pool = open(&disk);
        pool.begin().unwrap();
        let (id, _) = pool.undo_txn().unwrap();
        assert!(id > 40, "got {id}");
    }

    /// Ruling R4: after a log I/O failure the pool refuses work until it is
    /// reopened, and the reopen recovers.
    #[test]
    fn failed_commit_flush_needs_reopen() {
        let disk = SimDisk::new(14);
        let pool = open(&disk);
        let mut t = base_tree(&pool, 10);
        let want = contents(&t);
        pool.begin().unwrap();
        t.insert(b"new", b"1").unwrap();
        disk.set_fail_after(Some(0));
        assert!(pool.commit().is_err());
        disk.set_fail_after(None);
        assert!(matches!(t.insert(b"more", b"2"), Err(Error::WalPoisoned)));
        assert!(pool.checkpoint().is_err());
        drop(t);
        crash(&disk, pool);
        let pool = open(&disk);
        assert_eq!(contents(&root_tree(&pool)), want);
    }
}
