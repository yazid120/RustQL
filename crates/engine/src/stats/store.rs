//! The statistics tree: each table's `TableStats`, keyed by its lowercased
//! name, in a B+tree of its own whose meta page the catalog records under
//! the reserved key `catalog::STATS_KEY`. Writes are redo-only (no
//! transaction): statistics are never rolled back.
//!
//! An encoded `TableStats` can exceed one B+tree entry, so it is stored in
//! chunks, under a generation that makes each `put` atomic:
//! - the head record, key `<table>`: generation (u32), chunk count (u16);
//! - chunk `i` of generation `g`, key `<table> 0x00 g (u32 BE) i (u16 BE)`:
//!   the next slice of the encoding.
//!
//! Table names cannot contain NUL, so a table's chunks sort right after its
//! head and before any other table's keys. `put` writes the new
//! generation's chunks, then switches the head to it (one insert, so one
//! atomic mtr), then deletes the old generation's chunks: a crash at any
//! point leaves the head naming a complete generation (chunks a crash left
//! behind are deleted by the next `put` or `remove`).

use std::ops::Bound;
use std::sync::Arc;

use rustql_storage::{BTree, BufferPool, PageId};

use super::{IndexStats, TableStats};
use crate::error::{Error, Result};

/// The encoding's format version (the leading byte).
const FORMAT: u8 = 1;
/// Bytes of the encoding per chunk: well under the B+tree's entry limit
/// (`MAX_ENTRY`, 4000 bytes plus a record header) with the longest key
/// (a 64-character name, 4 bytes a character, plus 7).
const CHUNK: usize = 3000;

fn corrupt(msg: &str) -> Error {
    Error::Storage(rustql_storage::Error::Corrupt(format!("statistics: {msg}")))
}

/// The persistent statistics of every analyzed table.
pub(crate) struct StatsStore {
    tree: BTree,
    /// Test only: the tree writes `put` and `remove` may still make before
    /// failing (a crash point), if set.
    #[cfg(test)]
    pub(crate) fail_after_writes: Option<usize>,
}

/// The head record: the live generation and its chunk count.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Head {
    generation: u32,
    chunks: u16,
}

impl Head {
    fn encode(self) -> Vec<u8> {
        let mut out = self.generation.to_le_bytes().to_vec();
        out.extend_from_slice(&self.chunks.to_le_bytes());
        out
    }

    fn decode(b: &[u8]) -> Result<Head> {
        let (g, c) = match (b.get(..4), b.get(4..6), b.len()) {
            (Some(g), Some(c), 6) => (g, c),
            _ => return Err(corrupt("bad head record")),
        };
        Ok(Head {
            generation: u32::from_le_bytes(g.try_into().map_err(|_| corrupt("bad head"))?),
            chunks: u16::from_le_bytes(c.try_into().map_err(|_| corrupt("bad head"))?),
        })
    }
}

fn head_key(table: &str) -> Vec<u8> {
    table.to_ascii_lowercase().into_bytes()
}

fn chunk_key(table: &str, generation: u32, i: u16) -> Vec<u8> {
    let mut k = head_key(table);
    k.push(0);
    k.extend_from_slice(&generation.to_be_bytes());
    k.extend_from_slice(&i.to_be_bytes());
    k
}

impl StatsStore {
    /// A new, empty statistics tree (redo-only mtrs).
    pub fn create(pool: Arc<BufferPool>) -> Result<StatsStore> {
        Ok(StatsStore {
            tree: BTree::create(pool, None)?,
            #[cfg(test)]
            fail_after_writes: None,
        })
    }

    pub fn open(pool: Arc<BufferPool>, meta: PageId) -> Result<StatsStore> {
        Ok(StatsStore {
            tree: BTree::open(pool, meta)?,
            #[cfg(test)]
            fail_after_writes: None,
        })
    }

    pub fn meta_page(&self) -> PageId {
        self.tree.meta_page()
    }

    /// Called before each tree write: in tests, fails once
    /// `fail_after_writes` runs out.
    fn before_write(&mut self) -> Result<()> {
        #[cfg(test)]
        if let Some(n) = &mut self.fail_after_writes {
            if *n == 0 {
                return Err(Error::sql(
                    1105,
                    "Unknown error: test failure in a statistics write",
                ));
            }
            *n -= 1;
        }
        Ok(())
    }

    fn head(&self, table: &str) -> Result<Option<Head>> {
        self.tree
            .get(&head_key(table))?
            .map(|b| Head::decode(&b))
            .transpose()
    }

    /// `table`'s statistics, if it has any.
    pub fn get(&self, table: &str) -> Result<Option<TableStats>> {
        let Some(head) = self.head(table)? else {
            return Ok(None);
        };
        let mut bytes = Vec::new();
        for i in 0..head.chunks {
            let chunk = self
                .tree
                .get(&chunk_key(table, head.generation, i))?
                .ok_or_else(|| corrupt("missing chunk"))?;
            bytes.extend_from_slice(&chunk);
        }
        Ok(Some(decode(&bytes)?))
    }

    /// Replaces `table`'s statistics with `stats`, atomically (see the
    /// module docs).
    pub fn put(&mut self, table: &str, stats: &TableStats) -> Result<()> {
        let old = self.head(table)?;
        let generation = old.map_or(0, |h| h.generation.wrapping_add(1));
        // Chunks of a `put` a crash cut short may hold this generation.
        self.delete_chunks(table, old.map(|h| h.generation))?;
        let bytes = encode(stats);
        let chunks = bytes.chunks(CHUNK).collect::<Vec<_>>();
        let count = u16::try_from(chunks.len()).map_err(|_| corrupt("too many chunks"))?;
        for (i, chunk) in (0..count).zip(&chunks) {
            self.before_write()?;
            self.tree
                .insert(None, &chunk_key(table, generation, i), chunk)?;
        }
        let head = Head {
            generation,
            chunks: count,
        };
        self.before_write()?;
        self.tree.insert(None, &head_key(table), &head.encode())?;
        self.delete_chunks(table, Some(generation))
    }

    /// Deletes `table`'s statistics, if any.
    pub fn remove(&mut self, table: &str) -> Result<()> {
        self.before_write()?;
        self.tree.delete(None, &head_key(table))?;
        self.delete_chunks(table, None)
    }

    /// Deletes every chunk of `table` except those of generation `keep`.
    fn delete_chunks(&mut self, table: &str, keep: Option<u32>) -> Result<()> {
        let mut start = head_key(table);
        start.push(0);
        let mut end = head_key(table);
        end.push(1);
        let mut doomed = Vec::new();
        for entry in self
            .tree
            .range(Bound::Included(&start), Bound::Excluded(&end))?
        {
            let (key, _) = entry?;
            let generation = key
                .get(start.len()..start.len() + 4)
                .and_then(|g| <[u8; 4]>::try_from(g).ok())
                .map(u32::from_be_bytes);
            if generation.is_none() || generation != keep {
                doomed.push(key);
            }
        }
        for key in doomed {
            self.before_write()?;
            self.tree.delete(None, &key)?;
        }
        Ok(())
    }
}

/// Layout: format byte, rows (u64 LE), u16 index count, per index: name
/// (u32 length-prefixed), leaf pages (u64), height (u32), u16 prefix count
/// and the `n_diff` values (u64 each). All little-endian.
pub(crate) fn encode(stats: &TableStats) -> Vec<u8> {
    let mut out = vec![FORMAT];
    out.extend_from_slice(&stats.rows.to_le_bytes());
    out.extend_from_slice(&(stats.indexes.len() as u16).to_le_bytes());
    for idx in &stats.indexes {
        out.extend_from_slice(&(idx.name.len() as u32).to_le_bytes());
        out.extend_from_slice(idx.name.as_bytes());
        out.extend_from_slice(&idx.leaf_pages.to_le_bytes());
        out.extend_from_slice(&(idx.height as u32).to_le_bytes());
        out.extend_from_slice(&(idx.n_diff.len() as u16).to_le_bytes());
        for d in &idx.n_diff {
            out.extend_from_slice(&d.to_le_bytes());
        }
    }
    out
}

struct Reader<'a>(&'a [u8]);

impl<'a> Reader<'a> {
    fn take(&mut self, n: usize) -> Result<&'a [u8]> {
        if self.0.len() < n {
            return Err(corrupt("truncated"));
        }
        let (head, tail) = self.0.split_at(n);
        self.0 = tail;
        Ok(head)
    }

    fn array<const N: usize>(&mut self) -> Result<[u8; N]> {
        <[u8; N]>::try_from(self.take(N)?).map_err(|_| corrupt("truncated"))
    }

    fn u16(&mut self) -> Result<u16> {
        Ok(u16::from_le_bytes(self.array()?))
    }

    fn u32(&mut self) -> Result<u32> {
        Ok(u32::from_le_bytes(self.array()?))
    }

    fn u64(&mut self) -> Result<u64> {
        Ok(u64::from_le_bytes(self.array()?))
    }
}

pub(crate) fn decode(b: &[u8]) -> Result<TableStats> {
    let mut r = Reader(b);
    if r.array::<1>()? != [FORMAT] {
        return Err(corrupt("unsupported format version"));
    }
    let rows = r.u64()?;
    let nidx = r.u16()?;
    let mut indexes = Vec::new();
    for _ in 0..nidx {
        let len = r.u32()? as usize;
        let name = String::from_utf8(r.take(len)?.to_vec())
            .map_err(|_| corrupt("index name is not UTF-8"))?;
        let leaf_pages = r.u64()?;
        let height = r.u32()? as usize;
        let n = r.u16()?;
        let mut n_diff = Vec::new();
        for _ in 0..n {
            n_diff.push(r.u64()?);
        }
        indexes.push(IndexStats {
            name,
            leaf_pages,
            height,
            n_diff,
        });
    }
    if !r.0.is_empty() {
        return Err(corrupt("trailing bytes"));
    }
    Ok(TableStats { rows, indexes })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_util::tmp;
    use rustql_storage::StorageOptions;

    fn stats(indexes: usize, columns: usize) -> TableStats {
        TableStats {
            rows: 12345,
            indexes: (0..indexes)
                .map(|i| IndexStats {
                    name: format!("index_{i}_é"),
                    leaf_pages: 7 + i as u64,
                    height: 2,
                    n_diff: (1..=columns as u64).collect(),
                })
                .collect(),
        }
    }

    #[test]
    fn encoding_roundtrip_and_corruption() {
        let s = stats(3, 4);
        let bytes = encode(&s);
        assert_eq!(decode(&bytes).unwrap(), s);
        for cut in 0..bytes.len() {
            assert!(decode(&bytes[..cut]).is_err(), "cut {cut}");
        }
        let mut bad = bytes.clone();
        bad[0] = 9;
        assert!(decode(&bad).is_err());
        let mut extra = bytes;
        extra.push(0);
        assert!(decode(&extra).is_err());
    }

    #[test]
    fn store_put_get_remove_in_chunks() {
        let (_g, p) = tmp();
        let pool = BufferPool::open(&p, StorageOptions::default()).unwrap();
        let mut store = StatsStore::create(Arc::clone(&pool)).unwrap();
        // Several chunks: 64 indexes of 16 prefixes is about 9 KB.
        let big = stats(64, 16);
        assert!(encode(&big).len() > 2 * CHUNK);
        let small = stats(1, 1);
        assert_eq!(store.get("t").unwrap(), None);
        store.put("T", &big).unwrap();
        store.put("t\u{1}", &small).unwrap();
        store.put("s", &small).unwrap();
        assert_eq!(store.get("t").unwrap(), Some(big.clone()));
        // Replacing leaves only the new generation's chunks.
        store.put("t", &small).unwrap();
        assert_eq!(store.get("t").unwrap(), Some(small.clone()));
        store.put("t", &big).unwrap();
        assert_eq!(store.get("t").unwrap(), Some(big.clone()));
        let entries = store.tree.iter().unwrap().count();
        let chunks = encode(&big).len().div_ceil(CHUNK);
        assert_eq!(entries, (1 + chunks) + 2 * 2);
        store.remove("t").unwrap();
        assert_eq!(store.get("t").unwrap(), None);
        assert_eq!(store.get("t\u{1}").unwrap(), Some(small.clone()));
        assert_eq!(store.get("s").unwrap(), Some(small));
        assert_eq!(store.tree.iter().unwrap().count(), 4);
        // Reopened from its meta page.
        let meta = store.meta_page();
        drop(store);
        let store = StatsStore::open(Arc::clone(&pool), meta).unwrap();
        assert_eq!(store.get("t").unwrap(), None);
        assert!(store.get("s").unwrap().is_some());
    }

    #[test]
    fn put_after_an_interrupted_put_cleans_up() {
        let (_g, p) = tmp();
        let pool = BufferPool::open(&p, StorageOptions::default()).unwrap();
        let mut store = StatsStore::create(pool).unwrap();
        let s = stats(2, 2);
        store.put("t", &s).unwrap();
        // A put cut short before its head switch: generation 1's chunk.
        store
            .tree
            .insert(None, &chunk_key("t", 1, 0), b"garbage")
            .unwrap();
        assert_eq!(store.get("t").unwrap(), Some(s.clone()));
        let s2 = stats(3, 1);
        store.put("t", &s2).unwrap();
        assert_eq!(store.get("t").unwrap(), Some(s2));
        assert_eq!(store.tree.iter().unwrap().count(), 2);
    }
}
