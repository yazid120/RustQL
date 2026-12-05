//! A persistent B+tree over the buffer pool, InnoDB style: all entries live in
//! the leaves, which are chained left to right through their `aux` field;
//! internal nodes hold separator keys and child pointers.
//!
//! # On-disk shape
//!
//! - A meta page whose bytes 0..8 hold the root `PageId` (u64 LE). Its id is
//!   the tree's stable handle (`meta_page`); the root moves when it splits.
//! - Internal node: `aux` is the leftmost child, holding keys `< key_0`; cell
//!   `i` is `(key_i, child_i)` and `child_i` holds keys in `[key_i, key_i+1)`.
//! - Leaf: sorted `(key, value)` cells; `aux` is the next leaf (0 = none).
//!
//! # Guard discipline
//!
//! Frame locks are not reentrant, so no guard is ever held across recursion
//! into a child: a node is read, its child id computed and the guard dropped
//! before descending. At most two guards are held at once (the node being
//! split plus its freshly allocated right sibling), so a pool of a few frames
//! never hits `PoolExhausted`.
//!
//! Concurrency: single writer (`insert` takes `&mut self`); latch crabbing for
//! concurrent writers is deferred to Milestone 5.

pub(crate) mod node;

use std::sync::Arc;

use crate::buffer::BufferPool;
use crate::error::{Error, Result};
use crate::page::{PAGE_SIZE, PageBuf, PageId};
use node::{MAX_ENTRY, MAX_KEY, NodeKind};

/// Descent deeper than this means a cycle in a corrupt file (a real tree of
/// 16 KiB pages is never more than a handful of levels deep).
const MAX_DEPTH: usize = 32;

/// What a child reports to its parent after an insert: the separator key and
/// the new right sibling to link in, if the child split.
type Split = Option<(Vec<u8>, PageId)>;

/// A B+tree mapping byte-string keys to byte-string values.
pub struct BTree {
    pool: Arc<BufferPool>,
    meta: PageId,
}

impl BTree {
    /// Allocates a meta page and an empty leaf root.
    pub fn create(pool: Arc<BufferPool>) -> Result<BTree> {
        let mut meta = pool.new_page()?;
        let root = {
            let mut g = pool.new_page()?;
            node::init(&mut g, NodeKind::Leaf);
            g.page_id()
        };
        meta[0..8].copy_from_slice(&root.0.to_le_bytes());
        let meta_id = meta.page_id();
        drop(meta);
        Ok(BTree {
            pool,
            meta: meta_id,
        })
    }

    /// Opens an existing tree by its meta page. No I/O happens here; a bad
    /// meta page surfaces as `Corrupt` on first use.
    pub fn open(pool: Arc<BufferPool>, meta: PageId) -> BTree {
        BTree { pool, meta }
    }

    /// The tree's meta page id, to pass to `open` later.
    pub fn meta_page(&self) -> PageId {
        self.meta
    }

    /// Looks up `key`.
    pub fn get(&self, key: &[u8]) -> Result<Option<Vec<u8>>> {
        let mut page = self.root()?;
        for _ in 0..MAX_DEPTH {
            let g = self.pool.fetch_read(page)?;
            node::validate(&g)?;
            match node::kind(&g)? {
                NodeKind::Leaf => {
                    return Ok(node::search(&g, key)
                        .ok()
                        .map(|i| node::value_at(&g, i).to_vec()));
                }
                NodeKind::Internal => page = child_for(&g, key)?,
            }
        }
        Err(too_deep())
    }

    /// Inserts or replaces `key`, returning the previous value if any.
    pub fn insert(&mut self, key: &[u8], value: &[u8]) -> Result<Option<Vec<u8>>> {
        // Validate before touching any page: inside the tree a failed node
        // insert means "split needed", never "too large".
        if key.len() > MAX_KEY {
            return Err(Error::EntryTooLarge {
                size: key.len(),
                max: MAX_KEY,
            });
        }
        let size = key.len() + value.len();
        if size > MAX_ENTRY {
            return Err(Error::EntryTooLarge {
                size,
                max: MAX_ENTRY,
            });
        }
        let root = self.root()?;
        let (old, split) = self.insert_into(root, key, value, 0)?;
        if let Some((sep, right)) = split {
            self.grow_root(root, &sep, right)?;
        }
        Ok(old)
    }

    fn root(&self) -> Result<PageId> {
        let g = self.pool.fetch_read(self.meta)?;
        let mut b = [0u8; 8];
        b.copy_from_slice(&g[0..8]);
        let root = PageId(u64::from_le_bytes(b));
        if root == PageId::HEADER || root == self.meta {
            return Err(Error::Corrupt(format!(
                "meta page {:?} has invalid root {root:?}",
                self.meta
            )));
        }
        Ok(root)
    }

    /// Recursive insert into the subtree rooted at `page`. Holds no guard
    /// across the recursive call.
    fn insert_into(
        &self,
        page: PageId,
        key: &[u8],
        value: &[u8],
        depth: usize,
    ) -> Result<(Option<Vec<u8>>, Split)> {
        if depth >= MAX_DEPTH {
            return Err(too_deep());
        }
        let child = {
            let g = self.pool.fetch_read(page)?;
            node::validate(&g)?;
            match node::kind(&g)? {
                NodeKind::Leaf => None,
                NodeKind::Internal => Some(child_for(&g, key)?),
            }
        };
        match child {
            None => self.insert_leaf(page, key, value),
            Some(child) => {
                let (old, split) = self.insert_into(child, key, value, depth + 1)?;
                let split = match split {
                    Some((sep, right)) => self.insert_internal(page, sep, right)?,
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
        page: PageId,
        key: &[u8],
        value: &[u8],
    ) -> Result<(Option<Vec<u8>>, Split)> {
        let mut g = self.pool.fetch_write(page)?;
        let (pos, old) = match node::search(&g, key) {
            Ok(i) => (i, Some(node::value_at(&g, i).to_vec())),
            Err(i) => (i, None),
        };
        let need = node::leaf_cell_need(key.len(), value.len());
        let reclaimed = old
            .as_ref()
            .map_or(0, |v| node::leaf_cell_need(key.len(), v.len()));
        if need <= node::free_bytes(&g) + reclaimed {
            if old.is_some() {
                node::remove_at(&mut g, pos);
            }
            if !node::leaf_insert_at(&mut g, pos, key, value) {
                return Err(Error::Corrupt(format!(
                    "leaf {page:?} rejected an entry that fits"
                )));
            }
            return Ok((old, None));
        }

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

        let mut right = self.pool.new_page()?;
        let right_id = right.page_id();
        *right = right_buf;
        drop(right);
        node::set_aux(&mut left, right_id);
        *g = left;
        Ok((old, Some((entries[m].0.clone(), right_id))))
    }

    /// Links the new child `right` (holding keys `>= sep`) into internal node
    /// `page`, splitting it if needed. Holds at most two guards.
    fn insert_internal(&self, page: PageId, sep: Vec<u8>, right: PageId) -> Result<Split> {
        let mut g = self.pool.fetch_write(page)?;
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

        let mut new = self.pool.new_page()?;
        let new_id = new.page_id();
        *new = right_buf;
        drop(new);
        *g = left;
        Ok(Some((up_key, new_id)))
    }

    /// The root split: a new internal root over the old root and its new
    /// right sibling, recorded in the meta page.
    fn grow_root(&self, old_root: PageId, sep: &[u8], right: PageId) -> Result<()> {
        let new_root = {
            let mut g = self.pool.new_page()?;
            node::init(&mut g, NodeKind::Internal);
            node::set_aux(&mut g, old_root);
            if !node::internal_insert_at(&mut g, 0, sep, right) {
                return Err(Error::Corrupt(
                    "separator does not fit an empty root".to_string(),
                ));
            }
            g.page_id()
        };
        let mut meta = self.pool.fetch_write(self.meta)?;
        meta[0..8].copy_from_slice(&new_root.0.to_le_bytes());
        Ok(())
    }
}

/// The child of internal node `buf` whose range contains `key`.
fn child_for(buf: &PageBuf, key: &[u8]) -> Result<PageId> {
    let child = match node::search(buf, key) {
        Ok(i) => node::child_at(buf, i),
        Err(0) => node::aux(buf),
        Err(i) => node::child_at(buf, i - 1),
    };
    if child == PageId::HEADER {
        return Err(Error::Corrupt(
            "internal node points at the header page".to_string(),
        ));
    }
    Ok(child)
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
    use crate::disk::DiskManager;
    use crate::test_util::tmp;

    fn tree(path: &std::path::Path, capacity: usize) -> BTree {
        let pool = Arc::new(BufferPool::new(DiskManager::open(path).unwrap(), capacity));
        BTree::create(pool).unwrap()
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
        assert_eq!(t.insert(b"b", b"2").unwrap(), None);
        assert_eq!(t.insert(b"a", b"1").unwrap(), None);
        assert_eq!(t.get(b"a").unwrap(), Some(b"1".to_vec()));
        assert_eq!(t.get(b"b").unwrap(), Some(b"2".to_vec()));
        assert_eq!(t.get(b"c").unwrap(), None);
    }

    #[test]
    fn upsert_returns_old_value() {
        let (_g, p) = tmp();
        let mut t = tree(&p, 16);
        assert_eq!(t.insert(b"k", b"v1").unwrap(), None);
        assert_eq!(t.insert(b"k", b"v2").unwrap(), Some(b"v1".to_vec()));
        assert_eq!(t.get(b"k").unwrap(), Some(b"v2".to_vec()));
    }

    #[test]
    fn empty_key_and_value_allowed() {
        let (_g, p) = tmp();
        let mut t = tree(&p, 16);
        assert_eq!(t.insert(b"", b"").unwrap(), None);
        assert_eq!(t.get(b"").unwrap(), Some(Vec::new()));
        assert_eq!(t.insert(b"", b"x").unwrap(), Some(Vec::new()));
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
            assert_eq!(t.insert(key.as_bytes(), &value(i)).unwrap(), None);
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
            assert_eq!(t.insert(key.as_bytes(), &value(i)).unwrap(), None);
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
            t.insert(format!("k{i:04}").as_bytes(), b"small").unwrap();
        }
        for i in 0..300u32 {
            let big = vec![(i % 256) as u8; 1000];
            let old = t.insert(format!("k{i:04}").as_bytes(), &big).unwrap();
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
        t.insert(b"a", b"1").unwrap();
        assert!(matches!(
            t.insert(&[0u8; 1025], b""),
            Err(Error::EntryTooLarge {
                size: 1025,
                max: 1024
            })
        ));
        assert!(matches!(
            t.insert(&[0u8; 10], &[0u8; 3991]),
            Err(Error::EntryTooLarge {
                size: 4001,
                max: 4000
            })
        ));
        assert_eq!(t.get(b"a").unwrap(), Some(b"1".to_vec()));
    }
}
