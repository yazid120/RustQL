//! The `Database` handle: opens a file and holds the state its sessions
//! share; statements run in sessions (see `session.rs`).

use std::collections::HashMap;
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError, RwLock, RwLockReadGuard, RwLockWriteGuard};
use std::thread::JoinHandle;
use std::time::Duration;

use rustql_storage::{BufferPool, FileIo, PageId, StorageOptions};

use crate::catalog::{Catalog, STATS_KEY, TableDef};
use crate::error::{Error, Result};
use crate::index::CatalogKeys;
use crate::locks::SchemaLock;
use crate::session::{Exec, Session, SessionState};
use crate::stats::TableStats;
use crate::stats::recalc::{self, Recalc};
use crate::stats::store::StatsStore;
use crate::value::Value;

/// The default lock-wait timeout (`innodb_lock_wait_timeout`'s default).
const DEFAULT_LOCK_WAIT_TIMEOUT: Duration = Duration::from_secs(50);

/// Settings shared by every database of a server: `innodb_stats_auto_recalc`
/// and the global `innodb_lock_wait_timeout`. A lone `Database` has its own;
/// an instance passes one `Globals` to all its databases (`Database::open_in`).
pub struct Globals {
    auto_recalc: AtomicBool,
    lock_wait_timeout: Mutex<Duration>,
}

impl Globals {
    /// The defaults: auto-recalc on (off in the engine's own unit tests,
    /// whose plans change only through an explicit `ANALYZE TABLE`), lock
    /// wait timeout 50 s.
    pub fn new() -> Arc<Globals> {
        Arc::new(Globals {
            auto_recalc: AtomicBool::new(!cfg!(test)),
            lock_wait_timeout: Mutex::new(DEFAULT_LOCK_WAIT_TIMEOUT),
        })
    }

    pub(crate) fn auto_recalc(&self) -> bool {
        self.auto_recalc.load(Ordering::SeqCst)
    }

    pub(crate) fn set_auto_recalc(&self, on: bool) {
        self.auto_recalc.store(on, Ordering::SeqCst);
    }

    pub(crate) fn lock_wait_timeout(&self) -> Duration {
        *self
            .lock_wait_timeout
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }

    pub(crate) fn set_lock_wait_timeout(&self, timeout: Duration) {
        *self
            .lock_wait_timeout
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = timeout;
    }
}

/// The outcome of one statement.
#[derive(Debug, Clone, PartialEq)]
pub enum QueryResult {
    Rows {
        columns: Vec<String>,
        rows: Vec<Vec<Value>>,
    },
    Affected {
        rows: u64,
    },
}

/// An open database. Statements run in sessions (`session`), or in the
/// default session the database owns (`execute`). They run in
/// transactions; the log makes each commit durable. Call `close` for a
/// clean shutdown; dropping a `Database` without it only rolls back the
/// default session's open transaction (the next open recovers from the
/// log).
///
/// A failed commit, rollback or statement rollback (or any error reporting
/// the log poisoned) leaves the database *broken*: what is on disk and in
/// memory may disagree, and a transaction may be left half undone. Every
/// later `execute`, in every session, then fails with ERROR 1105 (see
/// `broken_error`), `close` only releases the files, and the next open
/// recovers from the log.
pub struct Database {
    pub(crate) shared: Arc<Shared>,
    /// The statistics thread (`stats::recalc`); `None` once joined.
    stats_thread: Option<JoinHandle<()>>,
    /// The session `execute` runs in.
    default: SessionState,
    /// The shared lock-wait timeout the default session last followed; the
    /// session follows later changes only while it still holds this value
    /// (it has not run its own `SET innodb_lock_wait_timeout`).
    default_synced: Duration,
}

/// A foreign key that references a table: the `fk`th of `child`'s.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Referrer {
    /// Lowercased.
    pub(crate) child: String,
    /// Index into the child's `foreign_keys`.
    pub(crate) fk: usize,
}

/// The state every session shares.
pub(crate) struct Shared {
    pub(crate) pool: Arc<BufferPool>,
    pub(crate) catalog: Mutex<Catalog>,
    /// Table definitions by lowercased name, read through the catalog
    /// (see `table_def`); statements look tables up here, not in the
    /// catalog. Taken after the catalog mutex, and nothing is taken while
    /// it is held.
    defs: RwLock<HashMap<String, Arc<TableDef>>>,
    /// The reverse map of foreign keys (see `referencing`), built lazily,
    /// cleared with the definitions. Taken after `defs` is released.
    referrers: RwLock<Option<HashMap<String, Arc<Vec<Referrer>>>>>,
    pub(crate) name: String,
    /// Set by a failed commit, rollback or statement rollback, or by an
    /// error reporting the log poisoned; cleared only by reopening.
    broken: AtomicBool,
    pub(crate) schema: SchemaLock,
    /// The settings shared with the server's other databases.
    pub(crate) globals: Arc<Globals>,
    /// A value `Database::set_lock_wait_timeout` set that the default
    /// session has not yet been offered (`Database::execute` takes it).
    /// `SET GLOBAL` leaves it alone: it never reaches existing sessions.
    api_lock_wait_timeout: Mutex<Option<Duration>>,
    /// The next session id.
    next_session: AtomicU64,
    /// Each table's AUTO_INCREMENT and hidden row-id counters, by table
    /// tree (see `Counters`); nothing else is taken while it is held.
    counters: Mutex<HashMap<PageId, Counters>>,
    /// The statistics tree and a cache of what was read from it, by
    /// lowercased table name (`None`: the table has no statistics). Taken
    /// with neither the catalog mutex nor any tree latch held (lock order:
    /// where the catalog mutex is, never together with it).
    stats: Mutex<StatsState>,
    /// The change counters and the statistics thread's queue.
    pub(crate) recalc: Recalc,
    /// Test only: how many times the catalog mutex was taken.
    #[cfg(test)]
    pub(crate) catalog_locks: AtomicU64,
    /// Test only: makes the next CREATE INDEX look its table up again (so
    /// the cache holds its uncommitted definition) and then fail, after
    /// its catalog write.
    #[cfg(test)]
    pub(crate) fail_after_index_put: AtomicBool,
}

/// A table's next AUTO_INCREMENT value and next hidden row id, as MySQL
/// keeps them: in memory, not transactional. A value is not handed out
/// again after the transaction that took it rolls back (a rolled-back insert
/// leaves a gap). Values taken only by statements that failed before writing
/// any row can be handed out again after a clean restart or a rolled-back
/// DROP TABLE; no row ever holds such a value. Loaded from the
/// catalog's `TableDef` the first time a table is used; an INSERT writes
/// them back to the catalog, redo-only, before it writes a row (see
/// `Exec::persist_counters`), so after a crash they are above every value a
/// committed row holds. Values only uncommitted rows held may be handed out
/// again after a crash, as in MySQL 8.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Counters {
    pub(crate) auto_inc: u64,
    pub(crate) row_id: u64,
}

/// The statistics store and its cache (see `Shared::stats`).
struct StatsState {
    store: StatsStore,
    cache: HashMap<String, Option<Arc<TableStats>>>,
}

/// The error every statement gets once the database is broken.
pub(crate) fn broken_error() -> Error {
    Error::sql(
        1105,
        "Unknown error: database must be reopened after a failed commit or rollback",
    )
}

impl Shared {
    /// The catalog, behind its mutex (lock order: after the schema lock
    /// and the purge mutex, before any tree latch; see `crate::locks`).
    pub(crate) fn catalog(&self) -> MutexGuard<'_, Catalog> {
        #[cfg(test)]
        self.catalog_locks.fetch_add(1, Ordering::Relaxed);
        self.catalog.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// The definition of table `name`, or `None` if there is no such
    /// table. A hit takes only the cache's read lock. A miss reads the
    /// catalog and caches what it found while still holding the catalog
    /// mutex.
    ///
    /// The caller must hold the schema lock, shared or exclusive: the
    /// cache is correct only because of it. (A rollback undoes catalog
    /// writes under the catalog tree's latch, not the catalog mutex, so
    /// the mutex alone does not order a miss against a DDL's rollback.)
    ///
    /// Why no stale definition stays cached:
    /// - Statements call this holding the schema lock shared, until their
    ///   transaction ends; DDL holds it exclusive from before its catalog
    ///   write until after its commit or rollback (`Exec::run_statement`).
    ///   So no statement's lookup overlaps a DDL at all.
    /// - DDL forgets the entries it changes after each catalog write
    ///   (`forget_def`): an entry cached before the write goes, and one
    ///   cached after it read the catalog after it.
    /// - Releasing the exclusive schema lock clears the whole cache
    ///   (`Exec::release_locks`), so a rolled-back DDL, whose catalog
    ///   writes are undone, leaves nothing it cached behind.
    /// - The only other catalog write, `Exec::persist_counters` (the
    ///   AUTO_INCREMENT and row-id counters), refreshes the entry under the
    ///   catalog mutex (`refresh_def`).
    pub(crate) fn table_def(&self, name: &str) -> Result<Option<Arc<TableDef>>> {
        let key = name.to_ascii_lowercase();
        if let Some(def) = self.defs_read().get(&key) {
            return Ok(Some(Arc::clone(def)));
        }
        let catalog = self.catalog();
        let Some(def) = catalog.get(&key)? else {
            return Ok(None);
        };
        let def = Arc::new(def);
        self.defs_write().insert(key, Arc::clone(&def));
        Ok(Some(def))
    }

    /// Forgets the cached definition of table `name`. DDL calls it after
    /// each catalog write, under the exclusive schema lock.
    pub(crate) fn forget_def(&self, name: &str) {
        self.defs_write().remove(&name.to_ascii_lowercase());
        self.forget_referrers();
    }

    /// Forgets every cached definition (as the exclusive schema lock is
    /// released, so a rolled-back DDL leaves no entry behind).
    pub(crate) fn clear_defs(&self) {
        self.defs_write().clear();
        self.forget_referrers();
    }

    fn forget_referrers(&self) {
        *self
            .referrers
            .write()
            .unwrap_or_else(PoisonError::into_inner) = None;
    }

    /// The foreign keys that reference table `parent`, ordered by child
    /// name, then by position in the child. (No creation time is stored,
    /// so this stands in for the order the keys were created in.) Built
    /// from the whole catalog on first use; cleared by `forget_def` and
    /// `clear_defs`, so DDL, which forgets each table it changes, never
    /// leaves a stale map.
    #[allow(dead_code)] // first used by the foreign key checks (later task)
    pub(crate) fn referencing(&self, parent: &str) -> Result<Arc<Vec<Referrer>>> {
        let parent = parent.to_ascii_lowercase();
        if let Some(map) = self
            .referrers
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .as_ref()
        {
            return Ok(map.get(&parent).cloned().unwrap_or_default());
        }
        let mut map: HashMap<String, Vec<Referrer>> = HashMap::new();
        let mut tables = self.catalog().tables()?;
        tables.sort_by(|a, b| a.name.cmp(&b.name));
        for t in &tables {
            for (fk, f) in t.foreign_keys.iter().enumerate() {
                map.entry(f.parent.clone()).or_default().push(Referrer {
                    child: t.name.clone(),
                    fk,
                });
            }
        }
        let map: HashMap<String, Arc<Vec<Referrer>>> =
            map.into_iter().map(|(k, v)| (k, Arc::new(v))).collect();
        let got = map.get(&parent).cloned().unwrap_or_default();
        *self
            .referrers
            .write()
            .unwrap_or_else(PoisonError::into_inner) = Some(map);
        Ok(got)
    }

    /// Replaces the cached definition of `def`'s table with `def`, if one
    /// of the same table tree is cached. Called under the catalog mutex,
    /// after `def` was written to the catalog.
    pub(crate) fn refresh_def(&self, def: &TableDef) {
        let mut defs = self.defs_write();
        if let Some(cached) = defs.get_mut(&def.name.to_ascii_lowercase())
            && cached.tree_meta == def.tree_meta
        {
            *cached = Arc::new(def.clone());
        }
    }

    fn defs_read(&self) -> RwLockReadGuard<'_, HashMap<String, Arc<TableDef>>> {
        self.defs.read().unwrap_or_else(PoisonError::into_inner)
    }

    fn defs_write(&self) -> RwLockWriteGuard<'_, HashMap<String, Arc<TableDef>>> {
        self.defs.write().unwrap_or_else(PoisonError::into_inner)
    }

    pub(crate) fn is_broken(&self) -> bool {
        self.broken.load(Ordering::SeqCst)
    }

    pub(crate) fn set_broken(&self) {
        self.broken.store(true, Ordering::SeqCst);
    }

    pub(crate) fn lock_wait_timeout(&self) -> Duration {
        self.globals.lock_wait_timeout()
    }

    /// Runs `f` on the counters of `def`'s table, loading them from `def`
    /// (read from the catalog) if this is their first use.
    pub(crate) fn with_counters<R>(&self, def: &TableDef, f: impl FnOnce(&mut Counters) -> R) -> R {
        let mut map = self.counters.lock().unwrap_or_else(PoisonError::into_inner);
        let c = map.entry(def.tree_meta).or_insert(Counters {
            auto_inc: def.next_auto_inc,
            row_id: def.next_row_id,
        });
        f(c)
    }

    /// Forgets the counters of the table whose tree is `meta` (DROP TABLE:
    /// the tree's pages may later belong to another table).
    pub(crate) fn forget_counters(&self, meta: PageId) {
        self.counters
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(&meta);
    }

    fn stats_state(&self) -> MutexGuard<'_, StatsState> {
        self.stats.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Table `name`'s statistics (cached), or `None` if it has none or they
    /// cannot be read: statistics are advisory, so a read error only means
    /// "no statistics".
    pub(crate) fn table_stats(&self, name: &str) -> Option<Arc<TableStats>> {
        let key = name.to_ascii_lowercase();
        let mut st = self.stats_state();
        if let Some(cached) = st.cache.get(&key) {
            return cached.clone();
        }
        let stats = st.store.get(&key).ok()?.map(Arc::new);
        st.cache.insert(key, stats.clone());
        stats
    }

    /// Test only: stores `stats` as table `name`'s statistics as they are.
    #[cfg(test)]
    pub(crate) fn save_stats(&self, name: &str, stats: TableStats) -> Result<()> {
        self.update_stats(name, |_| Some(stats))
    }

    /// Stores `fresh`, a new `analyze` of table `name`, as its statistics,
    /// with the histograms stored at this moment (none if it had no
    /// statistics), and resets its change counter. Taking them under the
    /// statistics mutex, not before the scan, keeps a histogram made or
    /// dropped meanwhile (a concurrent `UPDATE`/`DROP HISTOGRAM`) as it is.
    pub(crate) fn save_analyzed(&self, name: &str, fresh: TableStats) -> Result<()> {
        self.update_stats(name, |current| {
            let mut fresh = fresh;
            fresh.histograms = current.map(|s| s.histograms.clone()).unwrap_or_default();
            Some(fresh)
        })?;
        self.recalc.reset(&name.to_ascii_lowercase());
        Ok(())
    }

    /// Replaces table `name`'s statistics by `f` of the current ones (read
    /// and written under one hold of the statistics mutex); `None` from `f`
    /// leaves them as they are. The write is redo-only (never rolled back)
    /// and cached; unreadable current statistics count as none. `f` must
    /// not take any lock.
    pub(crate) fn update_stats(
        &self,
        name: &str,
        f: impl FnOnce(Option<&TableStats>) -> Option<TableStats>,
    ) -> Result<()> {
        let key = name.to_ascii_lowercase();
        let mut st = self.stats_state();
        let current = match st.cache.get(&key) {
            Some(cached) => cached.clone(),
            None => st.store.get(&key).ok().flatten().map(Arc::new),
        };
        let Some(stats) = f(current.as_deref()) else {
            return Ok(());
        };
        // Whatever happens, what is cached must not outlive the write.
        st.cache.remove(&key);
        st.store.put(&key, &stats)?;
        st.cache.insert(key, Some(Arc::new(stats)));
        Ok(())
    }

    /// Deletes table `name`'s statistics and its change counter (DROP
    /// TABLE, once committed; CREATE TABLE). Errors are ignored (an error reporting the log poisoned
    /// breaks the database, as any does): stale statistics are only
    /// advisory.
    pub(crate) fn forget_stats(&self, name: &str) {
        let key = name.to_ascii_lowercase();
        self.recalc.reset(&key);
        let mut st = self.stats_state();
        match st.store.remove(&key) {
            Ok(()) => {
                st.cache.insert(key, None);
            }
            Err(e) => {
                st.cache.remove(&key);
                if matches!(e, Error::Storage(rustql_storage::Error::WalPoisoned)) {
                    self.set_broken();
                }
            }
        }
    }

    /// Moves table `from`'s statistics to `to` (a committed RENAME), and
    /// resets both change counters. What is cached under either name goes
    /// first, so nothing cached outlives the write, whatever happens.
    pub(crate) fn rename_stats(&self, from: &str, to: &str) -> Result<()> {
        let (from, to) = (from.to_ascii_lowercase(), to.to_ascii_lowercase());
        self.recalc.reset(&from);
        self.recalc.reset(&to);
        let mut st = self.stats_state();
        st.cache.remove(&from);
        st.cache.remove(&to);
        st.store.rename(&from, &to)
    }

    /// Test only: makes the statistics store fail after `writes` more
    /// tree writes (`None`: never).
    #[cfg(test)]
    pub(crate) fn fail_stats_after(&self, writes: Option<usize>) {
        self.stats_state().store.fail_after_writes = writes;
    }

    /// Test only: how many chunks table `name`'s stored statistics span.
    #[cfg(test)]
    pub(crate) fn stats_chunks(&self, name: &str) -> Option<u16> {
        self.stats_state().store.chunk_count(name).unwrap()
    }

    pub(crate) fn next_session_id(&self) -> u64 {
        self.next_session.fetch_add(1, Ordering::Relaxed)
    }

    /// Purges every log no read view needs, waiting for a purge already
    /// running (writers may run alongside; it stops early at a row one of
    /// them holds). DDL calls it under the exclusive schema lock, when no
    /// transaction is open, so it purges everything. An error reporting
    /// the log poisoned breaks the database.
    pub(crate) fn purge_all(&self) -> Result<()> {
        let r = self.pool.purge_all(&mut CatalogKeys::new(self));
        if matches!(r, Err(rustql_storage::Error::WalPoisoned)) {
            self.set_broken();
        }
        Ok(r?)
    }
}

impl Database {
    /// Opens the database file with the default storage options (the log
    /// synced at each commit); see `open_with`.
    pub fn open(path: &Path) -> Result<Database> {
        Database::open_with(path, StorageOptions::default())
    }

    /// Opens the database file and its log (`<path>.wal`), creating them
    /// (and the catalog) if needed, and recovering from a crash.
    pub fn open_with(path: &Path, opts: StorageOptions) -> Result<Database> {
        Database::open_in(path, opts, Globals::new())
    }

    /// `open_with`, sharing `globals` with the server's other databases.
    pub fn open_in(path: &Path, opts: StorageOptions, globals: Arc<Globals>) -> Result<Database> {
        let pool = BufferPool::open(path, opts)?;
        let name = path
            .file_stem()
            .map(|s| s.to_string_lossy().into_owned())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| "rustql".to_string());
        Database::with_pool(pool, name, globals)
    }

    /// Opens a database over the data file `data` and the log file `log`
    /// (e.g. `SimDisk` files, for crash tests). Its name is `rustql`.
    pub fn open_on(
        data: Box<dyn FileIo>,
        log: Box<dyn FileIo>,
        opts: StorageOptions,
    ) -> Result<Database> {
        Database::open_on_in(data, log, opts, Globals::new())
    }

    /// `open_on`, sharing `globals` with the server's other databases.
    pub fn open_on_in(
        data: Box<dyn FileIo>,
        log: Box<dyn FileIo>,
        opts: StorageOptions,
        globals: Arc<Globals>,
    ) -> Result<Database> {
        let pool = BufferPool::open_with(data, log, opts)?;
        Database::with_pool(pool, "rustql".to_string(), globals)
    }

    fn with_pool(pool: Arc<BufferPool>, name: String, globals: Arc<Globals>) -> Result<Database> {
        let root = pool.root_pointer();
        // Outside a transaction: these mtrs are redo-only and the log keeps
        // them in order, so recovery never sees the root pointer without
        // the catalog it names, nor the catalog's statistics record without
        // the tree it names. (In a transaction, a crash before the commit
        // would undo the catalog's creation but redo the root pointer.) The
        // checkpoint makes what was created durable at once.
        let mut created = false;
        let mut catalog = if root == 0 {
            let catalog = Catalog::create(Arc::clone(&pool))?;
            pool.set_root_pointer(catalog.meta_page().0)?;
            created = true;
            catalog
        } else {
            Catalog::open(Arc::clone(&pool), rustql_storage::PageId(root))?
        };
        // A database made before statistics existed has no statistics tree:
        // it gets one now.
        let store = match catalog.get_reserved(STATS_KEY)? {
            Some(bytes) => {
                let meta = <[u8; 8]>::try_from(bytes.as_slice()).map_err(|_| {
                    Error::Storage(rustql_storage::Error::Corrupt(
                        "catalog: bad statistics record".to_string(),
                    ))
                })?;
                StatsStore::open(Arc::clone(&pool), PageId(u64::from_le_bytes(meta)))?
            }
            None => {
                let store = StatsStore::create(Arc::clone(&pool))?;
                catalog.put_reserved(None, STATS_KEY, &store.meta_page().0.to_le_bytes())?;
                created = true;
                store
            }
        };
        if created {
            pool.checkpoint()?;
        }
        let shared = Shared {
            pool,
            catalog: Mutex::new(catalog),
            defs: RwLock::new(HashMap::new()),
            referrers: RwLock::new(None),
            name,
            broken: AtomicBool::new(false),
            schema: SchemaLock::default(),
            globals: Arc::clone(&globals),
            api_lock_wait_timeout: Mutex::new(None),
            next_session: AtomicU64::new(1),
            counters: Mutex::new(HashMap::new()),
            stats: Mutex::new(StatsState {
                store,
                cache: HashMap::new(),
            }),
            recalc: Recalc::new(globals),
            #[cfg(test)]
            catalog_locks: AtomicU64::new(0),
            #[cfg(test)]
            fail_after_index_put: AtomicBool::new(false),
        };
        // After recovery: nothing is open, so every log goes.
        shared.purge_all()?;
        let shared = Arc::new(shared);
        // Ids are taken here, in order, not on the statistics thread: the
        // default session is always connection 1 (as before the thread
        // existed), the thread's schema-lock owner 2.
        let default_id = shared.next_session_id();
        let stats_owner = shared.next_session_id();
        let stats_thread = Some(recalc::spawn(Arc::clone(&shared), stats_owner)?);
        let default_synced = shared.lock_wait_timeout();
        let default = SessionState::new(default_id, default_synced);
        Ok(Database {
            shared,
            stats_thread,
            default,
            default_synced,
        })
    }

    /// A new session: its own autocommit setting and transaction, sharing
    /// this database with every other session. It borrows the database, so
    /// `close` can't run while it lives.
    pub fn session(&self) -> Session<'_> {
        Session::new(Arc::clone(&self.shared))
    }

    /// A session that holds the database's shared state by `Arc`, so it
    /// outlives any borrow of the database (a connection keeps one across
    /// database switches). It must be dropped before `close`.
    pub fn owned_session(&self) -> Session<'static> {
        Session::new(Arc::clone(&self.shared))
    }

    /// How many tables the catalog lists.
    pub fn table_count(&self) -> Result<u64> {
        Ok(self.shared.catalog().list()?.len() as u64)
    }

    /// The file format version this database is written in.
    pub fn format_version(&self) -> u32 {
        self.shared.pool.format_version()
    }

    /// Whether the database is broken (see `Database`); it must be reopened.
    pub fn is_broken(&self) -> bool {
        self.shared.is_broken()
    }

    /// How long a statement waits for a lock (the schema lock or a row
    /// lock) before it fails with ERROR 1205; 50 s by default. It is the
    /// starting value of every session opened after the call, and applies
    /// to the default session (`execute`) unless that session has run its
    /// own `SET innodb_lock_wait_timeout`. Sessions already opened with
    /// `session()` keep their own value.
    pub fn set_lock_wait_timeout(&self, timeout: Duration) {
        self.shared.globals.set_lock_wait_timeout(timeout);
        *self
            .shared
            .api_lock_wait_timeout
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = Some(timeout);
    }

    /// Runs `sql` in the default session: parses all statements first (a
    /// syntax error runs nothing), then runs them in order, stopping at the
    /// first error. Each statement runs in a transaction, so a failed
    /// statement changes nothing (see `Exec::execute` and
    /// `Exec::run_in_txn`).
    pub fn execute(&mut self, sql: &str) -> Result<Vec<QueryResult>> {
        let api = self
            .shared
            .api_lock_wait_timeout
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take();
        if let Some(timeout) = api {
            if self.default.lock_wait_timeout == self.default_synced {
                self.default.lock_wait_timeout = timeout;
            }
            self.default_synced = timeout;
        }
        Exec::new(&self.shared, &mut self.default).execute(sql)
    }

    /// Whether the default session has a transaction open (after `BEGIN`,
    /// or after a write with autocommit off).
    pub fn in_transaction(&self) -> bool {
        self.default.txn.is_some()
    }

    /// Closes the database cleanly, as a MySQL disconnect does: rolls back
    /// the default session's open transaction, then checkpoints (everything
    /// on disk, log emptied) and syncs. A broken database is only released
    /// (`Ok`): the next open recovers from the log. Sessions from
    /// `owned_session` must be dropped first: while one is alive, `close`
    /// fails with ERROR 1105 and the database is dropped as `Drop` does.
    pub fn close(mut self) -> Result<()> {
        if self.shared.is_broken() {
            return Ok(());
        }
        if self.has_open_sessions() {
            return Err(Error::sql(
                1105,
                "Unknown error: cannot close a database while a session on it is still open",
            ));
        }
        Exec::new(&self.shared, &mut self.default).rollback_open()?;
        let pool = Arc::clone(&self.shared.pool);
        // Joins the statistics thread and drops the catalog's and `self`'s
        // handles: `pool` is the last one.
        drop(self);
        Ok(pool.close()?)
    }

    /// Whether a session (from `session` or `owned_session`) is still
    /// alive; `close` refuses while one is.
    pub(crate) fn has_open_sessions(&self) -> bool {
        // The statistics thread holds one handle of its own.
        let own = 1 + usize::from(self.stats_thread.is_some());
        Arc::strong_count(&self.shared) > own
    }

    /// Turns automatic statistics recalculation on or off
    /// (`SET GLOBAL innodb_stats_auto_recalc`; on by default): with it on,
    /// a table whose statements changed more than `max(1000, rows / 10)`
    /// rows since its last analyze is re-analyzed by a background thread.
    pub fn set_stats_auto_recalc(&self, on: bool) {
        self.shared.recalc.set_auto(on);
    }

    /// Stops the statistics thread and joins it (it finishes the table in
    /// progress first).
    fn stop_stats_thread(&mut self) {
        self.shared.recalc.stop();
        if let Some(h) = self.stats_thread.take() {
            let _ = h.join();
        }
    }

    /// Purges every undo log no open read view needs (all of them if none
    /// is open): delete-marked rows and stale index entries are removed
    /// and the logs' pages freed. It runs alongside writers and stops early
    /// at a row one of them holds locked (the rest is purged later). Purge
    /// also runs by itself: a bounded step after each commit, to the end at
    /// open and before each DDL statement.
    pub fn purge(&self) -> Result<()> {
        if self.shared.is_broken() {
            return Err(broken_error());
        }
        self.shared.purge_all()
    }

    /// The database name (the file stem), used by `SHOW TABLES`.
    pub fn name(&self) -> &str {
        &self.shared.name
    }
}

impl Drop for Database {
    /// Without `close`: rolls back the default session's open transaction
    /// (best effort, and not when broken) and stops the statistics thread,
    /// and does nothing else; the next open recovers from the log.
    fn drop(&mut self) {
        Exec::new(&self.shared, &mut self.default).finish();
        self.stop_stats_thread();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::catalog::{Column, TableDef};
    use crate::error::Error;
    use crate::test_util::{crash_and_reopen, open_sim, power_loss, tmp};
    use rustql_sql::DataType;
    use rustql_storage::PageId;

    /// Pages in use, not counting the undo logs of committed transactions
    /// (one page per small transaction), which stay in the history list
    /// until purge frees them.
    fn used_pages(db: &Database) -> u64 {
        db.shared.pool.page_count() - db.shared.pool.history_pages().unwrap()
    }

    fn t(s: &str) -> Value {
        Value::Text(s.to_string())
    }

    fn rows(mut r: Vec<QueryResult>) -> Vec<Vec<Value>> {
        match r.pop() {
            Some(QueryResult::Rows { rows, .. }) => rows,
            other => panic!("expected rows, got {other:?}"),
        }
    }

    fn err(db: &mut Database, sql: &str) -> String {
        db.execute(sql).unwrap_err().to_string()
    }

    #[test]
    fn shell_qualified_names() {
        let (_g, p) = tmp();
        let mut db = Database::open(&p).unwrap();
        let own = db.shared.name.clone();
        db.execute("CREATE TABLE t (a INT PRIMARY KEY, b INT)")
            .unwrap();
        db.execute(&format!("INSERT INTO `{own}`.t VALUES (1, 1)"))
            .unwrap();
        let r = db
            .execute(&format!(
                "SELECT `{}`.t.a FROM `{own}`.t",
                own.to_ascii_uppercase()
            ))
            .unwrap();
        assert_eq!(rows(r), vec![vec![Value::Int(1)]]);
        db.execute(&format!(
            "UPDATE `{own}`.t SET b = `{own}`.t.b + 1 WHERE `{own}`.t.a = 1"
        ))
        .unwrap();
        db.execute(&format!("DELETE FROM t WHERE `{own}`.t.a = 1"))
            .unwrap();
        assert!(rows(db.execute("SELECT * FROM t").unwrap()).is_empty());
        assert_eq!(
            err(&mut db, "SELECT * FROM elsewhere.t"),
            "ERROR 1049: Unknown database 'elsewhere'"
        );
        assert_eq!(
            err(&mut db, "INSERT INTO elsewhere.t VALUES (1, 1)"),
            "ERROR 1049: Unknown database 'elsewhere'"
        );
        assert_eq!(
            err(&mut db, "SELECT * FROM nope"),
            format!("ERROR 1146: Table '{own}.nope' doesn't exist")
        );
        db.close().unwrap();
    }

    #[test]
    fn explain_with_own_database_qualifier_matches_bare() {
        let (_g, p) = tmp();
        let mut db = Database::open(&p).unwrap();
        let own = db.shared.name.clone();
        db.execute("CREATE TABLE t (a INT PRIMARY KEY, b INT)")
            .unwrap();
        let bare = rows(db.execute("EXPLAIN SELECT b FROM t WHERE a = 3").unwrap());
        let qualified = rows(
            db.execute(&format!(
                "EXPLAIN SELECT `{own}`.t.b FROM `{own}`.t WHERE `{own}`.t.a = 3"
            ))
            .unwrap(),
        );
        assert_eq!(bare, qualified);
        let text = format!("{bare:?}");
        assert!(
            text.contains("Primary") || text.contains("PRIMARY"),
            "{text}"
        );
        db.close().unwrap();
    }

    #[test]
    fn default_session_connection_id_is_deterministic() {
        // As before the statistics thread existed: the default session is
        // connection 1 on every open, whatever the thread does. The thread's
        // own id (2) is taken before `open` returns, so the first session
        // opened is always 3.
        let (_g, p) = tmp();
        for _ in 0..50 {
            let mut db = Database::open(&p).unwrap();
            let first = db.session().id();
            assert_eq!(first, 3);
            assert_eq!(
                rows(db.execute("SELECT CONNECTION_ID()").unwrap()),
                vec![vec![Value::Int(1)]]
            );
            db.close().unwrap();
        }
    }

    #[test]
    fn tabledef_roundtrip() {
        let col = |name: &str, ty, nullable, default| Column {
            name: name.to_string(),
            ty,
            nullable,
            default,
            auto_increment: false,
            instant: None,
        };
        let def = TableDef {
            name: "things".to_string(),
            columns: vec![
                Column {
                    auto_increment: true,
                    ..col("Id", DataType::BigInt, false, None)
                },
                col("n", DataType::Varchar(20), true, Some(t("héllo"))),
                col("x", DataType::Double, true, Some(Value::Double(-2.5))),
                col("d", DataType::Date, true, Some(Value::Date(19000))),
                col("dt", DataType::DateTime, false, Some(Value::DateTime(-5))),
                col("i", DataType::Int, true, Some(Value::Int(i64::MIN))),
                col("b", DataType::Boolean, true, None),
                col("tx", DataType::Text, true, None),
            ],
            primary_key: vec![0, 2],
            tree_meta: PageId(77),
            next_auto_inc: 12,
            next_row_id: 99,
            indexes: Vec::new(),
            foreign_keys: Vec::new(),
            other_db: None,
        };
        let bytes = def.encode();
        assert_eq!(TableDef::decode(&bytes).unwrap(), def);
        assert_eq!(def.column_index("ID"), Some(0));
        assert_eq!(def.column_index("nope"), None);
        // Bad bytes are errors, never panics.
        for cut in 0..bytes.len() {
            assert!(TableDef::decode(&bytes[..cut]).is_err());
        }
        let mut bad = bytes.clone();
        bad[0] = 9;
        assert!(TableDef::decode(&bad).is_err());
        let mut extra = bytes;
        extra.push(0);
        assert!(TableDef::decode(&extra).is_err());
    }

    #[test]
    fn create_show_describe() {
        let (_g, p) = tmp();
        let mut db = Database::open(&p).unwrap();
        let r = db
            .execute(
                "CREATE TABLE users (id INT AUTO_INCREMENT PRIMARY KEY, \
                 name VARCHAR(10) NOT NULL DEFAULT 'x', ok BOOLEAN)",
            )
            .unwrap();
        assert_eq!(r, vec![QueryResult::Affected { rows: 0 }]);

        let r = db.execute("SHOW TABLES").unwrap();
        assert_eq!(
            r,
            vec![QueryResult::Rows {
                columns: vec![format!("Tables_in_{}", db.name())],
                rows: vec![vec![t("users")]],
            }]
        );
        assert!(db.name().starts_with("rustql-engine-test-"));

        let r = db.execute("DESCRIBE users").unwrap();
        assert_eq!(
            r,
            vec![QueryResult::Rows {
                columns: ["Field", "Type", "Null", "Key", "Default", "Extra"]
                    .iter()
                    .map(|s| s.to_string())
                    .collect(),
                rows: vec![
                    vec![
                        t("id"),
                        t("int"),
                        t("NO"),
                        t("PRI"),
                        Value::Null,
                        t("auto_increment")
                    ],
                    vec![t("name"), t("varchar(10)"), t("NO"), t(""), t("x"), t("")],
                    vec![
                        t("ok"),
                        t("tinyint(1)"),
                        t("YES"),
                        t(""),
                        Value::Null,
                        t("")
                    ],
                ],
            }]
        );
        db.close().unwrap();
    }

    #[test]
    fn create_twice_errors_1050() {
        let (_g, p) = tmp();
        let mut db = Database::open(&p).unwrap();
        db.execute("CREATE TABLE a (x INT)").unwrap();
        assert_eq!(
            err(&mut db, "CREATE TABLE a (y INT)"),
            "ERROR 1050: Table 'a' already exists"
        );
    }

    #[test]
    fn if_not_exists_ok() {
        let (_g, p) = tmp();
        let mut db = Database::open(&p).unwrap();
        db.execute("CREATE TABLE a (x INT)").unwrap();
        let r = db.execute("CREATE TABLE IF NOT EXISTS a (y INT)").unwrap();
        assert_eq!(r, vec![QueryResult::Affected { rows: 0 }]);
        // The original definition is untouched.
        assert_eq!(rows(db.execute("DESCRIBE a").unwrap())[0][0], t("x"));
    }

    #[test]
    fn drop_then_recreate_reuses_pages() {
        let (_g, p) = tmp();
        let mut db = Database::open(&p).unwrap();
        db.execute("CREATE TABLE a (x INT PRIMARY KEY)").unwrap();
        let before = used_pages(&db);
        db.execute("DROP TABLE a").unwrap();
        db.execute("CREATE TABLE a (x INT PRIMARY KEY)").unwrap();
        assert_eq!(used_pages(&db), before);
        assert_eq!(rows(db.execute("SHOW TABLES").unwrap()), vec![vec![t("a")]]);
    }

    #[test]
    fn drop_errors_and_if_exists() {
        let (_g, p) = tmp();
        let mut db = Database::open(&p).unwrap();
        assert_eq!(
            err(&mut db, "DROP TABLE nope"),
            "ERROR 1051: Unknown table 'nope'"
        );
        let r = db.execute("DROP TABLE IF EXISTS nope").unwrap();
        assert_eq!(r, vec![QueryResult::Affected { rows: 0 }]);
        db.execute("CREATE TABLE a (x INT)").unwrap();
        // Nothing is dropped when any name is unknown.
        assert!(db.execute("DROP TABLE a, nope").is_err());
        assert_eq!(rows(db.execute("SHOW TABLES").unwrap()).len(), 1);
        db.execute("DROP TABLE IF EXISTS a, nope").unwrap();
        assert!(rows(db.execute("SHOW TABLES").unwrap()).is_empty());
    }

    #[test]
    fn catalog_survives_reopen() {
        let (_g, p) = tmp();
        let mut db = Database::open(&p).unwrap();
        db.execute("CREATE TABLE b (x INT); CREATE TABLE a (y TEXT DEFAULT 'q')")
            .unwrap();
        db.close().unwrap();
        let mut db = Database::open(&p).unwrap();
        assert_eq!(
            rows(db.execute("SHOW TABLES").unwrap()),
            vec![vec![t("a")], vec![t("b")]]
        );
        assert_eq!(rows(db.execute("DESCRIBE a").unwrap())[0][4], t("q"));
        db.close().unwrap();
    }

    #[test]
    fn table_names_case_insensitive() {
        let (_g, p) = tmp();
        let mut db = Database::open(&p).unwrap();
        db.execute("CREATE TABLE Foo (Bar INT)").unwrap();
        let r = rows(db.execute("DESCRIBE foo").unwrap());
        assert_eq!(r[0][0], t("Bar"));
        assert_eq!(
            rows(db.execute("SHOW TABLES").unwrap()),
            vec![vec![t("foo")]]
        );
        assert_eq!(
            err(&mut db, "CREATE TABLE FOO (x INT)"),
            "ERROR 1050: Table 'FOO' already exists"
        );
        db.execute("DROP TABLE FOO").unwrap();
    }

    #[test]
    fn ddl_error_codes() {
        let (_g, p) = tmp();
        let mut db = Database::open(&p).unwrap();
        assert_eq!(
            err(&mut db, "CREATE TABLE t (a INT, A INT)"),
            "ERROR 1060: Duplicate column name 'A'"
        );
        assert_eq!(
            err(
                &mut db,
                "CREATE TABLE t (a INT PRIMARY KEY, PRIMARY KEY (a))"
            ),
            "ERROR 1068: Multiple primary key defined"
        );
        assert_eq!(
            err(
                &mut db,
                "CREATE TABLE t (a INT, b INT, PRIMARY KEY (a), PRIMARY KEY (b))"
            ),
            "ERROR 1068: Multiple primary key defined"
        );
        assert_eq!(
            err(&mut db, "CREATE TABLE t (a INT, PRIMARY KEY (zz))"),
            "ERROR 1072: Key column 'zz' doesn't exist in table"
        );
        let auto = "ERROR 1075: Incorrect table definition; there can be only one auto column and it must be defined as a key";
        assert_eq!(
            err(
                &mut db,
                "CREATE TABLE t (a INT AUTO_INCREMENT PRIMARY KEY, b INT AUTO_INCREMENT)"
            ),
            auto
        );
        assert_eq!(
            err(
                &mut db,
                "CREATE TABLE t (a INT AUTO_INCREMENT, b INT PRIMARY KEY)"
            ),
            auto
        );
        assert_eq!(
            err(
                &mut db,
                "CREATE TABLE t (a DOUBLE AUTO_INCREMENT PRIMARY KEY)"
            ),
            auto
        );
        assert_eq!(
            err(&mut db, "CREATE TABLE t (a VARCHAR(300) PRIMARY KEY)"),
            "ERROR 1071: Specified key was too long; max key length is 1024 bytes"
        );
        assert_eq!(
            err(&mut db, "CREATE TABLE t (a TEXT PRIMARY KEY)"),
            "ERROR 1170: BLOB/TEXT column 'a' used in key specification without a key length"
        );
        assert_eq!(
            err(&mut db, "CREATE TABLE t (a INT DEFAULT 1 + 2)"),
            "ERROR 1067: Invalid default value for 'a'"
        );
        assert_eq!(
            err(&mut db, "CREATE TABLE t (a INT NOT NULL DEFAULT NULL)"),
            "ERROR 1067: Invalid default value for 'a'"
        );
        assert_eq!(
            err(&mut db, "CREATE TABLE t (a INT PRIMARY KEY DEFAULT NULL)"),
            "ERROR 1067: Invalid default value for 'a'"
        );
        assert_eq!(
            err(&mut db, "CREATE TABLE t (a INT DEFAULT 'abc')"),
            "ERROR 1067: Invalid default value for 'a'"
        );
        assert_eq!(
            err(&mut db, "DESCRIBE Missing"),
            format!(
                "ERROR 1146: Table '{}.Missing' doesn't exist",
                db.shared.name
            )
        );
        // Tag + 4n + terminator per VARCHAR column: 511 + 515 = 1026 > 1024.
        assert_eq!(
            err(
                &mut db,
                "CREATE TABLE t (a VARCHAR(127), b VARCHAR(128), PRIMARY KEY (a, b))"
            ),
            "ERROR 1071: Specified key was too long; max key length is 1024 bytes"
        );
        // A single VARCHAR(255) key is 1 + 1020 + 2 = 1023 bytes.
        db.execute("CREATE TABLE ok2 (a VARCHAR(255) PRIMARY KEY)")
            .unwrap();
        db.execute("DROP TABLE ok2").unwrap();
        // A composite key of two VARCHAR(100) (806 bytes) fits under the limit.
        db.execute("CREATE TABLE ok (a VARCHAR(100), b VARCHAR(100), PRIMARY KEY (a, b))")
            .unwrap();
        // Nothing above created a table besides `ok`.
        assert_eq!(
            rows(db.execute("SHOW TABLES").unwrap()),
            vec![vec![t("ok")]]
        );
    }

    #[test]
    fn identifier_and_definition_limits() {
        let (_g, p) = tmp();
        let mut db = Database::open(&p).unwrap();
        let long = "t".repeat(65);
        assert_eq!(
            err(&mut db, &format!("CREATE TABLE {long} (a INT)")),
            format!("ERROR 1059: Identifier name '{long}' is too long")
        );
        assert_eq!(
            err(&mut db, &format!("CREATE TABLE t (a INT, `{long}` INT)")),
            format!("ERROR 1059: Identifier name '{long}' is too long")
        );
        // 64 characters is the limit, counted in characters, not bytes.
        let max = "é".repeat(64);
        db.execute(&format!("CREATE TABLE `{max}` (`{max}` INT)"))
            .unwrap();
        assert_eq!(
            rows(db.execute("SHOW TABLES").unwrap()),
            vec![vec![t(&max)]]
        );
        db.execute(&format!("DROP TABLE `{max}`")).unwrap();

        // 60 columns with 64-character names: over 4000 bytes of definition.
        let cols: Vec<String> = (0..60).map(|i| format!("c{i:063} INT")).collect();
        let before = used_pages(&db);
        assert_eq!(
            err(&mut db, &format!("CREATE TABLE wide ({})", cols.join(", "))),
            "ERROR 1118: Row size too large. The maximum row size for the used table type is 4000 bytes"
        );
        assert!(rows(db.execute("SHOW TABLES").unwrap()).is_empty());
        // The failed table's tree was freed, so a new table reuses its pages.
        db.execute("CREATE TABLE small (a INT)").unwrap();
        assert_eq!(used_pages(&db), before);
    }

    #[test]
    fn defaults_and_key_nullability() {
        let (_g, p) = tmp();
        let mut db = Database::open(&p).unwrap();
        db.execute(
            "CREATE TABLE t (a INT DEFAULT -5, b DOUBLE DEFAULT +1.5, c DATE DEFAULT '2024-02-29', \
             d INT DEFAULT NULL, e BOOLEAN DEFAULT TRUE, f INT, PRIMARY KEY (f))",
        )
        .unwrap();
        let r = rows(db.execute("DESCRIBE t").unwrap());
        assert_eq!(r[0][4], t("-5"));
        assert_eq!(r[1][4], t("1.5"));
        assert_eq!(r[2][4], t("2024-02-29"));
        assert_eq!(r[3][4], Value::Null);
        assert_eq!(r[4][4], t("1"));
        assert_eq!(r[5][2], t("NO"));
        assert_eq!(r[5][3], t("PRI"));
    }

    /// `mem::forget` skips `close` and every `Drop` flush, like a killed process.
    #[test]
    fn survives_kill_without_close() {
        let (_g, p) = tmp();
        // A fresh file whose catalog was never flushed by `close`.
        std::mem::forget(Database::open(&p).unwrap());
        let mut db = Database::open(&p).unwrap();
        assert!(rows(db.execute("SHOW TABLES").unwrap()).is_empty());

        db.execute("CREATE TABLE t (id INT PRIMARY KEY, v TEXT)")
            .unwrap();
        db.execute("INSERT INTO t VALUES (1, 'a'), (2, 'b')")
            .unwrap();
        std::mem::forget(db);
        let mut db = Database::open(&p).unwrap();
        assert_eq!(
            rows(db.execute("SELECT * FROM t").unwrap()),
            vec![vec![Value::Int(1), t("a")], vec![Value::Int(2), t("b")]]
        );

        db.execute("UPDATE t SET v = 'z' WHERE id = 2; DELETE FROM t WHERE id = 1")
            .unwrap();
        std::mem::forget(db);
        let mut db = Database::open(&p).unwrap();
        assert_eq!(
            rows(db.execute("SELECT * FROM t").unwrap()),
            vec![vec![Value::Int(2), t("z")]]
        );

        db.execute("DROP TABLE t").unwrap();
        std::mem::forget(db);
        let mut db = Database::open(&p).unwrap();
        assert!(rows(db.execute("SHOW TABLES").unwrap()).is_empty());
        db.execute("CREATE TABLE t (id INT PRIMARY KEY)").unwrap();
        db.close().unwrap();
    }

    #[test]
    fn syntax_error_runs_nothing() {
        let (_g, p) = tmp();
        let mut db = Database::open(&p).unwrap();
        assert!(matches!(
            db.execute("CREATE TABLE a (x INT); CREATE TABL b")
                .unwrap_err(),
            Error::Parse(_)
        ));
        assert!(rows(db.execute("SHOW TABLES").unwrap()).is_empty());
    }

    fn index_names(db: &Database, table: &str) -> Vec<String> {
        db.shared
            .lookup(table)
            .unwrap()
            .indexes
            .iter()
            .map(|i| i.name.clone())
            .collect()
    }

    #[test]
    fn auto_names() {
        let (_g, p) = tmp();
        let mut db = Database::open(&p).unwrap();
        db.execute("CREATE TABLE t (a INT UNIQUE, b INT, KEY (a), INDEX (a))")
            .unwrap();
        assert_eq!(index_names(&db, "t"), ["a", "a_2", "a_3"]);
        // Names compare case-insensitively; the definition's spelling is kept.
        db.execute("CREATE TABLE u (B INT, INDEX (b), KEY (B))")
            .unwrap();
        assert_eq!(index_names(&db, "u"), ["B", "B_2"]);
        db.execute("CREATE TABLE x (`primary` INT, KEY (`primary`))")
            .unwrap();
        assert_eq!(index_names(&db, "x"), ["primary_2"]);
        crate::index::check_indexes(&db, "t").unwrap();
    }

    #[test]
    fn index_errors() {
        let (_g, p) = tmp();
        let mut db = Database::open(&p).unwrap();
        db.execute("CREATE TABLE t (a INT, b INT, tx TEXT, INDEX named (a))")
            .unwrap();
        let cases = [
            (
                "CREATE INDEX named ON t (b)",
                "ERROR 1061: Duplicate key name 'named'",
            ),
            (
                "CREATE INDEX NAMED ON t (b)",
                "ERROR 1061: Duplicate key name 'NAMED'",
            ),
            (
                "CREATE INDEX `PRIMARY` ON t (b)",
                "ERROR 1280: Incorrect index name 'PRIMARY'",
            ),
            (
                "CREATE INDEX x ON t (zz)",
                "ERROR 1072: Key column 'zz' doesn't exist in table",
            ),
            (
                "CREATE INDEX x ON t (a, A)",
                "ERROR 1060: Duplicate column name 'A'",
            ),
            (
                "CREATE INDEX x ON t (tx)",
                "ERROR 1170: BLOB/TEXT column 'tx' used in key specification without a key length",
            ),
            ("CREATE INDEX x ON nope (a)", "ERROR 1146: Table '"),
            (
                "DROP INDEX nope ON t",
                "ERROR 1091: Can't DROP 'nope'; check that column/key exists",
            ),
            (
                "DROP INDEX `PRIMARY` ON t",
                "ERROR 1091: Can't DROP 'PRIMARY'; check that column/key exists",
            ),
            ("DROP INDEX named ON nope", "ERROR 1146: Table '"),
            (
                "CREATE TABLE d (a INT, INDEX i (a), KEY I (a))",
                "ERROR 1061: Duplicate key name 'I'",
            ),
            ("CREATE TABLE d (a INT, INDEX (zz))", "ERROR 1072"),
        ];
        for (sql, want) in cases {
            let e = err(&mut db, sql);
            assert!(e.starts_with(want), "{sql}: got {e}");
        }
        let missing = format!("ERROR 1146: Table '{}.nope' doesn't exist", db.shared.name);
        assert_eq!(err(&mut db, "CREATE INDEX x ON nope (a)"), missing);
        assert_eq!(err(&mut db, "DROP INDEX named ON nope"), missing);
        // A failed CREATE TABLE leaves nothing behind.
        assert_eq!(rows(db.execute("SHOW TABLES").unwrap()), vec![vec![t("t")]]);

        // 1070: more than 16 columns.
        let cols: Vec<String> = (0..17).map(|i| format!("c{i} INT")).collect();
        let names: Vec<String> = (0..17).map(|i| format!("c{i}")).collect();
        db.execute(&format!("CREATE TABLE wide ({})", cols.join(", ")))
            .unwrap();
        let e = err(
            &mut db,
            &format!("CREATE INDEX w ON wide ({})", names.join(", ")),
        );
        assert_eq!(
            e,
            "ERROR 1070: Too many key parts specified; max 16 parts allowed"
        );
        db.execute(&format!(
            "CREATE INDEX w ON wide ({})",
            names[..16].join(", ")
        ))
        .unwrap();

        // 1071: index columns plus the clustered key exceed 1024 bytes.
        db.execute("CREATE TABLE big (p VARCHAR(255) PRIMARY KEY, a VARCHAR(255))")
            .unwrap();
        let e = err(&mut db, "CREATE INDEX i ON big (a)");
        assert_eq!(
            e,
            "ERROR 1071: Specified key was too long; max key length is 1024 bytes"
        );
        let e = err(
            &mut db,
            "CREATE TABLE big2 (p VARCHAR(255) PRIMARY KEY, a VARCHAR(255), KEY (a))",
        );
        assert!(e.starts_with("ERROR 1071"), "{e}");
        // A hidden row id costs 7 bytes: 1015 + 7 fits.
        db.execute("CREATE TABLE ok (a VARCHAR(253), KEY (a))")
            .unwrap();

        // 1069: at most 64 indexes.
        db.execute("CREATE TABLE many (a INT)").unwrap();
        for i in 0..64 {
            db.execute(&format!("CREATE INDEX i{i} ON many (a)"))
                .unwrap();
        }
        assert_eq!(
            err(&mut db, "CREATE INDEX i64 ON many (a)"),
            "ERROR 1069: Too many keys specified; max 64 keys allowed"
        );
        db.execute("DROP INDEX i0 ON many").unwrap();
        db.execute("CREATE INDEX i64 ON many (a)").unwrap();
    }

    #[test]
    fn oversized_definition_is_1118_and_changes_nothing() {
        let (_g, p) = tmp();
        let mut db = Database::open(&p).unwrap();
        db.execute("CREATE TABLE t (a INT)").unwrap();
        let mut failed = None;
        for i in 0..64 {
            let before = used_pages(&db);
            let name = format!("{}{i:02}", "n".repeat(60));
            if let Err(e) = db.execute(&format!("CREATE INDEX {name} ON t (a)")) {
                failed = Some((i, e.to_string(), before));
                break;
            }
        }
        let (i, e, before) = failed.expect("definition should outgrow the catalog entry");
        assert!(e.starts_with("ERROR 1118"), "{e}");
        assert_eq!(index_names(&db, "t").len(), i);
        // The failed statement allocated nothing.
        assert_eq!(used_pages(&db), before);
        crate::index::check_indexes(&db, "t").unwrap();
    }

    #[test]
    fn create_unique_index_on_duplicates_changes_nothing() {
        let (_g, p) = tmp();
        let mut db = Database::open(&p).unwrap();
        db.execute(
            "CREATE TABLE t (id INT PRIMARY KEY, a INT, b VARCHAR(5)); \
             INSERT INTO t VALUES (1, 1, 'x'), (2, 2, 'y'), (3, 1, 'x'), (4, NULL, 'z'), (5, NULL, 'z')",
        )
        .unwrap();
        let before = rows(db.execute("SHOW INDEX FROM t").unwrap());
        let def_before = db.shared.lookup("t").unwrap();
        assert_eq!(
            err(&mut db, "CREATE UNIQUE INDEX ua ON t (a)"),
            "ERROR 1062: Duplicate entry '1' for key 'ua'"
        );
        assert_eq!(
            err(&mut db, "CREATE UNIQUE INDEX uab ON t (a, b)"),
            "ERROR 1062: Duplicate entry '1-x' for key 'uab'"
        );
        assert_eq!(rows(db.execute("SHOW INDEX FROM t").unwrap()), before);
        assert_eq!(db.shared.lookup("t").unwrap(), def_before);
        crate::index::check_indexes(&db, "t").unwrap();
        // NULLs never collide, and a plain index is fine with repeats.
        db.execute("CREATE UNIQUE INDEX ub ON t (a, id)").unwrap();
        db.execute("CREATE INDEX ia ON t (a)").unwrap();
        crate::index::check_indexes(&db, "t").unwrap();
        let shown = rows(db.execute("SHOW INDEX FROM t").unwrap());
        assert_eq!(shown.len(), 1 + 2 + 1);
    }

    #[test]
    fn drop_index_frees_and_forgets() {
        let (_g, p) = tmp();
        let mut db = Database::open(&p).unwrap();
        db.execute("CREATE TABLE t (a INT, b INT)").unwrap();
        for i in 0..300 {
            db.execute(&format!("INSERT INTO t VALUES ({i}, {})", i % 7))
                .unwrap();
        }
        db.execute("CREATE INDEX ia ON t (a); CREATE INDEX ib ON t (b)")
            .unwrap();
        crate::index::check_indexes(&db, "t").unwrap();
        let grown = used_pages(&db);
        db.execute("DROP INDEX ia ON t").unwrap();
        assert_eq!(index_names(&db, "t"), ["ib"]);
        assert_eq!(rows(db.execute("SHOW INDEX FROM t").unwrap()).len(), 1);
        // The freed pages are reused: re-creating does not grow the file.
        db.execute("CREATE INDEX ia ON t (a)").unwrap();
        assert_eq!(used_pages(&db), grown);
        assert_eq!(index_names(&db, "t"), ["ib", "ia"]);
        crate::index::check_indexes(&db, "t").unwrap();
        // DROP TABLE frees the index trees too.
        db.execute("DROP TABLE t").unwrap();
        db.execute("CREATE TABLE t (a INT, b INT)").unwrap();
        for i in 0..300 {
            db.execute(&format!("INSERT INTO t VALUES ({i}, {})", i % 7))
                .unwrap();
        }
        db.execute("CREATE INDEX ia ON t (a); CREATE INDEX ib ON t (b)")
            .unwrap();
        assert_eq!(used_pages(&db), grown);
        db.close().unwrap();
    }

    fn ids(db: &mut Database) -> Vec<Vec<Value>> {
        rows(db.execute("SELECT id FROM t").unwrap())
    }

    fn ints(v: &[i64]) -> Vec<Vec<Value>> {
        v.iter().map(|&i| vec![Value::Int(i)]).collect()
    }

    #[test]
    fn transactions_across_reopen() {
        let (_g, p) = tmp();
        let mut db = Database::open(&p).unwrap();
        assert!(!db.in_transaction());
        db.execute("CREATE TABLE t (id INT PRIMARY KEY, u INT UNIQUE)")
            .unwrap();
        assert!(!db.in_transaction());
        db.execute("BEGIN; INSERT INTO t VALUES (1, 1); COMMIT")
            .unwrap();
        db.execute("BEGIN; INSERT INTO t VALUES (2, 2)").unwrap();
        assert!(db.in_transaction());
        db.execute("ROLLBACK").unwrap();
        assert!(!db.in_transaction());
        // An open transaction is rolled back by `close`.
        db.execute("START TRANSACTION; INSERT INTO t VALUES (3, 3)")
            .unwrap();
        db.close().unwrap();

        let mut db = Database::open(&p).unwrap();
        assert_eq!(ids(&mut db), ints(&[1]));
        // ... and by a drop without `close`.
        db.execute("BEGIN; INSERT INTO t VALUES (4, 4)").unwrap();
        drop(db);
        let mut db = Database::open(&p).unwrap();
        assert_eq!(ids(&mut db), ints(&[1]));
        // A committed transaction survives a kill (no close, no drop).
        db.execute("BEGIN; INSERT INTO t VALUES (5, 5); COMMIT; INSERT INTO t VALUES (6, 6)")
            .unwrap();
        db.execute("BEGIN; INSERT INTO t VALUES (7, 7)").unwrap();
        std::mem::forget(db);
        let mut db = Database::open(&p).unwrap();
        assert!(!db.in_transaction());
        assert_eq!(ids(&mut db), ints(&[1, 5, 6]));
        crate::index::check_indexes(&db, "t").unwrap();
        db.close().unwrap();
    }

    #[test]
    fn failed_ddl_in_a_transaction_commits_first() {
        let (_g, p) = tmp();
        let mut db = Database::open(&p).unwrap();
        db.execute("CREATE TABLE t (id INT PRIMARY KEY, a INT)")
            .unwrap();
        db.execute("BEGIN; INSERT INTO t VALUES (1, 1), (2, 1)")
            .unwrap();
        assert!(err(&mut db, "CREATE UNIQUE INDEX ua ON t (a)").starts_with("ERROR 1062"),);
        assert!(!db.in_transaction());
        db.execute("ROLLBACK").unwrap();
        assert_eq!(ids(&mut db), ints(&[1, 2]));
        assert!(index_names(&db, "t").is_empty());
        // The failed index's tree (2 pages) was freed by the rollback, and
        // the committed transaction's undo page by the DDL's purge: the new
        // index's tree and undo page reuse them, so the file doesn't grow.
        let grown = db.shared.pool.page_count();
        db.execute("CREATE INDEX ia ON t (a)").unwrap();
        assert_eq!(db.shared.pool.page_count(), grown);
        crate::index::check_indexes(&db, "t").unwrap();
        // DROP INDEX inside a transaction is committed at once.
        db.execute("BEGIN; DROP INDEX ia ON t; ROLLBACK").unwrap();
        assert!(index_names(&db, "t").is_empty());
    }

    #[test]
    fn open_on_sim_disk_survives_crash() {
        let disk = rustql_storage::SimDisk::new(7);
        let open = |disk: &rustql_storage::SimDisk| {
            Database::open_on(
                Box::new(disk.file("db")),
                Box::new(disk.file("db.wal")),
                StorageOptions::default(),
            )
            .unwrap()
        };
        let mut db = open(&disk);
        assert_eq!(db.name(), "rustql");
        db.execute("CREATE TABLE t (id INT PRIMARY KEY); INSERT INTO t VALUES (1)")
            .unwrap();
        db.execute("BEGIN; INSERT INTO t VALUES (2)").unwrap();
        std::mem::forget(db);
        disk.crash();
        let mut db = open(&disk);
        assert_eq!(ids(&mut db), ints(&[1]));
        db.close().unwrap();
    }

    const BROKEN: &str =
        "ERROR 1105: Unknown error: database must be reopened after a failed commit or rollback";

    /// An I/O failure at each point of a COMMIT. If the COMMIT fails, the
    /// database refuses every later statement; after a crash, the
    /// transaction is either all there or absent. If it succeeds, it is
    /// durable.
    #[test]
    fn failed_commit_breaks_until_reopen() {
        let mut failures = 0;
        for n in 0..6 {
            let disk = rustql_storage::SimDisk::new(n);
            let mut db = open_sim(&disk, 1024);
            db.execute(
                "CREATE TABLE t (id INT PRIMARY KEY, u INT UNIQUE); INSERT INTO t VALUES (1, 1)",
            )
            .unwrap();
            db.execute("BEGIN; INSERT INTO t VALUES (2, 2), (3, 3)")
                .unwrap();
            disk.set_fail_after(Some(n));
            let committed = db.execute("COMMIT").is_ok();
            if committed {
                std::mem::forget(db);
            } else {
                failures += 1;
                // Autocommit writes and reads are refused, not run in the
                // dangling transaction.
                assert_eq!(err(&mut db, "INSERT INTO t VALUES (4, 4)"), BROKEN);
                assert_eq!(err(&mut db, "SELECT * FROM t"), BROKEN);
                assert_eq!(err(&mut db, "COMMIT"), BROKEN);
                db.close().unwrap();
            }
            let mut db = crash_and_reopen(&disk, 1024);
            let got = ids(&mut db);
            if committed {
                assert_eq!(got, ints(&[1, 2, 3]), "n={n}");
            } else {
                assert!(
                    got == ints(&[1]) || got == ints(&[1, 2, 3]),
                    "n={n}: {got:?}"
                );
            }
            crate::index::check_indexes(&db, "t").unwrap();
            db.execute("INSERT INTO t VALUES (9, 9)").unwrap();
            db.close().unwrap();
        }
        assert!(failures > 0, "no COMMIT failed");
    }

    /// `Session::is_database_broken` turns true with the failed COMMIT
    /// itself (not one statement later), in every session.
    #[test]
    fn session_reports_database_broken() {
        let mut broke = false;
        for n in 0..6 {
            let disk = rustql_storage::SimDisk::new(n);
            let db = open_sim(&disk, 1024);
            let other = db.session();
            let mut s = db.session();
            s.execute("CREATE TABLE t (id INT PRIMARY KEY); BEGIN; INSERT INTO t VALUES (1)")
                .unwrap();
            assert!(!s.is_database_broken());
            disk.set_fail_after(Some(n));
            let committed = s.execute("COMMIT").is_ok();
            assert_eq!(s.is_database_broken(), !committed, "n={n}");
            assert_eq!(other.is_database_broken(), !committed, "n={n}");
            broke |= !committed;
            drop((s, other));
            drop(db);
        }
        assert!(broke, "no COMMIT failed");
    }

    /// A statement inside BEGIN fails on I/O after writing; its rollback
    /// fails too, so the database refuses every later statement. After a
    /// crash, only the committed state remains.
    #[test]
    fn failed_statement_rollback_breaks_until_reopen() {
        let disk = rustql_storage::SimDisk::new(3);
        // A small pool: the big INSERT has to evict (and so write) pages.
        let mut db = open_sim(&disk, 32);
        db.execute("CREATE TABLE t (id INT PRIMARY KEY, v TEXT); INSERT INTO t VALUES (1, 'a')")
            .unwrap();
        db.execute("BEGIN; INSERT INTO t VALUES (2, 'b')").unwrap();
        // Every page clean: the first page the INSERT must write back is
        // one of its own, so the log flush before it fails and poisons the
        // log, and the statement's rollback fails too. (A page whose
        // changes are already durable would be written without a flush;
        // that failure leaves the log, and so the rollback, working.)
        db.shared.pool.checkpoint().unwrap();
        let rows: Vec<String> = (10..2000)
            .map(|i| format!("({i}, '{}')", "x".repeat(300)))
            .collect();
        disk.set_fail_after(Some(0));
        let e = db
            .execute(&format!("INSERT INTO t VALUES {}", rows.join(", ")))
            .expect_err("the INSERT must hit the I/O failure")
            .to_string();
        assert_ne!(e, BROKEN);
        let after = db.execute("SELECT * FROM t").map(|_| ());
        assert_eq!(
            after.map_err(|e| e.to_string()),
            Err(BROKEN.to_string()),
            "INSERT failed with: {e}"
        );
        assert_eq!(err(&mut db, "COMMIT"), BROKEN);
        assert_eq!(err(&mut db, "ROLLBACK"), BROKEN);
        db.close().unwrap();
        let mut db = crash_and_reopen(&disk, 32);
        assert_eq!(ids(&mut db), ints(&[1]));
        crate::index::check_indexes(&db, "t").unwrap();
        db.close().unwrap();
    }

    /// The smallest pool: the 3000-row table and its copy span more pages
    /// than it holds, so an ALTER evicts (and writes) pages mid-statement.
    const ALTER_POOL: usize = 32;

    /// A durable `t (id, v, KEY (v))` of 3000 rows (ids 1 to 3000), on a
    /// freshly reopened database.
    fn altered_table_setup(disk: &rustql_storage::SimDisk) -> Database {
        let mut db = open_sim(disk, ALTER_POOL);
        db.execute("CREATE TABLE t (id INT PRIMARY KEY, v VARCHAR(10), KEY (v))")
            .unwrap();
        let values: Vec<String> = (1..=3000)
            .map(|i| format!("({i}, 'v{:09}')", i % 997))
            .collect();
        db.execute(&format!("INSERT INTO t VALUES {}", values.join(", ")))
            .unwrap();
        db.close().unwrap();
        crash_and_reopen(disk, ALTER_POOL)
    }

    /// Runs `sql` with the disk failing after `fail_after` operations, then
    /// loses power and reopens. Returns the recovered database and whether
    /// `sql` succeeded.
    fn crash_during(
        disk: &rustql_storage::SimDisk,
        mut db: Database,
        sql: &str,
        fail_after: u64,
    ) -> (Database, bool) {
        disk.set_fail_after(Some(fail_after));
        let ok = db.execute(sql).is_ok();
        power_loss(disk, db);
        (crash_and_reopen(disk, ALTER_POOL), ok)
    }

    fn all_ids() -> Vec<Vec<Value>> {
        ints(&(1..=3000).collect::<Vec<_>>())
    }

    /// `DESCRIBE t`'s column names and types.
    fn described(db: &mut Database) -> Vec<(Value, Value)> {
        rows(db.execute("DESCRIBE t").unwrap())
            .into_iter()
            .map(|r| (r[0].clone(), r[1].clone()))
            .collect()
    }

    /// An I/O failure at points spread through a COPY rebuild, then a
    /// crash: the ALTER is all there or absent, every row survives, the
    /// indexes match, and the statement can be run (again).
    #[test]
    fn alter_copy_crash_is_atomic() {
        const ALTER: &str = "ALTER TABLE t MODIFY v VARCHAR(20), ADD w INT FIRST";
        let before = vec![(t("id"), t("int")), (t("v"), t("varchar(10)"))];
        let after = vec![
            (t("w"), t("int")),
            (t("id"), t("int")),
            (t("v"), t("varchar(20)")),
        ];
        let (mut applied, mut absent) = (0, 0);
        for n in 0..12 {
            let disk = rustql_storage::SimDisk::new(n);
            let db = altered_table_setup(&disk);
            let (mut db, ok) = crash_during(&disk, db, ALTER, n * 7);
            let got = described(&mut db);
            if ok {
                assert_eq!(got, after, "n={n}: a successful ALTER must be durable");
            }
            assert!(got == before || got == after, "n={n}: {got:?}");
            assert_eq!(ids(&mut db), all_ids(), "n={n}");
            assert_eq!(
                rows(db.execute("SELECT v FROM t WHERE id = 1234").unwrap()),
                vec![vec![t("v000000237")]],
                "n={n}"
            );
            crate::index::check_indexes(&db, "t").unwrap();
            if got == after {
                applied += 1;
                assert_eq!(
                    err(&mut db, ALTER),
                    "ERROR 1060: Duplicate column name 'w'",
                    "n={n}"
                );
            } else {
                absent += 1;
                db.execute(ALTER).unwrap();
                assert_eq!(described(&mut db), after, "n={n}");
                assert_eq!(ids(&mut db), all_ids(), "n={n}");
                crate::index::check_indexes(&db, "t").unwrap();
            }
            db.close().unwrap();
        }
        assert!(
            absent > 0 && applied > 0,
            "absent={absent} applied={applied}"
        );
    }

    /// An instant ADD COLUMN under I/O failures: after a crash, the column
    /// is absent, or there with its default in every row.
    #[test]
    fn instant_add_crash_is_atomic() {
        const ALTER: &str = "ALTER TABLE t ADD c INT DEFAULT 4";
        let mut absent = 0;
        for n in 0..12 {
            let disk = rustql_storage::SimDisk::new(n);
            let db = altered_table_setup(&disk);
            let (mut db, ok) = crash_during(&disk, db, ALTER, n * 7);
            match db.execute("SELECT c FROM t") {
                Ok(r) => assert_eq!(rows(r), vec![vec![Value::Int(4)]; 3000], "n={n}"),
                Err(e) => {
                    assert!(!ok, "n={n}: a successful ALTER must be durable");
                    assert_eq!(
                        e.to_string(),
                        "ERROR 1054: Unknown column 'c' in 'field list'"
                    );
                    absent += 1;
                    db.execute(ALTER).unwrap();
                }
            }
            assert_eq!(ids(&mut db), all_ids(), "n={n}");
            crate::index::check_indexes(&db, "t").unwrap();
            db.close().unwrap();
        }
        assert!(absent > 0, "no ALTER was lost");
    }

    /// A swap through a temporary name under I/O failures: after a crash,
    /// the two tables hold their own or each other's rows, and no table is
    /// missing or left under the temporary name.
    #[test]
    fn rename_crash_is_atomic() {
        let mut swapped = 0;
        let mut kept = 0;
        for n in 0..12 {
            let disk = rustql_storage::SimDisk::new(n);
            let mut db = open_sim(&disk, ALTER_POOL);
            db.execute(
                "CREATE TABLE a (id INT PRIMARY KEY); INSERT INTO a VALUES (1), (2); \
                 CREATE TABLE b (id INT PRIMARY KEY); INSERT INTO b VALUES (7)",
            )
            .unwrap();
            db.close().unwrap();
            let db = crash_and_reopen(&disk, ALTER_POOL);
            let (mut db, ok) =
                crash_during(&disk, db, "RENAME TABLE a TO tmp, b TO a, tmp TO b", n);
            let a = rows(db.execute("SELECT id FROM a").unwrap());
            let b = rows(db.execute("SELECT id FROM b").unwrap());
            if (a.clone(), b.clone()) == (ints(&[7]), ints(&[1, 2])) {
                swapped += 1;
            } else {
                assert!(!ok, "n={n}: a successful RENAME must be durable");
                assert_eq!((a, b), (ints(&[1, 2]), ints(&[7])), "n={n}");
                kept += 1;
            }
            assert!(db.execute("SELECT * FROM tmp").is_err(), "n={n}");
            db.close().unwrap();
        }
        assert!(swapped > 0 && kept > 0, "swapped={swapped} kept={kept}");
    }

    #[test]
    fn describe_and_show_index_shapes() {
        let (_g, p) = tmp();
        let mut db = Database::open(&p).unwrap();
        db.execute(
            "CREATE TABLE t (id INT PRIMARY KEY, u INT, m INT, n INT NOT NULL, w INT, \
             UNIQUE (u), KEY (m, n), UNIQUE (n, w))",
        )
        .unwrap();
        let keys: Vec<Value> = rows(db.execute("DESCRIBE t").unwrap())
            .into_iter()
            .map(|r| r[3].clone())
            .collect();
        assert_eq!(keys, [t("PRI"), t("UNI"), t("MUL"), t("MUL"), t("")]);
        let r = rows(db.execute("SHOW INDEX FROM t").unwrap());
        let got: Vec<String> = r
            .iter()
            .map(|r| {
                r.iter()
                    .map(|v| v.to_string())
                    .collect::<Vec<_>>()
                    .join("|")
            })
            .collect();
        assert_eq!(
            got,
            [
                "t|0|PRIMARY|1|id||BTREE",
                "t|0|u|1|u|YES|BTREE",
                "t|1|m|1|m|YES|BTREE",
                "t|1|m|2|n||BTREE",
                "t|0|n|1|n||BTREE",
                "t|0|n|2|w|YES|BTREE",
            ]
        );
    }

    /// The column names a `SELECT *` returns.
    fn columns(mut r: Vec<QueryResult>) -> Vec<String> {
        match r.pop() {
            Some(QueryResult::Rows { columns, .. }) => columns,
            other => panic!("expected rows, got {other:?}"),
        }
    }

    fn catalog_locks(db: &Database) -> u64 {
        db.shared.catalog_locks.load(Ordering::Relaxed)
    }

    #[test]
    fn def_cache_hit_takes_no_catalog_mutex() {
        let (_g, p) = tmp();
        let mut db = Database::open(&p).unwrap();
        db.execute(
            "CREATE TABLE t (id INT PRIMARY KEY, a INT, KEY (a)); \
             INSERT INTO t VALUES (1, 10), (2, 20), (3, 30)",
        )
        .unwrap();
        // Nothing left for a purge step to read the catalog for.
        db.purge().unwrap();
        // The first use after the DDL misses and fills the cache.
        db.execute("SELECT * FROM t WHERE id = 1").unwrap();
        let before = catalog_locks(&db);
        for i in 0..100 {
            let r = rows(
                db.execute(&format!("SELECT a FROM t WHERE id = {}", i % 3 + 1))
                    .unwrap(),
            );
            assert_eq!(r, [[Value::Int(10 * (i % 3 + 1))]]);
        }
        assert_eq!(catalog_locks(&db), before);
    }

    #[test]
    fn ddl_invalidates_def_cache() {
        let (_g, p) = tmp();
        let mut db = Database::open(&p).unwrap();
        db.execute("CREATE TABLE t (a INT); INSERT INTO t VALUES (1)")
            .unwrap();
        assert_eq!(columns(db.execute("SELECT * FROM t").unwrap()), ["a"]);
        db.execute("DROP TABLE t").unwrap();
        assert!(err(&mut db, "SELECT * FROM t").starts_with("ERROR 1146"));
        db.execute("CREATE TABLE t (x INT, y VARCHAR(5)); INSERT INTO t VALUES (2, 'b')")
            .unwrap();
        let r = db.execute("SELECT * FROM t").unwrap();
        assert_eq!(columns(r.clone()), ["x", "y"]);
        assert_eq!(rows(r), [[Value::Int(2), t("b")]]);
    }

    #[test]
    fn create_index_invalidates_def_cache() {
        let (_g, p) = tmp();
        let mut db = Database::open(&p).unwrap();
        db.execute("CREATE TABLE t (id INT PRIMARY KEY, a INT); INSERT INTO t VALUES (1, 1)")
            .unwrap();
        db.execute("SELECT * FROM t").unwrap();
        db.execute("CREATE INDEX ia ON t (a)").unwrap();
        // The insert must see the new index, or it leaves no entry there.
        db.execute("INSERT INTO t VALUES (2, 2)").unwrap();
        crate::index::check_indexes(&db, "t").unwrap();
        assert_eq!(index_names(&db, "t"), ["ia"]);
        db.execute("DROP INDEX ia ON t").unwrap();
        // ...and must not write to the dropped index's freed tree.
        db.execute("INSERT INTO t VALUES (3, 3)").unwrap();
        crate::index::check_indexes(&db, "t").unwrap();
        assert!(index_names(&db, "t").is_empty());
        assert_eq!(rows(db.execute("SELECT id FROM t").unwrap()).len(), 3);
    }

    #[test]
    fn rolled_back_ddl_leaves_no_stale_def() {
        let (_g, p) = tmp();
        let mut db = Database::open(&p).unwrap();
        db.execute("CREATE TABLE t (id INT PRIMARY KEY, a INT); INSERT INTO t VALUES (1, 1)")
            .unwrap();
        db.execute("SELECT * FROM t").unwrap();
        // Fails after its catalog write, with its own definition cached:
        // the rollback undoes the write, and the cache must not keep it.
        db.shared.fail_after_index_put.store(true, Ordering::SeqCst);
        assert!(err(&mut db, "CREATE INDEX ia ON t (a)").starts_with("ERROR 1105"));
        assert!(index_names(&db, "t").is_empty());
        // An insert that saw the rolled-back index would write to its freed tree.
        db.execute("INSERT INTO t VALUES (2, 2)").unwrap();
        crate::index::check_indexes(&db, "t").unwrap();
        let cached = db.shared.table_def("t").unwrap().unwrap();
        let stored = db.shared.catalog().get("t").unwrap().unwrap();
        assert_eq!(*cached, stored);
    }

    #[test]
    fn failed_create_index_leaves_def_unchanged() {
        let (_g, p) = tmp();
        let mut db = Database::open(&p).unwrap();
        db.execute(
            "CREATE TABLE t (id INT PRIMARY KEY, a INT); INSERT INTO t VALUES (1, 1), (2, 1)",
        )
        .unwrap();
        db.execute("SELECT * FROM t").unwrap();
        // Fails before its catalog write (1062 while filling the index).
        assert!(err(&mut db, "CREATE UNIQUE INDEX ua ON t (a)").starts_with("ERROR 1062"));
        assert!(index_names(&db, "t").is_empty());
        db.execute("INSERT INTO t VALUES (3, 1)").unwrap();
        crate::index::check_indexes(&db, "t").unwrap();
        let cached = db.shared.table_def("t").unwrap().unwrap();
        let stored = db.shared.catalog().get("t").unwrap().unwrap();
        assert_eq!(*cached, stored);
    }

    #[test]
    fn def_cache_follows_persisted_counters() {
        let (_g, p) = tmp();
        let mut db = Database::open(&p).unwrap();
        db.execute("CREATE TABLE t (id INT AUTO_INCREMENT PRIMARY KEY, a INT)")
            .unwrap();
        db.execute("INSERT INTO t (a) VALUES (1), (2), (3)")
            .unwrap();
        let cached = db.shared.table_def("t").unwrap().unwrap();
        let stored = db.shared.catalog().get("t").unwrap().unwrap();
        assert_eq!(stored.next_auto_inc, 4);
        assert_eq!(*cached, stored);
        db.execute("INSERT INTO t (a) VALUES (4)").unwrap();
        let r = rows(db.execute("SELECT id FROM t").unwrap());
        assert_eq!(r.last(), Some(&vec![Value::Int(4)]));
    }

    #[test]
    fn definition_at_the_v2_size_limit_still_fits() {
        // Table name "t" (1 byte, counted twice: key and entry). Fixed part:
        // version 1 + name 4+1 + column count 2 + key count 2 + key position
        // 2 + three u64s 24 + index count 2 = 38; `id INT` is 4+2+1+1 = 8;
        // each 60-character INT column is 4+60+1+1 = 66. 1 + 38 + 8 + 59*66
        // = 3941, and a last column named with 53 characters (59 bytes)
        // brings the entry to exactly 4000.
        let (_g, p) = tmp();
        let mut db = Database::open(&p).unwrap();
        let mut cols = vec!["id INT AUTO_INCREMENT PRIMARY KEY".to_string()];
        for i in 0..59 {
            cols.push(format!("{}{i:02} INT", "c".repeat(58)));
        }
        cols.push(format!("{} INT", "z".repeat(53)));
        db.execute(&format!("CREATE TABLE t ({})", cols.join(", ")))
            .unwrap();
        let stored = db.shared.catalog().get("t").unwrap().unwrap();
        assert_eq!(stored.name.len() + stored.encode_v2().len(), 4000);
        assert_eq!(stored.encode(), stored.encode_v2());
        // Persisting the AUTO_INCREMENT counter rewrites the definition.
        db.execute(&format!("INSERT INTO t ({}) VALUES (1)", "z".repeat(53)))
            .unwrap();
        let stored = db.shared.catalog().get("t").unwrap().unwrap();
        assert_eq!(stored.next_auto_inc, 2);
        assert_eq!(stored.encode()[0], 2);
        // One byte more is still refused.
        *cols.last_mut().unwrap() = format!("{} INT", "z".repeat(54));
        let e = err(&mut db, &format!("CREATE TABLE u ({})", cols.join(", ")));
        assert!(e.starts_with("ERROR 1118"), "{e}");
    }
}

#[cfg(test)]
mod instance_support_tests {
    use super::*;
    use crate::test_util::{TempPath, tmp};

    fn temp_db_in(_tag: &str, globals: Arc<Globals>) -> (Database, TempPath) {
        let (guard, path) = tmp();
        let db = Database::open_in(&path, StorageOptions::default(), globals).unwrap();
        (db, guard)
    }

    fn temp_db(tag: &str) -> (Database, TempPath) {
        temp_db_in(tag, Globals::new())
    }

    fn scalar_in(s: &mut Session<'_>, sql: &str) -> Value {
        match s.execute(sql).unwrap().pop().unwrap() {
            QueryResult::Rows { mut rows, .. } => rows.pop().unwrap().pop().unwrap(),
            other => panic!("{other:?}"),
        }
    }

    fn scalar(db: &Database, sql: &str) -> Value {
        scalar_in(&mut db.session(), sql)
    }

    #[test]
    fn owned_session_outlives_the_borrow() {
        let (db, _dir) = temp_db("owned");
        let mut s: Session<'static> = db.owned_session();
        s.execute("CREATE TABLE t (a INT)").unwrap();
        s.execute("INSERT INTO t VALUES (1)").unwrap();
        assert_eq!(db.table_count().unwrap(), 1);
    }

    #[test]
    fn globals_are_shared_between_databases() {
        let g = Globals::new();
        let (a, _da) = temp_db_in("a", Arc::clone(&g));
        let (b, _db) = temp_db_in("b", Arc::clone(&g));
        a.session()
            .execute("SET GLOBAL innodb_stats_auto_recalc = ON")
            .unwrap();
        assert_eq!(
            scalar(&b, "SELECT @@global.innodb_stats_auto_recalc"),
            Value::Int(1)
        );
        a.session()
            .execute("SET GLOBAL innodb_lock_wait_timeout = 7")
            .unwrap();
        assert_eq!(
            scalar(&b, "SELECT @@global.innodb_lock_wait_timeout"),
            Value::Int(7)
        );
    }

    #[test]
    fn settings_carry_to_another_database() {
        let (a, _da) = temp_db("a");
        let (b, _db) = temp_db("b");
        let mut s = a.owned_session();
        s.execute("SET autocommit = 0").unwrap();
        s.execute("SET SESSION TRANSACTION ISOLATION LEVEL READ COMMITTED")
            .unwrap();
        s.execute("SET wait_timeout = 99, rustql_batch_size = 16, rustql_vectorized = OFF")
            .unwrap();
        s.set_connection_id(42);
        let mut t = b.owned_session();
        t.apply_settings(&s.settings());
        t.set_connection_id(42);
        assert_eq!(scalar_in(&mut t, "SELECT @@autocommit"), Value::Int(0));
        assert_eq!(
            scalar_in(&mut t, "SELECT @@transaction_isolation"),
            Value::Text("READ-COMMITTED".into())
        );
        assert_eq!(scalar_in(&mut t, "SELECT @@wait_timeout"), Value::Int(99));
        assert_eq!(
            scalar_in(&mut t, "SELECT @@rustql_batch_size"),
            Value::Int(16)
        );
        assert_eq!(t.id(), 42);
        assert_eq!(scalar_in(&mut t, "SELECT CONNECTION_ID()"), Value::Int(42));
    }

    #[test]
    fn close_fails_while_an_owned_session_lives() {
        let (db, _dir) = temp_db("close");
        let s = db.owned_session();
        let (db2, _dir2) = temp_db("close2");
        let s2 = db2.owned_session();
        let e = db2.close().unwrap_err();
        assert_eq!(e.code(), 1105);
        drop(s2);
        drop(s);
        db.close().unwrap();
    }
    #[test]
    fn set_global_lock_wait_timeout_spares_existing_sessions() {
        let (mut db, _dir) = temp_db("lwt");
        db.execute("SET GLOBAL innodb_lock_wait_timeout = 3")
            .unwrap();
        let r = db.execute("SELECT @@innodb_lock_wait_timeout").unwrap();
        assert!(matches!(&r[0], QueryResult::Rows { rows, .. } if rows[0][0] == Value::Int(50)));
        assert_eq!(
            scalar(&db, "SELECT @@innodb_lock_wait_timeout"),
            Value::Int(3)
        );
    }

    #[test]
    fn format_version_is_current() {
        let (db, _dir) = temp_db("fmt");
        assert_eq!(db.format_version(), 5);
        assert!(!db.is_broken());
    }
}

#[cfg(test)]
mod referrer_tests {
    use super::*;
    use crate::catalog::{Column, ForeignKeyDef};
    use crate::test_util::tmp;
    use rustql_sql::DataType;
    use rustql_sql::ast::RefAction;
    use rustql_storage::PageId;

    fn table(name: &str, parents: &[&str]) -> TableDef {
        TableDef {
            name: name.to_string(),
            columns: vec![Column {
                name: "a".to_string(),
                ty: DataType::Int,
                nullable: true,
                default: None,
                auto_increment: false,
                instant: None,
            }],
            primary_key: vec![0],
            tree_meta: PageId(5),
            next_auto_inc: 1,
            next_row_id: 1,
            indexes: Vec::new(),
            foreign_keys: parents
                .iter()
                .enumerate()
                .map(|(i, p)| ForeignKeyDef {
                    name: format!("fk{i}"),
                    columns: vec![0],
                    parent: p.to_string(),
                    parent_columns: vec!["a".to_string()],
                    on_delete: RefAction::Restrict,
                    on_update: RefAction::Restrict,
                })
                .collect(),
            other_db: None,
        }
    }

    fn store(shared: &Shared, def: &TableDef) {
        let txn = shared.pool.begin();
        shared.catalog().put(Some(&txn), def).unwrap();
        txn.commit().unwrap();
    }

    fn r(child: &str, fk: usize) -> Referrer {
        Referrer {
            child: child.to_string(),
            fk,
        }
    }

    #[test]
    fn referencing_lists_children() {
        let (_g, p) = tmp();
        let db = Database::open(&p).unwrap();
        let shared = &db.shared;
        store(shared, &table("p", &[]));
        store(shared, &table("c2", &["p"]));
        store(shared, &table("c1", &["p", "p"]));
        assert_eq!(
            *shared.referencing("p").unwrap(),
            vec![r("c1", 0), r("c1", 1), r("c2", 0)]
        );
        assert!(shared.referencing("c1").unwrap().is_empty());
        // A child stored after the map was built shows up once the
        // definition is forgotten.
        store(shared, &table("c0", &["p"]));
        shared.forget_def("c0");
        assert_eq!(
            *shared.referencing("p").unwrap(),
            vec![r("c0", 0), r("c1", 0), r("c1", 1), r("c2", 0)]
        );
    }
}
