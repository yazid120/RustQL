//! Statistics primitives for the optimizer: leaf sampling (InnoDB's
//! persistent-statistics sampling) and index dives (InnoDB's
//! `records_in_range`).
//!
//! Both run under the tree's shared latch, which keeps out every change to
//! the tree's shape (see "Concurrency" in the module docs): only leaf
//! contents change meanwhile. `estimate_range` descends latch-coupled, as
//! `seek_leaf` does. `sample_leaves` reads the internal levels and then the
//! chosen leaves one page at a time, holding a single page latch, as
//! `walk` does: page ids read from an internal node stay valid while the
//! shared latch is held.

use std::collections::BTreeSet;
use std::ops::Bound;

use super::node::{self, NodeKind};
use super::{BTree, MAX_DEPTH, child_at_pos, child_pos, parse_root, too_deep};
use crate::error::{Error, Result};
use crate::mvcc;
use crate::page::PageId;

/// The xorshift64* state used for seed 0 (an all-zero state never moves).
const SEED_ZERO: u64 = 0x9E37_79B9_7F4A_7C15;

/// What `BTree::sample_leaves` read.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LeafSample {
    /// The exact number of leaves, counted from the level above them.
    pub leaf_pages: u64,
    /// The tree's levels, the leaf level included.
    pub height: usize,
    /// The keys of the live records of each sampled leaf, in key order;
    /// the leaves in tree order.
    pub leaves: Vec<Vec<Vec<u8>>>,
    /// Whether every leaf was read.
    pub all_leaves: bool,
}

/// One level of an index dive: the page, the position the bound falls at
/// (a child position, 0 = `aux`, in an internal node; a slot, `0..=len`,
/// in a leaf) and the page's entries (children of an internal node,
/// records of a leaf).
struct Step {
    page: PageId,
    slot: usize,
    len: usize,
}

impl BTree {
    /// Reads up to `max_pages` leaves for statistics: every leaf if there
    /// are at most `max_pages`, else `max_pages` distinct leaves chosen by
    /// an xorshift64* generator seeded with `seed` (the same tree and seed
    /// choose the same leaves), read in tree order. Each sampled leaf
    /// gives the keys of its live records: in a `versioned` tree those
    /// whose latest record is not delete-marked (what `latest_range`
    /// reports as `deleted`), in an unversioned one every record. The tree
    /// cannot tell which it is, so the caller says: a table's clustered
    /// tree passes `true`, a secondary index `false` (its stale entries,
    /// awaiting purge, then count as live: acceptable for advisory
    /// statistics). `leaf_pages` is exact, counted from the level above
    /// the leaves. The levels and leaves are read one page latch at a time
    /// under the tree's shared latch (see the module docs).
    pub fn sample_leaves(
        &self,
        max_pages: usize,
        seed: u64,
        versioned: bool,
    ) -> Result<LeafSample> {
        let _s = self.shared();
        let (height, leaves) = self.leaf_ids()?;
        let n = leaves.len();
        let all_leaves = n <= max_pages;
        let chosen: Vec<usize> = if all_leaves {
            (0..n).collect()
        } else {
            pick(n, max_pages, seed)
        };
        let mut sampled = Vec::with_capacity(chosen.len());
        for i in chosen {
            sampled.push(self.live_keys(leaves[i], versioned)?);
        }
        Ok(LeafSample {
            leaf_pages: n as u64,
            height,
            leaves: sampled,
            all_leaves,
        })
    }

    /// Estimates the records with keys within `start..end` by an index
    /// dive: one latch-coupled descent per bound, recording where the
    /// bound falls on each level. Both in one leaf: the exact count of its
    /// slots between them. Otherwise, below the deepest level where both
    /// paths share a page: the subtrees strictly between the two paths
    /// count as whole subtrees, of an average size from the entries of the
    /// pages on the two paths, and the two boundary leaves count exactly
    /// (the records right of the start, left of the end): a refinement of
    /// the plain "slot difference at the split level times the average
    /// subtree size", which overestimates a short range straddling two
    /// leaves by a whole leaf. Delete-marked
    /// records are counted. A range empty by its bounds (start above end)
    /// is 0.
    pub fn estimate_range(&self, start: Bound<&[u8]>, end: Bound<&[u8]>) -> Result<u64> {
        if empty_range(start, end) {
            return Ok(0);
        }
        let _s = self.shared();
        let left = self.dive(start, false)?;
        let right = self.dive(end, true)?;
        if left.len() != right.len() {
            return Err(Error::Corrupt(
                "B+tree leaves at different depths".to_string(),
            ));
        }
        let leaf = left.len() - 1;
        // The root is on both paths; `split` is the deepest shared level.
        let split = left
            .iter()
            .zip(&right)
            .take_while(|(l, r)| l.page == r.page)
            .count()
            .saturating_sub(1);
        if split == leaf {
            return Ok(right[leaf].slot.saturating_sub(left[leaf].slot) as u64);
        }
        // Bottom up: `weight` is the average records under one entry of
        // the level being counted.
        let mut est = (left[leaf].len.saturating_sub(left[leaf].slot) + right[leaf].slot) as f64;
        let mut weight = (left[leaf].len + right[leaf].len) as f64 / 2.0;
        for level in (split + 1..leaf).rev() {
            let (l, r) = (&left[level], &right[level]);
            // Children right of the start's, left of the end's.
            est += (l.len.saturating_sub(l.slot + 1) + r.slot) as f64 * weight;
            weight *= (l.len + r.len) as f64 / 2.0;
        }
        let between = right[split].slot as f64 - left[split].slot as f64 - 1.0;
        est += between * weight;
        Ok(est.max(0.0).round() as u64)
    }

    /// The tree's height and its leaves in order, from the internal levels
    /// (of the leaves, only the leftmost is read, to learn the height).
    fn leaf_ids(&self) -> Result<(usize, Vec<PageId>)> {
        let mut level = vec![self.root()?];
        for depth in 0..MAX_DEPTH {
            {
                let g = self.pool.fetch_read(level[0])?;
                node::validate(&g)?;
                if node::kind(&g)? == NodeKind::Leaf {
                    return Ok((depth + 1, level));
                }
            }
            let mut next = Vec::new();
            for &page in &level {
                let g = self.pool.fetch_read(page)?;
                node::validate(&g)?;
                if node::kind(&g)? != NodeKind::Internal {
                    return Err(Error::Corrupt(format!(
                        "leaf {page:?} at depth {depth} beside internal nodes"
                    )));
                }
                for pos in 0..=node::len(&g) {
                    next.push(child_at_pos(&g, pos)?);
                }
                if next.len() as u64 > self.pool.page_count() {
                    return Err(Error::Corrupt(format!(
                        "B+tree level {} has more pages than the file",
                        depth + 1
                    )));
                }
            }
            level = next;
        }
        Err(too_deep())
    }

    /// The keys of leaf `page`'s live records (see `sample_leaves`).
    fn live_keys(&self, page: PageId, versioned: bool) -> Result<Vec<Vec<u8>>> {
        let g = self.pool.fetch_read(page)?;
        node::validate(&g)?;
        if node::kind(&g)? != NodeKind::Leaf {
            return Err(Error::Corrupt(format!(
                "page {page:?} on the leaf level is not a leaf"
            )));
        }
        let mut keys = Vec::with_capacity(node::len(&g));
        for i in 0..node::len(&g) {
            if versioned && mvcc::decode_version(node::value_at(&g, i))?.deleted {
                continue;
            }
            keys.push(node::key_at(&g, i).to_vec());
        }
        Ok(keys)
    }

    /// Descends to `bound` latch-coupled (as `seek_leaf`), recording each
    /// level's `Step`. `end` reads the bound as a range's end: `Unbounded`
    /// then falls after every entry, and the leaf slot is the first record
    /// past the range rather than the first one in it.
    fn dive(&self, bound: Bound<&[u8]>, end: bool) -> Result<Vec<Step>> {
        let mut path = Vec::new();
        let mut g = self.pool.fetch_read(self.meta)?;
        let mut page = parse_root(&g, self.meta)?;
        for _ in 0..MAX_DEPTH {
            // The child first, then the parent goes (the assignment drops it).
            g = self.pool.fetch_read(page)?;
            node::validate(&g)?;
            let n = node::len(&g);
            match node::kind(&g)? {
                NodeKind::Leaf => {
                    let slot = match (bound, end) {
                        (Bound::Unbounded, false) => 0,
                        (Bound::Unbounded, true) => n,
                        (Bound::Included(k), false) | (Bound::Excluded(k), true) => {
                            node::search(&g, k).unwrap_or_else(|i| i)
                        }
                        (Bound::Excluded(k), false) | (Bound::Included(k), true) => {
                            node::search(&g, k).map_or_else(|i| i, |i| i + 1)
                        }
                    };
                    path.push(Step { page, slot, len: n });
                    return Ok(path);
                }
                NodeKind::Internal => {
                    let pos = match bound {
                        Bound::Unbounded if end => n,
                        Bound::Unbounded => 0,
                        Bound::Included(k) | Bound::Excluded(k) => child_pos(&g, k),
                    };
                    path.push(Step {
                        page,
                        slot: pos,
                        len: n + 1,
                    });
                    page = child_at_pos(&g, pos)?;
                    // S-latching the held page again would hang behind a
                    // queued X request.
                    if page == g.page_id() || page == self.meta {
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
}

/// Whether `start..end` admits no key by its bounds alone.
fn empty_range(start: Bound<&[u8]>, end: Bound<&[u8]>) -> bool {
    match (start, end) {
        (Bound::Included(s), Bound::Included(e)) => s > e,
        (Bound::Included(s) | Bound::Excluded(s), Bound::Included(e) | Bound::Excluded(e)) => {
            s >= e
        }
        _ => false,
    }
}

/// `k` distinct ordinals out of `0..n` (`k < n`), ascending, drawn by
/// xorshift64* seeded with `seed` (0 replaced by `SEED_ZERO`).
fn pick(n: usize, k: usize, seed: u64) -> Vec<usize> {
    let mut x = if seed == 0 { SEED_ZERO } else { seed };
    let mut chosen = BTreeSet::new();
    while chosen.len() < k {
        x ^= x >> 12;
        x ^= x << 25;
        x ^= x >> 27;
        let r = x.wrapping_mul(0x2545_F491_4F6C_DD1D);
        // The high bits, scaled to `0..n` (no modulo bias to speak of).
        chosen.insert(((u128::from(r) * n as u128) >> 64) as usize);
    }
    chosen.into_iter().collect()
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use super::*;
    use crate::io::SimDisk;
    use crate::page::PageId;
    use crate::test_util::sim_pool;

    fn key(i: u32) -> Vec<u8> {
        format!("k{i:05}").into_bytes()
    }

    /// A tree of keys `0..n` with `value_len`-byte values, inserted in order.
    fn tree(disk: &SimDisk, n: u32, value_len: usize) -> BTree {
        let pool = sim_pool(disk, 256);
        let mut t = BTree::create(pool, None).unwrap();
        for i in 0..n {
            t.insert(None, &key(i), &vec![7; value_len]).unwrap();
        }
        t
    }

    /// The tree's leaves in order, by walking the leaf chain.
    fn leaf_chain(t: &BTree) -> Vec<PageId> {
        let leaves: std::collections::HashSet<PageId> = t
            .page_set()
            .unwrap()
            .into_iter()
            .filter(|&p| p != t.meta_page())
            .filter(|&p| node::kind(&t.pool.fetch_read(p).unwrap()).unwrap() == NodeKind::Leaf)
            .collect();
        let mut out = Vec::new();
        let mut g = super::super::seek_leaf(&t.pool, t.meta, Bound::Unbounded).unwrap();
        loop {
            out.push(g.page_id());
            match super::super::next_leaf(&t.pool, g).unwrap() {
                Some(next) => g = next,
                None => break,
            }
        }
        assert_eq!(out.len(), leaves.len(), "the chain reaches every leaf");
        out
    }

    #[test]
    fn sample_small_tree_reads_every_leaf() {
        let d = SimDisk::new(1);
        let t = tree(&d, 50, 10);
        let s = t.sample_leaves(20, 1, false).unwrap();
        assert!(s.all_leaves);
        assert_eq!(s.leaf_pages, s.leaves.len() as u64);
        let flat: Vec<Vec<u8>> = s.leaves.into_iter().flatten().collect();
        assert_eq!(flat, (0..50).map(key).collect::<Vec<_>>());
    }

    #[test]
    fn sample_is_deterministic() {
        let d = SimDisk::new(2);
        let t = tree(&d, 6000, 400);
        let chain = leaf_chain(&t);
        assert!(chain.len() > 200, "{} leaves", chain.len());
        let a = t.sample_leaves(20, 7, false).unwrap();
        let b = t.sample_leaves(20, 7, false).unwrap();
        assert_eq!(a, b);
        assert_eq!(a.leaves.len(), 20);
        assert!(!a.all_leaves);
        assert_eq!(a.leaf_pages, chain.len() as u64);
        assert_eq!(a.height, 2);
        // Leaves in tree order: their first keys ascend.
        assert!(a.leaves.windows(2).all(|w| w[0][0] < w[1][0]));
        let c = t.sample_leaves(20, 8, false).unwrap();
        assert_ne!(a.leaves, c.leaves, "another seed picks other leaves");
        assert_eq!(c.leaf_pages, a.leaf_pages);
        // Seed 0 is usable too.
        assert_eq!(t.sample_leaves(20, 0, false).unwrap().leaves.len(), 20);
    }

    #[test]
    fn sample_skips_delete_marked() {
        let d = SimDisk::new(3);
        let pool = sim_pool(&d, 256);
        let mut t = BTree::create(Arc::clone(&pool), None).unwrap();
        let txn = pool.begin();
        for i in 0..600u32 {
            t.put_version(&txn, &key(i), &[5; 100]).unwrap();
        }
        for i in (0..600u32).step_by(2) {
            assert!(t.delete_mark(&txn, &key(i)).unwrap());
        }
        txn.commit().unwrap();
        let s = t.sample_leaves(1000, 1, true).unwrap();
        assert!(s.all_leaves);
        assert!(s.leaf_pages > 1);
        let flat: Vec<Vec<u8>> = s.leaves.into_iter().flatten().collect();
        assert_eq!(flat, (1..600).step_by(2).map(key).collect::<Vec<_>>());
    }

    #[test]
    fn estimate_range_same_leaf_exact() {
        let d = SimDisk::new(4);
        let t = tree(&d, 10_000, 10);
        let leaf = t.leaf_page(&key(5000)).unwrap();
        let keys: Vec<Vec<u8>> = {
            let g = t.pool.fetch_read(leaf).unwrap();
            (0..node::len(&g))
                .map(|i| node::key_at(&g, i).to_vec())
                .collect()
        };
        let n = keys.len();
        assert!(n > 10);
        let (lo, hi) = (keys[1].as_slice(), keys[n - 2].as_slice());
        let est = |s, e| t.estimate_range(s, e).unwrap();
        assert_eq!(est(Bound::Included(lo), Bound::Excluded(hi)), n as u64 - 3);
        assert_eq!(est(Bound::Included(lo), Bound::Included(hi)), n as u64 - 2);
        assert_eq!(est(Bound::Excluded(lo), Bound::Excluded(hi)), n as u64 - 4);
        // A bound between keys: "k05000a" lies after k05000.
        let mid = [keys[3].as_slice(), b"a"].concat();
        assert_eq!(
            est(Bound::Included(&mid), Bound::Included(hi)),
            n as u64 - 2 - 3
        );
        assert_eq!(est(Bound::Included(lo), Bound::Excluded(lo)), 0);
    }

    #[test]
    fn estimate_range_within_factor_two() {
        let d = SimDisk::new(5);
        let t = tree(&d, 10_000, 10);
        assert!(leaf_chain(&t).len() > 1);
        let within = |est: u64, want: u64| {
            assert!(
                est as f64 >= 0.5 * want as f64 && est as f64 <= 2.0 * want as f64,
                "estimate {est}, true {want}"
            );
        };
        for (start, len) in [(4321u32, 100u32), (17, 100), (2500, 1000), (100, 5000)] {
            let (s, e) = (key(start), key(start + len));
            let est = t
                .estimate_range(Bound::Included(&s), Bound::Excluded(&e))
                .unwrap();
            within(est, len as u64);
        }
        within(
            t.estimate_range(Bound::Unbounded, Bound::Unbounded)
                .unwrap(),
            10_000,
        );
        within(
            t.estimate_range(Bound::Included(&key(9000)), Bound::Unbounded)
                .unwrap(),
            1000,
        );
        within(
            t.estimate_range(Bound::Unbounded, Bound::Excluded(&key(3000)))
                .unwrap(),
            3000,
        );
        // Empty: start above end, in one leaf and across leaves.
        for (a, b) in [(5001u32, 5000u32), (9000, 100)] {
            let (s, e) = (key(a), key(b));
            assert_eq!(
                t.estimate_range(Bound::Included(&s), Bound::Included(&e))
                    .unwrap(),
                0
            );
        }
    }

    /// Long keys keep the fan-out small, so the dives cross internal
    /// levels below the one where the paths split.
    #[test]
    fn estimate_range_deep_tree() {
        let d = SimDisk::new(7);
        let pool = sim_pool(&d, 256);
        let mut t = BTree::create(pool, None).unwrap();
        let long = |i: u32| [key(i), vec![b'x'; 900]].concat();
        for i in 0..3000 {
            t.insert(None, &long(i), b"v").unwrap();
        }
        let s = t.sample_leaves(20, 1, false).unwrap();
        assert!(s.height >= 3, "height {}", s.height);
        for (start, len) in [(1234u32, 30u32), (10, 300), (500, 2000)] {
            let (a, b) = (long(start), long(start + len));
            let est = t
                .estimate_range(Bound::Included(&a), Bound::Excluded(&b))
                .unwrap();
            assert!(
                est * 2 >= len as u64 && est <= 2 * len as u64,
                "range of {len}: estimate {est}"
            );
        }
        let all = t
            .estimate_range(Bound::Unbounded, Bound::Unbounded)
            .unwrap();
        assert!((1500..=6000).contains(&all), "estimate {all}");
    }

    #[test]
    fn root_leaf_tree() {
        let d = SimDisk::new(6);
        let t = tree(&d, 0, 0);
        let s = t.sample_leaves(20, 1, false).unwrap();
        assert_eq!(
            s,
            LeafSample {
                leaf_pages: 1,
                height: 1,
                leaves: vec![vec![]],
                all_leaves: true,
            }
        );
        assert_eq!(
            t.estimate_range(Bound::Unbounded, Bound::Unbounded)
                .unwrap(),
            0
        );
    }
}
