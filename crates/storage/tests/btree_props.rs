//! Randomized tests of the B+tree against `std::collections::BTreeMap`.
//!
//! Each test loops over fixed seeds and drives a tiny in-file xorshift RNG,
//! so failures are reproducible: assert messages carry the seed and op index.
//!
//! The trees run on a minimum-size pool (`MIN_CAPACITY` = 32 frames), so
//! most page accesses of a grown tree go through eviction and disk. The key pool
//! mixes short keys with 512..=1024-byte ones, so internal nodes hold few
//! cells and trees grow several levels deep with modest op counts.
//!
//! Cost control: `check_invariants` walks the whole tree, so seeds with at
//! most `SMALL_SEED_OPS` ops run it after every op, longer seeds every
//! `INVARIANT_STRIDE` ops (and once at the end). The full `iter()` plus one
//! random range are compared with the model every `COMPARE_EVERY` ops. Op
//! counts stay at most 2000 per seed.

use std::collections::BTreeMap;
use std::ops::Bound;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use rustql_storage::{BTree, BufferPool, MIN_CAPACITY, PageId, StorageOptions, log_path};

const SEEDS: u64 = 64;
const KEY_POOL: usize = 4_000;
/// Half of all key picks come from the first `HOT_KEYS` keys of the pool,
/// so deletes, gets and upserts hit existing keys despite the large pool.
const HOT_KEYS: usize = 200;
const MAX_ENTRY: usize = 4_000;
const SMALL_SEED_OPS: usize = 300;
const INVARIANT_STRIDE: usize = 50;
const COMPARE_EVERY: usize = 200;

type Entries = Vec<(Vec<u8>, Vec<u8>)>;
type Model = BTreeMap<Vec<u8>, Vec<u8>>;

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
        let _ = std::fs::remove_file(log_path(&self.0));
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

/// Opens the database at `path` with a pool of `capacity` frames and creates
/// a tree (`meta` = `None`) or reopens the one with meta page `meta`.
fn open_tree(path: &Path, capacity: usize, meta: Option<PageId>) -> (Arc<BufferPool>, BTree) {
    let opts = StorageOptions {
        frames: capacity,
        ..StorageOptions::default()
    };
    let pool = BufferPool::open(path, opts).expect("open pool");
    let tree = match meta {
        None => BTree::create(Arc::clone(&pool), None).expect("create tree"),
        Some(meta) => BTree::open(Arc::clone(&pool), meta).expect("open tree"),
    };
    (pool, tree)
}

/// Drops the tree and closes the pool, reporting flush errors. Returns the
/// tree's meta page for reopening.
fn close_tree(pool: Arc<BufferPool>, tree: BTree) -> PageId {
    let meta = tree.meta_page();
    drop(tree);
    assert_eq!(Arc::strong_count(&pool), 1, "pool still shared at close");
    pool.close().expect("close pool");
    meta
}

/// A fixed key set (so deletes and re-inserts can hit): one key in ten is
/// 512..=1024 bytes long, the rest 0..64 bytes.
fn key_pool(rng: &mut Rng, n: usize) -> Vec<Vec<u8>> {
    (0..n)
        .map(|_| {
            let len = if rng.below(10) == 0 {
                512 + rng.below(513)
            } else {
                rng.below(64)
            };
            rng.bytes(len)
        })
        .collect()
}

fn pick_key<'k>(rng: &mut Rng, keys: &'k [Vec<u8>]) -> &'k [u8] {
    let n = if rng.below(2) == 0 {
        HOT_KEYS.min(keys.len())
    } else {
        keys.len()
    };
    &keys[rng.below(n)]
}

/// A value for `key`: usually 0..512 bytes, one in eight times up to the
/// most that keeps `key + value <= MAX_ENTRY`.
fn value_for(rng: &mut Rng, key: &[u8]) -> Vec<u8> {
    let max = if rng.below(8) == 0 {
        MAX_ENTRY - key.len()
    } else {
        511
    };
    let len = rng.below(max + 1);
    rng.bytes(len)
}

fn random_bound(rng: &mut Rng, keys: &[Vec<u8>]) -> Bound<Vec<u8>> {
    match rng.below(4) {
        0 => Bound::Unbounded,
        1 => Bound::Included(pick_key(rng, keys).to_vec()),
        2 => Bound::Excluded(pick_key(rng, keys).to_vec()),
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

/// Checks one random range of `tree` against `model`.
fn check_range(tree: &BTree, model: &Model, rng: &mut Rng, keys: &[Vec<u8>], ctx: &str) {
    let start = random_bound(rng, keys);
    let end = random_bound(rng, keys);
    let got: Entries = tree
        .range(as_slice(&start), as_slice(&end))
        .expect("range")
        .collect::<Result<_, _>>()
        .expect("range item");
    if is_empty_range(&start, &end) {
        assert!(got.is_empty(), "expected empty range: {ctx}");
    } else {
        let want: Entries = model
            .range::<[u8], _>((as_slice(&start), as_slice(&end)))
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect();
        assert_eq!(got, want, "range mismatch: {ctx}");
    }
}

/// Compares the full `iter()` and one random range with the model.
fn check_all(tree: &BTree, model: &Model, rng: &mut Rng, keys: &[Vec<u8>], ctx: &str) {
    let got: Entries = tree
        .iter()
        .expect("iter")
        .collect::<Result<_, _>>()
        .expect("iter item");
    let want: Entries = model.iter().map(|(k, v)| (k.clone(), v.clone())).collect();
    assert_eq!(got, want, "iter mismatch: {ctx}");
    check_range(tree, model, rng, keys, ctx);
}

fn check_invariants(tree: &BTree, ctx: &str) {
    if let Err(e) = tree.check_invariants() {
        panic!("invariant violated: {ctx}: {e}");
    }
}

#[test]
fn matches_btreemap() {
    for seed in 0..SEEDS {
        let mut rng = Rng::new(seed);
        let keys = key_pool(&mut rng, KEY_POOL);
        let tmp = TempPath::new("map");
        let (mut pool, mut tree) = open_tree(tmp.path(), MIN_CAPACITY, None);
        let mut model = Model::new();
        let ops = 1 + rng.below(2000);
        let stride = if ops <= SMALL_SEED_OPS {
            1
        } else {
            INVARIANT_STRIDE
        };
        // Two of the seeds close and reopen pool and tree halfway through.
        let reopen_at = (seed % 32 == 5).then_some(ops / 2);

        for i in 0..ops {
            let ctx = format!("seed {seed} op {i}");
            if reopen_at == Some(i) {
                let meta = close_tree(pool, tree);
                (pool, tree) = open_tree(tmp.path(), MIN_CAPACITY, Some(meta));
                check_invariants(&tree, &ctx);
                check_all(&tree, &model, &mut rng, &keys, &format!("{ctx} (reopened)"));
            }
            let key = pick_key(&mut rng, &keys);
            match rng.below(3) {
                0 => {
                    let val = value_for(&mut rng, key);
                    let got = tree.insert(None, key, &val).expect("insert");
                    let want = model.insert(key.to_vec(), val);
                    assert_eq!(got, want, "insert mismatch: {ctx}");
                }
                1 => {
                    let got = tree.delete(None, key).expect("delete");
                    let want = model.remove(key);
                    assert_eq!(got, want, "delete mismatch: {ctx}");
                }
                _ => {
                    let got = tree.get(key).expect("get");
                    let want = model.get(key).cloned();
                    assert_eq!(got, want, "get mismatch: {ctx}");
                }
            }
            if (i + 1) % stride == 0 {
                check_invariants(&tree, &ctx);
            }
            if (i + 1) % COMPARE_EVERY == 0 {
                check_all(&tree, &model, &mut rng, &keys, &ctx);
            }
        }

        let ctx = format!("seed {seed} end ({ops} ops)");
        check_invariants(&tree, &ctx);
        check_all(&tree, &model, &mut rng, &keys, &ctx);
    }
}

#[test]
fn range_matches_btreemap() {
    for seed in 0..SEEDS {
        let mut rng = Rng::new(1_000 + seed);
        let keys = key_pool(&mut rng, KEY_POOL);
        let tmp = TempPath::new("range");
        let (_pool, mut tree) = open_tree(tmp.path(), MIN_CAPACITY, None);
        let mut model = Model::new();

        // Three inserts to one delete, so ranges also cross merged nodes.
        let n = 50 + rng.below(1000);
        for i in 0..n {
            let key = pick_key(&mut rng, &keys);
            if rng.below(4) == 0 {
                let got = tree.delete(None, key).expect("delete");
                assert_eq!(got, model.remove(key), "delete: seed {seed} op {i}");
            } else {
                let val = value_for(&mut rng, key);
                tree.insert(None, key, &val).expect("insert");
                model.insert(key.to_vec(), val);
            }
        }
        check_invariants(&tree, &format!("seed {seed} after build"));

        for q in 0..40 {
            check_range(
                &tree,
                &model,
                &mut rng,
                &keys,
                &format!("seed {seed} query {q}"),
            );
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
        let (_pool, mut tree) = open_tree(tmp.path(), 16, None);
        for i in 0..count {
            tree.insert(None, &key(i), &val(i)).expect("insert");
        }
        tree.meta_page()
        // tree and pool dropped here without an explicit flush
    };

    let (_pool, tree) = open_tree(tmp.path(), 16, Some(meta));
    for i in 0..count {
        assert_eq!(
            tree.get(&key(i)).expect("get"),
            Some(val(i)),
            "missing or wrong value for key {i}"
        );
    }
    let n = tree.iter().expect("iter").count();
    assert_eq!(n, count as usize);
    check_invariants(&tree, "after reopen");
}

/// Pages freed before a close are on the persisted free list: after
/// reopening, re-inserting the same amount of data reuses them instead of
/// growing the file.
#[test]
fn free_list_survives_reopen() {
    let tmp = TempPath::new("freelist");
    let key = |i: u32| format!("key-{i:08}").into_bytes();
    let val = |i: u32, generation: u8| {
        let mut v = vec![generation; 100];
        v[..4].copy_from_slice(&i.to_le_bytes());
        v
    };

    let (pool, mut tree) = open_tree(tmp.path(), 16, None);
    for i in 0..5_000u32 {
        tree.insert(None, &key(i), &val(i, 1)).expect("insert");
    }
    for i in 1_000..5_000u32 {
        assert_eq!(tree.delete(None, &key(i)).expect("delete"), Some(val(i, 1)));
    }
    check_invariants(&tree, "after deletes");
    let pages_before = pool.page_count();
    let meta = close_tree(pool, tree);

    let (pool, mut tree) = open_tree(tmp.path(), 16, Some(meta));
    assert_eq!(pool.page_count(), pages_before);
    check_invariants(&tree, "after reopen");
    for i in 0..5_000u32 {
        let want = (i < 1_000).then(|| val(i, 1));
        assert_eq!(tree.get(&key(i)).expect("get"), want, "key {i}");
    }
    let got: Entries = tree
        .iter()
        .expect("iter")
        .collect::<Result<_, _>>()
        .expect("iter item");
    let want: Entries = (0..1_000u32).map(|i| (key(i), val(i, 1))).collect();
    assert_eq!(got, want, "contents after reopen");

    for i in 1_000..5_000u32 {
        assert_eq!(
            tree.insert(None, &key(i), &val(i, 2)).expect("insert"),
            None
        );
    }
    let pages_after = pool.page_count();
    assert!(
        pages_after <= pages_before + 2,
        "file grew from {pages_before} to {pages_after} pages: free list lost"
    );
    check_invariants(&tree, "after re-inserts");
    let got: Entries = tree
        .iter()
        .expect("iter")
        .collect::<Result<_, _>>()
        .expect("iter item");
    let want: Entries = (0..5_000u32)
        .map(|i| (key(i), val(i, if i < 1_000 { 1 } else { 2 })))
        .collect();
    assert_eq!(got, want, "final contents");
    for i in (0..5_000u32).step_by(97) {
        let generation = if i < 1_000 { 1 } else { 2 };
        assert_eq!(tree.get(&key(i)).expect("get"), Some(val(i, generation)));
    }
}

/// Joins `h`, failing if it is still running after a 10 s guard (only a
/// guard against a hang, never the assertion).
fn join_within<T>(h: std::thread::JoinHandle<T>) -> T {
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    while !h.is_finished() {
        assert!(
            std::time::Instant::now() < deadline,
            "thread did not finish"
        );
        std::thread::sleep(std::time::Duration::from_millis(1));
    }
    h.join().expect("thread panicked")
}

/// `matches_btreemap` with 4 threads on one tree (optimistic writes,
/// pessimistic splits and merges racing). Each thread's keys end in its
/// own tag byte, so the threads' ranges are disjoint but interleaved
/// (they share leaves); each checks its own keys against its own model
/// as it goes. A shared range (tag `SHARED`) takes inserts and gets from
/// every thread: a key's value there is a function of the key, so a get
/// sees it or nothing, and the range ends as the union of the keys
/// inserted. At the end the whole tree is checked against the models.
#[test]
fn matches_btreemap_multithreaded() {
    const THREADS: u8 = 4;
    const SHARED: u8 = 0xFF;
    const OPS: usize = 1500;
    for seed in 0..4u64 {
        let mut rng = Rng::new(5_000 + seed);
        let keys = Arc::new(key_pool(&mut rng, KEY_POOL));
        let tmp = TempPath::new("mt");
        // Room for every thread's pins at once (a split pins its path).
        let (pool, tree) = open_tree(tmp.path(), 256, None);
        let meta = tree.meta_page();
        let tagged = |key: &[u8], tag: u8| [key, &[tag]].concat();
        let shared_value = |key: &[u8]| key.iter().rev().copied().take(300).collect::<Vec<u8>>();
        let handles: Vec<_> = (0..THREADS)
            .map(|tag| {
                let (pool, keys) = (Arc::clone(&pool), Arc::clone(&keys));
                std::thread::spawn(move || {
                    let mut tree = BTree::open(pool, meta).expect("open tree");
                    let mut rng = Rng::new(seed * 100 + u64::from(tag));
                    let mut model = Model::new();
                    let mut shared = std::collections::BTreeSet::new();
                    for i in 0..OPS {
                        let ctx = format!("seed {seed} thread {tag} op {i}");
                        // One byte short of the longest key: room for the tag.
                        let base = pick_key(&mut rng, &keys);
                        let base = &base[..base.len().min(1023)];
                        if rng.below(5) == 0 {
                            let key = tagged(base, SHARED);
                            let want = shared_value(&key);
                            if rng.below(2) == 0 {
                                let got = tree.insert(None, &key, &want).expect("insert");
                                assert!(got.is_none() || got == Some(want), "shared: {ctx}");
                                shared.insert(key);
                            } else {
                                let got = tree.get(&key).expect("get");
                                assert!(got.is_none() || got == Some(want), "shared: {ctx}");
                            }
                            continue;
                        }
                        let key = tagged(base, tag);
                        match rng.below(3) {
                            0 => {
                                let val = value_for(&mut rng, &key);
                                let got = tree.insert(None, &key, &val).expect("insert");
                                assert_eq!(got, model.insert(key, val), "insert: {ctx}");
                            }
                            1 => {
                                let got = tree.delete(None, &key).expect("delete");
                                assert_eq!(got, model.remove(&key), "delete: {ctx}");
                            }
                            _ => {
                                let got = tree.get(&key).expect("get");
                                assert_eq!(got, model.get(&key).cloned(), "get: {ctx}");
                            }
                        }
                    }
                    (model, shared)
                })
            })
            .collect();
        let mut want = Model::new();
        for h in handles {
            let (model, shared) = join_within(h);
            want.extend(model);
            for key in shared {
                let value = shared_value(&key);
                want.insert(key, value);
            }
        }
        let ctx = format!("seed {seed} end");
        check_invariants(&tree, &ctx);
        let got: Entries = tree
            .iter()
            .expect("iter")
            .collect::<Result<_, _>>()
            .expect("iter item");
        let want: Entries = want.into_iter().collect();
        assert_eq!(got.len(), want.len(), "entry count: {ctx}");
        assert!(got == want, "contents: {ctx}");
        // Page accounting: every page is exactly one of the header, the
        // transaction-system page, the tree's, or free (no transaction ran:
        // no undo pages). No free page is also the tree's.
        let mut used = tree.page_set().expect("tree pages");
        for p in pool.free_pages().expect("free pages") {
            assert!(used.insert(p), "free page {} is in use: {ctx}", p.0);
        }
        assert_eq!(
            2 + used.len() as u64,
            pool.page_count(),
            "page accounting: {ctx}"
        );
    }
}
