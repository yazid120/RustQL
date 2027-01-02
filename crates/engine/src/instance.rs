//! `Instance`: every database in one data folder, for a server.
//!
//! Database `<name>` is the file `<dir>/<name>.db` with its log
//! `<dir>/<name>.db.wal`. The instance opens them all at start and keeps a
//! registry of the open ones, keyed by the lower-cased name (names compare
//! case-insensitively; each keeps the spelling it was created with). A
//! connection works in a database through a `Lease`; `DROP` and `RENAME`
//! refuse while another lease exists, so a database is closed only when no
//! one can reach it.
//!
//! Two locks: `changes` makes `create`, `drop_database` and `rename` run one
//! at a time (they hold it across file work); `state` guards the registry
//! itself and is only ever held briefly. A lease is taken under `state`, and
//! `drop_database`/`rename` check for leases and take the database out of
//! the registry under `state` too, so a lease either comes first (and the
//! change is refused) or finds the name gone (ERROR 1049).

use std::collections::{BTreeMap, HashSet};
use std::fmt;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::SystemTime;

use rustql_storage::{SimDisk, StorageOptions, log_path};

use crate::accounts;
use crate::database::{Database, Globals, broken_error};
use crate::error::{Error, Result};
use crate::grants::Grants;
use crate::session::Session;

/// Whether `name` is a valid database name: 1 to 64 characters from
/// `A-Z a-z 0-9 _ $`.
pub fn valid_database_name(name: &str) -> bool {
    (1..=64).contains(&name.len())
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'$')
}

/// One row of `SHOW DATABASE STATUS`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DatabaseStatus {
    pub name: String,
    pub tables: u64,
    /// Size of `<name>.db` in bytes.
    pub data_length: u64,
    /// Size of `<name>.db.wal` in bytes.
    pub log_length: u64,
    /// The data file's creation time, if the file system reports one.
    pub created: Option<SystemTime>,
    /// The data file format version.
    pub format: u32,
}

/// A connection's hold on one open database: while it lives, the database
/// can't be dropped or renamed by anyone else. Dropping it releases it.
pub struct Lease {
    name: String,
    db: Arc<Database>,
}

impl Lease {
    /// The database's name, in its stored spelling.
    pub fn name(&self) -> &str {
        &self.name
    }

    pub fn database(&self) -> &Database {
        &self.db
    }
}

impl fmt::Debug for Lease {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Lease").field("name", &self.name).finish()
    }
}

/// An open database in the registry. Its `Arc` is held by the registry and
/// by each lease, so the strong count minus one is the number of leases.
struct Entry {
    name: String,
    db: Arc<Database>,
}

#[derive(Default)]
struct State {
    /// Open databases by lower-cased name.
    open: BTreeMap<String, Entry>,
    /// The starting database's lower-cased name, while it exists.
    starting: Option<String>,
    /// Lower-cased stems of `.db` files that could not be opened: those
    /// names count as taken, so the files are never overwritten.
    skipped: HashSet<String>,
}

/// The databases of one data folder (see the module comment).
pub struct Instance {
    dir: PathBuf,
    opts: StorageOptions,
    globals: Arc<Globals>,
    /// An in-memory database for connections with no database selected.
    scratch: Database,
    /// Start-up notes, and later ones from a failed reopen.
    warnings: Mutex<Vec<String>>,
    next_id: AtomicU64,
    changes: Mutex<()>,
    /// Serializes account changes (`with_accounts`).
    account_changes: Mutex<()>,
    /// True inside `enable_accounts`: its reload leaves printing to the caller.
    enabling: std::sync::atomic::AtomicBool,
    /// The grants snapshot; `None` until `enable_accounts`.
    grants: Mutex<Option<Arc<Grants>>>,
    /// The instance's own hold on `mysql` once accounts are enabled.
    mysql_lease: Mutex<Option<Lease>>,
    state: Mutex<State>,
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

fn io_error(e: io::Error) -> Error {
    Error::Storage(rustql_storage::Error::Io(e))
}

fn exists_error(name: &str) -> Error {
    Error::sql(
        1007,
        format!("Can't create database '{name}'; database exists"),
    )
}

fn unknown_error(name: &str) -> Error {
    Error::sql(1049, format!("Unknown database '{name}'"))
}

fn invalid_error(name: &str) -> Error {
    Error::sql(1102, format!("Incorrect database name '{name}'"))
}

fn in_use_error(name: &str) -> Error {
    Error::sql(
        1105,
        format!("Database '{name}' is in use by another connection"),
    )
}

/// An open error as a start-up note: a storage error without the
/// `ERROR 1030` wrapping, which says nothing to someone reading the log.
fn describe(e: &Error) -> String {
    match e {
        Error::Storage(s) => s.to_string(),
        other => other.to_string(),
    }
}

/// Removes `path`; a missing file is fine.
fn remove_if_exists(path: &Path) -> io::Result<()> {
    match fs::remove_file(path) {
        Err(e) if e.kind() != io::ErrorKind::NotFound => Err(e),
        _ => Ok(()),
    }
}

/// Renames `from` to `to`. For a change of case only, a file system that
/// refuses (it sees the same name) gets two steps via a temporary name.
fn move_file(from: &Path, to: &Path, case_only: bool) -> io::Result<()> {
    match fs::rename(from, to) {
        Err(_) if case_only => {
            let mut tmp = to.as_os_str().to_owned();
            tmp.push(".renaming");
            let tmp = PathBuf::from(tmp);
            fs::rename(from, &tmp)?;
            fs::rename(&tmp, to)
        }
        r => r,
    }
}

impl Instance {
    /// Opens the data folder `dir` (created if missing): opens or creates
    /// `<starting>.db` (an error there fails `open`), then opens every other
    /// `*.db` whose stem is a valid name. Files that fail to open, or whose
    /// stem is not a valid name, are skipped with a note in `warnings`; a
    /// log with no data file of its name is deleted (it is never replayed),
    /// with a note too.
    pub fn open(dir: &Path, starting: Option<&str>, opts: StorageOptions) -> Result<Arc<Instance>> {
        fs::create_dir_all(dir).map_err(io_error)?;
        let globals = Globals::new();
        let mut warnings = Vec::new();
        let mut st = State::default();

        // Orphan logs first, so a starting database with only a log is
        // created fresh.
        for file in list_dir(dir)? {
            if let Some(stem) = file.strip_suffix(".db.wal") {
                let data = dir.join(format!("{stem}.db"));
                if !data.exists() {
                    // One bad file must not stop the server: a log that
                    // can't be deleted is only noted.
                    match remove_if_exists(&dir.join(&file)) {
                        Ok(()) => warnings.push(format!(
                            "deleted {file}: no {stem}.db beside it (a log without its data file is never replayed)"
                        )),
                        Err(e) => warnings.push(format!(
                            "could not delete {file} (no {stem}.db beside it): {e}"
                        )),
                    }
                }
            }
        }

        if let Some(name) = starting {
            if !valid_database_name(name) {
                return Err(invalid_error(name));
            }
            let path = dir.join(format!("{name}.db"));
            let db = Database::open_in(&path, opts, Arc::clone(&globals))?;
            let key = name.to_ascii_lowercase();
            st.open.insert(
                key.clone(),
                Entry {
                    name: name.to_string(),
                    db: Arc::new(db),
                },
            );
            st.starting = Some(key);
        }

        let files = list_dir(dir)?;
        let starting_listed = starting.is_some_and(|s| files.contains(&format!("{s}.db")));
        for file in &files {
            let Some(stem) = file.strip_suffix(".db") else {
                continue;
            };
            if !dir.join(file).is_file() || starting == Some(stem) {
                continue;
            }
            if !valid_database_name(stem) {
                warnings.push(format!(
                    "ignoring {file}: '{stem}' is not a valid database name (1 to 64 characters from A-Z a-z 0-9 _ $)"
                ));
                continue;
            }
            let key = stem.to_ascii_lowercase();
            if st.starting.as_deref() == Some(key.as_str()) && !starting_listed {
                // A case-insensitive file system lists the starting
                // database's file in its own spelling: the same file.
                continue;
            }
            if let Some(other) = st.open.get(&key) {
                warnings.push(format!(
                    "skipping {file}: database '{}' already has this name in another case",
                    other.name
                ));
                st.skipped.insert(key);
                continue;
            }
            if st.skipped.contains(&key) {
                warnings.push(format!(
                    "skipping {file}: another skipped file has this name in another case"
                ));
                continue;
            }
            match Database::open_in(&dir.join(file), opts, Arc::clone(&globals)) {
                Ok(db) => {
                    st.open.insert(
                        key,
                        Entry {
                            name: stem.to_string(),
                            db: Arc::new(db),
                        },
                    );
                }
                Err(e) => {
                    warnings.push(format!("skipping {file}: {}", describe(&e)));
                    st.skipped.insert(key);
                }
            }
        }

        let scratch_disk = SimDisk::new(0);
        let scratch = Database::open_on_in(
            Box::new(scratch_disk.file("db")),
            Box::new(scratch_disk.file("db.wal")),
            StorageOptions { frames: 0, ..opts },
            Arc::clone(&globals),
        )?;

        Ok(Arc::new(Instance {
            dir: dir.to_path_buf(),
            opts,
            globals,
            scratch,
            warnings: Mutex::new(warnings),
            next_id: AtomicU64::new(1),
            changes: Mutex::new(()),
            account_changes: Mutex::new(()),
            enabling: std::sync::atomic::AtomicBool::new(false),
            grants: Mutex::new(None),
            mysql_lease: Mutex::new(None),
            state: Mutex::new(st),
        }))
    }

    /// Turns accounts on: opens (creating) `mysql`, holds a lease on it for
    /// the life of the instance, creates the missing grant tables, makes
    /// sure `root` exists (see below) and loads the grants snapshot. Without
    /// `enable_accounts` an instance behaves as before.
    ///
    /// With no `user` rows, `root@%` is inserted with every global
    /// privilege and the password `root_password` (none: empty). With a
    /// password given and rows present, `root@%` (inserted if missing) and
    /// any `root@localhost` are reset to that password and every global
    /// privilege: the recovery path. A grant table with other columns
    /// refuses to start.
    pub fn enable_accounts(&self, root_password: Option<&str>) -> Result<()> {
        let _changes = lock(&self.changes);
        if lock(&self.mysql_lease).is_some() {
            return Err(Error::sql(1105, "Accounts are already enabled"));
        }
        let have = {
            let st = lock(&self.state);
            if st.open.contains_key("mysql") {
                true
            } else if st.skipped.contains("mysql") {
                return Err(Error::sql(
                    1105,
                    "mysql.db could not be opened; move it aside to recreate it",
                ));
            } else {
                false
            }
        };
        if !have {
            self.insert("mysql")?;
        }
        *lock(&self.mysql_lease) = Some(self.lease("mysql")?);
        self.enabling
            .store(true, std::sync::atomic::Ordering::SeqCst);
        let result = self.bootstrap_accounts(root_password);
        self.enabling
            .store(false, std::sync::atomic::Ordering::SeqCst);
        if result.is_err() {
            *lock(&self.mysql_lease) = None;
            *lock(&self.grants) = None;
        }
        result
    }

    fn bootstrap_accounts(&self, root_password: Option<&str>) -> Result<()> {
        {
            let mut s = self.mysql_session()?;
            accounts::upgrade_tables(&mut s)?;
            accounts::ensure_tables(&mut s)?;
        }
        self.with_accounts(|s| accounts::bootstrap(s, root_password))
    }

    /// The grants snapshot; `None` until accounts are enabled.
    pub fn grants(&self) -> Option<Arc<Grants>> {
        lock(&self.grants).clone()
    }

    /// Re-reads the grant tables into a new snapshot; on an error the old
    /// one stays. Rows that are skipped add a line to `warnings` (once). The
    /// lines that are new are returned, and written to standard error as
    /// they are found, except while accounts are being enabled (the server
    /// prints `warnings` itself after that).
    pub fn reload_grants(&self) -> Result<Vec<String>> {
        let (grants, notes) = {
            let mut s = self.mysql_session()?;
            accounts::read_grants(&mut s)?
        };
        let mut fresh = Vec::new();
        {
            let mut w = lock(&self.warnings);
            for n in notes {
                if !w.contains(&n) {
                    w.push(n.clone());
                    fresh.push(n);
                }
            }
        }
        if !self.enabling.load(std::sync::atomic::Ordering::SeqCst) {
            for n in &fresh {
                eprintln!("{n}");
            }
        }
        *lock(&self.grants) = Some(Arc::new(grants));
        Ok(fresh)
    }

    /// Runs `f` on a fresh session on `mysql` in one transaction (committed
    /// on `Ok`, rolled back on `Err`), one account change at a time, then
    /// reloads the grants.
    pub fn with_accounts<T>(&self, f: impl FnOnce(&mut Session<'_>) -> Result<T>) -> Result<T> {
        let _one = lock(&self.account_changes);
        let mut s = self.mysql_session()?;
        s.execute("BEGIN")?;
        match f(&mut s) {
            Ok(v) => {
                if let Err(e) = s.execute("COMMIT") {
                    let _ = s.execute("ROLLBACK");
                    return Err(e);
                }
                drop(s);
                self.reload_grants()?;
                Ok(v)
            }
            Err(e) => {
                let _ = s.execute("ROLLBACK");
                Err(e)
            }
        }
    }

    /// A new session on `mysql`, through the instance's own lease.
    fn mysql_session(&self) -> Result<Session<'static>> {
        let guard = lock(&self.mysql_lease);
        let lease = guard.as_ref().ok_or_else(accounts::not_enabled_error)?;
        let mut s = lease.database().owned_session();
        s.select_db(lease.name())?;
        Ok(s)
    }

    /// ERROR 3552 when accounts are enabled and any of `names` is `mysql`
    /// (any case).
    pub(crate) fn check_not_system(&self, names: &[&str]) -> Result<()> {
        if names.iter().any(|n| n.eq_ignore_ascii_case("mysql")) && self.grants().is_some() {
            return Err(accounts::system_schema_error());
        }
        Ok(())
    }

    /// Start-up notes, one line each, each naming its file (and any later
    /// note from a database that could not be reopened after a failed
    /// drop or rename).
    pub fn warnings(&self) -> Vec<String> {
        lock(&self.warnings).clone()
    }

    /// The starting database's current spelling (it follows a rename);
    /// `None` without one, or after it was dropped.
    pub fn starting(&self) -> Option<String> {
        let st = lock(&self.state);
        let key = st.starting.as_ref()?;
        st.open.get(key).map(|e| e.name.clone())
    }

    /// The open databases, sorted by name case-insensitively.
    pub fn names(&self) -> Vec<String> {
        lock(&self.state)
            .open
            .values()
            .map(|e| e.name.clone())
            .collect()
    }

    /// A new connection id: 1, 2, 3...
    pub fn next_connection_id(&self) -> u64 {
        self.next_id.fetch_add(1, Ordering::Relaxed)
    }

    /// A lease on the open database `name` (any case); ERROR 1049 if there
    /// is none.
    pub fn lease(&self, name: &str) -> Result<Lease> {
        let st = lock(&self.state);
        let e = st
            .open
            .get(&name.to_ascii_lowercase())
            .ok_or_else(|| unknown_error(name))?;
        Ok(Lease {
            name: e.name.clone(),
            db: Arc::clone(&e.db),
        })
    }

    /// The table names of the open database `db` (any case), with its
    /// stored spelling; ERROR 1049 if there is none.
    pub fn table_names(&self, db: &str) -> Result<(String, Vec<String>)> {
        let lease = self.lease(db)?;
        let names = lease.database().owned_session().table_names()?;
        Ok((lease.name().to_string(), names))
    }

    /// A session on the instance's in-memory scratch database, for a
    /// connection with no database selected.
    pub fn scratch_session(&self) -> Session<'static> {
        self.scratch.owned_session()
    }

    /// `CREATE DATABASE [IF NOT EXISTS] name`: rows affected, 1 (or 0 for
    /// the `IF NOT EXISTS` no-op). A stray `<name>.db.wal` is deleted
    /// first, never replayed.
    pub fn create(&self, name: &str, if_not_exists: bool) -> Result<u64> {
        if !valid_database_name(name) {
            return Err(invalid_error(name));
        }
        let _changes = lock(&self.changes);
        {
            let st = lock(&self.state);
            if st.open.contains_key(&name.to_ascii_lowercase()) || self.is_known_file(&st, name) {
                return if if_not_exists {
                    Ok(0)
                } else {
                    Err(exists_error(name))
                };
            }
        }
        let data = self.data_path(name);
        remove_if_exists(&log_path(&data)).map_err(io_error)?;
        self.insert(name)?;
        Ok(1)
    }

    /// `DROP DATABASE [IF EXISTS] name`: the number of tables it held (0
    /// for the `IF EXISTS` no-op). `own` is the caller's lease on that
    /// database, if it holds one: it does not count as another
    /// connection's. On a refusal the lease comes back.
    pub fn drop_database(
        &self,
        name: &str,
        if_exists: bool,
        own: Option<Lease>,
    ) -> std::result::Result<u64, (Error, Option<Lease>)> {
        if let Err(e) = self.check_not_system(&[name]) {
            return Err((e, own));
        }
        let _changes = lock(&self.changes);
        let key = name.to_ascii_lowercase();
        let (entry, tables, was_starting) = {
            let mut st = lock(&self.state);
            let Some(entry) = st.open.get(&key) else {
                return if if_exists {
                    Ok(0)
                } else {
                    Err((
                        Error::sql(
                            1008,
                            format!("Can't drop database '{name}'; database doesn't exist"),
                        ),
                        own,
                    ))
                };
            };
            if let Err(e) = check_free(entry, own.as_ref()) {
                return Err((e, own));
            }
            let tables = match entry.db.table_count() {
                Ok(n) => n,
                Err(_) if entry.db.is_broken() => 0,
                Err(e) => return Err((e, own)),
            };
            let entry = st.open.remove(&key).expect("looked up above");
            let was_starting = st.starting.as_deref() == Some(key.as_str());
            if was_starting {
                st.starting = None;
            }
            drop(own);
            (entry, tables, was_starting)
        };
        let name = entry.name.clone();
        let data = self.data_path(&name);
        if let Err(e) = close_entry(entry) {
            // Its files are untouched: it reopens (recovering) and stays.
            self.reinsert(&name, was_starting, false, None);
            return Err((e, None));
        }
        // The data file first, then the log. A crash between the two leaves
        // a log with no data file, which the next start (or a `create` or
        // `rename` onto the name) deletes without replaying: the drop is
        // complete. Deleting the log first could instead leave the data file
        // of a broken database without the log holding its committed changes.
        remove_if_exists(&data).map_err(|e| (io_error(e), None))?;
        remove_if_exists(&log_path(&data)).map_err(|e| (io_error(e), None))?;
        Ok(tables)
    }

    /// `RENAME DATABASE from TO to`. On success, a lease on the renamed
    /// database if `own` (the caller's lease on `from`) was given. On a
    /// refusal the lease comes back.
    pub fn rename(
        &self,
        from: &str,
        to: &str,
        own: Option<Lease>,
    ) -> std::result::Result<Option<Lease>, (Error, Option<Lease>)> {
        if let Err(e) = self.check_not_system(&[from, to]) {
            return Err((e, own));
        }
        let _changes = lock(&self.changes);
        let from_key = from.to_ascii_lowercase();
        let to_key = to.to_ascii_lowercase();
        let case_only = from_key == to_key;
        let wanted = own.is_some();
        let (entry, was_starting) = {
            let mut st = lock(&self.state);
            let Some(entry) = st.open.get(&from_key) else {
                return Err((unknown_error(from), own));
            };
            if !valid_database_name(to) {
                return Err((invalid_error(to), own));
            }
            if !case_only && (st.open.contains_key(&to_key) || self.is_known_file(&st, to)) {
                return Err((exists_error(to), own));
            }
            // On a case-sensitive file system a skipped file may differ from
            // `from` only in case (`shop.db` beside an open `Shop.db`): a
            // case-only rename must not move over it.
            if case_only && st.skipped.contains(&to_key) {
                return Err((exists_error(to), own));
            }
            if let Err(e) = check_free(entry, own.as_ref()) {
                return Err((e, own));
            }
            // A broken database is closed without a checkpoint: its log may
            // hold committed changes its data file lacks, and moving the
            // two apart could lose them. It recovers at the next start.
            if entry.db.is_broken() {
                return Err((broken_error(), own));
            }
            if entry.name == to {
                return Ok(own);
            }
            let entry = st.open.remove(&from_key).expect("looked up above");
            let was_starting = st.starting.as_deref() == Some(from_key.as_str());
            if was_starting {
                st.starting = None;
            }
            drop(own);
            (entry, was_starting)
        };
        let old_name = entry.name.clone();
        let old_data = self.data_path(&old_name);
        let new_data = self.data_path(to);
        let restore = |e: Error| {
            let lease = self.reinsert(&old_name, was_starting, wanted, Some(&new_data));
            (e, lease)
        };
        // Broken databases are refused above, so `clean` holds after a
        // successful close; it is kept explicit for the log below.
        let clean = !entry.db.is_broken();
        close_entry(entry).map_err(restore)?;
        if !case_only {
            // A stray log under the new name must not be replayed.
            remove_if_exists(&log_path(&new_data)).map_err(|e| restore(io_error(e)))?;
        }
        move_file(&old_data, &new_data, case_only).map_err(|e| restore(io_error(e)))?;
        let old_log = log_path(&old_data);
        if old_log.exists()
            && let Err(e) = move_file(&old_log, &log_path(&new_data), case_only)
        {
            // After a clean close the log holds nothing to replay, so it may
            // go (as at start-up, for a log with no data file). Otherwise,
            // or if it can't go, the data file moves back beside it and the
            // rename fails with the error.
            let gone = clean && remove_if_exists(&old_log).is_ok();
            if !gone {
                // If even that fails, the reopen finds no data file and
                // records a warning naming where it is.
                let _ = move_file(&new_data, &old_data, case_only);
                return Err(restore(io_error(e)));
            }
        }
        match self.insert(to) {
            Ok(db) => {
                let mut st = lock(&self.state);
                if was_starting {
                    st.starting = Some(to_key);
                }
                Ok(wanted.then(|| Lease {
                    name: to.to_string(),
                    db,
                }))
            }
            Err(e) => {
                lock(&self.state).skipped.insert(to_key);
                Err((e, None))
            }
        }
    }

    /// `SHOW DATABASE STATUS [LIKE pattern]`: one row per open database
    /// (the pattern compares case-insensitively), sorted by name.
    pub fn status(&self, like: Option<&str>) -> Result<Vec<DatabaseStatus>> {
        let pattern = like.map(str::to_lowercase);
        let st = lock(&self.state);
        let mut out = Vec::new();
        for (key, e) in &st.open {
            if pattern
                .as_deref()
                .is_some_and(|p| !crate::eval::like(key, p))
            {
                continue;
            }
            let tables = match e.db.table_count() {
                Ok(n) => n,
                Err(_) if e.db.is_broken() => 0,
                Err(err) => return Err(err),
            };
            let data = self.data_path(&e.name);
            let meta = fs::metadata(&data).ok();
            out.push(DatabaseStatus {
                name: e.name.clone(),
                tables,
                data_length: meta.as_ref().map_or(0, fs::Metadata::len),
                log_length: fs::metadata(log_path(&data)).map_or(0, |m| m.len()),
                created: meta.and_then(|m| m.created().ok()),
                format: e.db.format_version(),
            });
        }
        Ok(out)
    }

    /// Whether `name` (not open) is taken by a file anyway: one skipped at
    /// start, or one that appeared since. `create` and `rename` never
    /// overwrite it.
    fn is_known_file(&self, st: &State, name: &str) -> bool {
        st.skipped.contains(&name.to_ascii_lowercase()) || self.data_path(name).exists()
    }

    fn data_path(&self, name: &str) -> PathBuf {
        self.dir.join(format!("{name}.db"))
    }

    /// Opens (or creates) `<name>.db` and adds it to the registry.
    fn insert(&self, name: &str) -> Result<Arc<Database>> {
        let db = Database::open_in(&self.data_path(name), self.opts, Arc::clone(&self.globals))?;
        let db = Arc::new(db);
        lock(&self.state).open.insert(
            name.to_ascii_lowercase(),
            Entry {
                name: name.to_string(),
                db: Arc::clone(&db),
            },
        );
        Ok(db)
    }

    /// After a failed drop or rename step: reopens `name` (its files
    /// untouched, so recovery runs if the close did not finish), with a
    /// lease if `wanted`. A data file left under the case-only rename's
    /// temporary name (`<name>.db.renaming`, any case) is moved back first.
    /// If the data file is still missing, nothing is created: the name is
    /// marked as a skipped file, with a warning naming where the data may
    /// be (`hint`, the rename's target). If the reopen fails, the name is
    /// marked skipped too, so it is never overwritten.
    fn reinsert(
        &self,
        name: &str,
        was_starting: bool,
        wanted: bool,
        hint: Option<&Path>,
    ) -> Option<Lease> {
        let key = name.to_ascii_lowercase();
        let data = self.data_path(name);
        self.move_back_renaming(&data);
        if !data.is_file() {
            lock(&self.state).skipped.insert(key);
            let file = |p: &Path| {
                p.file_name()
                    .map_or_else(String::new, |f| f.to_string_lossy().into_owned())
            };
            let place = match hint {
                Some(h) => format!(" (its data may be in {} or {}.renaming)", file(h), file(h)),
                None => String::new(),
            };
            lock(&self.warnings).push(format!(
                "database '{name}' could not be reopened: {name}.db is missing{place}"
            ));
            return None;
        }
        // A skipped file already marked under this name (another case on
        // disk) must stay protected after the reopen.
        let was_skipped = lock(&self.state).skipped.contains(&key);
        match self.insert(name) {
            Ok(db) => {
                let mut st = lock(&self.state);
                if !was_skipped {
                    st.skipped.remove(&key);
                }
                if was_starting {
                    st.starting = Some(key);
                }
                wanted.then(|| Lease {
                    name: name.to_string(),
                    db,
                })
            }
            Err(e) => {
                lock(&self.state).skipped.insert(key);
                lock(&self.warnings).push(format!(
                    "database '{name}' could not be reopened: {}",
                    describe(&e)
                ));
                None
            }
        }
    }

    /// Moves `<data>.renaming` and `<data>.wal.renaming` (names compared
    /// case-insensitively), left by a case-only rename's failed second
    /// step, back to `data` and its log, when those are missing. Best
    /// effort.
    fn move_back_renaming(&self, data: &Path) {
        let Ok(files) = list_dir(&self.dir) else {
            return;
        };
        for target in [data.to_path_buf(), log_path(data)] {
            let Some(base) = target.file_name().and_then(|f| f.to_str()) else {
                continue;
            };
            let tmp = format!("{base}.renaming").to_ascii_lowercase();
            if target.exists() {
                continue;
            }
            if let Some(found) = files.iter().find(|f| f.to_ascii_lowercase() == tmp) {
                let _ = fs::rename(self.dir.join(found), &target);
            }
        }
    }
}

/// Closes a database taken out of the registry. `check_free` passed under
/// the registry lock and no lease can be made since, so the registry's
/// handle is the only one.
fn close_entry(entry: Entry) -> Result<()> {
    match Arc::try_unwrap(entry.db) {
        Ok(db) => db.close(),
        Err(_) => unreachable!("a lease was made on a database outside the registry"),
    }
}

/// ERROR 1105 unless the only handles on `entry`'s database are the
/// registry's and `own` (when `own` is a lease on it), and no session on
/// it outlives its lease.
/// `own`, when given, must be a lease on this database: one on another
/// database would be released by the change, so it is refused. Errors name
/// the database in its stored spelling.
fn check_free(entry: &Entry, own: Option<&Lease>) -> Result<()> {
    let name = &entry.name;
    if own.is_some_and(|l| !Arc::ptr_eq(&l.db, &entry.db)) {
        return Err(Error::sql(
            1105,
            format!("Unknown error: the lease passed in is not on database '{name}'"),
        ));
    }
    let handles = 1 + usize::from(own.is_some());
    if Arc::strong_count(&entry.db) > handles || entry.db.has_open_sessions() {
        return Err(in_use_error(name));
    }
    Ok(())
}

/// The UTF-8 file names in `dir`, sorted (others are not database files).
fn list_dir(dir: &Path) -> Result<Vec<String>> {
    let mut names = Vec::new();
    for entry in fs::read_dir(dir).map_err(io_error)? {
        let entry = entry.map_err(io_error)?;
        if let Ok(name) = entry.file_name().into_string() {
            names.push(name);
        }
    }
    names.sort();
    Ok(names)
}

impl Drop for Instance {
    /// Closes every database no lease holds any more cleanly (best effort);
    /// the rest are left to recover on the next open.
    fn drop(&mut self) {
        *lock(&self.mysql_lease) = None;
        let open = std::mem::take(&mut lock(&self.state).open);
        for (_, entry) in open {
            if let Ok(db) = Arc::try_unwrap(entry.db) {
                let _ = db.close();
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicU64, Ordering};

    use rustql_storage::StorageOptions;

    use super::Instance;
    use crate::database::{Database, QueryResult};
    use crate::value::Value;

    static COUNTER: AtomicU64 = AtomicU64::new(0);

    /// A fresh, empty temp folder, removed on drop.
    struct TempDir(PathBuf);

    impl TempDir {
        fn new() -> TempDir {
            let n = COUNTER.fetch_add(1, Ordering::SeqCst);
            let p = std::env::temp_dir()
                .join(format!("rustql-instance-unit-{}-{n}", std::process::id()));
            let _ = fs::remove_dir_all(&p);
            fs::create_dir_all(&p).unwrap();
            TempDir(p)
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    /// A reopen with the data file gone (moved away by a rename step that
    /// failed) must not create an empty database over the name.
    #[test]
    fn reinsert_without_data_file_skips_the_name() {
        let dir = TempDir::new();
        let inst = Instance::open(&dir.0, None, StorageOptions::default()).unwrap();
        let hint = dir.0.join("elsewhere.db");
        assert!(inst.reinsert("ghost", false, true, Some(&hint)).is_none());
        assert!(!dir.0.join("ghost.db").exists());
        assert!(inst.names().is_empty());
        assert!(super::lock(&inst.state).skipped.contains("ghost"));
        let w = inst.warnings();
        assert!(
            w.iter()
                .any(|l| l.contains("ghost.db") && l.contains("elsewhere.db")),
            "{w:?}"
        );
        assert_eq!(
            inst.create("GHOST", false).unwrap_err().to_string(),
            "ERROR 1007: Can't create database 'GHOST'; database exists"
        );
    }

    /// A data file left under the two-step rename's temporary name is
    /// moved back and reopened.
    #[test]
    fn reinsert_moves_a_renaming_file_back() {
        let dir = TempDir::new();
        let path = dir.0.join("Keep.db");
        let mut db = Database::open(&path).unwrap();
        db.execute("CREATE TABLE t (x INT); INSERT INTO t VALUES (5)")
            .unwrap();
        db.close().unwrap();
        fs::rename(&path, dir.0.join("KEEP.db.renaming")).unwrap();
        let inst = Instance::open(&dir.0, None, StorageOptions::default()).unwrap();
        assert!(inst.names().is_empty());
        let lease = inst.reinsert("Keep", false, true, None).unwrap();
        assert!(path.exists());
        assert!(!dir.0.join("KEEP.db.renaming").exists());
        match lease
            .database()
            .session()
            .execute("SELECT x FROM t")
            .unwrap()
            .pop()
        {
            Some(QueryResult::Rows { rows, .. }) => assert_eq!(rows, vec![vec![Value::Int(5)]]),
            other => panic!("{other:?}"),
        }
    }
}
