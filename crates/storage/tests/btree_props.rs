//! Randomized tests of the B+tree against `std::collections::BTreeMap`.
//!
//! Each test loops over fixed seeds and drives a tiny in-file xorshift RNG,
//! so failures are reproducible: assert messages carry the seed and op index.

use std::collections::BTreeMap;
use std::ops::Bound;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use rustql_storage::{BTree, BufferPool, DiskManager};

const SEEDS: u64 = 64;

type Entries = Vec<(Vec<u8>, Vec<u8>)>;

/// Unique temp file path, removed on drop.
struct TempPath(PathBuf);

impl TempPath {
    fn new(tag: &str) -> TempPath {
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        let n = COUNTER.fetch_add(1, Ordering::Relaxed);
        let name = format!("rustql-props-{}-{}-{}.db", std::process::id(), tag, n);
        TempPath(std::env::temp_dir().join(name))
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempPath {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

/// xorshift64* seeded through splitmix64 so small seeds give distinct streams.
struct Rng(u64);

impl Rng {
    fn new(seed: u64) -> Rng {
        let mut z = seed.wrapping_add(0x9E37_79B9_7F4A_7C15);
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^= z >> 31;
        Rng(if z == 0 { 1 } else { z })
    }

    fn next(&mut self) -> u64 {
        let mut x = self.0;
        x ^= x >> 12;
        x ^= x << 25;
        x ^= x >> 27;
        self.0 = x;
        x.wrapping_mul(0x2545_F491_4F6C_DD1D)
    }

    /// Value in `0..n` (n > 0), taken from the high 32 bits.
    fn below(&mut self, n: usize) -> usize {
        ((self.next() >> 32) as usize) % n
    }

    fn bytes(&mut self, len: usize) -> Vec<u8> {
        (0..len).map(|_| (self.next() >> 56) as u8).collect()
    }
}

fn new_tree(path: &Path, capacity: usize) -> BTree {
    let disk = DiskManager::open(path).expect("open disk");
    let pool = Arc::new(BufferPool::new(disk, capacity));
    BTree::create(pool).expect("create tree")
}

/// A small fixed key set (so deletes and re-inserts hit), lengths 0..64.
fn key_pool(rng: &mut Rng, n: usize) -> Vec<Vec<u8>> {
    (0..n)
        .map(|_| {
            let len = rng.below(64);
            rng.bytes(len)
        })
        .collect()
}

#[test]
fn matches_btreemap() {
    for seed in 0..SEEDS {
        let mut rng = Rng::new(seed);
        let keys = key_pool(&mut rng, 150);
        let tmp = TempPath::new("map");
        let mut tree = new_tree(tmp.path(), 8);
        let mut model: BTreeMap<Vec<u8>, Vec<u8>> = BTreeMap::new();
        let ops = 1 + rng.below(2000);

        for i in 0..ops {
            let key = &keys[rng.below(keys.len())];
            match rng.below(3) {
                0 => {
                    let vlen = rng.below(512);
                    let val = rng.bytes(vlen);
                    let got = tree.insert(key, &val).expect("insert");
                    let want = model.insert(key.clone(), val);
                    assert_eq!(got, want, "insert mismatch: seed {seed} op {i}");
                }
                1 => {
                    let got = tree.delete(key).expect("delete");
                    let want = model.remove(key);
                    assert_eq!(got, want, "delete mismatch: seed {seed} op {i}");
                }
                _ => {
                    let got = tree.get(key).expect("get");
                    let want = model.get(key).cloned();
                    assert_eq!(got, want, "get mismatch: seed {seed} op {i}");
                }
            }
        }

        let got: Entries = tree
            .iter()
            .expect("iter")
            .collect::<Result<_, _>>()
            .expect("iter item");
        let want: Entries = model.into_iter().collect();
        assert_eq!(got, want, "final iter mismatch: seed {seed} ({ops} ops)");
    }
}

fn random_bound(rng: &mut Rng, keys: &[Vec<u8>]) -> Bound<Vec<u8>> {
    match rng.below(4) {
        0 => Bound::Unbounded,
        1 => Bound::Included(keys[rng.below(keys.len())].clone()),
        2 => Bound::Excluded(keys[rng.below(keys.len())].clone()),
        _ => {
            // A key that is usually absent from the tree.
            let len = rng.below(64);
            Bound::Included(rng.bytes(len))
        }
    }
}

fn as_slice(b: &Bound<Vec<u8>>) -> Bound<&[u8]> {
    match b {
        Bound::Included(v) => Bound::Included(v.as_slice()),
        Bound::Excluded(v) => Bound::Excluded(v.as_slice()),
        Bound::Unbounded => Bound::Unbounded,
    }
}

/// True when the range is empty and `BTreeMap::range` could panic on it:
/// start > end, or equal bounds where either is `Excluded`.
fn is_empty_range(start: &Bound<Vec<u8>>, end: &Bound<Vec<u8>>) -> bool {
    match (start, end) {
        (Bound::Included(s), Bound::Included(e)) => s > e,
        (Bound::Included(s) | Bound::Excluded(s), Bound::Included(e) | Bound::Excluded(e)) => {
            s >= e
        }
        _ => false,
    }
}

#[test]
fn range_matches_btreemap() {
    for seed in 0..SEEDS {
        let mut rng = Rng::new(1_000 + seed);
        let keys = key_pool(&mut rng, 300);
        let tmp = TempPath::new("range");
        let mut tree = new_tree(tmp.path(), 8);
        let mut model: BTreeMap<Vec<u8>, Vec<u8>> = BTreeMap::new();

        let n = 50 + rng.below(1000);
        for _ in 0..n {
            let key = &keys[rng.below(keys.len())];
            let vlen = rng.below(512);
            let val = rng.bytes(vlen);
            tree.insert(key, &val).expect("insert");
            model.insert(key.clone(), val);
        }

        for q in 0..40 {
            let start = random_bound(&mut rng, &keys);
            let end = random_bound(&mut rng, &keys);
            let got: Entries = tree
                .range(as_slice(&start), as_slice(&end))
                .expect("range")
                .collect::<Result<_, _>>()
                .expect("range item");
            if is_empty_range(&start, &end) {
                assert!(
                    got.is_empty(),
                    "expected empty range: seed {seed} query {q} {start:?}..{end:?}"
                );
            } else {
                let want: Entries = model
                    .range::<[u8], _>((as_slice(&start), as_slice(&end)))
                    .map(|(k, v)| (k.clone(), v.clone()))
                    .collect();
                assert_eq!(
                    got, want,
                    "range mismatch: seed {seed} query {q} {start:?}..{end:?}"
                );
            }
        }
    }
}

#[test]
fn persists_across_reopen_without_flush() {
    let tmp = TempPath::new("persist");
    let count: u32 = 5_000;
    let key = |i: u32| format!("key-{i:08}").into_bytes();
    let val = |i: u32| {
        format!("value-{i}")
            .repeat(1 + (i % 7) as usize)
            .into_bytes()
    };

    let meta = {
        let disk = DiskManager::open(tmp.path()).expect("open disk");
        let pool = Arc::new(BufferPool::new(disk, 16));
        let mut tree = BTree::create(Arc::clone(&pool)).expect("create");
        for i in 0..count {
            tree.insert(&key(i), &val(i)).expect("insert");
        }
        tree.meta_page()
        // tree and pool dropped here without an explicit flush
    };

    let disk = DiskManager::open(tmp.path()).expect("reopen disk");
    let pool = Arc::new(BufferPool::new(disk, 16));
    let tree = BTree::open(pool, meta);
    for i in 0..count {
        assert_eq!(
            tree.get(&key(i)).expect("get"),
            Some(val(i)),
            "missing or wrong value for key {i}"
        );
    }
    let n = tree.iter().expect("iter").count();
    assert_eq!(n, count as usize);
}
