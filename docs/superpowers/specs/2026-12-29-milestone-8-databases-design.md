# Milestone 8: several databases per server

## Intent

RustQL serves one database per server today: one file, whose name is the
database's name. `SHOW DATABASES` returns that one name, `USE` accepts only
it, and there is no `CREATE DATABASE` or `DROP DATABASE`. The user wants
RustQL Admin to manage databases the way phpMyAdmin does: list, create,
drop, rename, switch, and see each database's size and creation details.

The user chose to make this an engine feature, the MySQL way, rather than
have the admin tool juggle one server per file. The point is a RustQL that
feels like a real MySQL server, so that the `mysql` CLI, PHP and RustQL
Admin all see the same databases through ordinary SQL.

This milestone is in two parts, built in order:

1. **Engine and server (this repo).** A data folder holds many databases.
   New statements create, drop, rename, list and describe them, and `USE`
   switches between them on one connection.
2. **RustQL Admin screens (repo `rustql-admin`).** Its own short design,
   `docs/superpowers/specs/2026-12-29-database-management-design.md` in that
   repo, built on the statements this part provides.

## Goals

- One server process serves every database in a data folder.
- `CREATE DATABASE`, `DROP DATABASE`, `RENAME DATABASE`, `SHOW DATABASES`,
  `SHOW CREATE DATABASE`, `SHOW DATABASE STATUS` and a switching `USE` work
  from any MySQL client.
- Each database keeps everything it has today: its own file and log, crash
  recovery, MVCC, row locks, statistics.
- Existing ways of starting RustQL keep working.

## Non-goals

- Queries across databases (`db.table` names, joins between databases,
  one transaction spanning two databases).
- A buffer pool shared by all databases. Each open database keeps its own,
  as today.
- Users, grants and per-database privileges. `root` still sees everything.
- `information_schema` and `SHOW TABLE STATUS`.
- Multiple databases in the interactive shell (`rustql FILE` without
  `--serve`).
- Character sets and collations per database.

## Anti-goals

- **Data loss from a database operation.** A crash during `CREATE`,
  `DROP` or `RENAME DATABASE` must never leave a database that recovers
  wrongly. A crash may leave the operation not done; it must never leave it
  half done in a way that corrupts or mixes data. A stray log from a dropped
  database must never be replayed into a new database of the same name.
- **One bad file stopping the server.** An unreadable or old-format file in
  the data folder must not prevent the server from starting.
- **Pulling a database out from under a connection.** Dropping or renaming
  a database another connection is using must fail, not break that
  connection.

## Constraints

- Std only, no crates, as everywhere in RustQL.
- MySQL parity where MySQL has the behaviour, including error numbers and
  messages.
- No change to the data file format. (Creation time comes from the file
  system, below.)
- Tests run under WSL (Smart App Control blocks cargo-built test binaries
  on Windows).

## Approaches considered

- **A. Engine support, the MySQL way (chosen by the user).** The server
  owns a data folder and a registry of open databases; the new statements
  are real SQL. Every client sees the same thing. Costs a milestone of
  engine and server work, mainly because a connection must move between
  databases.
- **B. The admin tool runs one server per file.** No engine change, but
  databases exist only inside the tool; other clients still see one
  database, and "switching" is reconnecting. Rejected because it does not
  make RustQL itself any more like MySQL.

## Design

### The data folder

- A database is a file `<name>.db` in the data folder, with its log
  `<name>.db.wal` beside it, exactly as today's files are laid out.
- Starting the server:
  - `rustql --serve --datadir DIR [--port N ...]`: serves every database in
    `DIR`. `DIR` is created if missing. No starting database.
  - `rustql --serve FILE [...]` (today's form, e.g. `--serve admin.db`):
    the data folder is `FILE`'s folder, and `FILE`'s database is the
    **starting database** (below). `FILE` is created if missing, as today.
  - `rustql --serve` with neither: today the default file is `rustql.db`;
    that stays, so the data folder is the current folder and `rustql` is the
    starting database.
  - `--datadir` and `FILE` together are an error.
  - With `--serve`, `FILE` must end in `.db` and its stem must be a valid
    database name (below); otherwise the CLI refuses before opening
    anything, with a message saying to rename the file or use `--datadir`.
    (Files like `mydata` or `my-data.db` worked before; this is the one
    start-up form that stops working. The shell, without `--serve`, still
    takes any file.)
- At start the server opens every `*.db` file in the data folder (running
  crash recovery for each, as opening does today). A file that fails to
  open (old format, corrupt, locked) is skipped with one line on stderr
  naming the file and the error. It does not appear in `SHOW DATABASES`,
  and `CREATE DATABASE` of its name fails with ERROR 1007 so it is never
  overwritten. If the starting database itself fails to open, the server
  exits with the error, as today.
- Files whose stem is not a valid database name (below) are ignored, and
  noted on stderr.

### Database names

- 1 to 64 characters from `A-Z a-z 0-9 _ $`. Anything else is ERROR 1102
  `Incorrect database name '<name>'`. Names may be written with backticks.
- Names compare case-insensitively everywhere (`USE`, `DROP`, `RENAME`,
  `CREATE`'s exists check), because the data folder may be on a
  case-insensitive file system. A database keeps the spelling it was
  created with; that spelling is what `SHOW DATABASES` and `DATABASE()`
  return. (Today `DATABASE()` returns the spelling written in `USE`; it now
  returns the stored spelling, like MySQL with `lower_case_table_names` set.)

### The starting database and "no database selected"

- A connection that names a database at login, or sends `COM_INIT_DB`, or
  runs `USE`, has that database as its current one. An unknown name is
  ERROR 1049 as today.
- A connection that names none starts in the starting database, if the
  server has one. This keeps every existing client and test working: today
  every connection can reach the one database without `USE`. Such a
  connection has the starting database **selected**: `DATABASE()` returns
  its name (today it returns NULL until `USE`). Server tests that expect
  NULL before `USE` change accordingly. The shell and embedded
  `Database::session()` users keep today's behaviour (NULL until `USE`).
- With no starting database (`--datadir`) and no database selected, any
  statement that needs tables is ERROR 1046 `No database selected`.
  Statements that do not (`SELECT 1`, `SET`, `SHOW DATABASES`, the
  database statements below, `BEGIN`/`COMMIT`/`ROLLBACK` with nothing to
  do) work.

### Switching databases

- `USE name`, `COM_INIT_DB` and a login database switch the connection to
  that database.
- Switching to a different database while a transaction is open is
  refused with ERROR 1105 `Cannot change the database while a transaction
  is open; COMMIT or ROLLBACK first`. Switching to the current database is a
  no-op and always allowed. (MySQL allows it and lets one transaction span
  databases; RustQL's databases are independent engines, so it cannot.)
  The rule applies only while the connection has a current database: with
  none selected, a transaction open on its scratch session (autocommit off
  opens one with any statement; it can touch no table) is rolled back and
  the switch goes ahead.
- What survives a switch: the connection id (`CONNECTION_ID()` and the id
  in the handshake), `@@autocommit`, the session isolation level,
  `@@wait_timeout`, `@@innodb_lock_wait_timeout`, `@@rustql_vectorized`,
  `@@rustql_batch_size`, and `LAST_INSERT_ID()`. The connection's state in
  the old database is ended: nothing is open there by the rule above, so
  nothing is lost.
- `COM_RESET_CONNECTION` keeps the current database, as today.

### CREATE DATABASE

- `CREATE DATABASE [IF NOT EXISTS] name` (also `CREATE SCHEMA`).
- Creates `<name>.db` and its log in the data folder and opens it; it
  appears in `SHOW DATABASES` at once. It does not change the connection's
  current database.
- Exists already (any case): ERROR 1007 `Can't create database '<name>';
  database exists`; with `IF NOT EXISTS`, OK with a warning count of 0 and
  nothing done.
- A stray `<name>.db.wal` with no `<name>.db` (left by a crash between the
  two renames of a rename, or by a data file moved away by hand) is
  deleted before the new file is created, never replayed. At start-up the
  same rule applies: a log with no data file of its name is deleted, with a
  line on stderr.
- Result: OK, 1 row affected (MySQL's count).
- Commits the connection's open transaction first, as RustQL's other DDL
  does.

### DROP DATABASE

- `DROP DATABASE [IF EXISTS] name` (also `DROP SCHEMA`).
- Unknown: ERROR 1008 `Can't drop database '<name>'; database doesn't
  exist`; with `IF EXISTS`, OK and nothing done.
- In use by another connection (its current database, or a database it is
  switching into): ERROR 1105 `Database '<name>' is in use by another
  connection`. MySQL waits on a metadata lock instead; RustQL refuses at
  once so a forgotten `mysql` session cannot hang the admin tool.
- The dropping connection may drop its own current database; afterwards it
  has no current database (`DATABASE()` is NULL) even if that was the
  starting database, like MySQL.
- Closes the database cleanly, then deletes the data file first and the
  log second. A crash between the two leaves a log with no data file of
  its name, which the next start deletes without replaying it: the drop
  completed. (Deleting the log first could leave a broken database's data
  file without the log holding its committed changes.) A crash after both
  is a completed drop.
- The starting database may be dropped. New connections that name no
  database then have none (ERROR 1046 rules apply).
- Result: OK with affected rows = the number of tables the database held
  (MySQL's count).
- Commits the connection's open transaction first.

### RENAME DATABASE

- `RENAME DATABASE old TO new` (RustQL extension; MySQL removed this
  statement). The user asked for rename "if supported by the engine"; it is
  supported here because one database is one closed file pair.
- Errors: `old` unknown is ERROR 1049; `new` exists is ERROR 1007; `new`
  invalid is ERROR 1102; `old` in use by another connection is the ERROR
  1105 above. Renaming to the same name with a different case is allowed
  (spelling change only).
- Closes the database cleanly so that its log holds nothing that must be
  replayed, renames the data file, then the log, then reopens it under the
  new name. A crash between the two renames leaves `new.db` closed cleanly
  beside `old.db.wal`; at start, a log with no data file of its name is
  deleted (it holds nothing to replay, the database was closed cleanly), so
  `new` opens fine.
- A broken database (see below) is refused with its ERROR 1105 (`must be
  reopened`): it closes without a checkpoint, so its log may hold committed
  changes its data file lacks, and the two must not be moved apart. A
  restart recovers it; then it can be renamed.
- If the renaming connection's current database was `old`, it is now
  `new`. If `old` was the starting database, `new` becomes the starting
  database.
- Result: OK, 0 rows affected. Commits the connection's open transaction
  first.

### SHOW DATABASES

- Lists every open database, one column `Database`, sorted by name
  case-insensitively. `SHOW SCHEMAS` and `SHOW DATABASES LIKE 'pattern'`
  work (the `LIKE` filter compares case-insensitively).

### SHOW CREATE DATABASE

- `SHOW CREATE DATABASE [IF NOT EXISTS] name` returns two columns,
  `Database` and `Create Database`:
  ``CREATE DATABASE `name` /*!40100 DEFAULT CHARACTER SET utf8mb4 */``
  (with `IF NOT EXISTS` after `DATABASE` when asked, as MySQL prints it).
  Unknown: ERROR 1049.

### SHOW DATABASE STATUS (RustQL extension)

- `SHOW DATABASE STATUS [LIKE 'pattern']` returns one row per database,
  sorted like `SHOW DATABASES`, with these columns:

  | Column | Meaning |
  |---|---|
  | `Database` | name |
  | `Tables` | number of tables (BIGINT) |
  | `Data_length` | size of `<name>.db` in bytes (BIGINT) |
  | `Log_length` | size of `<name>.db.wal` in bytes (BIGINT) |
  | `Total_length` | the two added (BIGINT) |
  | `Create_time` | the data file's creation time from the file system, as DATETIME in UTC; NULL when the file system does not report one |
  | `Format` | the data file format version (INT) |

- These are read at the moment of the statement and need no lock that
  writers wait on. Sizes may be a moment stale under concurrent writes.

### Concurrency

- A registry in the server maps names to open databases. Each connection
  holds a handle to its current database; the registry knows how many
  connections are in each database.
- `CREATE`, `DROP` and `RENAME` change the registry one at a time (one
  lock for the registry's changes). `USE` and `SHOW` take it only briefly.
- A connection switching into a database that is being dropped or renamed
  either gets in first (and the drop or rename then fails with ERROR 1105)
  or finds it gone (ERROR 1049). It never ends up in a closed database.

### Server-wide settings

- `SET GLOBAL innodb_stats_auto_recalc` is server-wide, as in MySQL: it
  applies to every open database and to databases created or reopened
  later. The server keeps the value and applies it to each database it
  opens.

### A broken database

- When one database becomes broken (a failed commit, rollback or statement
  rollback, today's ERROR 1105 "restart to recover" state), only that
  database refuses statements. Other databases keep working. The stderr
  note names the database. `DROP DATABASE` of a broken database is allowed
  (it closes without the clean-close step and deletes both files), and so
  is switching away from it. `RENAME DATABASE` of it is refused (see
  RENAME DATABASE). A restart reopens it with crash recovery, as
  today.

### Shell mode

- The interactive shell (`rustql FILE`, `rustql FILE -e SQL`) stays one
  database. `CREATE`, `DROP` and `RENAME DATABASE` and `SHOW DATABASE
  STATUS` there fail with ERROR 1105 `<STATEMENT> needs the server
  (--serve)`. `SHOW DATABASES`, `SHOW CREATE DATABASE` and `USE` behave as
  today for the one database.

### Batches

- The new statements work inside multi-statement batches and run in
  order with the statements around them: `CREATE DATABASE d; USE d; CREATE
  TABLE t (...)` in one `COM_QUERY` creates `t` in `d`. The first error
  stops the batch, keeping earlier effects, as today.

## Testing

- SQL logic tests for the statements and their errors, where the harness
  can host a data folder.
- Server tests over the wire: two connections, drop refused while the
  other is in the database; switch refused inside a transaction; connection
  id and settings survive `USE`; login with a database; `COM_INIT_DB`;
  ERROR 1046 with `--datadir`; starting database behaviour with `FILE`.
- Crash tests: crash between the two deletes of a drop (the orphan log is
  deleted at restart and the database is gone) and between the two
  renames, then restart; a stray log is never replayed into a new database
  of the same name.
- Start-up: an old-format file in the folder is skipped with a warning and
  its name cannot be created over.
- A `mysql` CLI smoke test: `CREATE DATABASE`, `USE`, `SHOW DATABASES`,
  `DROP DATABASE`.

## Left to the builder

- Where the registry lives (a new engine type above `Database`, or in the
  server crate) and how statements that need it are routed from the batch
  runner.
- How a connection holds a database across switches. Today `Session<'db>`
  borrows the `Database`; owning an `Arc` (the shared state is already an
  `Arc<Shared>`) or another arrangement is the builder's call, as long as
  the public engine API used by the shell and tests keeps working.
- How the stable connection id is kept when the session behind a
  connection changes databases.
- Parser shapes for the new statements.
- How `Create_time` is read on each platform (`std::fs::Metadata::created`
  is the obvious source; it can fail, which gives NULL).

## Calls I made (not discussed with the user)

- The `FILE` form keeps meaning "start in this database" and also serves
  its folder. Consequence for the user's current command (`--serve
  admin.db` in the RustQL repo root): the root becomes the data folder,
  `demo.db` (old format) is skipped with a warning, and new databases are
  created in the repo root. A `data/` folder with `--datadir data` is the
  tidier way to run it.
- Drop and rename refuse at once when another connection is in the
  database, instead of waiting like MySQL.
- `USE` to another database inside a transaction is refused.
- Rename is a RustQL extension, allowed only when no other connection is
  in the database.
- Creation time comes from the file system rather than being stored, to
  avoid a data format change.
- `SHOW DATABASE STATUS` is a new statement; MySQL has no direct
  equivalent without `information_schema`, which stays out of scope.
- A connection placed in the starting database has it selected
  (`DATABASE()` returns its name), so RustQL Admin sees the tables at once.
- `--serve FILE` requires a `.db` file with a valid name.
- `SET GLOBAL innodb_stats_auto_recalc` is server-wide.
- A broken database only stops itself; it can still be dropped.
