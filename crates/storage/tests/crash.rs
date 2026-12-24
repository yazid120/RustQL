//! Crash-injection property test: random transactions on a `SimDisk` whose
//! I/O starts failing after a seeded number of file operations, then a
//! power loss and a reopen. The recovered tree must hold exactly the
//! committed transactions.
//!
//! Two workloads share the harness (see `SMALL` and `EVICTION`): the brief's
//! small tree with frequent checkpoints, and a tree much larger than the
//! pool with rare checkpoints, so uncommitted dirty pages are evicted
//! (stolen) and failures strike inside inserts and deletes too.
//!
//! Per seed:
//! - open on a fresh `SimDisk` (32 frames, `FlushPolicy::Sync`, checkpoint
//!   at 64 KiB of log for `SMALL`, so checkpoints run too);
//! - create the tree (preloaded for `EVICTION`) in its own committed
//!   transaction and name it in the header's root pointer. This happens before any failure point, so the
//!   tree always exists after recovery; reopening through `root_pointer()`
//!   (rather than a remembered meta id) also checks that the header page is
//!   recovered;
//! - arm `set_fail_after` with a seeded count, then run up to 60
//!   transactions of 1 to 40 insert / overwrite / delete operations (keys
//!   0..500, values 1..=300 bytes for `SMALL`), each ending in commit (80%) or
//!   rollback. The model (`BTreeMap`) takes a transaction only when
//!   `commit()` returns `Ok`;
//! - stop at the first `Err` (the WAL poisons itself after an I/O failure),
//!   lose power, clear the failure point and reopen. If no failure struck,
//!   power is lost after the last transaction all the same;
//! - in 30% of seeds the reopen itself fails after a few file operations
//!   (a crash during recovery), followed by another power loss and a clean
//!   reopen;
//! - the tree must pass `check_invariants` and equal the model, or the
//!   model plus the in-flight transaction when the failure struck inside
//!   `commit()` (its `Commit` record may or may not have reached the disk).
//!
//! `RUSTQL_CRASH_SEEDS` sets the number of seeds (default 200 for `SMALL`,
//! 100 for `EVICTION`);
//! `RUSTQL_CRASH_SEED` runs that single seed. Each failure names its seed.

use std::collections::BTreeMap;
use std::sync::Arc;

use rustql_storage::{
    BTree, BufferPool, Error, FlushPolicy, PageId, Result, SimDisk, StorageOptions, Txn,
};

const MAX_TXNS: usize = 60;
const MAX_OPS: usize = 40;
const COMMIT_PERCENT: usize = 80;
const RECOVERY_CRASH_PERCENT: usize = 30;
/// A crash during recovery strikes within this many file operations.
const RECOVERY_FAIL_RANGE: usize = 12;

type Model = BTreeMap<Vec<u8>, Vec<u8>>;

/// The workload of one test.
struct Params {
    /// Seeds run unless `RUSTQL_CRASH_SEEDS` says otherwise.
    seeds: u64,
    /// Keys are drawn from `0..keys`.
    keys: u32,
    /// Values are 1..=max_value bytes.
    max_value: usize,
    checkpoint_bytes: u64,
    /// Keys `0..preload` are committed with the tree, before the failure
    /// point is armed.
    preload: u32,
    /// The failure point is drawn from `0..ops_per_txn * txns` file
    /// operations, so most seeds fail partway and some never fail before
    /// the final power loss.
    ops_per_txn: usize,
}

/// The brief's workload. The tree stays small enough to fit in the pool,
/// and checkpoints every 64 KiB of log keep pages clean: failures strike in
/// commit (a log write and sync, about two file operations), rollback,
/// checkpoints and recovery.
const SMALL: Params = Params {
    seeds: 200,
    keys: 500,
    max_value: 300,
    checkpoint_bytes: 64 * 1024,
    preload: 0,
    ops_per_txn: 4,
};

/// A tree far larger than the 32 frames (16 KiB pages) and a log that is
/// rarely checkpointed: uncommitted dirty pages are stolen (evicted to the
/// data file) mid-transaction, and failures also strike inside inserts and
/// deletes.
const EVICTION: Params = Params {
    seeds: 100,
    keys: 2000,
    max_value: 2000,
    checkpoint_bytes: 8 * 1024 * 1024,
    preload: 1000,
    ops_per_txn: 16,
};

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

fn key(i: u32) -> Vec<u8> {
    format!("k{i:04}").into_bytes()
}

fn try_open(p: &Params, disk: &SimDisk) -> Result<Arc<BufferPool>> {
    let opts = StorageOptions {
        frames: 32,
        flush: FlushPolicy::Sync,
        checkpoint_bytes: p.checkpoint_bytes,
    };
    BufferPool::open_with(
        Box::new(disk.file("data")),
        Box::new(disk.file("wal")),
        opts,
    )
}

/// Power loss: the pool writes nothing more (its `Drop` flush fails, and
/// so does the best-effort rollback of a transaction left open), then the
/// disk keeps only synced data plus a random part of the rest.
fn power_loss(disk: &SimDisk, pool: Arc<BufferPool>, tree: Option<BTree>, txn: Option<Txn>) {
    disk.set_fail_after(Some(0));
    drop(txn);
    drop(tree);
    drop(pool);
    disk.crash();
    disk.set_fail_after(None);
}

/// Where the failure struck.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum FailedIn {
    /// Nowhere: power was lost after the last transaction.
    Nothing,
    /// In an insert or delete (page eviction I/O).
    Op,
    /// Inside `rollback()`.
    Rollback,
    /// Inside `commit()`.
    Commit,
}

/// One transaction's operations, applied to `tree` and to `view` (the
/// model as the transaction sees it). Returns the first error.
fn run_ops(
    p: &Params,
    rng: &mut Rng,
    tree: &mut BTree,
    txn: &Txn,
    view: &mut Model,
    log: &mut Vec<String>,
) -> Result<()> {
    let n = 1 + rng.below(MAX_OPS);
    for _ in 0..n {
        match rng.below(3) {
            0 => {
                // Insert: any key (new or existing).
                let k = key(rng.below(p.keys as usize) as u32);
                let v = value(p, rng);
                log.push(format!("insert {} ({} bytes)", show(&k), v.len()));
                let got = tree.insert(Some(txn), &k, &v)?;
                assert_eq!(got, view.insert(k, v), "insert result ({})", log.join("; "));
            }
            1 => {
                // Overwrite: an existing key if there is one.
                let k = pick_existing(p, rng, view);
                let v = value(p, rng);
                log.push(format!("overwrite {} ({} bytes)", show(&k), v.len()));
                let got = tree.insert(Some(txn), &k, &v)?;
                assert_eq!(
                    got,
                    view.insert(k, v),
                    "overwrite result ({})",
                    log.join("; ")
                );
            }
            _ => {
                // Delete: an existing key three times in four.
                let k = if rng.below(4) == 0 {
                    key(rng.below(p.keys as usize) as u32)
                } else {
                    pick_existing(p, rng, view)
                };
                log.push(format!("delete {}", show(&k)));
                let got = tree.delete(Some(txn), &k)?;
                assert_eq!(got, view.remove(&k), "delete result ({})", log.join("; "));
            }
        }
    }
    Ok(())
}

/// A value of 1..=max_value random bytes.
fn value(p: &Params, rng: &mut Rng) -> Vec<u8> {
    let len = 1 + rng.below(p.max_value);
    rng.bytes(len)
}

fn pick_existing(p: &Params, rng: &mut Rng, view: &Model) -> Vec<u8> {
    if view.is_empty() {
        return key(rng.below(p.keys as usize) as u32);
    }
    view.keys()
        .nth(rng.below(view.len()))
        .expect("index below len")
        .clone()
}

fn show(k: &[u8]) -> String {
    String::from_utf8_lossy(k).into_owned()
}

fn contents(tree: &BTree) -> Result<Model> {
    tree.iter()?.collect()
}

/// Opens the tree named by the root pointer, checks its invariants and
/// compares it with `model` or, if given, `alt`.
fn verify(pool: &Arc<BufferPool>, model: &Model, alt: Option<&Model>, ctx: &str) -> BTree {
    let root = pool.root_pointer();
    assert_ne!(root, 0, "{ctx}: root pointer lost");
    let tree = BTree::open(Arc::clone(pool), PageId(root))
        .unwrap_or_else(|e| panic!("{ctx}: open tree: {e}"));
    if let Err(e) = tree.check_invariants() {
        panic!("{ctx}: invariants: {e}");
    }
    let got = contents(&tree).unwrap_or_else(|e| panic!("{ctx}: iter: {e}"));
    if got != *model && alt != Some(&got) {
        let diff = describe_diff(&got, model);
        panic!(
            "{ctx}: recovered tree ({} keys) matches neither the model ({} keys){}: {diff}",
            got.len(),
            model.len(),
            if alt.is_some() {
                " nor the model plus the in-flight transaction"
            } else {
                ""
            },
        );
    }
    tree
}

/// The first few keys where `got` and `want` differ.
fn describe_diff(got: &Model, want: &Model) -> String {
    let mut out = Vec::new();
    for k in got.keys().chain(want.keys()) {
        let (g, w) = (got.get(k), want.get(k));
        if g != w && out.len() < 8 {
            let len = |v: Option<&Vec<u8>>| v.map_or("absent".to_string(), |v| v.len().to_string());
            out.push(format!("{} got {} want {}", show(k), len(g), len(w)));
        }
    }
    out.dedup();
    out.join(", ")
}

/// Panics unless `e` comes from the injected I/O failure: any other error
/// during the run is a bug.
fn injected(seed: u64, e: &Error, log: &[String]) {
    if !matches!(e, Error::Io(_) | Error::WalPoisoned) {
        panic!("seed {seed}: unexpected error {e} ({})", log.join("; "));
    }
}

/// Outcome of one seed, for the summary line.
#[derive(Default)]
struct Stats {
    seeds: usize,
    no_failure: usize,
    failed_in_op: usize,
    failed_in_commit: usize,
    failed_in_rollback: usize,
    recovery_crashes: usize,
    recovery_crash_hit: usize,
    committed: usize,
}

fn run_seed(p: &Params, seed: u64, stats: &mut Stats) {
    let mut rng = Rng::new(seed);
    let disk = SimDisk::new(seed);
    let pool = try_open(p, &disk).unwrap_or_else(|e| panic!("seed {seed}: initial open: {e}"));

    // The tree is created, named and preloaded in a committed transaction
    // before any failure point, so it must exist after every recovery.
    let mut model = Model::new();
    let mut tree = {
        let txn = pool.begin();
        let mut t = BTree::create(Arc::clone(&pool), Some(&txn)).expect("create tree");
        pool.set_root_pointer(t.meta_page().0)
            .expect("set root pointer");
        for i in 0..p.preload {
            let v = value(p, &mut rng);
            t.insert(Some(&txn), &key(i), &v).expect("preload");
            model.insert(key(i), v);
        }
        txn.commit().expect("commit tree creation");
        t
    };

    let txns = 1 + rng.below(MAX_TXNS);
    let fail_after = rng.below(p.ops_per_txn * txns) as u64;
    disk.set_fail_after(Some(fail_after));

    let mut in_flight: Option<Model> = None;
    let mut failed = FailedIn::Nothing;
    let mut log: Vec<String> = Vec::new();
    // A transaction an operation failed in: still open at the power loss.
    let mut open_txn: Option<Txn> = None;
    for t in 0..txns {
        log.clear();
        log.push(format!("txn {t}"));
        let mut view = model.clone();
        // `begin` does no I/O: it cannot fail.
        let txn = pool.begin();
        if let Err(e) = run_ops(p, &mut rng, &mut tree, &txn, &mut view, &mut log) {
            injected(seed, &e, &log);
            failed = FailedIn::Op;
            open_txn = Some(txn);
            break;
        }
        if rng.below(100) < COMMIT_PERCENT {
            log.push("commit".to_string());
            match txn.commit() {
                Ok(()) => {
                    model = view;
                    stats.committed += 1;
                }
                Err(e) => {
                    injected(seed, &e, &log);
                    failed = FailedIn::Commit;
                    in_flight = Some(view);
                    break;
                }
            }
        } else {
            log.push("rollback".to_string());
            if let Err(e) = txn.rollback() {
                injected(seed, &e, &log);
                failed = FailedIn::Rollback;
                break;
            }
        }
    }
    match failed {
        FailedIn::Nothing => stats.no_failure += 1,
        FailedIn::Op => stats.failed_in_op += 1,
        FailedIn::Commit => stats.failed_in_commit += 1,
        FailedIn::Rollback => stats.failed_in_rollback += 1,
    }
    let ctx = format!(
        "seed {seed} (fail after {fail_after} ops, failed in {failed:?}, last: {})",
        log.join("; ")
    );

    power_loss(&disk, pool, Some(tree), open_txn);

    // A crash during recovery, then another power loss.
    if rng.below(100) < RECOVERY_CRASH_PERCENT {
        stats.recovery_crashes += 1;
        let n = rng.below(RECOVERY_FAIL_RANGE) as u64;
        disk.set_fail_after(Some(n));
        match try_open(p, &disk) {
            Ok(pool) => {
                // Recovery needed fewer operations: it must be right too.
                // Its outcome for the in-flight commit is now checkpointed,
                // so the next recovery must agree with it.
                let ctx = format!("{ctx}, recovery with {n} ops allowed");
                let tree = verify(&pool, &model, in_flight.as_ref(), &ctx);
                let got = contents(&tree).expect("iter");
                if in_flight.take().is_some_and(|alt| alt == got) {
                    model = got;
                }
                power_loss(&disk, pool, Some(tree), None);
            }
            Err(e) => {
                injected(seed, &e, &["recovery".to_string()]);
                stats.recovery_crash_hit += 1;
                disk.crash();
                disk.set_fail_after(None);
            }
        }
    }

    let pool = try_open(p, &disk).unwrap_or_else(|e| panic!("{ctx}: reopen: {e}"));
    let tree = verify(&pool, &model, in_flight.as_ref(), &ctx);

    // The recovered database keeps working.
    let mut tree = tree;
    let got = contents(&tree).expect("iter");
    let txn = pool.begin();
    tree.insert(Some(&txn), b"after", b"recovery")
        .expect("insert after recovery");
    txn.commit().expect("commit after recovery");
    tree.check_invariants().expect("invariants after recovery");
    let mut want = got;
    want.insert(b"after".to_vec(), b"recovery".to_vec());
    assert_eq!(
        contents(&tree).expect("iter"),
        want,
        "{ctx}: after recovery"
    );
}

/// Runs every seed of `p` (or `RUSTQL_CRASH_SEED` alone) and prints a
/// summary line headed by `name`.
fn run_all(name: &str, p: &Params) -> Stats {
    let seeds: Vec<u64> = match std::env::var("RUSTQL_CRASH_SEED") {
        Ok(s) => vec![s.parse().expect("RUSTQL_CRASH_SEED is a number")],
        Err(_) => {
            let n = std::env::var("RUSTQL_CRASH_SEEDS")
                .map(|s| s.parse().expect("RUSTQL_CRASH_SEEDS is a number"))
                .unwrap_or(p.seeds);
            (0..n).collect()
        }
    };
    let mut stats = Stats {
        seeds: seeds.len(),
        ..Stats::default()
    };
    for &seed in &seeds {
        // Every panic names its seed, including asserts and `expect`s whose
        // own message does not.
        let run = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            run_seed(p, seed, &mut stats)
        }));
        if let Err(panic) = run {
            eprintln!("{name}: seed {seed} failed (rerun with RUSTQL_CRASH_SEED={seed})");
            std::panic::resume_unwind(panic);
        }
    }
    eprintln!(
        "{name}: {} seeds: I/O failed in an insert or delete {}, \
         in commit {}, in rollback {}, never {}; {} commits; \
         {} crashed recoveries attempted, {} struck",
        seeds.len(),
        stats.failed_in_op,
        stats.failed_in_commit,
        stats.failed_in_rollback,
        stats.no_failure,
        stats.committed,
        stats.recovery_crashes,
        stats.recovery_crash_hit,
    );
    stats
}

#[test]
fn random_crashes_match_committed_model() {
    let stats = run_all("small tree", &SMALL);
    // Guards the coverage this test exists for (a short run may miss it).
    if stats.seeds >= 50 {
        assert!(
            stats.failed_in_commit > 0,
            "no seed's I/O failure struck inside a commit"
        );
    }
}

/// Review focus: steal. Dirty pages of uncommitted transactions reach the
/// data file through eviction, then the transaction rolls back or the
/// power fails; recovery must undo them.
#[test]
fn random_crashes_during_eviction_match_model() {
    let stats = run_all("eviction", &EVICTION);
    // Guards the coverage this test exists for (a single seed may miss it).
    if std::env::var("RUSTQL_CRASH_SEED").is_err() {
        assert!(
            stats.failed_in_op > 0,
            "no seed's I/O failure struck inside an insert or delete"
        );
    }
}

/// How long the concurrent test waits for one of its threads before failing:
/// only a guard against a hang (a seed's threads finish in well under a
/// second), never the assertion.
const GUARD: std::time::Duration = std::time::Duration::from_secs(10);
/// Seeds of `concurrent_mtrs_crash_matches_model`.
const CONCURRENT_SEEDS: u64 = 12;
/// Threads (and tables) of `concurrent_mtrs_crash_matches_model`.
const CONCURRENT_THREADS: usize = 4;
/// Workload of each of its threads.
const CONCURRENT: Params = Params {
    seeds: CONCURRENT_SEEDS,
    keys: 300,
    max_value: 600,
    checkpoint_bytes: 256 * 1024,
    preload: 0,
    ops_per_txn: 4,
};

/// What one thread of the concurrent test ended with.
struct ThreadEnd {
    tree: BTree,
    model: Model,
    /// The model plus the transaction in flight when a failure struck
    /// inside its `commit()`.
    in_flight: Option<Model>,
    /// A transaction an operation failed in, still open.
    open_txn: Option<Txn>,
    /// The injected failure stopped the thread (it did not run out of
    /// transactions first).
    failed: bool,
    log: Vec<String>,
}

/// One thread of the concurrent test: random transactions on its own
/// table until the injected failure strikes (or `txns` are done).
fn run_thread(seed: u64, n: usize, mut tree: BTree, pool: Arc<BufferPool>) -> ThreadEnd {
    let p = &CONCURRENT;
    let mut rng = Rng::new(seed.wrapping_mul(31).wrapping_add(n as u64 + 1));
    let mut model = Model::new();
    let mut log = Vec::new();
    let txns = 1 + rng.below(MAX_TXNS);
    for t in 0..txns {
        log.clear();
        log.push(format!("thread {n} txn {t}"));
        let mut view = model.clone();
        let txn = pool.begin();
        if let Err(e) = run_ops(p, &mut rng, &mut tree, &txn, &mut view, &mut log) {
            injected(seed, &e, &log);
            return ThreadEnd {
                tree,
                model,
                in_flight: None,
                open_txn: Some(txn),
                failed: true,
                log,
            };
        }
        if rng.below(100) < COMMIT_PERCENT {
            log.push("commit".to_string());
            if let Err(e) = txn.commit() {
                injected(seed, &e, &log);
                return ThreadEnd {
                    tree,
                    model,
                    in_flight: Some(view),
                    open_txn: None,
                    failed: true,
                    log,
                };
            }
            model = view;
        } else {
            log.push("rollback".to_string());
            if let Err(e) = txn.rollback() {
                injected(seed, &e, &log);
                return ThreadEnd {
                    tree,
                    model,
                    in_flight: None,
                    open_txn: None,
                    failed: true,
                    log,
                };
            }
        }
    }
    ThreadEnd {
        tree,
        model,
        in_flight: None,
        open_txn: None,
        failed: false,
        log,
    }
}

/// Opens the table `meta`, checks its invariants and compares it with
/// `model` or, if given, `alt`.
fn verify_table(
    pool: &Arc<BufferPool>,
    meta: PageId,
    model: &Model,
    alt: Option<&Model>,
    ctx: &str,
) {
    let tree = BTree::open(Arc::clone(pool), meta).unwrap_or_else(|e| panic!("{ctx}: open: {e}"));
    if let Err(e) = tree.check_invariants() {
        panic!("{ctx}: invariants: {e}");
    }
    let got = contents(&tree).unwrap_or_else(|e| panic!("{ctx}: iter: {e}"));
    if got != *model && alt != Some(&got) {
        panic!(
            "{ctx}: recovered table ({} keys) matches neither its model ({} keys) nor the \
             model plus its in-flight transaction: {}",
            got.len(),
            model.len(),
            describe_diff(&got, model)
        );
    }
}

/// Four threads run random transactions, each on its own table, on one
/// `SimDisk` pool, so their mtrs (index changes, undo writes, commits,
/// rollbacks, checkpoints) interleave. The I/O starts failing after a
/// seeded number of operations; power is lost, and each recovered table
/// must equal its thread's committed model (or the model plus the
/// transaction whose `commit()` the failure struck).
#[test]
fn concurrent_mtrs_crash_matches_model() {
    let p = &CONCURRENT;
    let seeds: Vec<u64> = match std::env::var("RUSTQL_CRASH_SEED") {
        Ok(s) => vec![s.parse().expect("RUSTQL_CRASH_SEED is a number")],
        Err(_) => (0..p.seeds).collect(),
    };
    // Seeds whose failure stopped two or more threads mid-run: their mtrs
    // were interleaving when it struck.
    let mut overlapping_failures = 0;
    for &seed in &seeds {
        let disk = SimDisk::new(seed);
        let opts = StorageOptions {
            frames: 128,
            flush: FlushPolicy::Sync,
            checkpoint_bytes: p.checkpoint_bytes,
        };
        let open = || {
            BufferPool::open_with(
                Box::new(disk.file("data")),
                Box::new(disk.file("wal")),
                opts,
            )
        };
        let pool = open().unwrap_or_else(|e| panic!("seed {seed}: open: {e}"));
        // The tables are created in a committed transaction before the
        // failure point is armed: they exist after every recovery.
        let trees: Vec<BTree> = {
            let txn = pool.begin();
            let trees = (0..CONCURRENT_THREADS)
                .map(|_| BTree::create(Arc::clone(&pool), Some(&txn)).expect("create"))
                .collect();
            txn.commit().expect("commit creation");
            trees
        };
        let metas: Vec<PageId> = trees.iter().map(BTree::meta_page).collect();
        let mut rng = Rng::new(seed);
        let fail_after = rng.below(CONCURRENT_THREADS * p.ops_per_txn * MAX_TXNS) as u64;
        disk.set_fail_after(Some(fail_after));
        let handles: Vec<_> = trees
            .into_iter()
            .enumerate()
            .map(|(n, tree)| {
                let pool = Arc::clone(&pool);
                std::thread::spawn(move || run_thread(seed, n, tree, pool))
            })
            .collect();
        let ends: Vec<ThreadEnd> = handles
            .into_iter()
            .map(|h| {
                let deadline = std::time::Instant::now() + GUARD;
                while !h.is_finished() {
                    assert!(
                        std::time::Instant::now() < deadline,
                        "seed {seed}: a thread hung"
                    );
                    std::thread::sleep(std::time::Duration::from_millis(1));
                }
                h.join()
                    .unwrap_or_else(|_| panic!("seed {seed}: a thread panicked"))
            })
            .collect();
        let ctx = |n: usize| {
            format!(
                "seed {seed} (fail after {fail_after} ops), table {n}, last: {}",
                ends[n].log.join("; ")
            )
        };
        let ctxs: Vec<String> = (0..ends.len()).map(ctx).collect();
        if ends.iter().filter(|e| e.failed).count() >= 2 {
            overlapping_failures += 1;
        }
        let mut models = Vec::new();
        disk.set_fail_after(Some(0));
        for end in ends {
            drop(end.open_txn);
            drop(end.tree);
            models.push((end.model, end.in_flight));
        }
        power_loss(&disk, pool, None, None);
        let pool = open().unwrap_or_else(|e| panic!("seed {seed}: reopen: {e}"));
        for (n, (model, alt)) in models.iter().enumerate() {
            verify_table(&pool, metas[n], model, alt.as_ref(), &ctxs[n]);
        }
        // The recovered database keeps working.
        let mut t = BTree::open(Arc::clone(&pool), metas[0]).expect("open");
        let txn = pool.begin();
        t.insert(Some(&txn), b"after", b"recovery")
            .expect("insert after recovery");
        txn.commit().expect("commit after recovery");
        t.check_invariants().expect("invariants after recovery");
    }
    eprintln!(
        "concurrent: {} seeds, {overlapping_failures} with the failure striking two or more \
         running threads",
        seeds.len()
    );
    // Guards the coverage this test exists for (one seed may miss it).
    if seeds.len() > 1 {
        assert!(
            overlapping_failures > 0,
            "no seed's failure struck while two threads were running"
        );
    }
}
