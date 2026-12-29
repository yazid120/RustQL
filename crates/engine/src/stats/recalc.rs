//! Automatic statistics recalculation (InnoDB's `innodb_stats_auto_recalc`):
//! each table counts the rows its statements changed since its last
//! analyze, in memory (reset on restart); past `max(1000, rows / 10)`
//! (`rows` from its statistics, 0 without), with auto-recalc on, the table
//! is queued for the database's statistics thread, `rustql-stats`, which
//! re-analyzes it in the background.
//!
//! The thread holds an `Arc<Shared>`. Per queued name it takes the schema
//! lock shared, looks the table up again (gone: skipped), analyzes it and
//! saves the result keeping the histograms stored at that moment
//! (`Shared::save_analyzed`). Every error is swallowed: statistics are
//! advisory, and a panic is contained: the schema lock and the queue entry
//! are released on unwind and the thread keeps serving. `Database::close`
//! and its `Drop` stop it (`stop`) and join it:
//! a table in progress is finished first, the rest of the queue dropped.
//!
//! Lock order: the recalc mutex is a leaf; nothing is taken while it is
//! held. The thread takes the schema lock with nothing held, and the
//! statistics mutex only to save (never across the scan).

use std::collections::{HashMap, HashSet, VecDeque};
use std::panic::AssertUnwindSafe;
#[cfg(test)]
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::thread::JoinHandle;

use crate::catalog::TableDef;
use crate::database::{Globals, Shared};
use crate::error::Result;

/// The fewest changed rows that trigger a recalculation.
const MIN_CHANGES: u64 = 1000;

/// The changed rows past which a table of `rows` estimated rows is
/// re-analyzed: `max(1000, rows / 10)`.
fn threshold(rows: u64) -> u64 {
    MIN_CHANGES.max(rows / 10)
}

#[derive(Default)]
struct State {
    /// Rows changed since the last analyze, by lowercased table name.
    changes: HashMap<String, u64>,
    /// Names queued or being analyzed: not queued again until done.
    pending: HashSet<String>,
    queue: VecDeque<String>,
    /// The thread is analyzing a table.
    busy: bool,
    stop: bool,
}

/// The change counters and the statistics thread's queue (see the module
/// docs).
pub(crate) struct Recalc {
    state: Mutex<State>,
    cv: Condvar,
    /// The server-wide settings, `@@innodb_stats_auto_recalc` among them.
    globals: Arc<Globals>,
    /// Test only: the next table the thread analyzes panics once it holds
    /// the schema lock.
    #[cfg(test)]
    pub(crate) panic_next: AtomicBool,
}

impl Recalc {
    /// Auto-recalc starts on, except in the engine's own unit tests, whose
    /// plans change only through an explicit `ANALYZE TABLE`.
    pub(crate) fn new(globals: Arc<Globals>) -> Recalc {
        Recalc {
            state: Mutex::new(State::default()),
            cv: Condvar::new(),
            globals,
            #[cfg(test)]
            panic_next: AtomicBool::new(false),
        }
    }

    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub(crate) fn auto(&self) -> bool {
        self.globals.auto_recalc()
    }

    pub(crate) fn set_auto(&self, on: bool) {
        self.globals.set_auto_recalc(on);
    }

    /// Adds `rows` to `name`'s counter; returns the new count.
    fn count(&self, name: &str, rows: u64) -> u64 {
        let mut st = self.lock();
        let c = st.changes.entry(name.to_string()).or_insert(0);
        *c = c.saturating_add(rows);
        *c
    }

    /// Queues `name` if its counter is still past `limit` and it is not
    /// pending already.
    fn queue_if_past(&self, name: &str, limit: u64) {
        let mut st = self.lock();
        let past = st.changes.get(name).is_some_and(|&c| c > limit);
        if past && !st.stop && st.pending.insert(name.to_string()) {
            st.queue.push_back(name.to_string());
            drop(st);
            self.cv.notify_all();
        }
    }

    /// Resets `name`'s counter (it was just analyzed, or dropped).
    pub(crate) fn reset(&self, name: &str) {
        self.lock().changes.remove(name);
    }

    /// Test only: whether nothing is queued or being analyzed.
    #[cfg(test)]
    fn idle(&self) -> bool {
        let st = self.lock();
        st.queue.is_empty() && !st.busy
    }

    /// Test only: whether the thread took the last queued name and is
    /// analyzing it (or waiting for the schema lock to).
    #[cfg(test)]
    fn taken(&self) -> bool {
        let st = self.lock();
        st.queue.is_empty() && st.busy
    }

    /// The next name to analyze, waiting for one; `None` once stopped.
    fn next(&self) -> Option<String> {
        let mut st = self.lock();
        loop {
            if st.stop {
                return None;
            }
            if let Some(name) = st.queue.pop_front() {
                st.busy = true;
                return Some(name);
            }
            st = self.cv.wait(st).unwrap_or_else(PoisonError::into_inner);
        }
    }

    /// `name` was analyzed (or skipped): it may be queued again.
    fn done(&self, name: &str) {
        let mut st = self.lock();
        st.busy = false;
        st.pending.remove(name);
    }

    /// Tells the thread to exit once the table in progress is done.
    pub(crate) fn stop(&self) {
        self.lock().stop = true;
        self.cv.notify_all();
    }
}

impl Shared {
    /// Counts `rows` changed rows of `def`'s table (after each successful
    /// INSERT, UPDATE or DELETE, its affected rows), queueing the table for
    /// the statistics thread once past the threshold with auto-recalc on.
    pub(crate) fn note_changes(&self, def: &Arc<TableDef>, rows: u64) {
        if rows == 0 {
            return;
        }
        let name = def.name.to_ascii_lowercase();
        let count = self.recalc.count(&name, rows);
        if count <= MIN_CHANGES || !self.recalc.auto() {
            return;
        }
        // The statistics mutex is taken with the recalc mutex released.
        let rows = self.table_stats(&name).map_or(0, |s| s.rows);
        self.recalc.queue_if_past(&name, threshold(rows));
    }

    /// Test only: whether the statistics thread has nothing to do.
    #[cfg(test)]
    pub(crate) fn stats_idle(&self) -> bool {
        self.recalc.idle()
    }

    /// Test only: whether the statistics thread is working on the last
    /// queued table.
    #[cfg(test)]
    pub(crate) fn stats_taken(&self) -> bool {
        self.recalc.taken()
    }
}

/// Starts the statistics thread of `shared`; it takes the schema lock as
/// session `owner` (allocated by the caller, so session ids stay
/// deterministic whatever the thread's start-up timing).
pub(crate) fn spawn(shared: Arc<Shared>, owner: u64) -> Result<JoinHandle<()>> {
    std::thread::Builder::new()
        .name("rustql-stats".to_string())
        .spawn(move || run(&shared, owner))
        .map_err(|e| {
            crate::error::Error::sql(
                1105,
                format!("Unknown error: cannot start the statistics thread: {e}"),
            )
        })
}

/// Marks a queued name done when dropped, so a panic while analyzing it
/// still clears the queue bookkeeping (`stats_idle`, a later re-queue).
struct Done<'a>(&'a Recalc, &'a str);

impl Drop for Done<'_> {
    fn drop(&mut self) {
        self.0.done(self.1);
    }
}

/// The schema lock held shared by `owner`, released when dropped, also
/// while unwinding from a panic (as `Exec::on_worker` releases a session's
/// locks): a panicking analyze never leaves DDL locked out.
struct SharedHold<'a>(&'a Shared, u64);

impl Drop for SharedHold<'_> {
    fn drop(&mut self) {
        self.0.schema.unlock_shared(self.1);
    }
}

fn run(shared: &Shared, owner: u64) {
    while let Some(name) = shared.recalc.next() {
        let _done = Done(&shared.recalc, &name);
        // Statistics are advisory: a panic in one table's analyze (printed
        // by the panic hook) is contained, and the thread keeps serving.
        let _ = std::panic::catch_unwind(AssertUnwindSafe(|| {
            recalc_table(shared, owner, &name);
        }));
    }
}

/// Re-analyzes table `name` under the schema lock (shared, as `owner`);
/// a table gone meanwhile is skipped, and every error swallowed.
fn recalc_table(shared: &Shared, owner: u64, name: &str) {
    if shared.is_broken()
        || shared
            .schema
            .lock_shared(owner, shared.lock_wait_timeout())
            .is_err()
    {
        return;
    }
    let _hold = SharedHold(shared, owner);
    #[cfg(test)]
    if shared.recalc.panic_next.swap(false, Ordering::SeqCst) {
        panic!("injected statistics thread panic");
    }
    shared.refresh_stats(name, false);
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::Ordering::SeqCst;
    use std::time::Duration;

    use crate::database::{Database, QueryResult};
    use crate::stats::PRIMARY;
    use crate::stats::histogram::Histogram;
    use crate::test_util::{join_in_time, tmp, wait_for};
    use crate::value::Value;

    fn rows_of(db: &Database, table: &str) -> Option<u64> {
        db.shared.table_stats(table).map(|s| s.rows)
    }

    /// Inserts rows `from..to` into `table (a, b, c)`, 500 per statement.
    fn insert(db: &mut Database, table: &str, from: i64, to: i64) {
        let mut start = from;
        while start < to {
            let end = (start + 500).min(to);
            let values: Vec<String> = (start..end)
                .map(|a| format!("({a}, {}, {})", a % 10, a % 3))
                .collect();
            db.execute(&format!("INSERT INTO {table} VALUES {}", values.join(", ")))
                .unwrap();
            start = end;
        }
    }

    fn create(db: &mut Database, table: &str) {
        db.execute(&format!(
            "CREATE TABLE {table} (a INT PRIMARY KEY, b INT, c INT, INDEX ib (b, c))"
        ))
        .unwrap();
    }

    fn one(db: &mut Database, sql: &str) -> Vec<Vec<Value>> {
        match db.execute(sql).unwrap().pop() {
            Some(QueryResult::Rows { rows, .. }) => rows,
            other => panic!("{sql}: {other:?}"),
        }
    }

    #[test]
    fn auto_recalc_after_threshold() {
        let (_g, p) = tmp();
        let mut db = Database::open(&p).unwrap();
        db.set_stats_auto_recalc(true);
        create(&mut db, "t");
        // One statement of 1 500 rows: past max(1000, 0).
        let values: Vec<String> = (0..1500).map(|a| format!("({a}, {a}, {a})")).collect();
        db.execute(&format!("INSERT INTO t VALUES {}", values.join(", ")))
            .unwrap();
        wait_for("background recalc of t", || rows_of(&db, "t") == Some(1500));
        db.close().unwrap();
    }

    #[test]
    fn no_recalc_below_threshold() {
        let (_g, p) = tmp();
        let mut db = Database::open(&p).unwrap();
        create(&mut db, "t");
        insert(&mut db, "t", 0, 5000);
        db.execute("ANALYZE TABLE t").unwrap();
        let before = db.shared.table_stats("t").unwrap();
        db.set_stats_auto_recalc(true);
        // 400 changes since the analyze: not past max(1000, rows / 10).
        insert(&mut db, "t", 5000, 5400);
        wait_for("the stats thread drains", || db.shared.stats_idle());
        assert_eq!(db.shared.table_stats("t"), Some(before.clone()));
        // 700 more: 1 100, past 1 000.
        insert(&mut db, "t", 5400, 6100);
        wait_for("background recalc of t", || {
            rows_of(&db, "t").is_some_and(|r| r != before.rows)
        });
        db.close().unwrap();
    }

    #[test]
    fn auto_recalc_off_by_sysvar() {
        let (_g, p) = tmp();
        let mut db = Database::open(&p).unwrap();
        // Unit tests start with it off.
        assert_eq!(
            one(&mut db, "SELECT @@innodb_stats_auto_recalc"),
            vec![vec![Value::Int(0)]]
        );
        db.execute("SET GLOBAL innodb_stats_auto_recalc = ON")
            .unwrap();
        assert_eq!(
            one(&mut db, "SELECT @@innodb_stats_auto_recalc"),
            vec![vec![Value::Int(1)]]
        );
        db.execute("SET GLOBAL innodb_stats_auto_recalc = 0")
            .unwrap();
        db.execute("SET GLOBAL innodb_stats_auto_recalc = 1")
            .unwrap();
        db.execute("SET GLOBAL innodb_stats_auto_recalc = OFF")
            .unwrap();
        assert_eq!(
            one(&mut db, "SELECT @@GLOBAL.innodb_stats_auto_recalc"),
            vec![vec![Value::Int(0)]]
        );
        for sql in [
            "SET SESSION innodb_stats_auto_recalc = ON",
            "SET innodb_stats_auto_recalc = ON",
        ] {
            assert_eq!(
                db.execute(sql).unwrap_err().to_string(),
                "ERROR 1229: Variable 'innodb_stats_auto_recalc' is a GLOBAL variable and should be set with SET GLOBAL",
                "{sql}"
            );
        }
        assert_eq!(
            db.execute("SET GLOBAL innodb_stats_auto_recalc = 2")
                .unwrap_err()
                .code(),
            1231
        );
        create(&mut db, "t");
        insert(&mut db, "t", 0, 2000);
        wait_for("the stats thread drains", || db.shared.stats_idle());
        assert_eq!(rows_of(&db, "t"), None);
        db.close().unwrap();
    }

    #[test]
    fn drop_while_recalc_pending() {
        let (_g, p) = tmp();
        let mut db = Database::open(&p).unwrap();
        create(&mut db, "t");
        insert(&mut db, "t", 0, 10);
        db.set_stats_auto_recalc(true);
        let def = db.shared.table_def("t").unwrap().unwrap();
        // Held exclusive, the schema lock keeps the thread waiting.
        let hook = db.shared.next_session_id();
        db.shared
            .schema
            .lock_exclusive(hook, Duration::from_secs(2))
            .unwrap();
        db.shared.note_changes(&def, 5000);
        wait_for("the thread takes t", || db.shared.stats_taken());
        std::thread::scope(|s| {
            let dropper = s.spawn(|| db.session().execute("DROP TABLE t").map(|_| ()));
            wait_for("DROP TABLE queues for the schema lock", || {
                db.shared.schema.exclusive_waiters() > 0
            });
            db.shared.schema.unlock_exclusive(hook);
            join_in_time(dropper).unwrap();
        });
        wait_for("the stats thread drains", || db.shared.stats_idle());
        assert_eq!(db.shared.table_stats("t"), None);
        // The thread still works.
        create(&mut db, "u");
        let values: Vec<String> = (0..1500).map(|a| format!("({a}, {a}, {a})")).collect();
        db.execute(&format!("INSERT INTO u VALUES {}", values.join(", ")))
            .unwrap();
        wait_for("background recalc of u", || rows_of(&db, "u") == Some(1500));
        db.close().unwrap();
    }

    #[test]
    fn create_index_refreshes_stats() {
        let (_g, p) = tmp();
        let mut db = Database::open(&p).unwrap();
        create(&mut db, "t");
        insert(&mut db, "t", 0, 100);
        db.execute("ANALYZE TABLE t UPDATE HISTOGRAM ON b").unwrap();
        db.execute("CREATE INDEX ic ON t (c)").unwrap();
        let s = db.shared.table_stats("t").unwrap();
        assert_eq!(s.index("ic").unwrap().n_diff, vec![3]);
        assert_eq!(s.histograms.len(), 1, "histograms kept");
        // DROP INDEX removes its statistics; re-made on other columns, the
        // same name gets fresh ones.
        db.execute("DROP INDEX ib ON t").unwrap();
        let s = db.shared.table_stats("t").unwrap();
        assert!(s.index("ib").is_none(), "{s:?}");
        assert_eq!(s.indexes.len(), 2);
        db.execute("CREATE INDEX ib ON t (a, c, b)").unwrap();
        let s = db.shared.table_stats("t").unwrap();
        assert_eq!(s.index("ib").unwrap().n_diff, vec![100, 100, 100]);
        assert_eq!(s.index(PRIMARY).unwrap().n_diff, vec![100]);

        // A table without statistics stays without.
        create(&mut db, "u");
        insert(&mut db, "u", 0, 100);
        db.execute("CREATE INDEX ic ON u (c)").unwrap();
        assert_eq!(db.shared.table_stats("u"), None);
        db.execute("DROP INDEX ic ON u").unwrap();
        assert_eq!(db.shared.table_stats("u"), None);
        db.close().unwrap();
    }

    #[test]
    fn recalc_save_keeps_concurrent_histogram_changes() {
        // The background thread's save takes the histograms stored at that
        // moment, not those read before its scan.
        let (_g, p) = tmp();
        let mut db = Database::open(&p).unwrap();
        create(&mut db, "t");
        insert(&mut db, "t", 0, 100);
        db.execute("ANALYZE TABLE t").unwrap();
        let def = db.shared.table_def("t").unwrap().unwrap();
        // Scanned before UPDATE HISTOGRAM, saved after: the histogram stays.
        let scanned = crate::stats::analyze(&db.shared, &def).unwrap();
        db.execute("ANALYZE TABLE t UPDATE HISTOGRAM ON b").unwrap();
        db.shared.save_analyzed("t", scanned).unwrap();
        let s = db.shared.table_stats("t").unwrap();
        assert_eq!(s.histograms.len(), 1);
        assert!(matches!(s.histograms[0].1, Histogram::Singleton { .. }));
        // Scanned before DROP HISTOGRAM, saved after: it is not brought back.
        let scanned = crate::stats::analyze(&db.shared, &def).unwrap();
        db.execute("ANALYZE TABLE t DROP HISTOGRAM ON b").unwrap();
        db.shared.save_analyzed("t", scanned).unwrap();
        assert!(db.shared.table_stats("t").unwrap().histograms.is_empty());
        db.close().unwrap();
    }

    #[test]
    fn stats_thread_panic_releases_schema_lock() {
        // A panic while the thread holds the schema lock shared releases it
        // (DDL still runs), clears the queue bookkeeping (the thread goes
        // idle, close returns) and leaves the thread serving.
        let (_g, p) = tmp();
        let mut db = Database::open(&p).unwrap();
        db.set_lock_wait_timeout(Duration::from_secs(1));
        create(&mut db, "t");
        db.shared.recalc.panic_next.store(true, SeqCst);
        db.set_stats_auto_recalc(true);
        insert(&mut db, "t", 0, 1500);
        wait_for("the injected panic", || {
            !db.shared.recalc.panic_next.load(SeqCst)
        });
        db.execute("CREATE TABLE u (a INT PRIMARY KEY)").unwrap();
        wait_for("the stats thread drains", || db.shared.stats_idle());
        assert_eq!(rows_of(&db, "t"), None);
        // The thread still works.
        create(&mut db, "v");
        insert(&mut db, "v", 0, 1500);
        wait_for("background recalc of v", || rows_of(&db, "v") == Some(1500));
        std::thread::scope(|s| {
            let closer = s.spawn(move || db.close());
            join_in_time(closer).unwrap();
        });
    }

    #[test]
    fn close_joins_stats_thread() {
        let (_g, p) = tmp();
        let mut db = Database::open(&p).unwrap();
        db.set_stats_auto_recalc(true);
        create(&mut db, "t");
        insert(&mut db, "t", 0, 3000);
        std::thread::scope(|s| {
            let closer = s.spawn(move || db.close());
            join_in_time(closer).unwrap();
        });
        // Whatever the thread finished is on disk, and the file opens.
        let db = Database::open(&p).unwrap();
        db.close().unwrap();
    }
}
