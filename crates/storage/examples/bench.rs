//! Plain timing benchmark: `cargo run --release -p rustql-storage --example bench`.

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Instant;

use rustql_storage::{BTree, BufferPool, DiskManager, OsFile, Wal, log_path};

const N: u64 = 100_000;
const POOL_CAPACITY: usize = 1024;

/// Temp database file, removed on drop.
struct TempFile(PathBuf);

impl Drop for TempFile {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
        let _ = std::fs::remove_file(log_path(&self.0));
    }
}

fn temp_file(tag: &str) -> TempFile {
    let name = format!("rustql-bench-{}-{}.db", std::process::id(), tag);
    TempFile(std::env::temp_dir().join(name))
}

fn new_tree(file: &TempFile) -> BTree {
    let disk = DiskManager::open(&file.0).expect("open disk");
    let log = OsFile::open(log_path(&file.0)).expect("open log file");
    let wal = Arc::new(Wal::open(Box::new(log)).expect("open log"));
    let pool = Arc::new(BufferPool::new(disk, wal, POOL_CAPACITY));
    BTree::create(pool).expect("create tree")
}

/// xorshift64* pseudo-random stream.
struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        let mut x = self.0;
        x ^= x >> 12;
        x ^= x << 25;
        x ^= x >> 27;
        self.0 = x;
        x.wrapping_mul(0x2545_F491_4F6C_DD1D)
    }
}

fn report(name: &str, start: Instant) {
    let secs = start.elapsed().as_secs_f64();
    println!(
        "{name}: {N} ops in {secs:.3}s = {:.0} ops/sec",
        N as f64 / secs
    );
}

fn main() {
    let value = [0xABu8; 100];

    // Sequential inserts.
    let file = temp_file("seq");
    let mut tree = new_tree(&file);
    let t = Instant::now();
    for i in 0..N {
        tree.insert(&i.to_be_bytes(), &value).expect("insert");
    }
    report("insert_sequential_100k", t);
    drop(tree);
    drop(file);

    // Random inserts.
    let seed = 0x1234_5678_9ABC_DEF1;
    let file = temp_file("rand");
    let mut tree = new_tree(&file);
    let mut rng = Rng(seed);
    let t = Instant::now();
    for _ in 0..N {
        tree.insert(&rng.next().to_be_bytes(), &value)
            .expect("insert");
    }
    report("insert_random_100k", t);

    // Random gets: replay the insert stream so every probe hits.
    let mut rng = Rng(seed);
    let t = Instant::now();
    let mut hits = 0u64;
    for _ in 0..N {
        if tree.get(&rng.next().to_be_bytes()).expect("get").is_some() {
            hits += 1;
        }
    }
    report("get_random_100k", t);
    assert_eq!(hits, N, "every probed key was inserted");
}
