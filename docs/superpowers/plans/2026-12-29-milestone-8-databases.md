# Milestone 8: several databases per server. Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** One RustQL server serves every database in a data folder, with
`CREATE`/`DROP`/`RENAME DATABASE`, `SHOW DATABASES [LIKE]`,
`SHOW CREATE DATABASE`, `SHOW DATABASE STATUS` and a `USE` that switches
databases on one connection.

**Architecture:** Two new engine types sit above `Database`. `Instance`
(`crates/engine/src/instance.rs`) owns the data folder and a registry of
open databases, with leases counting which connection is in which
database. `Connection` (`crates/engine/src/connection.rs`) is what a
client connection runs: it routes database statements to the `Instance`
and everything else to a `Session` of its current database, swapping
sessions on `USE` while carrying settings and the connection id. The
server crate swaps `Session` for `Connection` and `&Database` for
`Arc<Instance>`. The shell keeps using `Database` directly.

**Tech Stack:** Rust 2024, std only, crates `rustql-sql`, `rustql-engine`,
`rustql-server`, `rustql-cli`.

**Spec:** `docs/superpowers/specs/2026-12-29-milestone-8-databases-design.md`

## Global Constraints

- Rust std only: no new crates. No `unsafe`. No data file format change (stays v5).
- MySQL error numbers and messages, exactly:
  - `ERROR 1007: Can't create database '<name>'; database exists`
  - `ERROR 1008: Can't drop database '<name>'; database doesn't exist`
  - `ERROR 1049: Unknown database '<name>'` (existing)
  - `ERROR 1046: No database selected` (SQLSTATE 3D000, already mapped)
  - `ERROR 1102: Incorrect database name '<name>'`
  - `ERROR 1105: Database '<name>' is in use by another connection`
  - `ERROR 1105: Cannot change the database while a transaction is open; COMMIT or ROLLBACK first`
  - `ERROR 1105: <STATEMENT> needs the server (--serve)`, `<STATEMENT>` one of `CREATE DATABASE`, `DROP DATABASE`, `RENAME DATABASE`, `SHOW DATABASE STATUS` (shell only)
- Database names: 1 to 64 characters from `A-Z a-z 0-9 _ $`; compared case-insensitively everywhere; a database keeps the spelling it was created with, and that spelling is what `SHOW DATABASES` and `DATABASE()` return.
- Files: database `<name>` is `<dir>/<name>.db`, log `<dir>/<name>.db.wal`.
- Result shapes:
  - `CREATE DATABASE`: OK, 1 row affected.
  - `DROP DATABASE`: OK, affected rows = number of tables it held.
  - `RENAME DATABASE`: OK, 0 rows.
  - `IF [NOT] EXISTS` no-ops: OK, 0 rows.
  - `SHOW DATABASES`: one column `Database`, sorted by name case-insensitively.
  - `SHOW CREATE DATABASE`: columns `Database`, `Create Database`, the second ``CREATE DATABASE `name` /*!40100 DEFAULT CHARACTER SET utf8mb4 */`` (``CREATE DATABASE IF NOT EXISTS `name` ...`` when asked).
  - `SHOW DATABASE STATUS`: columns `Database`, `Tables` (BIGINT), `Data_length` (BIGINT), `Log_length` (BIGINT), `Total_length` (BIGINT), `Create_time` (DATETIME, UTC, NULL when the file system gives none), `Format` (INT); sorted like `SHOW DATABASES`.
- `CREATE`, `DROP` and `RENAME DATABASE` commit the connection's open transaction first, as other DDL does.
- `SET GLOBAL innodb_stats_auto_recalc` and `SET GLOBAL innodb_lock_wait_timeout` are server-wide across every database in an instance. (Plan ruling: the spec names only the first; the second is the same kind of MySQL global, held today in the same per-database `Shared`.)
- A connection id is stable for the life of a connection, across `USE`.
- The shell (`rustql FILE`, `-e`) and the public `Database` / `Database::session()` API keep today's behaviour, except the four statements above that need the server.
- Test command (cargo-built exes are blocked on Windows; run in WSL):
  `wsl.exe -e bash -lc 'export PATH=$HOME/.cargo/bin:$PATH; cd /mnt/c/laragon/www/RustQL && cargo test --target-dir /tmp/rustql-target -p <crate> <filter>'`
  Before each commit: `cargo test --workspace`, `cargo clippy --workspace --all-targets -- -D warnings`, `cargo fmt --check`, all with `--target-dir /tmp/rustql-target` where applicable, all clean.
- Commits end with `Co-Authored-By: Claude Opus 5.5 <noreply@anthropic.com>`. Never touch the untracked `demo.db`, `demo.db.wal`, `admin.db`, `admin.db.wal` or `test.sql`. Branch `milestone-8-databases`.

## Review Focus

1. Names differing only in case: `CREATE DATABASE Shop` when `shop` exists is ERROR 1007; `USE SHOP` enters `shop`, and `DATABASE()` returns `shop`. (Task 3 and Task 4 tests.)
2. Dropping your own current database inside an open transaction: the transaction commits first, the drop succeeds, `DATABASE()` is NULL, and the next `SHOW TABLES` is ERROR 1046. (Task 4 test.)
3. One batch `CREATE DATABASE d; USE d; CREATE TABLE t (a INT); INSERT INTO t VALUES (1)` leaves `t` with one row in `d`, and a failing statement mid-batch keeps the earlier effects. (Task 4 test.)
4. `--datadir` on an empty folder, client connects with no database: `SELECT 1` works, `SHOW TABLES` is ERROR 1046, `CREATE DATABASE x; USE x; SHOW TABLES` works. (Task 5 test.)
5. An old-format or garbage `.db` file in the folder: the server starts, prints a warning naming the file, does not list it, and `CREATE DATABASE` of its name is ERROR 1007 without touching the file. (Task 3 test.)

---

### Task 1: Parser and shell behaviour for the database statements

**Files:**
- Modify: `crates/sql/src/ast.rs`, `crates/sql/src/parser.rs`, `crates/sql/src/display.rs`
- Modify: `crates/engine/src/session.rs` (statement kinds), `crates/engine/src/sysvars.rs` (`SHOW DATABASES LIKE`, `SHOW CREATE DATABASE` for the one database, the needs-the-server errors)
- Test: parser unit tests in `crates/sql/src/parser.rs`; `crates/engine/tests/slt/server_sql.slt`

**Interfaces:**
- Produces (in `rustql_sql::Statement`):
  - `ShowDatabases { like: Option<String> }` (replaces the unit variant `ShowDatabases`)
  - `CreateDatabase { name: String, if_not_exists: bool }`, from `CREATE DATABASE|SCHEMA [IF NOT EXISTS] name`
  - `DropDatabase { name: String, if_exists: bool }`, from `DROP DATABASE|SCHEMA [IF EXISTS] name`
  - `RenameDatabase { from: String, to: String }`, from `RENAME DATABASE|SCHEMA a TO b`
  - `ShowCreateDatabase { name: String, if_not_exists: bool }`, from `SHOW CREATE DATABASE|SCHEMA [IF NOT EXISTS] name`
  - `ShowDatabaseStatus { like: Option<String> }`, from `SHOW DATABASE STATUS [LIKE 'pat']`
  - Names go through the existing `ident()` (backticks allowed). Display prints each back as written (canonical upper-case keywords, backticked names as other statements do).

- [ ] **Step 1: Parser tests**

```rust
#[test]
fn database_statements_parse() {
    assert_eq!(first_of("CREATE DATABASE shop"), Statement::CreateDatabase { name: "shop".into(), if_not_exists: false });
    assert_eq!(first_of("create schema if not exists `Shop`"), Statement::CreateDatabase { name: "Shop".into(), if_not_exists: true });
    assert_eq!(first_of("DROP DATABASE IF EXISTS shop"), Statement::DropDatabase { name: "shop".into(), if_exists: true });
    assert_eq!(first_of("RENAME DATABASE a TO b"), Statement::RenameDatabase { from: "a".into(), to: "b".into() });
    assert_eq!(first_of("SHOW DATABASES LIKE 'sh%'"), Statement::ShowDatabases { like: Some("sh%".into()) });
    assert_eq!(first_of("SHOW SCHEMAS"), Statement::ShowDatabases { like: None });
    assert_eq!(first_of("SHOW CREATE DATABASE IF NOT EXISTS shop"), Statement::ShowCreateDatabase { name: "shop".into(), if_not_exists: true });
    assert_eq!(first_of("SHOW DATABASE STATUS LIKE 's%'"), Statement::ShowDatabaseStatus { like: Some("s%".into()) });
    assert!(parse("RENAME DATABASE a b").is_err());
    assert!(parse("SHOW DATABASE").is_err());
}
```
Plus a Display round-trip assertion for each (`parse(&stmt.to_string())` gives the same statement), following the file's existing round-trip tests.

- [ ] **Step 2: Run, expect failure** — `cargo test ... -p rustql-sql database_statements` → FAIL (variants do not exist).

- [ ] **Step 3: Implement the variants, parser arms and Display arms.** `RENAME` is a new statement keyword at the top-level dispatch (`parser.rs` near line 255). Fix every exhaustive `match` on `Statement` the compiler reports in the engine.

- [ ] **Step 4: Shell behaviour in the engine.** In `Session`/`Database` execution:
  - `CreateDatabase`, `DropDatabase`, `RenameDatabase`, `ShowDatabaseStatus` fail with `ERROR 1105: <STATEMENT> needs the server (--serve)` (the four exact names in Global Constraints), before taking any lock.
  - `ShowDatabases { like }` returns the one database, filtered by `like` with the engine's existing LIKE matching, case-insensitively.
  - `ShowCreateDatabase` returns the two-column row for the database's own name (compared case-insensitively), else ERROR 1049.
  - These are `Kind::Control` (no lock, no transaction).

- [ ] **Step 5: slt cases** appended to `server_sql.slt` (database name `server_sql`):

```text
query
SHOW DATABASES LIKE 'server%'
----
server_sql

query
SHOW DATABASES LIKE 'nope%'
----

query
SHOW CREATE DATABASE SERVER_SQL
----
server_sql|CREATE DATABASE `server_sql` /*!40100 DEFAULT CHARACTER SET utf8mb4 */

statement error ERROR 1049: Unknown database 'other'
SHOW CREATE DATABASE other

statement error ERROR 1105: CREATE DATABASE needs the server (--serve)
CREATE DATABASE other

statement error ERROR 1105: SHOW DATABASE STATUS needs the server (--serve)
SHOW DATABASE STATUS
```

- [ ] **Step 6: Run** `cargo test ... -p rustql-sql` and `-p rustql-engine --test slt` → PASS; then the full pre-commit set.

- [ ] **Step 7: Commit** `feat(sql): database statements; shell answers for one database`

---

### Task 2: Engine plumbing for an instance: owned sessions, shared globals, settings carry, status facts

**Files:**
- Modify: `crates/engine/src/session.rs`, `crates/engine/src/database.rs`, `crates/engine/src/stats/recalc.rs`, `crates/engine/src/sysvars.rs`, `crates/engine/src/lib.rs`
- Modify: `crates/storage/src/buffer.rs` (expose the format version)
- Test: unit tests in `crates/engine/src/database.rs` (or a new `crates/engine/src/instance_support_tests.rs` registered in `lib.rs`)

**Interfaces:**
- Produces (all `pub`, exported from `rustql_engine`):
  - `pub struct Globals` with `pub fn new() -> Arc<Globals>`. Holds the server-wide `innodb_stats_auto_recalc` flag (default as today: on, off under `cfg(test)`) and the global `innodb_lock_wait_timeout` (default as today).
  - `Database::open_in(path: &Path, opts: StorageOptions, globals: Arc<Globals>) -> Result<Database>`. `open` and `open_with` keep their signatures and use a fresh `Globals`.
  - `Database::open_on_in(data: Box<dyn FileIo>, log: Box<dyn FileIo>, opts: StorageOptions, globals: Arc<Globals>) -> Result<Database>` (for the instance's in-memory scratch database).
  - `Database::owned_session(&self) -> Session<'static>`: a session that holds the shared state by `Arc`, so it outlives the borrow. `Session<'db>` keeps its lifetime parameter (a `PhantomData`), so `Database::session()` and every caller compile unchanged.
  - `pub struct SessionSettings { pub autocommit: bool, pub isolation: IsolationLevel, pub wait_timeout: u64, pub lock_wait_timeout: Duration, pub vectorized: bool, pub batch_size: usize, pub last_insert_id: u64 }` (`IsolationLevel` re-exported from `rustql_sql`).
  - `Session::settings(&self) -> SessionSettings` and `Session::apply_settings(&mut self, s: &SessionSettings)`.
  - `Session::set_connection_id(&mut self, id: u64)`: from then on `id()` and `CONNECTION_ID()` return `id`. Lock ownership keeps the internal per-database id.
  - `Database::table_count(&self) -> Result<u64>`, `Database::format_version(&self) -> u32`, `Database::is_broken(&self) -> bool`.

- [ ] **Step 1: Tests**

```rust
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
    a.session().execute("SET GLOBAL innodb_stats_auto_recalc = ON").unwrap();
    assert_eq!(scalar(&b, "SELECT @@global.innodb_stats_auto_recalc"), Value::Int(1));
    a.session().execute("SET GLOBAL innodb_lock_wait_timeout = 7").unwrap();
    assert_eq!(scalar(&b, "SELECT @@global.innodb_lock_wait_timeout"), Value::Int(7));
}

#[test]
fn settings_carry_to_another_database() {
    let (a, _da) = temp_db("a");
    let (b, _db) = temp_db("b");
    let mut s = a.owned_session();
    s.execute("SET autocommit = 0").unwrap();
    s.execute("SET SESSION TRANSACTION ISOLATION LEVEL READ COMMITTED").unwrap();
    s.execute("SET wait_timeout = 99, rustql_batch_size = 16, rustql_vectorized = OFF").unwrap();
    s.set_connection_id(42);
    let mut t = b.owned_session();
    t.apply_settings(&s.settings());
    t.set_connection_id(42);
    assert_eq!(scalar_in(&mut t, "SELECT @@autocommit"), Value::Int(0));
    assert_eq!(scalar_in(&mut t, "SELECT @@transaction_isolation"), Value::Text("READ-COMMITTED".into()));
    assert_eq!(scalar_in(&mut t, "SELECT @@wait_timeout"), Value::Int(99));
    assert_eq!(scalar_in(&mut t, "SELECT @@rustql_batch_size"), Value::Int(16));
    assert_eq!(scalar_in(&mut t, "SELECT CONNECTION_ID()"), Value::Int(42));
}

#[test]
fn format_version_is_current() {
    let (db, _dir) = temp_db("fmt");
    assert_eq!(db.format_version(), 5);
}
```
Use the file's existing temp-database helpers where they exist; add `temp_db_in` beside them. Value spellings must match what the engine returns today for these variables (check `server_sql.slt`).

- [ ] **Step 2: Run, expect failure** (compile errors: items do not exist).

- [ ] **Step 3: Implement.** `Session` holds `Arc<Shared>` instead of `&'db Shared`. `Recalc`'s `auto` flag and the shared lock-wait timeout move into `Globals` (held by `Arc` in `Shared`). `open_with` = `open_in(path, opts, Globals::new())`.

- [ ] **Step 4: Run** the new tests and the whole engine suite → PASS (the existing suite proves the shell API is unchanged).

- [ ] **Step 5: Commit** `feat(engine): owned sessions, shared globals and settings carry for an instance`

---

### Task 3: `Instance`, the data folder registry

**Files:**
- Create: `crates/engine/src/instance.rs` (export `Instance`, `Lease`, `DatabaseStatus`, `valid_database_name` from `lib.rs`)
- Test: `crates/engine/tests/instance.rs`

**Interfaces:**
- Consumes: `Globals`, `Database::open_in`, `open_on_in`, `table_count`, `format_version`, `is_broken` (Task 2).
- Produces:
  - `pub fn valid_database_name(name: &str) -> bool`
  - `Instance::open(dir: &Path, starting: Option<&str>, opts: StorageOptions) -> Result<Arc<Instance>>`: creates `dir` if missing; opens or creates `<starting>.db` (an error here fails `open`); opens every other `*.db` whose stem is a valid name; skips and warns on the rest; deletes a log with no data file (and warns).
  - `Instance::warnings(&self) -> Vec<String>`: start-up notes, one line each, each naming the file (e.g. `skipping demo.db: database file format 2 is from an older RustQL; recreate it`).
  - `Instance::starting(&self) -> Option<String>` (current spelling; follows a rename; `None` after it is dropped).
  - `Instance::names(&self) -> Vec<String>`: open databases, sorted case-insensitively.
  - `Instance::next_connection_id(&self) -> u64`: 1, 2, 3...
  - `Instance::lease(&self, name: &str) -> Result<Lease>`: ERROR 1049 if not open. `Lease::name(&self) -> &str`, `Lease::database(&self) -> &Database`. Dropping a lease releases it.
  - `Instance::scratch_session(&self) -> Session<'static>`: a session on the instance's in-memory scratch database (SimDisk files), for connections with no database.
  - `Instance::create(&self, name: &str, if_not_exists: bool) -> Result<u64>`: rows affected (1, or 0 for the no-op).
  - `Instance::drop_database(&self, name: &str, if_exists: bool, own: Option<Lease>) -> Result<u64, (Error, Option<Lease>)>`: tables dropped (0 for the no-op). `own` is the caller's lease on that database, if it holds one; it does not count as another connection. On refusal the lease comes back.
  - `Instance::rename(&self, from: &str, to: &str, own: Option<Lease>) -> Result<Option<Lease>, (Error, Option<Lease>)>`: on success, a lease on the renamed database if `own` was given.
  - `Instance::status(&self, like: Option<&str>) -> Result<Vec<DatabaseStatus>>`; `pub struct DatabaseStatus { pub name: String, pub tables: u64, pub data_length: u64, pub log_length: u64, pub created: Option<SystemTime>, pub format: u32 }`.
  - `Instance::is_known_file(&self, name: &str) -> bool` is internal; the rule it serves: a skipped file's name counts as existing for `create` and `rename`'s target check (ERROR 1007).
- Rules (from the spec, all tested below):
  - Registry changes (`create`, `drop_database`, `rename`) run one at a time under one mutex; `lease`, `names`, `status` take it briefly.
  - Drop: refuse with the in-use 1105 if any lease other than `own` exists. Otherwise close the database cleanly (`Database::close`; for a broken database `close` only releases the files, which is fine), delete the log, then the data file.
  - Rename: same in-use rule; ERROR 1049 for an unknown `from`, 1102 for an invalid `to`, 1007 if `to` exists unless it is `from` in another case. Close cleanly, rename the data file, then the log, reopen under the new name.
  - Create: a stray `<name>.db.wal` is deleted first; never replayed.
  - All name lookups are case-insensitive; the stored spelling is what `names()` returns. On a case-insensitive file system a case-only rename still renames the files (two-step via a temporary name if `fs::rename` refuses).
  - `Create_time` is `fs::metadata(data).created().ok()`.

- [ ] **Step 1: Tests** in `crates/engine/tests/instance.rs`, each over a fresh temp folder:

```rust
#[test] fn starting_database_is_created_and_listed()        // open(dir, Some("shop")) → names() == ["shop"], starting() == Some("shop"), shop.db exists
#[test] fn other_db_files_are_opened_sorted_case_insensitively() // pre-create b.db, A.db with Database::open → names() == ["A", "b", "shop"]
#[test] fn create_then_lease()                               // create("Orders", false) == Ok(1); lease("ORDERS").name() == "Orders"
#[test] fn create_existing_any_case_is_1007()                // create("SHOP") → "ERROR 1007: Can't create database 'SHOP'; database exists"; with if_not_exists → Ok(0)
#[test] fn invalid_names_are_1102()                          // "", "a-b", 65 × 'a', "x.y" → "ERROR 1102: Incorrect database name '<n>'"; 64 × 'a' and "a$_9" are fine
#[test] fn drop_returns_table_count_and_deletes_files()     // create t1, t2 in "d"; drop → Ok(2); d.db and d.db.wal gone; lease("d") is 1049
#[test] fn drop_unknown_is_1008()                            // "ERROR 1008: Can't drop database 'nope'; database doesn't exist"; if_exists → Ok(0)
#[test] fn drop_in_use_by_another_lease_is_refused()        // hold lease("d"); drop("d", false, None) → Err 1105 "Database 'd' is in use by another connection"
#[test] fn drop_with_own_lease_succeeds()                   // l = lease("d"); drop("d", false, Some(l)) → Ok
#[test] fn drop_starting_database_clears_starting()         // starting() == None afterwards
#[test] fn rename_moves_files_and_keeps_data()               // table+row in "a"; rename("a","b",None) → b.db, b.db.wal present, a.* gone; row readable via lease("b")
#[test] fn rename_errors()                                   // unknown from 1049; existing to 1007; invalid to 1102; in use 1105
#[test] fn rename_case_only_changes_spelling()               // rename("shop","Shop",None) → names() contains "Shop"; starting() == Some("Shop")
#[test] fn rename_with_own_lease_returns_new_lease()         // own lease on "a" → Ok(Some(l)), l.name() == "b"
#[test] fn bad_file_is_skipped_with_warning_and_protected()  // write b"garbage" to old.db → open ok; names() lacks "old"; warnings() has a line containing "old.db"; create("old") → 1007; old.db bytes unchanged
#[test] fn invalid_file_stem_is_ignored_with_warning()        // "my-data.db" present → not listed, warning names it
#[test] fn orphan_log_is_deleted_at_start()                  // after a clean rename crash state: b.db (closed cleanly) + a.db.wal; open → names() has "b", a.db.wal gone, warning names it
#[test] fn crash_between_drop_deletes_leaves_database()      // state: d.db closed cleanly, no d.db.wal → open lists "d", data intact
#[test] fn stray_log_is_not_replayed_on_create()             // copy a real non-empty log from another db to x.db.wal; create("x") → empty database, no error
#[test] fn globals_are_shared_across_the_instance()       // SET GLOBAL innodb_stats_auto_recalc = OFF through lease("a"); @@global value reads OFF through lease("b") and through a database created afterwards
#[test] fn status_reports_sizes_tables_format()              // one table in "shop": tables == 1, data_length == file len, log_length == wal len, format == 5; like Some("sh%") filters
#[test] fn concurrent_lease_and_drop_never_lease_a_closed_database() // 2 threads × 200 rounds: one creates/drops "d", other leases "d" and runs SELECT 1 through lease.database().session(); every lease either errors with 1049 or works; every drop either works or is 1105
```

Crash states are built by hand (stop the instance, then create or delete the files), not by fault injection.

- [ ] **Step 2: Run, expect failure** (module missing).
- [ ] **Step 3: Implement `instance.rs`** to the rules above.
- [ ] **Step 4: Run** `cargo test ... -p rustql-engine --test instance` → PASS; full pre-commit set.
- [ ] **Step 5: Commit** `feat(engine): instance registry for a data folder of databases`

---

### Task 4: `Connection`, routing and switching

**Files:**
- Create: `crates/engine/src/connection.rs` (export `Connection`)
- Modify: `crates/engine/tests/slt.rs` (instance mode)
- Create: `crates/engine/tests/slt/databases.slt`
- Test: unit tests in `connection.rs` for what slt cannot express

**Interfaces:**
- Consumes: `Instance`, `Lease` (Task 3); `owned_session`, `settings`, `apply_settings`, `set_connection_id` (Task 2); the new `Statement` variants (Task 1); `BatchOutcome`, `StatementResult`, `is_single_statement` (existing).
- Produces:
  - `Connection::new(instance: Arc<Instance>) -> Connection`: takes `next_connection_id()`; starts in the starting database (selected: `DATABASE()` returns its name) if there is one, else with none.
  - `Connection::execute_batch(&mut self, sql: &str) -> BatchOutcome`: same contract as `Session::execute_batch` (one statement at a time, first error stops, earlier effects kept, empty batch ERROR 1065).
  - `Connection::select_db(&mut self, name: &str) -> Result<()>` (login database, `COM_INIT_DB`, `USE`).
  - `Connection::database(&self) -> Option<&str>`, `in_transaction`, `autocommit`, `wait_timeout`, `id`, `is_database_broken(&self) -> Option<String>` (the broken database's name, if the current one is broken).
  - `Connection::reset(&mut self)`: `COM_RESET_CONNECTION`: a fresh session in the same database (settings back to defaults), same id.
- Routing (one `parse_first` walk over the batch; consecutive ordinary statements go to the current session as one text slice via `Session::execute_batch`, so they share one worker thread):
  - `Use`, `CreateDatabase`, `DropDatabase`, `RenameDatabase`, `ShowDatabases`, `ShowCreateDatabase`, `ShowDatabaseStatus` are handled by the connection and the instance.
  - Everything else runs on the current database's session. With no database, it runs on a scratch session if it needs no database, else ERROR 1046. A statement needs a database when it names a table anywhere (any `FROM`, subquery included, `INSERT`, `UPDATE`, `DELETE`, table/index DDL, `SHOW TABLES`, `SHOW INDEX`, `DESCRIBE`, `EXPLAIN`, `ANALYZE`). `SELECT` without tables, `SET`, `BEGIN`/`COMMIT`/`ROLLBACK`, `SET NAMES` do not.
  - Switching (`USE`/`select_db` to a different database): refused with the transaction 1105 if the session has a transaction open; same database (any case) is a no-op. On switch: take the new lease, make an owned session, `apply_settings` from the old one, `set_connection_id`, select the database's stored name, then drop the old session and lease.
  - `CREATE/DROP/RENAME DATABASE`: run `COMMIT` on the current session first (an error stops the batch). Drop or rename of the current database passes the connection's lease as `own`, after dropping its session; on refusal it re-enters with a new session carrying the same settings. After dropping its own current database the connection has none. After renaming it, it is in the new name.
  - The scratch session's settings are carried the same way (a `SET autocommit = 0` with no database survives `USE`).
- Result types for the connection-made results: `SHOW DATABASES` and `SHOW CREATE DATABASE` columns text; `SHOW DATABASE STATUS` per Global Constraints (`Create_time` converted from `SystemTime` to a UTC DATETIME value).

- [ ] **Step 1: slt instance mode.** A `.slt` file whose first line is `# mode: instance` runs on an `Instance` over a temp folder with a starting database named after the file, and its `connection <name>` sessions are `Connection`s running each record through `Connection::execute_batch`. Files without the header run exactly as today. `SHOW DATABASE STATUS` is checked by unit tests only (its sizes and times vary).

- [ ] **Step 2: `databases.slt`** (starting database `databases`):

```text
# mode: instance

query
SELECT DATABASE()
----
databases

statement ok
CREATE DATABASE Shop

statement error ERROR 1007: Can't create database 'SHOP'; database exists
CREATE DATABASE SHOP

statement ok
CREATE DATABASE IF NOT EXISTS shop

query
SHOW DATABASES
----
databases
Shop

statement ok
USE SHOP

query
SELECT DATABASE()
----
Shop

statement ok
CREATE DATABASE d; USE d; CREATE TABLE t (a INT); INSERT INTO t VALUES (1)

query
SELECT a FROM t
----
1

statement error ERROR 1146
CREATE DATABASE e; USE e; SELECT * FROM missing; CREATE TABLE never (a INT)

query
SELECT DATABASE()
----
e

query
SHOW TABLES
----

statement ok
USE d

statement ok
BEGIN

statement ok
INSERT INTO t VALUES (2)

statement error ERROR 1105: Cannot change the database while a transaction is open; COMMIT or ROLLBACK first
USE shop

statement ok
USE D

statement ok
DROP DATABASE d

query
SELECT DATABASE()
----
NULL

statement error ERROR 1046: No database selected
SHOW TABLES

query
SELECT 1 + 1
----
2

statement error ERROR 1049: Unknown database 'd'
USE d

connection other

statement ok
USE shop

connection default

statement error ERROR 1105: Database 'Shop' is in use by another connection
DROP DATABASE shop

statement error ERROR 1105: Database 'Shop' is in use by another connection
RENAME DATABASE shop TO store

connection other

statement ok
USE databases

connection default

statement ok
RENAME DATABASE shop TO store

query
SHOW DATABASES LIKE 'st%'
----
store

query
SHOW CREATE DATABASE STORE
----
store|CREATE DATABASE `store` /*!40100 DEFAULT CHARACTER SET utf8mb4 */

statement ok
DROP DATABASE IF EXISTS nope
```
The `BEGIN … INSERT … DROP DATABASE d` sequence also pins the implicit commit: after the drop no transaction is open (the next `USE` would otherwise be refused). The in-use message uses the stored spelling (`Shop`).

- [ ] **Step 3: Unit tests in `connection.rs`:**

```rust
#[test] fn connection_id_is_stable_across_use()        // CONNECTION_ID() same before and after USE other
#[test] fn settings_survive_use()                      // SET autocommit = 0, wait_timeout = 77; USE other → @@autocommit 0, @@wait_timeout 77
#[test] fn settings_set_with_no_database_survive_use() // instance without starting db; SET wait_timeout = 55; USE x → 55
#[test] fn last_insert_id_survives_use()               // AUTO_INCREMENT insert in a; USE b; SELECT LAST_INSERT_ID() == the value
#[test] fn refused_drop_keeps_settings()               // other connection in a; this one in a with autocommit 0 + COMMIT; DROP a → 1105; @@autocommit still 0; DATABASE() still a
#[test] fn rename_current_database_follows()           // in a; RENAME DATABASE a TO b → DATABASE() == "b"
#[test] fn status_row_shape()                          // SHOW DATABASE STATUS → 7 columns named per Global Constraints; Tables/Format values for a db with 2 tables are 2 and 5; Create_time a DATETIME or NULL
#[test] fn reset_keeps_database_and_id()               // USE a; SET autocommit = 0; reset() → DATABASE() a, @@autocommit 1, same id
#[test] fn broken_database_reports_its_name()          // force the current db broken (existing test hook); is_database_broken() == Some("a"); USE b works; statements in b work
#[test] fn broken_database_can_be_dropped()            // a broken; from b: DROP DATABASE a → OK; a.db and a.db.wal gone
```

- [ ] **Step 4: Run, expect failure** (module missing).
- [ ] **Step 5: Implement `connection.rs` and the slt mode.**
- [ ] **Step 6: Run** `-p rustql-engine --test slt` and the unit tests → PASS; full pre-commit set.
- [ ] **Step 7: Commit** `feat(engine): connections that switch between databases`

---

### Task 5: Server on an instance

**Files:**
- Modify: `crates/server/src/lib.rs`, `crates/server/src/conn.rs`
- Modify: `crates/server/tests/support/mod.rs`
- Create: `crates/server/tests/databases.rs`

**Interfaces:**
- Consumes: `Instance`, `Connection` (Tasks 3 and 4).
- Produces:
  - `pub fn serve(instance: Arc<Instance>, listener: TcpListener, cfg: &Config) -> io::Result<()>`
  - `pub enum Target { DataDir(PathBuf), File(PathBuf) }`
  - `pub fn run(target: &Target, bind: &str, port: u16, cfg: &Config) -> io::Result<()>`: `File(p)` opens the instance on `p`'s folder (`.` if none) with `p`'s stem as the starting database; `DataDir(d)` with none. Prints each `Instance::warnings()` line to stderr, then `listening on <addr>`.
  - `conn.rs` holds a `Connection` instead of a `Session`: the handshake id is `connection.id()`; a login database calls `select_db`; `COM_INIT_DB` calls `select_db`; `COM_RESET_CONNECTION` calls `reset()`; `status_flags` reads the connection.
  - The broken note is printed once per database name: `database '<name>' is broken; restart the server to recover`.
  - Test support: `start_server_with` keeps its signature; it creates `<dir>/shop.db` (was `shop.rql`), runs `setup` on a `Database` opened there and closes it, then serves `Instance::open(dir, Some("shop"), ..)`. New `start_datadir_server(cfg: Config) -> (SocketAddr, TestDir)` serves an empty folder with no starting database. `TestDir` removes the folder on drop and has `path()`.

- [ ] **Step 1: Tests** in `crates/server/tests/databases.rs`, over the wire with the existing test client:

```rust
#[test] fn datadir_without_database_selects_nothing()      // start_datadir_server; connect with no db; SELECT 1 → row 1; SHOW TABLES → ERR 1046 "No database selected", sqlstate 3D000
#[test] fn create_use_and_query_over_the_wire()            // CREATE DATABASE x; USE x; CREATE TABLE t (a INT); INSERT; SELECT → rows; SHOW DATABASES lists x
#[test] fn login_with_database_and_init_db()               // connect with db "x" after creating it on another connection; DATABASE() == x; init_db("y") switches; init_db("nope") → ERR 1049
#[test] fn drop_refused_while_another_client_is_in_it()    // client A USE x; client B DROP DATABASE x → ERR 1105 "Database 'x' is in use by another connection"; A quits; B retries → OK
#[test] fn file_target_starts_in_its_database()           // start_server (shop); connect without db; SELECT DATABASE() → "shop"; SHOW TABLES works
#[test] fn connection_id_in_handshake_matches_connection_id() // handshake thread id == SELECT CONNECTION_ID(), also after USE
#[test] fn reset_connection_keeps_database()               // USE x; reset(); SELECT DATABASE() → x
#[test] fn status_flags_follow_the_connection()            // in x: BEGIN → OK status has in-transaction bit; USE y → ERR 1105 (transaction rule)
```

- [ ] **Step 2: Run, expect failure.**
- [ ] **Step 3: Implement.** Update the existing server tests only where they depend on `.rql` or on `DATABASE()` being NULL before `USE` (it is now `shop`).
- [ ] **Step 4: Run** `-p rustql-server` → PASS; full pre-commit set.
- [ ] **Step 5: Commit** `feat(server): serve a data folder of databases`

---

### Task 6: CLI, README and a real-client smoke test

**Files:**
- Modify: `crates/cli/src/main.rs`, `README.md`

**Interfaces:**
- Consumes: `rustql_server::{run, Target}`, `rustql_engine::valid_database_name` (Tasks 3 and 5).
- Produces: `--datadir DIR` (needs `--serve`); `ServeArgs` gains `target: Target`. Usage line becomes
  `usage: rustql [DB_FILE] [-e SQL] | rustql --serve [DB_FILE | --datadir DIR] [--port N] [--bind ADDR] [--password PW] [--wait-timeout SECS]`.

- [ ] **Step 1: Parse tests** in `main.rs`'s test module:

```rust
assert_eq!(serve_target(&["--serve", "--datadir", "data"]), Target::DataDir("data".into()));
assert_eq!(serve_target(&["--serve", "admin.db"]), Target::File("admin.db".into()));
assert_eq!(serve_target(&["--serve"]), Target::File("rustql.db".into()));
assert_eq!(parse_err(&["--serve", "--datadir", "d", "x.db"]), "option --datadir cannot be used with a database file");
assert_eq!(parse_err(&["--datadir", "d"]), "option --datadir needs --serve");
assert_eq!(parse_err(&["--serve", "mydata"]), "cannot serve 'mydata': the file must end in .db and be named with letters, digits, _ or $ (rename it, or use --datadir)");
assert_eq!(parse_err(&["--serve", "my-data.db"]), "cannot serve 'my-data.db': the file must end in .db and be named with letters, digits, _ or $ (rename it, or use --datadir)");
assert!(parse(&["mydata"]).is_ok()); // the shell still takes any file
```
(`serve_target`/`parse_err` are small helpers over the existing `parse` test helper.)

- [ ] **Step 2: Run, expect failure. Step 3: Implement.**
- [ ] **Step 4: README**: a "Databases" section: starting with `--datadir`, the `FILE` form and its folder, the statements with one example each, the rules (case, in-use refusal, no `USE` inside a transaction, rename is a RustQL extension), and that the shell stays one database.
- [ ] **Step 5: Smoke test with the real `mysql` client.** In WSL build and start `target/release/rustql --serve --datadir /tmp/m8-smoke --port 3398 --password pw`; from Windows run Laragon's `mysql.exe -h 127.0.0.1 -P 3398 -u root -ppw -e "CREATE DATABASE smoke; USE smoke; CREATE TABLE t (a INT); INSERT INTO t VALUES (1); SHOW DATABASES; SHOW DATABASE STATUS; DROP DATABASE smoke; SHOW DATABASES"`. Expected: `smoke` listed then gone, status row with `Tables` 1. Record the output in the task report. Stop the server.
- [ ] **Step 6: Run** the full pre-commit set → clean.
- [ ] **Step 7: Commit** `feat(cli): --datadir and serving a folder; docs: databases`
