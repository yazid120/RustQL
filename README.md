# RustQL

RustQL is a learning-focused, InnoDB-style relational database management system written from scratch in Rust. Every core layer (disk manager, buffer pool, B+tree, and later the SQL front end, WAL, MVCC and wire protocol) is hand-written; the storage crate has zero external dependencies.

## Roadmap

Full design: [`docs/superpowers/specs/2026-12-05-rustql-design.md`](docs/superpowers/specs/2026-12-05-rustql-design.md).

- [x] **Milestone 1: Storage foundation.** Disk manager, page format, buffer pool, B+tree insert/search/delete/range-scan with splits and merges.
- [x] Milestone 2: Basic SQL (lexer, parser, catalog, `CREATE/DROP TABLE`, `INSERT`, `SELECT ... WHERE`, `UPDATE`, `DELETE`, REPL).
- [x] Milestone 3: Query power (secondary indexes, joins, `GROUP BY`, `ORDER BY`, `LIMIT`, `EXPLAIN`).
- [x] Milestone 4: Durability (WAL, checkpoints, crash recovery, transactions).
- [ ] Milestone 5: Concurrency (MVCC, read views, row locks, deadlock detection). 5a done: sessions, MVCC reads; 5b: row locks, deadlock detection.
- [ ] Milestone 6: MySQL wire protocol.
- [ ] Milestone 7: Advanced (cost-based optimizer, vectorized execution, benchmarks).

## Storage architecture

```
  BTree        ordered key/value API: get / insert / delete / range / iter
    |
  BufferPool   fixed number of in-memory frames, pin/unpin, clock eviction
    |
  DiskManager  reads and writes whole pages of one database file
```

- **DiskManager**: one file made of 16 KiB pages (`PAGE_SIZE`), page 0 is a header; allocates and reads/writes pages by `PageId`.
- **BufferPool**: caches pages in a fixed set of frames (at least `MIN_CAPACITY` = 4) with read/write guards, evicts unpinned frames with the clock algorithm, writes dirty pages back. `close()` flushes and reports errors; dropping the pool flushes on a best-effort basis.
- **BTree**: nodes use a slotted-page layout; leaves are linked; inserts split full nodes and deletes merge underfull nodes. `BTree::open` checks the meta page's tag. Range scans re-seek from the root whenever they move to the next leaf, so the tree may be modified during a scan. Limits: key up to 1024 bytes, key plus value up to 4017 bytes (`MAX_ENTRY`: 4000 plus the 17-byte version header a versioned record carries; the engine still limits a row's key plus encoded row to 4000 bytes, ERROR 1118).

## Concurrency

- **Sessions.** `Database::session()` gives a connection with its own autocommit setting, transaction and isolation level; sessions can run statements from different threads. `Database::execute` uses the database's own default session.
- **Isolation levels.** Plain `SELECT`s are consistent reads from a read view over versioned rows (an undo log of old versions). `REPEATABLE READ` (the default) takes one view at a transaction's first read; `READ COMMITTED` takes a new one for each statement. Set it with `SET [SESSION] TRANSACTION ISOLATION LEVEL ...`: with `SESSION` for every later transaction of the session, without it for the next transaction only (ERROR 1568 inside a transaction). `READ UNCOMMITTED` and `SERIALIZABLE` are refused (ERROR 1235). Writes (`UPDATE`, `DELETE`, the checks of `INSERT`) read the latest committed rows.
- **Write lock.** Until row locks arrive (5b), one session at a time may write: a writing transaction holds a database-wide write lock until it ends, and DDL also takes the schema lock exclusive. Readers never wait for writers; they wait only for DDL (a running DDL statement, or one waiting for the schema lock, which new readers queue behind). A wait longer than the lock-wait timeout (50 s by default, `Database::set_lock_wait_timeout`) fails with ERROR 1205.
- **Purge.** Old row versions, delete-marked records and stale index entries are reclaimed by purge once no read view can need them: in small steps after commits, fully at open and before DDL, and on demand with `Database::purge`.
- **File format v3.** MVCC changes the record and undo-log formats; files from earlier versions are refused at open and must be recreated.

## Build, test, bench

Make sure cargo is on your `PATH`:

```sh
export PATH="$HOME/.cargo/bin:$PATH"
```

```sh
cargo check --workspace --all-targets
cargo test --workspace
cargo clippy --workspace --all-targets -- -D warnings
cargo fmt --all -- --check

# timing benchmark (insert sequential/random, get random; 100k ops each)
cargo run --release -p rustql-storage --example bench
```

The integration tests in `crates/storage/tests/btree_props.rs` are seeded randomized tests comparing the B+tree against `std::collections::BTreeMap` (no external crates) with a structural invariant check, plus reopen-persistence and free-list tests.

**Test status: implemented; test suite pending first run on Linux/WSL.** Milestone 1 was developed on Windows with Smart App Control enabled, so the tests have been compiled, linted and desk-checked but not yet executed.

Note for Windows: with Smart App Control enabled, Windows blocks cargo-built executables, so tests and the bench example compile but will not run. Use Linux or WSL (install `build-essential`) to run them.

## Using the SQL shell

The `rustql` binary (crate `crates/cli`) is an interactive shell for the SQL engine:

```sh
cargo run -p rustql-cli -- [DB_FILE] [-e "SQL"]
```

`DB_FILE` defaults to `rustql.db`. With `-e` the given SQL is run and the shell exits; piped input (`rustql db < script.sql`) also works. Statements end with `;` (semicolons inside quotes and comments are ignored) and may span lines. `exit`, `quit` or `\q` leave. The `rustql> ` prompt is printed only when stdin is a terminal. When the shell is interactive, errors are printed to stdout and the session continues; with `-e` or piped input, the first error is printed to stderr and the process exits with code 1. Unknown options print a usage message and exit with code 2.

```
rustql> CREATE TABLE t (id INT PRIMARY KEY, name VARCHAR(10));
Query OK, 0 rows affected (0.00 sec)

rustql> INSERT INTO t VALUES (1, 'alice'), (2, NULL);
Query OK, 2 rows affected (0.00 sec)

rustql> SELECT id, name FROM t;
+----+-------+
| id | name  |
+----+-------+
|  1 | alice |
|  2 | NULL  |
+----+-------+
2 rows in set (0.00 sec)
```

Queries support `INNER`/`LEFT`/`CROSS` joins, `GROUP BY` with `COUNT`/`SUM`/`AVG`/`MIN`/`MAX`, `HAVING`, `DISTINCT`, `ORDER BY` and `LIMIT`/`OFFSET`. `EXPLAIN` prints the plan as a tree:

```
rustql> CREATE TABLE u (id INT PRIMARY KEY, name VARCHAR(10));
Query OK, 0 rows affected (0.00 sec)

rustql> INSERT INTO u VALUES (1, 'alice'), (2, 'bob'), (3, 'carol');
Query OK, 3 rows affected (0.00 sec)

rustql> CREATE TABLE o (id INT PRIMARY KEY, uid INT, total INT);
Query OK, 0 rows affected (0.00 sec)

rustql> INSERT INTO o VALUES (1, 1, 50), (2, 1, 120), (3, 2, 300), (4, 2, 150), (5, 3, 20);
Query OK, 5 rows affected (0.00 sec)

rustql> SELECT u.name, COUNT(*) AS orders, SUM(o.total) AS spent FROM u JOIN o ON o.uid = u.id WHERE o.total > 40 GROUP BY u.name ORDER BY spent DESC LIMIT 2;
+-------+--------+-------+
| name  | orders | spent |
+-------+--------+-------+
| bob   |      2 |   450 |
| alice |      2 |   170 |
+-------+--------+-------+
2 rows in set (0.00 sec)

rustql> EXPLAIN SELECT u.name, COUNT(*) AS orders, SUM(o.total) AS spent FROM u JOIN o ON o.uid = u.id WHERE o.total > 40 GROUP BY u.name ORDER BY spent DESC LIMIT 2;
+----------------------------------------------------+
| EXPLAIN                                            |
+----------------------------------------------------+
| -> Limit: 2 row(s)                                 |
|     -> Sort: sum(o.total) DESC                     |
|         -> Group aggregate: count(*), sum(o.total) |
|             -> Inner hash join (u.id = o.uid)      |
|                 -> Table scan on u                 |
|                 -> Hash                            |
|                     -> Filter: (o.total > 40)      |
|                         -> Table scan on o         |
+----------------------------------------------------+
8 rows in set (0.00 sec)
```

Secondary indexes: `CREATE [UNIQUE] INDEX name ON t (col, ...)`, `DROP INDEX name ON t`, `SHOW INDEX FROM t`, and inline `INDEX`/`KEY`/`UNIQUE` clauses in `CREATE TABLE`. Indexes are maintained by `INSERT`/`UPDATE`/`DELETE`, a `UNIQUE` index rejects duplicates with `ERROR 1062` (NULLs never conflict), and the planner uses them (and the primary key) for equality lookups, range scans and nested-loop joins; results never depend on which indexes exist.

```
rustql> CREATE TABLE users (id INT PRIMARY KEY, email VARCHAR(30), age INT);
Query OK, 0 rows affected (0.00 sec)

rustql> INSERT INTO users VALUES (1, 'a@x.com', 30), (2, 'b@x.com', 25), (3, 'c@x.com', 41);
Query OK, 3 rows affected (0.01 sec)

rustql> CREATE INDEX idx_age ON users (age);
Query OK, 0 rows affected (0.00 sec)

rustql> CREATE UNIQUE INDEX uq_email ON users (email);
Query OK, 0 rows affected (0.01 sec)

rustql> SHOW INDEX FROM users;
+-------+------------+----------+--------------+-------------+------+------------+
| Table | Non_unique | Key_name | Seq_in_index | Column_name | Null | Index_type |
+-------+------------+----------+--------------+-------------+------+------------+
| users |          0 | PRIMARY  |            1 | id          |      | BTREE      |
| users |          1 | idx_age  |            1 | age         | YES  | BTREE      |
| users |          0 | uq_email |            1 | email       | YES  | BTREE      |
+-------+------------+----------+--------------+-------------+------+------------+
3 rows in set (0.00 sec)

rustql> EXPLAIN SELECT * FROM users WHERE age = 25;
+---------------------------------------------------------+
| EXPLAIN                                                 |
+---------------------------------------------------------+
| -> Index lookup on users using idx_age (users.age = 25) |
+---------------------------------------------------------+
1 row in set (0.00 sec)

rustql> INSERT INTO users VALUES (4, 'a@x.com', 50);
ERROR 1062: Duplicate entry 'a@x.com' for key 'uq_email'
```

Not supported yet (`ERROR 1235`): `RIGHT JOIN`, `NATURAL JOIN` and `JOIN ... USING`; also not supported: `FULL` joins, subqueries, `UNION`, and functions other than the five aggregates. Also not supported for indexes: prefix indexes (`col(10)`), `FULLTEXT`/`SPATIAL` indexes, `ALTER TABLE` (so no `ADD INDEX`), and index-driven `UPDATE`/`DELETE` (they scan the table, though they do maintain indexes).

## Transactions and crash safety

Every statement runs in a transaction. By default each one commits on its own (autocommit); `BEGIN` (or `START TRANSACTION`) opens a transaction that lasts until `COMMIT` or `ROLLBACK`, and `SET autocommit = 0` makes the first write open one. A statement that fails inside a transaction is undone on its own and the transaction stays open. DDL (`CREATE`/`DROP` of tables and indexes) commits an open transaction first, then runs in its own. Leaving the shell (`exit`, `quit`, `\q` or end of input) rolls back an open transaction, as a MySQL disconnect does.

Changes are written ahead to a log next to the database file, `<file>.wal` (`bank.db.wal` for `bank.db`). A `COMMIT` returns once its log record is synced, so a committed transaction survives a crash or power loss: the next open replays the log and rolls back whatever was not committed. A clean exit checkpoints the database and empties the log.

```
rustql> CREATE TABLE accounts (id INT PRIMARY KEY, owner VARCHAR(10), balance INT);
Query OK, 0 rows affected (0.02 sec)

rustql> BEGIN;
Query OK, 0 rows affected (0.00 sec)

rustql> INSERT INTO accounts VALUES (1, 'alice', 100);
Query OK, 1 row affected (0.00 sec)

rustql> ROLLBACK;
Query OK, 0 rows affected (0.00 sec)

rustql> SELECT * FROM accounts;
Empty set (0.00 sec)

rustql> BEGIN;
Query OK, 0 rows affected (0.00 sec)

rustql> INSERT INTO accounts VALUES (1, 'alice', 100), (2, 'bob', 50);
Query OK, 2 rows affected (0.00 sec)

rustql> COMMIT;
Query OK, 0 rows affected (0.00 sec)

rustql> SELECT * FROM accounts;
+----+-------+---------+
| id | owner | balance |
+----+-------+---------+
|  1 | alice |     100 |
|  2 | bob   |      50 |
+----+-------+---------+
2 rows in set (0.00 sec)
```

A database file written by an earlier version of RustQL (file format 1, before the log existed) is refused with `database file format 1 is from an older RustQL; recreate it`.

Crash safety is tested by fault injection: `crates/storage/tests/crash.rs` (B+tree transactions) and `crates/engine/src/crash_tests.rs` (SQL statements and transactions) run seeded workloads on a simulated disk whose writes start failing at a random point, cut the power (keeping only synced data plus a random part of the rest), reopen, and compare the result with a model of the committed transactions. `RUSTQL_CRASH_SEEDS=<n>` changes the number of seeds and `RUSTQL_CRASH_SEED=<n>` reruns one.

Note for Windows: on a machine with Smart App Control enabled the `rustql` binary is blocked like the test executables; run it under Linux or WSL.
