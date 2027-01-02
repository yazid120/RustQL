//! Crash tests over SQL: random statements and transactions on a `SimDisk`
//! whose I/O starts failing after a seeded number of file operations, then
//! a power loss and a reopen. Plus persistence tests on real files and
//! targeted crashes after DDL.
//!
//! `sql_random_crashes_match_model`, per seed:
//! - open on a fresh `SimDisk` (32 frames, checkpoint at 32 KiB of log) and
//!   create `t (id INT PRIMARY KEY, u INT UNIQUE, v VARCHAR(20), KEY (v))`
//!   before any failure point; every tenth seed also preloads 6000 rows
//!   and mixes in full scans, so dirty pages are evicted (see
//!   `EVICTION_EVERY`);
//! - arm `set_fail_after` with a seeded count, then run up to 40 units: an
//!   autocommitted statement, or a `BEGIN` block of 1 to 6 statements ending
//!   in `COMMIT` (75%) or `ROLLBACK`. Statements are inserts, updates and
//!   deletes by primary key or by `v`; a duplicate `id` or `u` must fail with
//!   1062 (and leaves the block open). The model takes a unit when its
//!   autocommitted statement or its `COMMIT` returns `Ok`;
//! - stop at the first injected failure, lose power and reopen;
//! - `SELECT id, u, v FROM t ORDER BY id` must equal the model, or the model
//!   plus the in-flight unit when the failure struck inside its commit (the
//!   database then reports itself broken: see `struck_in_commit`);
//! - open must have purged the whole history (no delete-marked record or
//!   stale index entry left), `check_indexes` must pass and the database
//!   must keep working.
//!
//! `RUSTQL_CRASH_SEEDS` sets the number of seeds (default 100);
//! `RUSTQL_CRASH_SEED` runs that single seed. Each failure names its seed.

use std::collections::BTreeMap;
use std::ops::Bound;

use rustql_storage::{FlushPolicy, ReadMode, SimDisk, StorageOptions};

use crate::database::{Database, QueryResult};
use crate::error::Error;
use crate::index::{check_indexes, open_tree};
use crate::session::Session;
use crate::test_util::{Lcg, open_sim, power_loss, tmp, try_open_sim};
use crate::value::Value;

const SEEDS: u64 = 100;
const MAX_UNITS: u64 = 40;
const MAX_BLOCK_STATEMENTS: u64 = 6;
/// The failure point is drawn from `0..OPS_PER_UNIT * units` file
/// operations (an autocommit costs about two, a log write and a sync;
/// rollbacks and failed statements usually none), so most seeds fail partway
/// and a few never fail before the final power loss.
const OPS_PER_UNIT: u64 = 6;
/// Every `EVICTION_EVERY`-th seed preloads `PRELOAD` rows (ids from 1000,
/// `u` NULL, `v` 20 characters from `p`), more pages than the 32 frames,
/// and its units sometimes scan the table: the scans evict dirty pages,
/// uncommitted ones included (steal), so failures strike inside statements
/// and rollbacks too.
const EVICTION_EVERY: u64 = 10;
const PRELOAD: i64 = 6000;
const IDS: u64 = 40;
const US: u64 = 40;
const VS: u64 = 8;

const BROKEN: &str =
    "ERROR 1105: Unknown error: database must be reopened after a failed commit or rollback";

/// `id -> (u, v)`.
type Model = BTreeMap<i64, (Option<i64>, Option<String>)>;

fn rows(mut r: Vec<QueryResult>) -> Vec<Vec<Value>> {
    match r.pop() {
        Some(QueryResult::Rows { rows, .. }) => rows,
        other => panic!("expected rows, got {other:?}"),
    }
}

fn q(db: &mut Database, sql: &str) -> Vec<Vec<Value>> {
    match db.execute(sql) {
        Ok(r) => rows(r),
        Err(e) => panic!("{sql}: {e}"),
    }
}

fn run(db: &mut Database, sql: &str) {
    if let Err(e) = db.execute(sql) {
        panic!("{sql}: {e}");
    }
}

fn t(s: &str) -> Value {
    Value::Text(s.to_string())
}

fn ints(v: &[i64]) -> Vec<Vec<Value>> {
    v.iter().map(|&i| vec![Value::Int(i)]).collect()
}

/// The model as `SELECT id, u, v FROM t ORDER BY id` returns it.
fn expected(model: &Model) -> Vec<Vec<Value>> {
    model
        .iter()
        .map(|(&id, (u, v))| {
            vec![
                Value::Int(id),
                u.map_or(Value::Null, Value::Int),
                v.as_ref().map_or(Value::Null, |s| t(s)),
            ]
        })
        .collect()
}

fn sql_int(u: Option<i64>) -> String {
    u.map_or("NULL".to_string(), |u| u.to_string())
}

fn sql_text(v: &Option<String>) -> String {
    v.as_ref().map_or("NULL".to_string(), |v| format!("'{v}'"))
}

/// Whether another row than `except` holds `u`.
fn u_taken(view: &Model, u: Option<i64>, except: Option<i64>) -> bool {
    u.is_some()
        && view
            .iter()
            .any(|(&id, (ru, _))| Some(id) != except && *ru == u)
}

fn random_u(rng: &mut Lcg) -> Option<i64> {
    if rng.next(8) == 0 {
        None
    } else {
        Some(rng.next(US) as i64)
    }
}

fn random_v(rng: &mut Lcg) -> Option<String> {
    if rng.next(8) == 0 {
        None
    } else {
        Some(format!("v{}", rng.next(VS)))
    }
}

/// An existing id three times in four (when there is one), else any id.
fn pick_id(rng: &mut Lcg, view: &Model) -> i64 {
    if view.is_empty() || rng.next(4) == 0 {
        rng.next(IDS) as i64
    } else {
        *view
            .keys()
            .nth(rng.next(view.len() as u64) as usize)
            .expect("index below len")
    }
}

/// A random write statement. Applies it to `view` when it should succeed
/// and returns `(sql, should_succeed)`; a statement that should fail
/// (duplicate `id` or `u`) must fail with 1062 and leaves `view` alone.
fn statement(rng: &mut Lcg, view: &mut Model) -> (String, bool) {
    match rng.next(10) {
        0..=3 => {
            let id = rng.next(IDS) as i64;
            let (u, v) = (random_u(rng), random_v(rng));
            let sql = format!(
                "INSERT INTO t VALUES ({id}, {}, {})",
                sql_int(u),
                sql_text(&v)
            );
            let ok = !view.contains_key(&id) && !u_taken(view, u, None);
            if ok {
                view.insert(id, (u, v));
            }
            (sql, ok)
        }
        4 | 5 => {
            let id = pick_id(rng, view);
            let (u, v) = (random_u(rng), random_v(rng));
            let sql = format!(
                "UPDATE t SET u = {}, v = {} WHERE id = {id}",
                sql_int(u),
                sql_text(&v)
            );
            let ok = !view.contains_key(&id) || !u_taken(view, u, Some(id));
            if let Some(row) = view.get_mut(&id).filter(|_| ok) {
                *row = (u, v);
            }
            (sql, ok)
        }
        6 => {
            // Several rows at once, found through the index on `v`.
            let from = format!("v{}", rng.next(VS));
            let to = random_v(rng);
            let sql = format!("UPDATE t SET v = {} WHERE v = '{from}'", sql_text(&to));
            for (_, v) in view.values_mut() {
                if v.as_deref() == Some(from.as_str()) {
                    *v = to.clone();
                }
            }
            (sql, true)
        }
        7 | 8 => {
            let id = pick_id(rng, view);
            view.remove(&id);
            (format!("DELETE FROM t WHERE id = {id}"), true)
        }
        _ => {
            let v = format!("v{}", rng.next(VS));
            view.retain(|_, (_, rv)| rv.as_deref() != Some(v.as_str()));
            (format!("DELETE FROM t WHERE v = '{v}'"), true)
        }
    }
}

/// Whether `e` comes from the injected I/O failure (directly, or as the
/// refusal of a database broken by it).
fn is_injected(e: &Error) -> bool {
    matches!(
        e,
        Error::Storage(rustql_storage::Error::Io(_) | rustql_storage::Error::WalPoisoned)
    ) || e.to_string() == BROKEN
}

/// After a failed committing statement (an autocommitted write or a
/// `COMMIT`): whether the failure struck inside the commit. A failed commit
/// breaks the database; a statement that failed before its commit is rolled
/// back and leaves the database usable, unless that rollback failed too
/// (then the unit is absent all the same, so allowing it is only weaker).
fn struck_in_commit(db: &mut Session<'_>) -> bool {
    matches!(db.execute("SELECT id FROM t WHERE id = -1"), Err(e) if e.to_string() == BROKEN)
}

/// Where the failure struck.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum FailedIn {
    /// Nowhere: power was lost after the last unit.
    Nothing,
    /// In an autocommitted statement (its run, rollback or commit).
    Autocommit,
    /// In `BEGIN` or a statement of a block.
    Block,
    /// In an autocommitted scan (outside any transaction).
    Read,
    /// In a block's `COMMIT`.
    Commit,
    /// In a block's `ROLLBACK`.
    Rollback,
}

#[derive(Default)]
struct Stats {
    failed: BTreeMap<String, usize>,
    in_flight_allowed: usize,
    in_flight_present: usize,
    committed_units: usize,
    /// Seeds that had history, a delete-marked record and a stale index
    /// entry before the crash.
    history_seen: usize,
}

fn sim_opts() -> StorageOptions {
    StorageOptions {
        frames: 32,
        flush: FlushPolicy::Sync,
        checkpoint_bytes: 32 * 1024,
    }
}

/// How a statement met the injected failure.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Struck {
    /// It ran and failed on I/O (in its run, rollback or commit).
    Here,
    /// It was refused, unrun: an earlier statement that failed with 1062
    /// broke the database because its rollback hit the I/O failure.
    Earlier,
}

/// Runs `sql`: `Ok` if it succeeded, or failed with 1062, as the model
/// predicts; `Err` on an injected failure. Panics on any other outcome.
fn step(
    db: &mut Session<'_>,
    sql: &str,
    should_succeed: bool,
    log: &[String],
) -> std::result::Result<(), Struck> {
    match db.execute(sql) {
        Ok(_) if should_succeed => Ok(()),
        Ok(_) => panic!(
            "{sql}: succeeded, the model expected 1062 ({})",
            log.join("; ")
        ),
        Err(e) if e.to_string() == BROKEN => Err(Struck::Earlier),
        Err(e) if is_injected(&e) => Err(Struck::Here),
        Err(Error::Sql { code: 1062, .. }) if !should_succeed => Ok(()),
        Err(e) => panic!("{sql}: {e} ({})", log.join("; ")),
    }
}

/// A full scan of the clustered index or of the index on `v`, whose count
/// must match `view`. `Err` on an injected failure.
fn scan(
    rng: &mut Lcg,
    db: &mut Session<'_>,
    view: &Model,
    log: &[String],
) -> std::result::Result<(), ()> {
    let (sql, want) = if rng.next(2) == 0 {
        ("SELECT COUNT(*) FROM t", view.len())
    } else {
        let n = view
            .values()
            .filter(|(_, v)| v.as_deref().is_some_and(|v| v < "q"))
            .count();
        ("SELECT COUNT(*) FROM t WHERE v < 'q'", n)
    };
    match db.execute(sql) {
        Ok(r) => {
            assert_eq!(
                rows(r),
                vec![vec![Value::Int(want as i64)]],
                "{sql} ({})",
                log.join("; ")
            );
            Ok(())
        }
        Err(e) if is_injected(&e) => Err(()),
        Err(e) => panic!("{sql}: {e} ({})", log.join("; ")),
    }
}

fn run_seed(seed: u64, stats: &mut Stats) {
    run_seed_with(seed, stats, 1);
}

/// `run_seed` over `nsess` sessions: unit `i` runs on session `i % nsess`.
/// With two, the other session reads while a block is open: it must see
/// the committed model only (no dirty read).
fn run_seed_with(seed: u64, stats: &mut Stats, nsess: usize) {
    let mut rng = Lcg(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) ^ 0x5EED);
    let disk = SimDisk::new(seed);
    let mut db = try_open_sim(&disk, sim_opts())
        .unwrap_or_else(|e| panic!("seed {seed}: initial open: {e}"));
    run(
        &mut db,
        "CREATE TABLE t (id INT PRIMARY KEY, u INT UNIQUE, v VARCHAR(20), KEY (v))",
    );

    let mut model = Model::new();
    let eviction = seed % EVICTION_EVERY == EVICTION_EVERY - 1;
    if eviction {
        for chunk in (0..PRELOAD).collect::<Vec<_>>().chunks(500) {
            let values: Vec<String> = chunk
                .iter()
                .map(|i| format!("({}, NULL, 'p{i:019}')", 1000 + i))
                .collect();
            run(
                &mut db,
                &format!("INSERT INTO t VALUES {}", values.join(", ")),
            );
            for i in chunk {
                model.insert(1000 + i, (None, Some(format!("p{i:019}"))));
            }
        }
    }

    let mut sess: Vec<Session<'_>> = (0..nsess).map(|_| db.session()).collect();
    let units = 1 + rng.next(MAX_UNITS);
    let fail_after = rng.next(OPS_PER_UNIT * units);
    disk.set_fail_after(Some(fail_after));

    let mut in_flight: Option<Model> = None;
    let mut failed = FailedIn::Nothing;
    let mut log: Vec<String> = Vec::new();
    'units: for unit in 0..units {
        log.clear();
        log.push(format!("unit {unit}"));
        let mut view = model.clone();
        let k = unit as usize % nsess;
        if eviction && rng.next(5) == 0 {
            log.push("scan".to_string());
            if scan(&mut rng, &mut sess[k], &view, &log).is_err() {
                failed = FailedIn::Read;
                break;
            }
            continue;
        }
        if rng.next(10) < 6 {
            let (sql, ok) = statement(&mut rng, &mut view);
            log.push(sql.clone());
            if let Err(struck) = step(&mut sess[k], &sql, ok, &log) {
                failed = FailedIn::Autocommit;
                if ok && struck == Struck::Here && struck_in_commit(&mut sess[k]) {
                    in_flight = Some(view);
                }
                break;
            }
            if ok {
                model = view;
                stats.committed_units += 1;
            }
            continue;
        }
        log.push("BEGIN".to_string());
        if step(&mut sess[k], "BEGIN", true, &log).is_err() {
            failed = FailedIn::Block;
            break;
        }
        for _ in 0..1 + rng.next(MAX_BLOCK_STATEMENTS) {
            if eviction && rng.next(4) == 0 {
                log.push("scan".to_string());
                if scan(&mut rng, &mut sess[k], &view, &log).is_err() {
                    failed = FailedIn::Block;
                    break 'units;
                }
                continue;
            }
            let before = view.clone();
            let (sql, ok) = statement(&mut rng, &mut view);
            log.push(sql.clone());
            if step(&mut sess[k], &sql, ok, &log).is_err() {
                failed = FailedIn::Block;
                break 'units;
            }
            if nsess == 2 {
                // The other session sees the committed rows only.
                log.push("other session count".to_string());
                match sess[1 - k].execute("SELECT COUNT(*) FROM t") {
                    Ok(r) => assert_eq!(
                        rows(r),
                        vec![vec![Value::Int(model.len() as i64)]],
                        "dirty or stale read ({})",
                        log.join("; ")
                    ),
                    Err(e) if is_injected(&e) => {
                        failed = FailedIn::Block;
                        break 'units;
                    }
                    Err(e) => panic!("{e} ({})", log.join("; ")),
                }
            }
            if !ok {
                assert_eq!(view, before);
            }
        }
        if rng.next(4) < 3 {
            log.push("COMMIT".to_string());
            match step(&mut sess[k], "COMMIT", true, &log) {
                Ok(()) => {}
                Err(Struck::Earlier) => {
                    failed = FailedIn::Block;
                    break;
                }
                Err(Struck::Here) => {
                    failed = FailedIn::Commit;
                    // A failed COMMIT always breaks the database.
                    assert!(struck_in_commit(&mut sess[k]), "{}", log.join("; "));
                    in_flight = Some(view);
                    break;
                }
            }
            model = view;
            stats.committed_units += 1;
        } else {
            log.push("ROLLBACK".to_string());
            if step(&mut sess[k], "ROLLBACK", true, &log).is_err() {
                failed = FailedIn::Rollback;
                break;
            }
        }
    }
    *stats.failed.entry(format!("{failed:?}")).or_default() += 1;
    if in_flight.is_some() {
        stats.in_flight_allowed += 1;
    }
    let ctx = format!(
        "seed {seed} (fail after {fail_after} ops, failed in {failed:?}, last: {})",
        log.join("; ")
    );

    // The sessions die with the power: their rollbacks fail.
    disk.set_fail_after(Some(0));
    drop(sess);
    power_loss(&disk, db);
    let mut db = try_open_sim(&disk, sim_opts()).unwrap_or_else(|e| panic!("{ctx}: reopen: {e}"));
    assert!(!db.in_transaction(), "{ctx}");
    assert_fully_purged(&db, "t", &ctx);
    let got = q(&mut db, "SELECT id, u, v FROM t ORDER BY id");
    let alt = in_flight.as_ref().map(expected);
    if got != expected(&model) {
        assert_eq!(
            Some(&got),
            alt.as_ref(),
            "{ctx}: recovered rows match neither the model nor the model plus the in-flight unit"
        );
        stats.in_flight_present += 1;
    }
    if let Err(e) = check_indexes(&db, "t") {
        panic!("{ctx}: {e}");
    }

    // The recovered database keeps working, its indexes included.
    run(&mut db, "DELETE FROM t WHERE id >= 0");
    run(&mut db, "INSERT INTO t VALUES (1, 1, 'after')");
    assert_eq!(
        q(&mut db, "SELECT id FROM t WHERE v = 'after'"),
        ints(&[1]),
        "{ctx}"
    );
    check_indexes(&db, "t").unwrap_or_else(|e| panic!("{ctx}: after recovery: {e}"));
    db.close().unwrap_or_else(|e| panic!("{ctx}: close: {e}"));
}

/// Open purges the whole history after recovery: no undo log is left, and
/// with it no delete-marked record and no stale index entry.
fn assert_fully_purged(db: &Database, table: &str, ctx: &str) {
    assert_eq!(db.shared.pool.history_len().unwrap(), 0, "{ctx}: history");
    let def = db.shared.lookup(table).unwrap();
    let tree = db.shared.tree(&def).unwrap();
    let live = tree
        .rows(Bound::Unbounded, Bound::Unbounded, ReadMode::Latest)
        .unwrap()
        .count();
    assert_eq!(
        tree.iter().unwrap().count(),
        live,
        "{ctx}: delete-marked records left"
    );
    for idx in &def.indexes {
        let entries = open_tree(&db.shared, idx).unwrap().iter().unwrap().count();
        assert_eq!(entries, live, "{ctx}: stale entries left in '{}'", idx.name);
    }
}

/// The seeds to run: `RUSTQL_CRASH_SEED` alone, or `0..RUSTQL_CRASH_SEEDS`
/// (default `default`).
fn seeds(default: u64) -> Vec<u64> {
    match std::env::var("RUSTQL_CRASH_SEED") {
        Ok(s) => vec![s.parse().expect("RUSTQL_CRASH_SEED is a number")],
        Err(_) => {
            let n = std::env::var("RUSTQL_CRASH_SEEDS")
                .map(|s| s.parse().expect("RUSTQL_CRASH_SEEDS is a number"))
                .unwrap_or(default);
            (0..n).collect()
        }
    }
}

#[test]
fn sql_random_crashes_match_model() {
    let seeds = seeds(SEEDS);
    let mut stats = Stats::default();
    for &seed in &seeds {
        // Every panic names its seed, including asserts whose own message
        // does not.
        let r =
            std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| run_seed(seed, &mut stats)));
        if let Err(panic) = r {
            eprintln!("sql crash test: seed {seed} failed (rerun with RUSTQL_CRASH_SEED={seed})");
            std::panic::resume_unwind(panic);
        }
    }
    eprintln!(
        "sql crash test: {} seeds; failed in {:?}; {} committed units; \
         in-flight unit allowed {} times, present {}",
        seeds.len(),
        stats.failed,
        stats.committed_units,
        stats.in_flight_allowed,
        stats.in_flight_present,
    );
    // Guards the coverage this test exists for (a short run may miss it).
    if seeds.len() >= 50 {
        assert!(
            stats.failed.get("Commit").copied().unwrap_or(0) > 0,
            "no seed's I/O failure struck inside a block's COMMIT"
        );
        assert!(
            stats.in_flight_present > 0,
            "no seed recovered the in-flight unit"
        );
    }
}

#[test]
fn two_session_crash_injection() {
    let seeds = seeds(SEEDS);
    let mut stats = Stats::default();
    for &seed in &seeds {
        let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            run_seed_with(seed, &mut stats, 2)
        }));
        if let Err(panic) = r {
            eprintln!(
                "two-session crash test: seed {seed} failed (rerun with RUSTQL_CRASH_SEED={seed})"
            );
            std::panic::resume_unwind(panic);
        }
    }
    eprintln!(
        "two-session crash test: {} seeds; failed in {:?}; {} committed units",
        seeds.len(),
        stats.failed,
        stats.committed_units,
    );
}

/// Seeds for `crash_with_history_then_reopen_purges`.
const HISTORY_SEEDS: u64 = 60;

/// Session `w` commits updates and deletes on an indexed table, then leaves
/// a transaction open; session `r` holds an RR view throughout, so purge
/// cannot reclaim the history. The power is lost at a seeded point. After
/// the reopen: the open transaction's changes are gone, the committed ones
/// present, no history is left, every tree passes `check_invariants` and
/// index scans equal table scans.
fn run_history_seed(seed: u64, stats: &mut Stats) {
    let mut rng = Lcg(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) ^ 0xC0DE);
    let disk = SimDisk::new(seed);
    let mut db = try_open_sim(&disk, sim_opts())
        .unwrap_or_else(|e| panic!("seed {seed}: initial open: {e}"));
    run(
        &mut db,
        "CREATE TABLE t (id INT PRIMARY KEY, u INT UNIQUE, v VARCHAR(20), KEY (v))",
    );
    let mut model = Model::new();
    for id in 0..(IDS as i64 / 2) {
        run(
            &mut db,
            &format!("INSERT INTO t VALUES ({id}, {id}, 'v{}')", id as u64 % VS),
        );
        model.insert(id, (Some(id), Some(format!("v{}", id as u64 % VS))));
    }
    let mut r = db.session();
    let mut w = db.session();
    run_s(&mut r, "BEGIN; SELECT COUNT(*) FROM t");
    // `r`'s view is made by this first read and kept until its transaction
    // ends (REPEATABLE READ), so the count stays `at_view` whatever `w`
    // commits afterwards.
    let at_view = model.len() as i64;

    // Committed while `r` holds its view, so purge cannot reclaim it: a
    // DELETE leaves a delete-marked record, an UPDATE of the indexed `v`
    // a stale index entry.
    for sql in [
        "DELETE FROM t WHERE id = 0",
        "DELETE FROM t WHERE id = 1",
        "UPDATE t SET v = 'v7' WHERE v = 'v2'",
    ] {
        run_s(&mut w, sql);
    }
    model.remove(&0);
    model.remove(&1);
    for (_, v) in model.values_mut() {
        if v.as_deref() == Some("v2") {
            *v = Some("v7".to_string());
        }
    }
    assert!(
        db.shared.pool.history_len().unwrap() > 0,
        "seed {seed}: no history"
    );
    let def = db.shared.lookup("t").unwrap();
    let live = model.len();
    assert!(
        db.shared.tree(&def).unwrap().iter().unwrap().count() > live,
        "seed {seed}: no delete-marked record"
    );
    for idx in &def.indexes {
        assert!(
            open_tree(&db.shared, idx).unwrap().iter().unwrap().count() > live,
            "seed {seed}: no stale entry in '{}'",
            idx.name
        );
    }
    stats.history_seen += 1;

    let units = 2 + rng.next(10);
    disk.set_fail_after(Some(rng.next(OPS_PER_UNIT * (units + 3))));
    let mut log: Vec<String> = Vec::new();
    let mut in_flight: Option<Model> = None;
    let mut failed = false;
    for unit in 0..units + 1 {
        log.clear();
        log.push(format!("unit {unit}"));
        let mut view = model.clone();
        let open_txn = unit == units;
        if open_txn {
            log.push("BEGIN".to_string());
            if step(&mut w, "BEGIN", true, &log).is_err() {
                failed = true;
                break;
            }
        }
        let (sql, ok) = if open_txn {
            // An UPDATE known to succeed (no unique column changes).
            let id = *view
                .keys()
                .nth(rng.next(view.len() as u64) as usize)
                .unwrap();
            view.get_mut(&id).unwrap().1 = Some("open".to_string());
            (format!("UPDATE t SET v = 'open' WHERE id = {id}"), true)
        } else {
            statement(&mut rng, &mut view)
        };
        log.push(sql.clone());
        if let Err(struck) = step(&mut w, &sql, ok, &log) {
            failed = true;
            if !open_txn && ok && struck == Struck::Here && struck_in_commit(&mut w) {
                in_flight = Some(view);
            }
            break;
        }
        if ok && !open_txn {
            model = view;
            stats.committed_units += 1;
        }
        // The reader's snapshot does not move.
        log.push("reader count".to_string());
        match r.execute("SELECT COUNT(*) FROM t") {
            Ok(res) => assert_eq!(
                rows(res),
                vec![vec![Value::Int(at_view)]],
                "reader's view moved ({})",
                log.join("; ")
            ),
            Err(e) if is_injected(&e) => {
                failed = true;
                break;
            }
            Err(e) => panic!("{e} ({})", log.join("; ")),
        }
    }
    *stats.failed.entry(format!("{failed}")).or_default() += 1;
    if !failed {
        // Disarmed: an eviction write of this check must not meet the
        // injected failure (the power loss below arms it again).
        disk.set_fail_after(None);
        // The open transaction's change is there before the crash.
        assert_eq!(
            rows(
                w.execute("SELECT COUNT(*) FROM t WHERE v = 'open'")
                    .unwrap()
            ),
            vec![vec![Value::Int(1)]],
            "seed {seed}: open txn's change missing"
        );
    }
    let ctx = format!("seed {seed} (failed {failed}, last: {})", log.join("; "));

    disk.set_fail_after(Some(0));
    drop((r, w));
    power_loss(&disk, db);
    let mut db = try_open_sim(&disk, sim_opts()).unwrap_or_else(|e| panic!("{ctx}: reopen: {e}"));
    assert!(!db.in_transaction(), "{ctx}");
    assert_fully_purged(&db, "t", &ctx);
    let got = q(&mut db, "SELECT id, u, v FROM t ORDER BY id");
    if got != expected(&model) {
        assert_eq!(
            Some(&got),
            in_flight.as_ref().map(expected).as_ref(),
            "{ctx}: recovered rows match neither the model nor the model plus the in-flight unit"
        );
    }
    check_indexes(&db, "t").unwrap_or_else(|e| panic!("{ctx}: {e}"));
    let def = db.shared.lookup("t").unwrap();
    db.shared.tree(&def).unwrap().check_invariants().unwrap();
    for idx in &def.indexes {
        open_tree(&db.shared, idx)
            .unwrap()
            .check_invariants()
            .unwrap();
    }
    // Index scans equal table scans.
    for v in 0..VS {
        let by_index = q(&mut db, &format!("SELECT id FROM t WHERE v = 'v{v}'"));
        let by_table: Vec<Vec<Value>> = got
            .iter()
            .filter(|row| row[2] == t(&format!("v{v}")))
            .map(|row| vec![row[0].clone()])
            .collect();
        assert_eq!(sorted(by_index), sorted(by_table), "{ctx}: v{v}");
    }
    for u in [0, 5, 17, 39] {
        let by_index = q(&mut db, &format!("SELECT id FROM t WHERE u = {u}"));
        let by_table: Vec<Vec<Value>> = got
            .iter()
            .filter(|row| row[1] == Value::Int(u))
            .map(|row| vec![row[0].clone()])
            .collect();
        assert_eq!(by_index, by_table, "{ctx}: u = {u}");
    }
    db.close().unwrap_or_else(|e| panic!("{ctx}: close: {e}"));
}

fn sorted(mut rows: Vec<Vec<Value>>) -> Vec<Vec<Value>> {
    rows.sort_by_key(|r| format!("{:?}", r[0]));
    rows
}

fn run_s(s: &mut Session<'_>, sql: &str) {
    if let Err(e) = s.execute(sql) {
        panic!("{sql}: {e}");
    }
}

#[test]
fn crash_with_history_then_reopen_purges() {
    let seeds = seeds(HISTORY_SEEDS);
    let mut stats = Stats::default();
    for &seed in &seeds {
        let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            run_history_seed(seed, &mut stats)
        }));
        if let Err(panic) = r {
            eprintln!(
                "history crash test: seed {seed} failed (rerun with RUSTQL_CRASH_SEED={seed})"
            );
            std::panic::resume_unwind(panic);
        }
    }
    eprintln!(
        "history crash test: {} seeds; failed {:?}; {} committed units",
        seeds.len(),
        stats.failed,
        stats.committed_units,
    );
    assert_eq!(stats.history_seen, seeds.len(), "every seed had history");
    if seeds.len() >= 50 {
        assert!(
            stats.failed.get("false").copied().unwrap_or(0) > 0,
            "no seed reached the end with its transaction open"
        );
        assert!(
            stats.failed.get("true").copied().unwrap_or(0) > 0,
            "no seed's I/O failure struck"
        );
    }
}

fn ids(db: &mut Database) -> Vec<Vec<Value>> {
    q(db, "SELECT id FROM t ORDER BY id")
}

#[test]
fn committed_txn_survives_reopen() {
    let (_g, p) = tmp();
    let mut db = Database::open(&p).unwrap();
    run(
        &mut db,
        "CREATE TABLE t (id INT PRIMARY KEY, u INT UNIQUE, v VARCHAR(20), KEY (v))",
    );
    run(
        &mut db,
        "BEGIN; INSERT INTO t VALUES (1, 10, 'a'), (2, 20, 'b'); \
         UPDATE t SET v = 'z' WHERE id = 2; COMMIT",
    );
    // Killed: no close, no drop.
    std::mem::forget(db);
    let mut db = Database::open(&p).unwrap();
    assert_eq!(
        q(&mut db, "SELECT id, u, v FROM t ORDER BY id"),
        vec![
            vec![Value::Int(1), Value::Int(10), t("a")],
            vec![Value::Int(2), Value::Int(20), t("z")],
        ]
    );
    assert_eq!(q(&mut db, "SELECT id FROM t WHERE v = 'z'"), ints(&[2]));
    check_indexes(&db, "t").unwrap();
    // And after a clean close.
    run(&mut db, "BEGIN; DELETE FROM t WHERE id = 1; COMMIT");
    db.close().unwrap();
    let mut db = Database::open(&p).unwrap();
    assert_eq!(ids(&mut db), ints(&[2]));
    check_indexes(&db, "t").unwrap();
    db.close().unwrap();
}

#[test]
fn rolled_back_txn_absent_after_reopen() {
    let (_g, p) = tmp();
    let mut db = Database::open(&p).unwrap();
    run(
        &mut db,
        "CREATE TABLE t (id INT PRIMARY KEY, u INT UNIQUE, v VARCHAR(20), KEY (v)); \
         INSERT INTO t VALUES (1, 10, 'a')",
    );
    run(
        &mut db,
        "BEGIN; INSERT INTO t VALUES (2, 20, 'b'); UPDATE t SET u = 11 WHERE id = 1; \
         DELETE FROM t WHERE id = 1; ROLLBACK",
    );
    std::mem::forget(db);
    let mut db = Database::open(&p).unwrap();
    assert_eq!(
        q(&mut db, "SELECT id, u, v FROM t"),
        vec![vec![Value::Int(1), Value::Int(10), t("a")]]
    );
    check_indexes(&db, "t").unwrap();
    // The rolled-back values are free.
    run(
        &mut db,
        "INSERT INTO t VALUES (2, 20, 'b'); BEGIN; INSERT INTO t VALUES (3, 30, 'c'); ROLLBACK",
    );
    db.close().unwrap();
    let mut db = Database::open(&p).unwrap();
    assert_eq!(ids(&mut db), ints(&[1, 2]));
    check_indexes(&db, "t").unwrap();
    db.close().unwrap();
}

#[test]
fn close_with_open_txn_rolls_back() {
    let (_g, p) = tmp();
    let mut db = Database::open(&p).unwrap();
    run(
        &mut db,
        "CREATE TABLE t (id INT PRIMARY KEY, u INT UNIQUE, v VARCHAR(20), KEY (v)); \
         INSERT INTO t VALUES (1, 10, 'a')",
    );
    run(
        &mut db,
        "BEGIN; INSERT INTO t VALUES (2, 20, 'b'); DELETE FROM t WHERE id = 1",
    );
    assert!(db.in_transaction());
    db.close().unwrap();
    let mut db = Database::open(&p).unwrap();
    assert!(!db.in_transaction());
    assert_eq!(ids(&mut db), ints(&[1]));
    check_indexes(&db, "t").unwrap();
    // Without autocommit, the implicitly opened transaction is rolled back too.
    run(
        &mut db,
        "SET autocommit = 0; INSERT INTO t VALUES (3, 30, 'c')",
    );
    assert!(db.in_transaction());
    db.close().unwrap();
    let mut db = Database::open(&p).unwrap();
    assert_eq!(ids(&mut db), ints(&[1]));
    db.close().unwrap();
}

#[test]
fn drop_table_then_crash_no_corruption() {
    for seed in 0..16 {
        let disk = SimDisk::new(seed);
        let mut db = open_sim(&disk, 32);
        run(
            &mut db,
            "CREATE TABLE keep (id INT PRIMARY KEY, u INT UNIQUE, v VARCHAR(20), KEY (v)); \
             CREATE TABLE t (id INT PRIMARY KEY, u INT UNIQUE, v VARCHAR(20), KEY (v))",
        );
        // Enough rows for multi-level trees, so the drop frees many pages.
        for i in 0..20 {
            let values: Vec<String> = (0..50)
                .map(|j| {
                    let n = i * 50 + j;
                    format!("({n}, {n}, 'v{}')", n % 13)
                })
                .collect();
            let values = values.join(", ");
            run(&mut db, &format!("INSERT INTO keep VALUES {values}"));
            run(&mut db, &format!("INSERT INTO t VALUES {values}"));
        }
        run(&mut db, "DROP TABLE t");
        // The crash comes right after the DROP's commit.
        power_loss(&disk, db);
        let mut db = open_sim(&disk, 32);
        assert_eq!(
            q(&mut db, "SHOW TABLES"),
            vec![vec![t("keep")]],
            "seed {seed}"
        );
        assert_eq!(
            q(&mut db, "SELECT COUNT(*) FROM keep"),
            vec![vec![Value::Int(1000)]],
            "seed {seed}"
        );
        assert_eq!(
            q(&mut db, "SELECT COUNT(*) FROM keep WHERE v = 'v3'"),
            vec![vec![Value::Int(77)]],
            "seed {seed}"
        );
        check_indexes(&db, "keep").unwrap_or_else(|e| panic!("seed {seed}: {e}"));
        // The freed pages are reused without damaging `keep`.
        run(
            &mut db,
            "CREATE TABLE t (id INT PRIMARY KEY, u INT UNIQUE, v VARCHAR(20), KEY (v))",
        );
        for i in 0..20 {
            let values: Vec<String> = (0..50)
                .map(|j| format!("({}, {}, 'w')", i * 50 + j, i * 50 + j))
                .collect();
            run(
                &mut db,
                &format!("INSERT INTO t VALUES {}", values.join(", ")),
            );
        }
        check_indexes(&db, "t").unwrap_or_else(|e| panic!("seed {seed}: {e}"));
        check_indexes(&db, "keep").unwrap_or_else(|e| panic!("seed {seed}: {e}"));
        db.close().unwrap();
    }
}

#[test]
fn failed_create_index_then_crash() {
    for seed in 0..16 {
        let disk = SimDisk::new(seed);
        let mut db = open_sim(&disk, 32);
        run(
            &mut db,
            "CREATE TABLE t (id INT PRIMARY KEY, a INT, v VARCHAR(20))",
        );
        let values: Vec<String> = (0..400).map(|i| format!("({i}, {i}, 'v{i}')")).collect();
        run(
            &mut db,
            &format!("INSERT INTO t VALUES {}", values.join(", ")),
        );
        // The duplicate comes last, after most of the index is built.
        run(&mut db, "INSERT INTO t VALUES (400, 7, 'dup')");
        let e = db
            .execute("CREATE UNIQUE INDEX ua ON t (a)")
            .unwrap_err()
            .to_string();
        assert_eq!(e, "ERROR 1062: Duplicate entry '7' for key 'ua'");
        power_loss(&disk, db);
        let mut db = open_sim(&disk, 32);
        let show = q(&mut db, "SHOW INDEX FROM t");
        assert_eq!(show.len(), 1, "seed {seed}: {show:?}");
        assert_eq!(show[0][2], t("PRIMARY"));
        assert_eq!(
            q(&mut db, "SELECT COUNT(*) FROM t"),
            vec![vec![Value::Int(401)]]
        );
        check_indexes(&db, "t").unwrap_or_else(|e| panic!("seed {seed}: {e}"));
        // The table stays usable: a non-unique index on the same column.
        run(&mut db, "CREATE INDEX ia ON t (a)");
        assert_eq!(q(&mut db, "SELECT id FROM t WHERE a = 7"), ints(&[7, 400]));
        check_indexes(&db, "t").unwrap_or_else(|e| panic!("seed {seed}: {e}"));
        db.close().unwrap();
    }
}

/// Two writers' transactions are open side by side (no write lock keeps
/// them apart now) when the power is lost, while a third session commits
/// between their statements. After the reopen both open transactions'
/// changes are gone, the committed ones stay, the history is purged and
/// both new writers and purge work.
#[test]
fn two_writers_active_at_crash() {
    for seed in 0..16 {
        let ctx = format!("seed {seed}");
        let disk = SimDisk::new(seed);
        let mut db = open_sim(&disk, 32);
        // A guard: a wrong wait fails fast.
        db.set_lock_wait_timeout(std::time::Duration::from_secs(2));
        run(
            &mut db,
            "CREATE TABLE t (id INT PRIMARY KEY, v INT, KEY (v)); \
             INSERT INTO t VALUES (1, 1), (2, 2), (3, 3), (4, 4), (5, 5), (6, 6)",
        );
        let mut a = db.session();
        let mut b = db.session();
        let mut c = db.session();
        // Enough rows per writer to split pages, interleaved with the
        // other writer's.
        let bulk = |base: i64| -> String {
            let rows: Vec<String> = (0..150).map(|i| format!("({}, {i})", base + i)).collect();
            format!("INSERT INTO t VALUES {}", rows.join(", "))
        };
        run_s(&mut a, "BEGIN; UPDATE t SET v = 100 WHERE id = 1");
        run_s(&mut b, "BEGIN; UPDATE t SET v = 200 WHERE id = 3");
        run_s(&mut c, "UPDATE t SET v = 300 WHERE id = 5");
        run_s(&mut a, "DELETE FROM t WHERE id = 2");
        run_s(&mut b, "DELETE FROM t WHERE id = 4");
        run_s(&mut a, &bulk(1000));
        run_s(&mut b, &bulk(500));
        run_s(
            &mut c,
            "INSERT INTO t VALUES (7, 7); DELETE FROM t WHERE id = 6",
        );
        if seed % 2 == 1 {
            // Uncommitted pages reach the data file.
            db.shared.pool.checkpoint().unwrap();
        }
        // A's range ends at the supremum, past B's rows.
        run_s(&mut a, "UPDATE t SET v = v + 1 WHERE id >= 1000");
        run_s(&mut b, "INSERT INTO t VALUES (8, 8)");
        run_s(&mut c, "UPDATE t SET v = 70 WHERE id = 7");
        assert!(a.in_transaction() && b.in_transaction(), "{ctx}");
        disk.set_fail_after(Some(0));
        drop((a, b, c));
        power_loss(&disk, db);

        let mut db = open_sim(&disk, 32);
        assert!(!db.in_transaction(), "{ctx}");
        db.set_lock_wait_timeout(std::time::Duration::from_secs(2));
        assert_eq!(
            q(&mut db, "SELECT id, v FROM t ORDER BY id"),
            [(1, 1), (2, 2), (3, 3), (4, 4), (5, 300), (7, 70)]
                .iter()
                .map(|&(id, v)| vec![Value::Int(id), Value::Int(v)])
                .collect::<Vec<_>>(),
            "{ctx}"
        );
        assert_fully_purged(&db, "t", &ctx);
        check_indexes(&db, "t").unwrap_or_else(|e| panic!("{ctx}: {e}"));
        // Two writers again, then purge.
        let mut a = db.session();
        let mut b = db.session();
        run_s(
            &mut a,
            "BEGIN; DELETE FROM t WHERE id = 1; INSERT INTO t VALUES (9, 9)",
        );
        run_s(
            &mut b,
            "BEGIN; DELETE FROM t WHERE id = 3; INSERT INTO t VALUES (10, 10)",
        );
        run_s(&mut b, "COMMIT");
        run_s(&mut a, "COMMIT");
        drop((a, b));
        db.purge().unwrap();
        assert_fully_purged(&db, "t", &ctx);
        assert_eq!(db.shared.pool.lock_count(), 0, "{ctx}");
        assert_eq!(ids(&mut db), ints(&[2, 4, 5, 7, 9, 10]), "{ctx}");
        check_indexes(&db, "t").unwrap_or_else(|e| panic!("{ctx}: {e}"));
        db.close().unwrap();
    }
}

#[test]
fn v1_file_refused_by_database() {
    let (_g, p) = tmp();
    let mut hdr = vec![0u8; rustql_storage::PAGE_SIZE];
    hdr[0..8].copy_from_slice(b"RUSTQL\0\x01");
    hdr[8..12].copy_from_slice(&1u32.to_le_bytes());
    std::fs::write(&p, &hdr).unwrap();
    let e = Database::open(&p).err().expect("a v1 file is refused");
    assert_eq!(
        e.to_string(),
        "ERROR 1030: Got error from storage engine: \
         database file format 1 is from an older RustQL; recreate it"
    );
    // The file is left as it was.
    assert_eq!(std::fs::read(&p).unwrap(), hdr);
}

/// Review Focus 4: a crash anywhere in an `ANALYZE TABLE` leaves the
/// statistics it replaces or the ones it writes, never a mix, and the
/// table intact. The table's statistics span two chunks of the statistics
/// tree (36 indexes with long names), so a `put` makes several redo-only
/// mtrs. Its writes only reach the log buffer, so the statement does no
/// file I/O an injected I/O failure could strike: instead the store fails
/// after `k` tree writes, for each `k`, the log is then made durable (as a
/// later commit would) and power is lost, so recovery sees the log end at
/// each mtr boundary inside the `put`; until an `ANALYZE` makes every write.
#[test]
fn crash_during_analyze() {
    const ROWS: i64 = 600;
    let disk = SimDisk::new(42);
    let mut db = open_sim(&disk, 32);
    let indexes: Vec<String> = (0..36)
        .map(|i| {
            format!("INDEX index_with_a_rather_long_name_to_fill_the_statistics_{i:02} (a, b)")
        })
        .collect();
    run(
        &mut db,
        &format!(
            "CREATE TABLE t (id INT PRIMARY KEY, a INT, b INT, {})",
            indexes.join(", ")
        ),
    );
    let insert = |db: &mut Database, from: i64, to: i64| {
        let values: Vec<String> = (from..to)
            .map(|i| format!("({i}, {}, {})", i % 7, i % 13))
            .collect();
        run(db, &format!("INSERT INTO t VALUES {}", values.join(", ")));
    };
    insert(&mut db, 0, ROWS / 2);
    run(&mut db, "ANALYZE TABLE t");
    let first = db.shared.table_stats("t").expect("first statistics");
    // The record spans several chunks, so a put is several mtrs and the
    // crash points below fall between them.
    let chunks = db.shared.stats_chunks("t").expect("stored statistics");
    assert!(chunks >= 2, "statistics in {chunks} chunk(s)");
    insert(&mut db, ROWS / 2, ROWS);
    db.close().unwrap();

    let mut seen = (false, false);
    for k in 0.. {
        assert!(k < 100, "ANALYZE never finished");
        let mut db = open_sim(&disk, 32);
        // Each round starts from the first statistics.
        db.shared.save_stats("t", (*first).clone()).unwrap();
        db.shared.fail_stats_after(Some(k));
        let finished = match db.execute("ANALYZE TABLE t") {
            Ok(_) => true,
            Err(e) if e.code() == 1105 => false,
            Err(e) => panic!("fail after {k} writes: {e}"),
        };
        let wal = db.shared.pool.wal();
        wal.flush_to(wal.end_lsn()).unwrap();
        power_loss(&disk, db);
        let mut db = open_sim(&disk, 32);
        let got = db
            .shared
            .table_stats("t")
            .expect("statistics after the crash");
        assert_eq!(
            q(&mut db, "SELECT COUNT(*) FROM t"),
            vec![vec![Value::Int(ROWS)]],
            "fail after {k} writes"
        );
        check_indexes(&db, "t").unwrap_or_else(|e| panic!("fail after {k} writes: {e}"));
        if got == first {
            seen.0 = true;
        } else {
            // Not the first: the second, complete and correct.
            let def = db.shared.table_def("t").unwrap().unwrap();
            let second = crate::stats::analyze(&db.shared, &def).unwrap();
            assert_eq!(*got, second, "fail after {k} writes");
            assert_eq!(got.rows, ROWS as u64);
            seen.1 = true;
        }
        if finished {
            // Every write made and durable: the second statistics, also
            // in several chunks.
            assert_ne!(got, first);
            let chunks = db.shared.stats_chunks("t").expect("stored statistics");
            assert!(chunks >= 2, "statistics in {chunks} chunk(s)");
        }
        db.close().unwrap();
        if finished {
            break;
        }
    }
    assert_eq!(seen, (true, true));
}

/// A crash anywhere in a cascading `DELETE` leaves the parent and all its
/// children, or none of them. Parent 1 has 500 children of about 900 bytes
/// each, over more pages than the 32 frames hold, so the cascade evicts
/// dirty pages and the small checkpoint interval makes checkpoints inside
/// it; parent 2 has 10 children the delete must not touch. Per disk seed,
/// the failure is armed after `k` file operations for `k` = 0, `stride`,
/// 2 × `stride`, … (`stride` 3, 5, 7 or 11 by seed) until the delete
/// commits; each round loses power and reopens. Recovery must leave
/// (parent 1, 500 children) or (none, none), with the indexes consistent
/// and the history purged.
#[test]
fn crash_during_cascade() {
    const CHILDREN: i64 = 500;
    let count = |db: &mut Database, sql: &str| match q(db, sql).as_slice() {
        [row] => match row.as_slice() {
            [Value::Int(n)] => *n,
            other => panic!("{sql}: {other:?}"),
        },
        other => panic!("{sql}: {other:?}"),
    };
    for seed in 0..4u64 {
        let disk = SimDisk::new(seed);
        let mut db = try_open_sim(&disk, sim_opts()).unwrap();
        run(
            &mut db,
            "CREATE TABLE p (id INT PRIMARY KEY); \
             CREATE TABLE c (id INT PRIMARY KEY, pid INT, pad VARCHAR(1000), \
             CONSTRAINT f FOREIGN KEY (pid) REFERENCES p (id) ON DELETE CASCADE); \
             INSERT INTO p VALUES (1), (2)",
        );
        let pad = "x".repeat(900);
        for chunk in 0..CHILDREN / 50 {
            let values: Vec<String> = (chunk * 50..(chunk + 1) * 50)
                .map(|i| format!("({i}, 1, '{pad}')"))
                .collect();
            run(
                &mut db,
                &format!("INSERT INTO c VALUES {}", values.join(", ")),
            );
        }
        let values: Vec<String> = (0..10)
            .map(|i| format!("({}, 2, 'two')", 1000 + i))
            .collect();
        run(
            &mut db,
            &format!("INSERT INTO c VALUES {}", values.join(", ")),
        );
        db.close().unwrap();

        let stride = [3, 5, 7, 11][seed as usize];
        let mut failed_rounds = 0;
        for round in 0.. {
            let k = round * stride;
            let ctx = format!("seed {seed}, fail after {k}");
            assert!(round < 1000, "{ctx}: the delete never committed");
            let mut db = try_open_sim(&disk, sim_opts()).unwrap();
            disk.set_fail_after(Some(k));
            let committed = match db.execute("DELETE FROM p WHERE id = 1") {
                Ok(_) => true,
                Err(e) if is_injected(&e) => false,
                Err(e) => panic!("{ctx}: {e}"),
            };
            power_loss(&disk, db);
            let mut db = try_open_sim(&disk, sim_opts()).unwrap();
            let got = (
                count(&mut db, "SELECT COUNT(*) FROM p WHERE id = 1"),
                count(&mut db, "SELECT COUNT(*) FROM c WHERE pid = 1"),
            );
            assert!(got == (1, CHILDREN) || got == (0, 0), "{ctx}: {got:?}");
            if committed {
                assert_eq!(got, (0, 0), "{ctx}: a committed delete was lost");
            }
            assert_eq!(
                q(&mut db, "SELECT id FROM p WHERE id = 2"),
                ints(&[2]),
                "{ctx}"
            );
            assert_eq!(
                q(
                    &mut db,
                    "SELECT COUNT(*) FROM c WHERE pid = 2 AND pad = 'two'"
                ),
                ints(&[10]),
                "{ctx}"
            );
            assert_fully_purged(&db, "c", &ctx);
            check_indexes(&db, "p").unwrap_or_else(|e| panic!("{ctx}: {e}"));
            check_indexes(&db, "c").unwrap_or_else(|e| panic!("{ctx}: {e}"));
            db.close().unwrap();
            if got == (0, 0) {
                break;
            }
            failed_rounds += 1;
        }
        eprintln!("crash_during_cascade: seed {seed}, {failed_rounds} rounds before the commit");
        assert!(failed_rounds > 0, "seed {seed}: no crash struck the delete");
    }
}
