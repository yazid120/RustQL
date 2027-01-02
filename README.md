# RustQL

RustQL is a learning-focused, InnoDB-style relational database management system written from scratch in Rust. Every core layer (disk manager, buffer pool, B+tree, and later the SQL front end, WAL, MVCC and wire protocol) is hand-written; the storage crate has zero external dependencies.

## Roadmap

Full design: [`docs/superpowers/specs/2026-12-05-rustql-design.md`](docs/superpowers/specs/2026-12-05-rustql-design.md).

- [x] **Milestone 1: Storage foundation.** Disk manager, page format, buffer pool, B+tree insert/search/delete/range-scan with splits and merges.
- [x] Milestone 2: Basic SQL (lexer, parser, catalog, `CREATE/DROP TABLE`, `INSERT`, `SELECT ... WHERE`, `UPDATE`, `DELETE`, REPL).
- [x] Milestone 3: Query power (secondary indexes, joins, `GROUP BY`, `ORDER BY`, `LIMIT`, `EXPLAIN`).
- [x] Milestone 4: Durability (WAL, checkpoints, crash recovery, transactions).
- [x] Milestone 5: Concurrency (MVCC, read views, row locks, deadlock detection).
  - [x] 5a: sessions, MVCC reads, purge.
  - [x] 5b: row locks, locking reads, deadlock detection, concurrent writers.
  - [x] 5c: B+tree latch coupling, concurrent mtrs, disk I/O outside the buffer pool mutex, WAL group commit (throughput only, no SQL-visible change). See [Concurrency inside the storage engine](#concurrency-inside-the-storage-engine) and [Benchmark](#benchmark).
- [x] Milestone 6: MySQL wire protocol.
- [x] Milestone 7: Advanced (cost-based optimizer, vectorized execution, benchmarks).
  - [x] 7a: cost-based optimizer: persistent sampled statistics, `ANALYZE TABLE`, histograms, index dives, cost-based access paths, join order and join methods, `EXPLAIN` estimates, `EXPLAIN ANALYZE`, and a benchmark against the rule-based baseline, MySQL and SQLite. See [Cost-based optimizer](#cost-based-optimizer).
  - [x] 7b: vectorized (column-batch) execution of scans, filters, projections, hash aggregates and hash-join probes, with a benchmark of row against vectorized. `SET rustql_vectorized = OFF` switches back to the row path and `SET rustql_batch_size = N` (1..65536, default 1024) sets the batch size; results are identical either way. See [7b-compare.md](docs/benchmarks/7b-compare.md).
- [x] Milestone 12: `ALTER TABLE` and `RENAME TABLE`, run the InnoDB way (instant, in place or copy), with `ALGORITHM=` and `LOCK=`. See [Changing tables](#changing-tables).
- [x] Milestone 13: foreign keys (`FOREIGN KEY ... REFERENCES`, `RESTRICT`/`NO ACTION`/`CASCADE`/`SET NULL` actions, parent-row locking, `foreign_key_checks`, `SHOW CREATE TABLE`, the `REFERENCES` privilege). See [Foreign keys](#foreign-keys).

## Storage architecture

```
  BTree        ordered key/value API: get / insert / delete / range / iter
    |
  BufferPool   fixed number of in-memory frames, pin/unpin, clock eviction
    |
  DiskManager  reads and writes whole pages of one database file
```

- **DiskManager**: one file made of 16 KiB pages (`PAGE_SIZE`), page 0 is a header; allocates and reads/writes pages by `PageId`.
- **BufferPool**: caches pages in a fixed set of frames (at least `MIN_CAPACITY` = 32) with read/write guards, evicts unpinned frames with the clock algorithm, writes dirty pages back. `close()` flushes and reports errors; dropping the pool flushes on a best-effort basis.
- **BTree**: nodes use a slotted-page layout; leaves are linked; inserts split full nodes and deletes merge underfull nodes. `BTree::open` checks the meta page's tag. Range scans re-seek from the root whenever they move to the next leaf, so the tree may be modified during a scan. Limits: key up to 1024 bytes, key plus value up to 4017 bytes (`MAX_ENTRY`: 4000 plus the 17-byte version header a versioned record carries; the engine still limits a row's key plus encoded row to 4000 bytes, ERROR 1118).

## Concurrency

- **Sessions.** `Database::session()` gives a connection with its own autocommit setting, transaction and isolation level; sessions can run statements from different threads. `Database::execute` uses the database's own default session.
- **Isolation levels.** Plain `SELECT`s are consistent reads from a read view over versioned rows (an undo log of old versions). `REPEATABLE READ` (the default) takes one view at a transaction's first read; `READ COMMITTED` takes a new one for each statement. Set it with `SET [SESSION] TRANSACTION ISOLATION LEVEL ...`: with `SESSION` for every later transaction of the session, without it for the next transaction only (ERROR 1568 inside a transaction). `READ UNCOMMITTED` and `SERIALIZABLE` are refused (ERROR 1235). Writes (`UPDATE`, `DELETE`, the checks of `INSERT`) read the latest committed rows.
- **Row locks.** Writers are kept apart by row locks, as in InnoDB, so many sessions can have write transactions open at once; a writer waits only for another that holds a conflicting lock on the same index record or gap. Locks are shared (S) or exclusive (X), on a record only, a gap only, or both (next-key), plus insert-intention locks; they are held until the transaction ends. Inserted rows are locked implicitly (no lock-table entry until another transaction asks for the row). `UPDATE`, `DELETE` and the locking reads `SELECT ... FOR UPDATE` and `SELECT ... FOR SHARE` (or `LOCK IN SHARE MODE`; each optionally `NOWAIT` or `SKIP LOCKED`) lock what they scan: next-key locks under `REPEATABLE READ`, so a repeated locking read sees no phantoms; record locks only under `READ COMMITTED`, released as soon as the `WHERE` clause rejects the row (when the filter is directly over the table scan; rows rejected by joins, or not returned because of `LIMIT`, keep their locks until the transaction ends). A locking `SELECT` that reads the same table twice (a self-join) can, in a rare race, release a lock early that the other reference to the table relied on: it needs a concurrent insert into the scanned gap while the scan waits, plus a `WHERE` clause that rejects the row on revisit; use `REPEATABLE READ` if you need that guarantee. Plain `SELECT`s never wait for a row lock.
- **Schema lock.** DDL takes the schema lock exclusive, which waits for every open transaction; other statements wait at table level only for DDL (a running DDL statement, or one waiting for the schema lock, which new statements queue behind).
- **Lock waits and deadlocks.** A lock wait longer than `innodb_lock_wait_timeout` seconds (default 50; `SET [SESSION] innodb_lock_wait_timeout = N`, or `Database::set_lock_wait_timeout`) fails with `ERROR 1205 (HY000): Lock wait timeout exceeded; try restarting transaction`: only the statement is undone, and the transaction stays open with its earlier work and locks. A wait that would close a cycle of waiting transactions is a deadlock: it fails at once, for the cycle member that has done the least work (undo records plus locks held; the requester only on a tie), with `ERROR 1213 (40001): Deadlock found when trying to get lock; try restarting transaction`, and the victim's whole transaction is rolled back. With `NOWAIT`, a locking read fails with ERROR 3572 instead of waiting. See [Watching locks and deadlocks](#watching-locks-and-deadlocks).
- **AUTO_INCREMENT.** AUTO_INCREMENT values and hidden row ids are handed out outside transactions, as in MySQL: concurrent inserts get distinct values, and a value is not reused after its transaction rolls back. Values taken only by statements that failed before writing any row can be handed out again after a clean restart or a rolled-back `DROP TABLE`; no row ever holds such a value.
- **Purge.** Old row versions, delete-marked records and stale index entries are reclaimed by purge once no read view can need them: in small steps after commits, fully at open and before DDL, and on demand with `Database::purge`. Purge runs alongside writers and leaves a row another transaction holds locked for a later round.
- **File format v5.** MVCC changed the record and undo-log formats (v3), 5c moved each undo log's end into the log's own first page (v4), and 7a added the statistics record to the catalog (v5). A v4 file opens and is upgraded to v5 in place; v1-v3 files are refused at open (`database file format 3 is from an older RustQL; recreate it`) and must be recreated. A `demo.db` made before 5c is one of them.

## Concurrency inside the storage engine

Row locks (5b) decide *which* transactions may touch a row; they say nothing about two threads changing the same 16 KiB page at the same moment. Until 5c that was solved bluntly: every mini-transaction (mtr, the unit of atomic, logged page change) ran under one pool-wide mutex, so storage work was serial no matter how many sessions were connected. Milestone 5c removed that mutex and replaced it with InnoDB's finer-grained scheme. Nothing is visible from SQL; only throughput changes.

**Mtrs hold their latches until commit.** Every page has a hand-written S/X latch (`crates/storage/src/latch.rs`), because a std `RwLock` guard cannot be held past a lexical scope. An mtr records each latch it takes in its *memo* and keeps it until it commits, as InnoDB's `mtr_t` does. At commit it appends its redo records and an end marker to the log, stamps that LSN into every page it changed while still holding the X latches, and only then releases them. So no other thread ever sees a page change whose redo is not in the log, and dropping an mtr without committing restores every page from a before-image. Mtrs on different threads now run at once and are kept apart only by these page latches.

**A global latch order, checked in debug builds.** Deadlock freedom rests on one order, outermost first: schema lock, purge mutex, catalog mutex (engine); row-lock waits (only with nothing below held); tree latches, clustered tree before secondary index; the checkpoint gate; B+tree pages (parent before child, left before right); the transaction's undo pages; the transaction-system page; the allocator (header page); the buffer-pool mutex; the WAL mutexes. Each storage latch has a numeric level, and debug builds keep a per-thread stack of levels held and panic *before blocking* on an out-of-order acquisition, naming both latches, so an order bug fails a test instead of hanging it. The few deliberate exceptions (a page just allocated, which nothing can reach yet; the first page of the log at the end of the history list, only latched under the transaction-system page) are documented and latched through explicitly unchecked calls. The full list is in the docs of `crates/storage/src/buffer.rs`.

**Optimistic and pessimistic B+tree operations.** Each tree has a tree latch (an `RwLock`). Readers hold it shared and descend with **latch coupling**: the child is S-latched before the parent is released, so a reader holds at most two page latches. Writers first try **optimistically**, also under the shared tree latch: descend the same way, X-latch only the leaf, and make the change there if it needs no structural change (an insert that fits, a delete that leaves the leaf above the merge threshold). A per-tree height hint tells the descent which level is the leaf, so it can X-latch the leaf directly instead of upgrading a latch. If the change would split or merge, the attempt drops its mtr unchanged and restarts **pessimistically** under the exclusive tree latch, X-latching the whole root-to-leaf path. Every shape change (split, merge, root growth or collapse, page freed) happens under tree X, which is what lets readers and range scans walk the tree safely. Row-lock checks for an insert (duplicate key, insert intention) happen under the leaf's X latch, so two inserters can never both find a key free. Page latches cross trees in one direction only: a secondary index's unique check may read the clustered tree while holding the index leaf, never the reverse.

**Undo in its own mtr.** A write first logs its undo record in an mtr of its own, then makes the index change in a second mtr, as InnoDB does. The undo log's end (first page, last page, record count) now lives in the log's own first page instead of a shared slot in the transaction-system page, so writers of different transactions no longer contend on that page for every record; that layout change is data format v4. A crash between the two mtrs leaves an undo record whose change never happened, and rollback skips it. Transaction ids are handed out from memory: the header page stores an upper bound written 256 ids ahead, so only one transaction in 256 touches the header to get its id, and no id is reused after a crash.

**Disk I/O outside the buffer-pool mutex.** Each frame has an I/O state: free, reading, ready or writing. A miss maps the page as *reading* under the pool mutex, releases it, reads from disk, then marks it *ready* and wakes waiters; a second thread missing on the same page waits for that one read instead of issuing its own. A dirty eviction victim is marked *writing* (nobody can pin or reuse it), flushed with the mutex released, then unmapped. Debug builds assert that no read, write, sync or log flush happens while the pool mutex is held. A failed read wakes every waiter and frees the frame; the next fetch retries.

**WAL group commit.** Appending to the log buffer and writing it to disk use separate mutexes, and an append never waits for an fsync. A committing thread whose records are not yet durable either becomes the *leader* (takes everything buffered so far, writes and fsyncs it without the append mutex, then wakes everyone) or, if a flush is already in flight, waits for it and re-checks. While the leader is in its fsync other sessions keep appending, and the next leader makes all of their commits durable with one fsync. A failed fsync poisons the log and fails every waiter.

**Engine.** Statements used to read table definitions from the catalog under the global catalog mutex; they now come from an in-memory cache, invalidated by DDL (which already runs under the exclusive schema lock).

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

Note for Windows: with Smart App Control enabled, Windows blocks cargo-built executables, so tests and the bench example compile but will not run. Use Linux or WSL (install `build-essential`) to run them.

## Benchmark

`rustql-bench` (`crates/bench`, std only) measures transactions per second of autocommit SQL statements through the same `Database`/`Session` API the shell uses, one session per thread, at 1, 2, 4 and 8 threads:

- **insert-one**: `INSERT`s into one table, each thread in its own key range;
- **update-one**: `UPDATE t SET v = v + 1 WHERE id = ?` on random ids of a 100,000-row table;
- **insert-many**: like insert-one, but each thread has its own table;
- **point-select**: `SELECT v FROM t WHERE id = ?` on random ids of the same table.

```sh
# in WSL or Linux; prints a Markdown table plus lock-wait and deadlock counts
cargo run --release -p rustql-bench -- --repeat 3 --threads 1,2,4,8 --secs 5 --dir /tmp/rustql-bench-data
cargo run --release -p rustql-bench -- --repeat 3 --threads 1,2,4,8 --secs 5 --nosync --dir /tmp/rustql-bench-data
```

Other flags: `--workloads insert-one,point-select`, `--rows`, `--frames`, `--warmup`, `--checkpoint-bytes`. The default `Sync` policy fsyncs the log at every commit; `--nosync` writes it without fsync, which shows what the engine does when the disk is not the limit.

Results on an 8-core machine (WSL2 on Windows 11, data on ext4), before 5c (commit `abddac0`, the same benchmark source copied in) and after (`587294a`). Each cell is the median of 3 runs of 5 s, in transactions per second. Lock waits and deadlocks were 0 throughout. Full notes: [`docs/benchmarks/5c-baseline.md`](docs/benchmarks/5c-baseline.md), [`docs/benchmarks/5c-after.md`](docs/benchmarks/5c-after.md).

**Sync** (fsync at every commit), before → after:

| workload | 1 thread | 2 threads | 4 threads | 8 threads |
|---|---:|---:|---:|---:|
| insert-one | 138 → 181 | 144 → 190 | 166 → **380** | 147 → 385* |
| update-one | 137 → 165 | 103 → 179 | 157 → **328** | 141 → **563** |
| insert-many | 132 → 163 | 135 → 166 | 144 → **321** | 143 → **563** |
| point-select | 5680 → 6002 | 8922 → 8353 | 8512 → 7759 | 6742 → 6496 |

\* Noise: re-run with 7 repetitions on both commits, this cell is 183 → **698**.

**NoSync**, before → after:

| workload | 1 thread | 2 threads | 4 threads | 8 threads |
|---|---:|---:|---:|---:|
| insert-one | 1627 → 3172 | 2227 → 3436 | 1849 → **3732** | 1853 → 1952 |
| update-one | 1915 → 2748 | 2243 → 3181 | 1389 → **3427** | 1266 → 2292 |
| insert-many | 1842 → 3187 | 2109 → 3482 | 1971 → **3506** | 1945 → 2606 |
| point-select | 6270 → 5950 | 8086 → 8217 | 8083 → 8085 | 6706 → 6478 |

What the numbers say:

- **Sync writes now scale with threads**: 2.1-2.3x the old throughput at 4 threads and about 4x at 8. Before 5c every commit paid its own fsync behind the global mtr mutex; with group commit, one fsync covers every commit appended while the previous one ran. A single thread still pays one fsync per commit.
- **NoSync writes peak at 4 threads** at 1.8-2.5x the old throughput, and are up 43-95% even on one thread (transaction ids from memory, the table-definition cache, cheaper page diffing, and page latches that make no wake-up syscall when nobody waits). update-one gains most: an update rarely changes a tree's shape, so it rarely needs the tree X latch.
- **At 8 threads NoSync gains less** (+5% to +81%, below the 4-thread numbers): the remaining shared points below dominate.
- **Point-select is slightly slower** than before 5c in most cells. Re-run with 7 repetitions on both commits back to back, it is -1% to -12% in Sync and -9% to +3% in NoSync (it was up to -20% before the page latch stopped making a wake-up syscall on every uncontended release). Readers held the tree latch shared before 5c too; what is new is the descent below it, which latch-couples through the hand-written page latch, whose S lock goes through an internal mutex, and every reader passes the same meta and root pages. Before 5c a page read was a std `RwLock` read lock. A lock-free reader fast path would be the fix; it is not part of 5c.
- Medians of 3 vary by some tens of percent on this machine, so only large differences mean anything; the near-baseline cells were re-run (see `5c-after.md`).

**Where the gains stop.** What still serialises, roughly in order of how often a write meets it:

- **The transaction-system page**: every write transaction X-latches it twice (claiming an undo slot at its first write, pushing its undo log onto the history list at commit), whatever table it writes.
- **Purge after each commit**: it pops the history list under the same latch and frees undo pages under the allocator latch.
- **Tree X during pessimistic operations**: a split, merge or root change takes the whole tree's exclusive latch, which also blocks that tree's readers. There is no SX mode (InnoDB's "shared-exclusive", which lets readers continue while one writer restructures), so a split stops the tree.
- **The allocator latch** (the header page) during splits and page frees, one per database.
- **Secondary-index removals stay pessimistic** (rollback and purge remove index entries under the index's tree X), to keep implicit-lock conversion sound.
- **Sharp checkpoints**: a checkpoint takes the checkpoint gate exclusively and so waits for, and then stops, every mtr until it has flushed all dirty pages. The benchmark checkpoints at 1 GiB of log, so it rarely sees one.
- **The data-file mutex**: one page read or write on the data file at a time. The benchmark's data fits in the pool, so it mostly hides this; a working set larger than the pool would not.
- **A full pool**: when every frame is pinned, a fetch waits at most `FRAME_WAIT` (200 ms) for one to free up, then fails with `PoolExhausted`. Many concurrent mtrs on a small pool can hit this. `COMMIT` itself can fail this way: pushing the transaction's undo log onto the history list may have to fetch the list's last log page, and it waits `FRAME_WAIT` for a frame while holding the transaction-system page X (stalling every other commit meanwhile) before it gives up.
- **AUTO_INCREMENT persistence**: an `INSERT` that advances an AUTO_INCREMENT counter or the hidden row id writes the catalog under the global catalog mutex. The benchmark tables use explicit primary keys, so it does not measure this.
- **The WAL append mutex and the lock-system mutex**, both global and short, and the page latches, which sleep on a condition variable instead of spinning, so a contended hand-off costs a context switch.

5c made the data file format **v4**: files written before 5c are refused at open and must be recreated. (7a moved to v5 and upgrades v4 files; see [Cost-based optimizer](#cost-based-optimizer).)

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
+----------------------------------------------------------------------------+
| EXPLAIN                                                                    |
+----------------------------------------------------------------------------+
| -> Limit: 2 row(s)  (cost=469.89 rows=2)                                   |
|     -> Sort: sum(o.total) DESC  (cost=469.89 rows=100)                     |
|         -> Group aggregate: count(*), sum(o.total)  (cost=436.67 rows=100) |
|             -> Inner hash join (u.id = o.uid)  (cost=403.33 rows=333)      |
|                 -> Table scan on u  (cost=110.00 rows=1000)                |
|                 -> Hash                                                    |
|                     -> Filter: (o.total > 40)  (cost=110.00 rows=333)      |
|                         -> Table scan on o  (cost=110.00 rows=1000)        |
+----------------------------------------------------------------------------+
8 rows in set (0.00 sec)
```

Each line ends with the optimizer's estimate, as MySQL prints it: `cost` in MySQL's cost units and `rows` the rows the line is expected to produce. These tables were never analyzed, so the estimates are defaults (1000 rows per table); see [Cost-based optimizer](#cost-based-optimizer).

Secondary indexes: `CREATE [UNIQUE] INDEX name ON t (col, ...)`, `DROP INDEX name ON t`, `SHOW INDEX FROM t`, and inline `INDEX`/`KEY`/`UNIQUE` clauses in `CREATE TABLE`. Indexes are maintained by `INSERT`/`UPDATE`/`DELETE`, a `UNIQUE` index rejects duplicates with `ERROR 1062` (NULLs never conflict), and the planner uses them (and the primary key) for equality lookups, range scans and index nested-loop joins when its cost model finds them cheaper than a scan; results never depend on which indexes exist.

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
+-------------------------------------------------------------------------------+
| EXPLAIN                                                                       |
+-------------------------------------------------------------------------------+
| -> Index lookup on users using idx_age (users.age = 25)  (cost=14.00 rows=10) |
+-------------------------------------------------------------------------------+
1 row in set (0.00 sec)

rustql> INSERT INTO users VALUES (4, 'a@x.com', 50);
ERROR 1062: Duplicate entry 'a@x.com' for key 'uq_email'
```

Not supported yet (`ERROR 1235`): `RIGHT JOIN`, `NATURAL JOIN` and `JOIN ... USING`; also not supported: `FULL` joins and the functions listed under "Built-in functions" below as unsupported. `UNION`, `INTERSECT`, `EXCEPT` and `WITH` are not part of the grammar, so they give a syntax error (`ERROR 1064`). Also not supported for indexes: prefix indexes (`col(10)`), and `FULLTEXT`/`SPATIAL` indexes.

### Subqueries and qualified names

Since milestone 10, a subquery can appear in a `SELECT` list, `WHERE`, `HAVING`, `ORDER BY` and in the `SET` and `WHERE` of `UPDATE` and `DELETE` and the `VALUES` of `INSERT`:

```sql
SELECT name, (SELECT MAX(total) FROM orders o WHERE o.user_id = u.id) FROM users u;   -- scalar
SELECT * FROM users WHERE id [NOT] IN (SELECT user_id FROM orders);
SELECT * FROM users u WHERE [NOT] EXISTS (SELECT 1 FROM orders o WHERE o.user_id = u.id);
SELECT * FROM orders WHERE total > ALL (SELECT total FROM orders WHERE user_id = 2);   -- also ANY, SOME
SELECT d.n FROM (SELECT user_id, COUNT(*) AS n FROM orders GROUP BY user_id) AS d;     -- derived table
INSERT INTO archive SELECT * FROM orders WHERE total > 100;
```

- A subquery may be correlated (refer to columns of an enclosing query) at any depth. Results of a correlated subquery are cached per outer key (up to 1024 keys per subquery per statement). A scalar subquery returning more than one row is an error.
- A `SET` value cannot be a subquery (`ERROR 1235`).
- A derived table is always materialized in memory, once per statement (inside an expression subquery, on first use). It needs an alias and cannot refer to outer columns.
- A subquery in `UPDATE`, `DELETE` or `INSERT ... VALUES` that reads the table being written is refused (`ERROR 1093`); wrapping it in a derived table is allowed. `INSERT INTO t SELECT ... FROM t` is allowed: the source is read in full before any row is inserted.
- Locking: in `REPEATABLE READ`, a write whose subquery reads a table of the current database takes shared next-key locks on the rows it reads; in `READ COMMITTED` it reads consistently. An outer `FOR UPDATE` / `FOR SHARE` does not reach into subqueries; a subquery's own lock clause is honoured.
- `EXPLAIN` and `EXPLAIN ANALYZE` show `-> Select #N (subquery in ...; run only once)` or `dependent`, and a derived table as `Table scan on d` over `Materialize`. `EXPLAIN` is for `SELECT` only.
- Limits: subqueries are never flattened into joins (no semijoin or antijoin), derived tables are never merged into the outer query, and there is no `LATERAL`. No row subqueries or row constructors (`(a, b) IN (SELECT ...)`), no `UNION`/`WITH` inside a subquery, no column list on a derived table alias (`AS d(x, y)`), no `REPLACE ... SELECT` or `CREATE TABLE ... SELECT`. `LIMIT` inside an `IN`, `ANY` or `ALL` subquery is refused. Subqueries run on the row path only (no vectorized batches).

**Qualified names.** A table can be written `db.table` and a column `db.table.column`:

```sql
SELECT t.id, u.id FROM a.t JOIN b.u ON t.grp = u.grp;
INSERT INTO a.t SELECT id + 100, grp, 'n' FROM b.u;
```

- Reads of other databases work in any query, including joins and subqueries. An unknown database is `ERROR 1049`.
- Writes and DDL on another database (`INSERT INTO other.t`, `CREATE TABLE other.t`, ...) are refused: `ERROR 1235 ... 'writing to another database'`. So are locking reads of another database (`'locking reads of another database'`). To write there, `USE` it.
- Each database has its own transaction system, so a transaction holds one snapshot per database it reads. A cross-database read is consistent within each database, not across them.
- A missing table is reported with its database: `ERROR 1146: Table 'shop.orders' doesn't exist` (before milestone 10 the text named the table only).

### Built-in functions

Since milestone 11, scalar functions work anywhere an expression does (`SELECT`, `WHERE`, `ORDER BY`, `SET`, `VALUES`). Names are case-insensitive. An unknown name is `ERROR 1305` and a wrong argument count is `ERROR 1582`.

| Family | Functions |
| --- | --- |
| Control | `IF`, `IFNULL`, `NULLIF`, `COALESCE`, `ISNULL`, `CASE` (simple and searched), `CAST(x AS type)` |
| String | `LENGTH` (`OCTET_LENGTH`), `CHAR_LENGTH` (`CHARACTER_LENGTH`), `CONCAT`, `CONCAT_WS`, `UPPER` (`UCASE`), `LOWER` (`LCASE`), `SUBSTRING` (`SUBSTR`, `MID`), `LEFT`, `RIGHT`, `TRIM` (with `LEADING`/`TRAILING`/`BOTH`), `LTRIM`, `RTRIM`, `REPLACE`, `REVERSE`, `REPEAT`, `SPACE`, `LPAD`, `RPAD`, `INSTR`, `LOCATE`, `POSITION(a IN b)`, `STRCMP`, `ASCII`, `FORMAT`, `GREATEST`, `LEAST` |
| Numeric | `ABS`, `CEIL` (`CEILING`), `FLOOR`, `ROUND`, `TRUNCATE`, `MOD`, `SIGN`, `SQRT`, `POW` (`POWER`), `EXP`, `LN`, `LOG`, `LOG2`, `LOG10`, `PI`, `RAND` |
| Date and time | `NOW` (`CURRENT_TIMESTAMP`, `LOCALTIME`, `LOCALTIMESTAMP`), `CURDATE` (`CURRENT_DATE`), `UTC_DATE`, `UTC_TIMESTAMP`, `DATE`, `YEAR`, `MONTH`, `DAY` (`DAYOFMONTH`), `HOUR`, `MINUTE`, `SECOND`, `EXTRACT(unit FROM x)`, `DAYOFWEEK`, `WEEKDAY`, `DAYOFYEAR`, `DAYNAME`, `MONTHNAME`, `LAST_DAY`, `DATE_ADD` (`ADDDATE`), `DATE_SUB` (`SUBDATE`), `DATEDIFF`, `TIMESTAMPDIFF`, `DATE_FORMAT`, `STR_TO_DATE`, `UNIX_TIMESTAMP`, `FROM_UNIXTIME`, and `+`/`-` with `INTERVAL n unit` |

```sql
SELECT UPPER(name), LPAD(CAST(id AS CHAR), 5, '0') FROM users WHERE COALESCE(nick, name) LIKE 'a%';
SELECT DATE_ADD(created, INTERVAL 7 DAY), DATEDIFF(NOW(), created) FROM orders;
SELECT created - INTERVAL 1 MONTH, DATE_FORMAT(created, '%Y-%m') FROM orders;
SELECT DATE '2024-03-05', TIMESTAMP '2024-03-05 01:02:03';
```

A function has a result type decided when the query is planned, so a result column has one type on the wire (`BIGINT`, `DOUBLE`, `VARCHAR`/`TEXT`, `DATE`, `DATETIME`) whatever the rows hold. `NOW()` and the other clock functions are read once per statement.

Known differences from MySQL:

- There is no `DECIMAL`, so `ROUND` and `TRUNCATE` round decimal-style on a `DOUBLE`. `PI()` keeps full precision (`SELECT PI()` prints all digits).
- Dates in arithmetic are the number 1210, as in the rest of the engine: use `INTERVAL` (or `DATE_ADD`, `DATEDIFF`). `date +/- INTERVAL` on a text base returns text. Dates outside the years 1000 to 9999 give `NULL`.
- Relaxed date parsing applies only inside functions and `CAST`, not in comparisons or `INSERT`. `STR_TO_DATE` gives `NULL` for a partial, zero or time-only result.
- Times are UTC; there are no time zones. `NOW()` has no fractional-seconds argument.
- Comparisons are by byte order: no collations, and `UPPER`/`LOWER` map one character to one. `GREATEST`/`LEAST` compare as text when any argument is text.
- Two `RAND(n)` calls with the same constant seed in one statement share a stream.
- There are no warnings: where MySQL would warn and carry on, the statement succeeds without saying so.
- A result longer than 64 MiB is `NULL`.
- Some results are `TEXT` rather than `VARCHAR(n)` (`LPAD`, `RPAD`, `REPLACE`, `REPEAT`, `SPACE`, `FORMAT`, and `CAST ... AS CHAR` without a length).

Not supported: `DECIMAL`, `TIME`, `YEAR` and unsigned types, regular expressions (`REGEXP`, `REGEXP_REPLACE`), `GROUP_CONCAT`, window functions, hashing (`MD5`, `SHA2`), `UUID`, expression column defaults (`DEFAULT CURRENT_TIMESTAMP`), functional indexes and user-defined functions.

### Changing tables

Since milestone 12, `ALTER TABLE` and `RENAME TABLE` change a table that already exists. Each change takes the cheapest path InnoDB would: **instant** when only the definition changes, **in place** when only an index has to be built or dropped, and **copy** when every row has to be rewritten.

```sql
ALTER TABLE t action [, action ...]
--   ADD [COLUMN] col_def [FIRST | AFTER col]          ADD [COLUMN] (col_def, ...)
--   DROP [COLUMN] col                                  MODIFY [COLUMN] col_def [FIRST | AFTER col]
--   CHANGE [COLUMN] old col_def [FIRST | AFTER col]    RENAME COLUMN old TO new
--   ALTER [COLUMN] col {SET DEFAULT literal | DROP DEFAULT}
--   ADD {INDEX | KEY} [name] (col, ...)                ADD UNIQUE [INDEX | KEY] [name] (col, ...)
--   ADD PRIMARY KEY (col, ...)                         DROP PRIMARY KEY
--   DROP {INDEX | KEY} name                            RENAME {INDEX | KEY} old TO new
--   RENAME [TO | AS] new_tbl                           AUTO_INCREMENT [=] n
--   ALGORITHM [=] {DEFAULT | INSTANT | INPLACE | COPY}
--   LOCK [=] {DEFAULT | NONE | SHARED | EXCLUSIVE}
RENAME TABLE a TO b [, c TO d ...]
```

- Several actions in one statement apply in order to a working copy of the definition, and the result is checked once at the end against every `CREATE TABLE` rule. Later actions see earlier ones (`ADD COLUMN c, ADD INDEX (c)` works). The whole statement is atomic.
- `RENAME TABLE` applies its pairs in order in one transaction, so `a TO tmp, b TO a, tmp TO b` works. It moves the table's statistics with it. A missing source is `ERROR 1146` and an existing target `ERROR 1050`; either undoes every pair.
- Only tables of the current database can be altered or renamed (`ERROR 1049`, whatever the other database). `ALTER TABLE t` with no actions, or with only `ALGORITHM`/`LOCK`, succeeds and does nothing, except `ALGORITHM=COPY`, which rebuilds the table.
- Like other DDL, the statement commits an open transaction first and waits for the exclusive schema lock.

**Which algorithm.** The statement uses the most expensive algorithm among its actions (INSTANT < INPLACE < COPY). Comparison is by effect: a `MODIFY` that restates the column as it is costs INSTANT.

| Action | Algorithm |
| --- | --- |
| `ADD COLUMN` as the last column, not `AUTO_INCREMENT`, not in a new primary key | INSTANT |
| `ADD COLUMN` anywhere else | COPY |
| `DROP COLUMN` | COPY |
| `RENAME COLUMN`, and `CHANGE` that only renames | INSTANT |
| `ALTER COLUMN SET DEFAULT` / `DROP DEFAULT`, and `MODIFY`/`CHANGE` that only changes the default | INSTANT |
| `MODIFY`/`CHANGE` that only widens `VARCHAR(n)` to `VARCHAR(m)` (m >= n) or `VARCHAR` to `TEXT` | INPLACE |
| `MODIFY`/`CHANGE` that only turns `NOT NULL` into `NULL` | INPLACE |
| Any other `MODIFY`/`CHANGE`: type change, narrowing, `NULL` to `NOT NULL`, moving the column, adding or removing `AUTO_INCREMENT` | COPY |
| `ADD INDEX`, `ADD UNIQUE`, `DROP INDEX` | INPLACE |
| `RENAME INDEX`, `RENAME TO` | INSTANT |
| `ADD PRIMARY KEY`, `DROP PRIMARY KEY`, any change to a primary-key column's type or nullability | COPY |
| `AUTO_INCREMENT = n` | INPLACE |

**`ALGORITHM=` and `LOCK=`.** A requested algorithm cheaper than the one needed is refused with `ERROR 1846`, which names the one to try. A more expensive one is honoured: `ALGORITHM=COPY` rebuilds the table even for a rename. A COPY reports the rows copied; INSTANT and INPLACE report 0. `LOCK=DEFAULT` and `LOCK=EXCLUSIVE` are accepted; `NONE` and `SHARED` are refused.

```sql
CREATE TABLE users (id INT PRIMARY KEY, name VARCHAR(20) NOT NULL);
ALTER TABLE users ADD COLUMN age INT NOT NULL DEFAULT 18;                 -- instant, 0 rows affected
ALTER TABLE users ALGORITHM=INSTANT, MODIFY name VARCHAR(50) NOT NULL;
-- ERROR 1846: ALGORITHM=INSTANT is not supported for this operation. Try ALGORITHM=INPLACE.
ALTER TABLE users MODIFY name VARCHAR(50) NOT NULL, ALGORITHM=INPLACE;    -- ok
ALTER TABLE users LOCK=NONE, ADD INDEX i_age (age);
-- ERROR 1846: LOCK=NONE is not supported. Reason: RustQL runs ALTER TABLE with an exclusive lock. Try LOCK=EXCLUSIVE.
ALTER TABLE users ALGORITHM=COPY;                                         -- null rebuild, reports the rows copied
```

**Instant `ADD COLUMN`.** Adding a column after the last one reads and writes no row, however large the table. Stored rows already record how many columns they hold. A row with fewer columns than the table reads each missing column's *instant default*: the column's `DEFAULT`, else `NULL`, else the type's implicit value (`0`, `0.0` or `''`) for a `NOT NULL` column. The instant default is kept in the catalog, separate from the column's current `DEFAULT`, so a later `SET DEFAULT` changes what new rows get but not what old short rows read. This holds within one statement too: after `ALTER TABLE t ADD c INT DEFAULT 1, ALTER c SET DEFAULT 2`, existing rows read `1` and new rows get `2`. Any write of a row (`INSERT`, `UPDATE`) stores the full column count, so a short row becomes full the first time it is updated, and a COPY rewrites every row in full. `ALTER TABLE t ALGORITHM=COPY` therefore clears all short rows. A `NOT NULL DATE`/`DATETIME` without a default has no implicit value: on a non-empty table an instant add fails with `ERROR 1292`.

**Conversions and errors.** A COPY converts every row under the same strict rules as `INSERT`. The first row that does not fit fails the whole statement (`ERROR 1264`, `1366`, `1292` or `1406` with the row number; `ERROR 1138` for a `NULL` going into a `NOT NULL` column) and the table is left as it was. A duplicate key while building a primary key or `UNIQUE` index is `ERROR 1062` (`Duplicate entry '...' for key 'PRIMARY'`, RustQL's usual format, not MySQL 8's `'t.PRIMARY'`). Dropping a column removes it from every index, and an index left empty is dropped; dropping the whole primary key gives the table a hidden row id. A new `AUTO_INCREMENT` column numbers the existing rows in primary-key order.

**Crash safety.** An `ALTER` either happens completely or not at all, after a statement failure or a crash at any point. The new trees, the rows inserted into them and the catalog change are all undo-logged in the DDL transaction, and the old trees are freed only once the commit is durable. Like a failed `COMMIT`, a COPY can report an I/O error after its commit is already durable; it is still atomic.

**Privileges.** `ALTER TABLE` needs `ALTER` on the table; adding or dropping an index also passes with `INDEX`. `RENAME TABLE` and `ALTER TABLE ... RENAME` need `ALTER` and `DROP` on the old name and `CREATE` and `INSERT` on the new one. A refusal is `ERROR 1142`, naming the first missing privilege. When accounts are enabled, altering or renaming a table of the `mysql` grant database is refused (`ERROR 3552`).

Differences from InnoDB:

- The copy is undo-logged, where InnoDB copies into a `#sql-...` table with a DDL log. The undo log of a large COPY is as big as the table.
- Instant add works only at the end of the table, and instant drop is not supported (the MySQL 8.0.12 to 8.0.28 behaviour; 8.0.29 added row versions). Both copy.
- There is no online DDL: other sessions wait while an `ALTER` runs, so `LOCK=NONE` and `LOCK=SHARED` are refused.
- There is no `KILL QUERY`, so a long COPY runs until it completes or fails.
- Table privileges do not move on rename (MySQL does not move them either).

Not supported (`ERROR 1064` or `1235`): `CONVERT TO CHARACTER SET`, `ORDER BY`, `FORCE`, partitions, `ENGINE=`, table and column comments, `CHECK` constraints, `ADD FULLTEXT`/`SPATIAL`, prefix indexes (`col(10)`), and `DISABLE`/`ENABLE KEYS`.

### Foreign keys

Since milestone 13, a table can say that its rows belong to rows of another table, as in InnoDB. Every write is checked against the other table, row by row, inside the statement.

```sql
CREATE TABLE customers (id INT PRIMARY KEY, name VARCHAR(40));
CREATE TABLE orders (
  id INT PRIMARY KEY AUTO_INCREMENT,
  customer_id INT,
  CONSTRAINT fk_customer FOREIGN KEY (customer_id) REFERENCES customers (id)
    ON DELETE CASCADE ON UPDATE RESTRICT
);
ALTER TABLE orders ADD FOREIGN KEY (customer_id) REFERENCES customers (id);  -- named orders_ibfk_1
ALTER TABLE orders DROP FOREIGN KEY orders_ibfk_1;
```

```
[CONSTRAINT [name]] FOREIGN KEY [index_name] (col, ...)
    REFERENCES parent (col, ...) [ON DELETE action] [ON UPDATE action]
action: RESTRICT | NO ACTION | CASCADE | SET NULL
```

The clause is a table element of `CREATE TABLE`, or follows `ALTER TABLE ... ADD`; `ALTER TABLE ... DROP FOREIGN KEY name` removes one. Without a name, the key is called `table_ibfk_n`. Names are unique within a database. A `REFERENCES` written inside a column definition is parsed and ignored, as in MySQL. `CONSTRAINT`, `FOREIGN` and `REFERENCES` are now reserved words.

- **Child index.** The child columns need an index that starts with them, in order; the primary key counts. If there is none, an ordinary index is created (named `index_name`, else the constraint name). Dropping the foreign key keeps the index, and an index a foreign key relies on cannot be dropped (`ERROR 1553`).
- **Parent key.** The parent columns must be exactly the columns of the parent's primary key or of one of its `UNIQUE` indexes, and each pair of columns must have the same type (only `VARCHAR` lengths may differ).
- **NULL.** A child row with a `NULL` in any foreign-key column is not checked (`MATCH SIMPLE`).
- **Actions.** `RESTRICT` and `NO ACTION` (the default) refuse a parent delete or key change while children exist (`ERROR 1451`). `CASCADE` deletes the children, or gives them the parent's new key. `SET NULL` sets the child columns to `NULL`, so they cannot be `NOT NULL`. A cascade is an ordinary row change of the child table, so it can cascade again; a chain deeper than 15 levels is `ERROR 3008`. An `ON UPDATE CASCADE` or `ON UPDATE SET NULL` that would change a table already being updated higher up the chain (the statement's own table counts) acts like `RESTRICT` (`ERROR 1451`), as in MySQL; so a self-referencing `ON UPDATE CASCADE` refuses to change a key that has children, while `ON DELETE CASCADE` deletes a self-referencing tree whole. A child row with no parent is `ERROR 1452`. Both messages print the constraint the way `SHOW CREATE TABLE` does. A statement that fails changes nothing, cascaded rows included.
- **Locking.** A child insert or update takes a shared lock on the parent row it points at (or, under REPEATABLE READ, on the gap where the row would be), so no other transaction can delete that parent until this one ends. A parent delete or key change scans the child's foreign-key index with locks: shared locks for `RESTRICT`, exclusive locks for `CASCADE` and `SET NULL`, next-key locks under REPEATABLE READ and record locks under READ COMMITTED. These are current reads, never snapshot reads. Rows that a cascade changes are not counted in the statement's affected rows.
- **DDL.** `DROP TABLE` of a referenced table is `ERROR 3730` unless its children are dropped in the same statement. `RENAME TABLE` and `RENAME COLUMN`/`CHANGE` rewrite the foreign keys on both sides. Dropping a column a foreign key uses is `ERROR 1828` (child side) or `1829` (parent side). `ALTER ... ADD FOREIGN KEY` checks every existing row and is a COPY; with `foreign_key_checks = 0` it does not read rows and is INPLACE. `DROP FOREIGN KEY` is INPLACE.

```sql
INSERT INTO customers VALUES (1, 'Ana');
INSERT INTO orders (customer_id) VALUES (1);
INSERT INTO orders (customer_id) VALUES (2);   -- ERROR 1452
DELETE FROM customers WHERE id = 1;            -- the order goes too
```

**`foreign_key_checks`.** A session variable, 1 by default (`SET foreign_key_checks = 0`, also `OFF`; `SET GLOBAL` is refused). With 0 nothing is checked and nothing cascades, and a foreign key may name a parent that does not exist yet (a dangling key), which is how a dump creates children before parents. `DROP TABLE` of a parent is then allowed too. A dangling key is looked up by name each time it is used: with checks on, a child write with no `NULL` fails `1452` until a suitable table exists. Turning checks back on does not re-check existing rows.

```sql
SET foreign_key_checks = 0;
CREATE TABLE lines (id INT PRIMARY KEY, order_id INT, FOREIGN KEY (order_id) REFERENCES orders_later (id));
CREATE TABLE orders_later (id INT PRIMARY KEY);
SET foreign_key_checks = 1;
```

**`SHOW CREATE TABLE [db.]t`** prints MySQL's two columns, `Table` and `Create Table`, for any table: columns, `PRIMARY KEY`, indexes in creation order, then the foreign keys (`ON DELETE NO ACTION` and `ON UPDATE NO ACTION` are left out). The text runs as a statement and prints the same again. It needs any privilege on the table.

```sql
SHOW CREATE TABLE orders;
-- CREATE TABLE `orders` (
--   `id` int NOT NULL AUTO_INCREMENT,
--   `customer_id` int DEFAULT NULL,
--   PRIMARY KEY (`id`),
--   KEY `fk_customer` (`customer_id`),
--   CONSTRAINT `fk_customer` FOREIGN KEY (`customer_id`) REFERENCES `customers` (`id`) ON DELETE CASCADE ON UPDATE RESTRICT
-- )
```

**Privileges.** Creating a foreign key needs `REFERENCES` on the parent table, besides `CREATE` or `ALTER` on the child (`ERROR 1142`); `ALL` includes it, and `SHOW GRANTS` lists it after `INDEX`. Dropping one needs `ALTER`. Checks and cascades need no privilege on the other table. An existing instance gains the `References_priv` column in `mysql.user` and `mysql.db` when it is opened, filled from `Create_priv`, so accounts with `ALL` keep `ALL`.

Differences from MySQL 8.0:

- The parent columns must be a primary key or a `UNIQUE` index exactly (MySQL 8.0 also takes any index that starts with them; 8.4 refuses that by default, as RustQL does).
- The parent must be in the same database: `REFERENCES other.t` is `ERROR 1235`.
- `ON ... SET DEFAULT` and `MATCH FULL`/`MATCH PARTIAL` are `ERROR 1235`, as is an `AUTO_INCREMENT` child column with `ON UPDATE CASCADE` or `SET NULL`.
- A multi-row `UPDATE` of a self-referencing table with `RESTRICT` that moves a parent key and its child's reference together (rows `(1, NULL)` and `(2, 1)` with `SET id = id + 10, up = up + 10`) succeeds, because the end state is consistent; MySQL refuses it with `ERROR 1451`.
- `SHOW CREATE TABLE` prints no table options (`ENGINE=`, `CHARSET=`, `AUTO_INCREMENT=`), since RustQL's `CREATE TABLE` accepts none.
- There is no `information_schema`; `SHOW CREATE TABLE` is the way to read foreign keys back.

## Cost-based optimizer

Since milestone 7a the planner chooses plans by estimated cost, the MySQL 8.0 / InnoDB way. Before that it used fixed rules: the first usable index, joins in `FROM` order.

**Statistics.** `ANALYZE TABLE t [, t2 ...]` gathers persistent statistics, InnoDB-style:

- What it gathers:
  - per table: the estimated row count and the clustered index's leaf pages;
  - per index: `n_diff` for each key prefix (distinct values of its first 1..k columns) and its leaf pages.
- It samples 20 leaf pages per index (InnoDB's `innodb_stats_persistent_sample_pages`), or every leaf of an index with 20 or fewer. The sample is deterministic, so plans are reproducible.
- The result set is MySQL's: `Table | Op | Msg_type | Msg_text`.
- Statistics live in the database file and survive restarts.
- They are written outside user transactions, so they are never rolled back.
- `DROP TABLE` removes a table's statistics, and `CREATE INDEX` / `DROP INDEX` refresh them.
- They are advisory: missing or unreadable statistics make the planner fall back to default estimates, never to an error. On a table that was never analyzed, the defaults give the same plans the rules used to.

**Automatic recalculation.** `innodb_stats_auto_recalc` is ON by default:

- When a table's statements have changed more than `max(1000, rows / 10)` rows since its last analyze, a background thread re-analyzes it, as InnoDB does.
- After a bulk load the planner therefore gets real statistics without an explicit `ANALYZE`.
- `SET GLOBAL innodb_stats_auto_recalc = OFF` (or `0`) turns it off, and `SELECT @@innodb_stats_auto_recalc` reads it.
- The change counters are in memory and reset on restart.

**Histograms**, MySQL 8 style, on demand:

- `ANALYZE TABLE t UPDATE HISTOGRAM ON c1[, c2 ...] [WITH n BUCKETS]`, with 100 buckets by default and at most 1024.
- `ANALYZE TABLE t DROP HISTOGRAM ON c1[, ...]`.
- Built from a full scan. A singleton histogram when the distinct values fit in the buckets, else equi-height, with the NULL fraction recorded. String values are truncated to 42 characters.
- They estimate predicates that no index can, such as a range on an unindexed column.
- Like MySQL's, they are not refreshed automatically.

**Cost model.**

- Rows:
  - an equality on a whole unique key finds 1 row;
  - an equality on an index prefix finds rows / `n_diff`;
  - a range on an indexed column is estimated by **index dives**: the tree is descended to both bounds and the rows between them estimated, like InnoDB's `records_in_range`;
  - other predicates use a histogram when there is one, else MySQL's fixed guesses (equality 10%, range 1/3, `BETWEEN` 1/9, ...).
- Cost is pages read × IO cost plus rows evaluated × row cost, plus a clustered lookup per row for secondary-index access. The constants are MySQL 8.0's defaults (`io_block_read_cost` 1.0, `memory_block_read_cost` 0.25, `row_evaluate_cost` 0.1, `key_compare_cost` 0.05).
- Each table's access path is the cheapest of table scan, primary or secondary range scan, and equality lookup. This applies to `SELECT` and to how `UPDATE` / `DELETE` find rows.

**Join order and join methods.**

- Inner joins are reordered into the cheapest left-deep order: an exhaustive search with branch-and-bound for up to 7 tables, greedy beyond that.
- Each `LEFT JOIN` is a barrier: tables never move across it.
- Each join step is costed as an index nested-loop, a hash join (the smaller estimate is the build side) or, for non-equality conditions, a nested loop.
- A plan change never changes a result: `SELECT *` keeps `FROM` column order whatever the join order, and only the row order of a query without `ORDER BY` may differ.

**`EXPLAIN` and `EXPLAIN ANALYZE`.** Every `EXPLAIN` line ends with MySQL's `(cost=X rows=Y)` estimate. `EXPLAIN ANALYZE` runs the query and adds what really happened per line, `(actual time=first..last rows=R loops=L)` (MySQL 8.0.18's format), so estimates can be checked against reality:

```
rustql> ANALYZE TABLE u, o;
+-------+---------+----------+----------+
| Table | Op      | Msg_type | Msg_text |
+-------+---------+----------+----------+
| a.u   | analyze | status   | OK       |
| a.o   | analyze | status   | OK       |
+-------+---------+----------+----------+
2 rows in set (0.00 sec)

rustql> ANALYZE TABLE o UPDATE HISTOGRAM ON total WITH 10 BUCKETS;
+-------+-----------+----------+--------------------------------------------------+
| Table | Op        | Msg_type | Msg_text                                         |
+-------+-----------+----------+--------------------------------------------------+
| a.o   | histogram | status   | Histogram statistics created for column 'total'. |
+-------+-----------+----------+--------------------------------------------------+
1 row in set (0.00 sec)

rustql> EXPLAIN ANALYZE SELECT u.name, SUM(o.total) FROM u JOIN o ON o.uid = u.id WHERE o.total > 100 GROUP BY u.name;
+------------------------------------------------------------------------------------------------------+
| EXPLAIN                                                                                              |
+------------------------------------------------------------------------------------------------------+
| -> Group aggregate: sum(o.total)  (cost=4.15 rows=1) (actual time=0.017..0.018 rows=2 loops=1)       |
|     -> Inner hash join (u.id = o.uid)  (cost=3.85 rows=3) (actual time=0.010..0.014 rows=3 loops=1)  |
|         -> Table scan on u  (cost=1.30 rows=3) (actual time=0.001..0.006 rows=3 loops=1)             |
|         -> Hash                                                                                      |
|             -> Filter: (o.total > 100)  (cost=1.50 rows=3) (actual time=0.005..0.007 rows=3 loops=1) |
|                 -> Table scan on o  (cost=1.50 rows=5) (actual time=0.003..0.007 rows=5 loops=1)     |
+------------------------------------------------------------------------------------------------------+
6 rows in set (0.00 sec)
```

(The tables are `u` and `o` from the `EXPLAIN` example above, in a database file `a.db`.)

Not part of 7a: covering-index scans, using index order to skip a sort, bushy join trees, reordering across outer joins, optimizer hints and `optimizer_switch`, and `SHOW INDEX` cardinality.

**Known limitations.** A `Filter`'s row estimate does not use index dives: a condition on an indexed column with no histogram is estimated from `1 / n_diff` of its index (`=`) or from the default selectivity (1/3 for a range), even when the planner dove that range to choose the access path. Access-path choices use the dive and are unaffected, but `EXPLAIN` row counts on such a `Filter` can be far off (benchmark Q2: 5,000 estimated, 89,970 actual; Q4: 33,331 vs 98,302), and an estimate like this feeds join order and join-method choices when the filtered table is joined. Sampled `n_diff` can also overcount distinct values on low-cardinality, skewed columns, which makes the `1 / n_diff` estimate worse (Q2).

**File format v5.** The statistics record makes the data file format v5. A v4 file (5c) opens and is upgraded to v5 in place at its first open. The upgrade is one-way: RustQL builds from before 7a refuse a v5 file.

### Comparison benchmark

`rustql-bench compare` generates a fixed-seed dataset (10,000 customers, 1,000 products, 100,000 orders, 300,000 order lines) and seven queries, each built to exercise one optimizer decision. It runs them over the MySQL protocol against RustQL before 7a (`68959e5`, rules), RustQL 7a (costs) and MySQL 8.0.30, and in-process against SQLite. It reports each query's time only if every engine returned the same rows (row count plus an order-independent checksum).

```sh
rustql-bench compare emit --scale 1 --out DATA
rustql-bench compare run --engine NAME --addr HOST:PORT --user U [--password P] [--db NAME] \
    --dir DATA [--load] [--analyze FILE] --repeat 5 --out NAME.tsv
python3 crates/bench/compare_sqlite.py DATA --repeat 5 --out sqlite.tsv
rustql-bench compare report baseline.tsv 7a.tsv mysql.tsv sqlite.tsv
```

Median ms of 5 runs at scale 1. The machine is a 4-core laptop. RustQL and SQLite ran in WSL2. MySQL ran natively on Windows, reached from WSL over the Windows host address, so its round trips cross that network hop. SQLite ran in-process with no protocol at all. All four engines returned identical results. Full method, plans and per-query notes: [`docs/benchmarks/7a-compare.md`](docs/benchmarks/7a-compare.md).

| query | decision exercised | baseline | 7a | MySQL | SQLite |
|---|---|---:|---:|---:|---:|
| Q1 | join written in a bad order | 899.3 | 12.0 | 5.0 | 2.3 |
| Q2 | index on a 90% predicate | 127.7 | 34.5 | 188.0 | 8.6 |
| Q3 | narrow range | 0.7 | 0.7 | 0.8 | 0.05 |
| Q4 | 98% range | 199.1 | 37.4 | 46.9 | 50.3 |
| Q5 | 4-table star join | 404.6 | 47.5 | 29.9 | 19.5 |
| Q6 | GROUP BY over a full join | 222.3 | 67.1 | 246.0 | 64.3 |
| Q7 | histogram on an unindexed column | 143.6 | 8.2 | 4.7 | 0.6 |

What the numbers say:

- 7a beats the rule-based baseline on every query except Q3, where both run the same plan: 3.3x to 75x.
  - Join order: Q1, Q5 and Q7 start from the selective table instead of scanning the largest one.
  - Scan over index: Q2 and Q4 scan the table instead of using an index on most of it.
  - Hash join over index nested-loop: Q6.
- SQLite is faster than 7a on six of the seven queries; Q4 is the exception.
- MySQL is faster on Q1, Q5 and Q7. On Q1 and Q7 it runs the same plan as 7a, so that gap is execution speed, not plan choice.
- 7a is faster than MySQL on Q2 and Q6, where MySQL chose the index lookup or the nested loop, and on Q4, where both scan.
- These are single runs, and only large differences are meaningful.

## Transactions and crash safety

Every statement runs in a transaction. By default each one commits on its own (autocommit); `BEGIN` (or `START TRANSACTION`) opens a transaction that lasts until `COMMIT` or `ROLLBACK`, and `SET autocommit = 0` makes the first write open one. A statement that fails inside a transaction is undone on its own and the transaction stays open, except after a deadlock (ERROR 1213), which rolls back the whole transaction. DDL (`CREATE`/`DROP` of tables and indexes) commits an open transaction first, then runs in its own. Leaving the shell (`exit`, `quit`, `\q` or end of input) rolls back an open transaction, as a MySQL disconnect does.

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

## Connecting with a MySQL client

`rustql --serve` speaks the MySQL client/server protocol (4.1+), so the `mysql` command-line client and PHP's mysqli and PDO can connect to a RustQL database:

```
rustql --serve [DB_FILE | --datadir DIR] [--port N] [--bind ADDR] [--password PW] [--wait-timeout SECS]
```

It listens on `127.0.0.1:3307` by default (3307, so it does not clash with a MySQL server on 3306). The first start creates the account `root`, with an empty password unless `--password` sets one; see [Users and privileges](#users-and-privileges). `--wait-timeout` (default 28800, at least 1) is how many seconds a connection may stay idle between commands; it is also what `@@wait_timeout` reports. The server serves many connections at the same time, each with its own session (autocommit, transaction, isolation level). A database's name is its file stem: `demo` for `demo.db`. See [Databases](#databases) for serving several.

On Windows with Smart App Control, start the server in WSL; Windows programs reach it on `127.0.0.1` (WSL2 forwards localhost):

```sh
# in WSL, from the repository
cargo run --release -p rustql-cli -- --serve --datadir data
# listening on 127.0.0.1:3307
```

Then from Windows, with Laragon's client:

```
C:\laragon\bin\mysql\mysql-8.0.30-winx64\bin\mysql.exe -h 127.0.0.1 -P 3307 -u root
mysql> CREATE DATABASE IF NOT EXISTS demo;
mysql> USE demo;
mysql> CREATE TABLE users (id INT PRIMARY KEY AUTO_INCREMENT, name VARCHAR(20));
mysql> INSERT INTO users (name) VALUES ('ann'), ('bob');
mysql> SELECT * FROM users;
mysql> SHOW TABLES;
```

`-e "SELECT 1; SELECT 2"` and piped scripts (`mysql.exe -h 127.0.0.1 -P 3307 -u root demo < script.sql`) work too. If a client insists on TLS, pass `--ssl-mode=DISABLED`: the server does not offer TLS.

Security: the default bind address only accepts connections from this machine. `--bind 0.0.0.0` without `--password` lets anyone who can reach the port log in to a `%` account with no password, `root` by default (the server prints a warning naming those accounts when started like that). `--password PW` is visible to other users of the machine in the process list (the command line), so use it only where that is acceptable; there is no TLS either, so the login exchange and all data travel unencrypted.

From PHP (PDO must use its default emulated prepares):

```php
<?php
// mysqli
mysqli_report(MYSQLI_REPORT_ERROR | MYSQLI_REPORT_STRICT);
$m = new mysqli('127.0.0.1', 'root', '', 'demo', 3307);
$m->query("INSERT INTO users (name) VALUES ('cid')");
echo $m->insert_id, "\n";
foreach ($m->query("SELECT id, name FROM users") as $row) {
    echo $row['id'], ' ', $row['name'], "\n";
}

// PDO
$pdo = new PDO('mysql:host=127.0.0.1;port=3307;dbname=demo;charset=utf8mb4', 'root', '', [
    PDO::ATTR_ERRMODE => PDO::ERRMODE_EXCEPTION,
]);
$pdo->beginTransaction();
$st = $pdo->prepare('INSERT INTO users (name) VALUES (?)');
$st->execute(['dee']);
echo $pdo->lastInsertId(), "\n";
$pdo->commit();
try {
    $pdo->exec('SELECT * FROM nope');
} catch (PDOException $e) {
    echo $e->errorInfo[1], ' ', $e->getMessage(), "\n"; // 1146 SQLSTATE[42S02]: ...
}
```

Supported:

- Login with `mysql_native_password` (clients that start with `caching_sha2_password` are switched to it), `COM_QUERY`, `COM_PING`, `COM_INIT_DB` (`USE`), `COM_RESET_CONNECTION`, `COM_SET_OPTION` (mysqli's `multi_query`), `COM_QUIT`.
- Text result sets with column types, affected rows, last insert id, transaction status flags, and errors with MySQL's codes and SQLSTATEs (`ERROR 1146 (42S02): ...`).
- Multi-statement queries (`SELECT 1; SELECT 2`): one result per statement; an error stops the batch there.
- What clients send on their own: system variables (`@@version_comment`, `@@autocommit`, `@@character_set_*`, `@@wait_timeout`...), `SET NAMES`, `SET autocommit`, `SET [SESSION] var = value`, `USE`, `SHOW DATABASES`, `DATABASE()`, `VERSION()`, `CONNECTION_ID()`, `LAST_INSERT_ID()`, and the mysql client's `status`.

Not supported:

- Server-side prepared statements (`COM_STMT_*`) and binary result rows: PDO with `ATTR_EMULATE_PREPARES => false` gets an error.
- TLS, compression, `caching_sha2_password` as the server's own method.
- `KILL`: Ctrl-C in the mysql client cannot cancel a running query.
- GUI tools' `information_schema`, `SHOW VARIABLES` and `SHOW STATUS` queries.
- Graceful shutdown: stopping the server with Ctrl-C is a crash. Committed transactions are safe in the log, and the next start recovers from it and rolls back what was not committed.

## Databases

One server can serve many databases. Each is a file `<name>.db` (with its log `<name>.db.wal`) in one folder, the data folder.

```
rustql --serve --datadir data      # serve every <name>.db in the folder data (created if missing)
rustql --serve admin.db            # the folder of admin.db is the data folder; connections start in admin
rustql --serve                     # the current folder is the data folder; connections start in rustql (rustql.db)
```

With `--serve FILE` the file's name must be `<name>.db`, with the name made of letters, digits, `_` or `$`. Connections start in the `FILE` database; with `--datadir` they start with no database selected until `USE`.

The server acts on every file in the data folder, also with `--serve FILE` and bare `--serve`, where that is the file's folder or the current one. At start:

- a log `<name>.db.wal` with no `<name>.db` beside it is deleted (never replayed);
- a `.db` file in the previous file format (v4) is upgraded in place to v5, after which older RustQL binaries can no longer open it;
- a zero-byte `.db` file becomes an empty database;
- a `.db` file whose name is not a valid database name is ignored with a warning;
- a `.db` file that is unreadable or from a format too old to upgrade is skipped with a warning: it does not appear in `SHOW DATABASES`, and `CREATE DATABASE` of its name is ERROR 1007, so it is never overwritten.

So give the server a folder of its own: `--datadir DIR` with a dedicated folder, rather than `--serve FILE` on a file in a folder holding other things.

In this repository that folder is `data/`: run `rustql --serve --datadir data` from the repository root. `data/` is in `.gitignore` (as are `*.db` and `*.db.wal` anywhere), so the databases you create, and the `mysql` accounts database, stay out of git.

```sql
CREATE DATABASE shop;                 -- also CREATE SCHEMA, IF NOT EXISTS
USE shop;                             -- switches the connection's database
SHOW DATABASES;                       -- also SHOW SCHEMAS, LIKE 'pattern'
SHOW CREATE DATABASE shop;
SHOW DATABASE STATUS;                 -- RustQL extension: Tables, Data_length, Log_length, Total_length, Create_time, Format
RENAME DATABASE shop TO store;        -- RustQL extension (MySQL removed it)
DROP DATABASE store;                  -- also IF EXISTS; deletes the data file, then its log
```

Rules:

- Database names are case-insensitive (`Shop` and `shop` are the same database); the spelling used at creation is what `SHOW DATABASES` and `DATABASE()` return.
- `DROP DATABASE` and `RENAME DATABASE` are refused while another connection is in that database.
- `USE` to another database inside an open transaction is refused; commit or roll back first. (With no database selected yet, an open transaction is rolled back and `USE` goes ahead.)
- `CREATE`, `DROP` and `RENAME DATABASE` commit the connection's open transaction first, as other DDL does.
- `RENAME DATABASE` of a broken database (one that failed a commit or rollback) is refused; restart the server to recover it first.
- `RENAME DATABASE` is a RustQL extension, not MySQL syntax.
- `SET GLOBAL innodb_stats_auto_recalc` and `innodb_lock_wait_timeout` are server-wide.
- The `rustql` shell stays one database: `rustql FILE` opens that file, and `USE` of that one database works there; `CREATE`, `DROP` and `RENAME DATABASE` and `SHOW DATABASE STATUS` need the server (`--serve`).

## Users and privileges

`rustql --serve` keeps its accounts in a database named `mysql`: `mysql.db` appears in the data folder at the first start (beside the file too with `--serve FILE`, since that file's folder is the data folder). It is an ordinary database that `USE` and `SELECT` can read; `DROP DATABASE mysql` and `RENAME DATABASE mysql ...` are refused. Its three tables follow MySQL: `user`, `db` and `tables_priv`.

The first start creates `'root'@'%'` with every privilege and the password from `--password` (empty without it). A later start with `--password PW` sets `root`'s password to `PW` and gives it every privilege again, also when it was lost, revoked or dropped: that is how to get back in. An existing `'root'@'localhost'` is reset the same way, since a client on this machine tries `localhost` first. Without `--password` the stored accounts stand. The shell (`rustql FILE`) and in-process use run as an all-powerful built-in account; the account statements below need the server.

An account is a user name and a host, `'ana'@'%'` or `'bo'@'localhost'`. Only the hosts `%` (anywhere) and `localhost` (a client on this machine) exist, and no host means `%`. A client on this machine matches `localhost` first, then `%`; any other client matches `%`. Passwords are stored as MySQL's `mysql_native_password` hash, never as text.

```sql
CREATE USER ana IDENTIFIED BY 'a1';
GRANT SELECT, INSERT ON shop.* TO ana;
GRANT SELECT ON shop.orders TO 'bo'@'localhost' WITH GRANT OPTION;
SHOW GRANTS FOR ana;
REVOKE INSERT ON shop.* FROM ana;
ALTER USER ana IDENTIFIED BY 'new';
SET PASSWORD = 'mine';                 -- own password
RENAME USER ana TO anna;
DROP USER anna;
FLUSH PRIVILEGES;                      -- re-read mysql.user, mysql.db, mysql.tables_priv
```

Statements: `CREATE USER [IF NOT EXISTS]`, `DROP USER [IF EXISTS]`, `ALTER USER ... IDENTIFIED BY`, `RENAME USER`, `SET PASSWORD [FOR acct]`, `GRANT`, `REVOKE` (also `REVOKE ALL PRIVILEGES, GRANT OPTION FROM acct`), `SHOW GRANTS [FOR acct]`, `FLUSH PRIVILEGES`, and `SHOW TABLES FROM db`. One account per statement. A grant or revoke applies from the affected connection's next statement, without reconnecting.

| Privilege | Levels | Allows |
|---|---|---|
| `SELECT` | global, database, table | reading rows; `DESCRIBE` and `SHOW INDEX` need any privilege on the table |
| `INSERT`, `UPDATE`, `DELETE` | global, database, table | the statement of that name |
| `CREATE` | global, database, table | `CREATE TABLE`, `CREATE DATABASE` |
| `DROP` | global, database, table | `DROP TABLE`, `DROP DATABASE` |
| `ALTER` | global, database, table | `ALTER TABLE`, `RENAME TABLE` (which also needs `DROP` on the old name and `CREATE` and `INSERT` on the new one; `DROP` alone does not allow it), `RENAME DATABASE` (with `DROP` on the old name and `CREATE` on the new) |
| `INDEX` | global, database, table | `CREATE INDEX`, `DROP INDEX`, and adding or dropping an index with `ALTER TABLE` |
| `REFERENCES` | global, database, table | creating a foreign key that points at the table |
| `CREATE USER` | global | `CREATE`, `DROP`, `RENAME USER`, `ALTER USER`, `SET PASSWORD FOR` another account |
| `RELOAD` | global | `FLUSH PRIVILEGES` |
| `SUPER` | global | `SET GLOBAL ...` |
| `GRANT OPTION` | global, database, table | granting and revoking the privileges one holds at that level |

`ALL [PRIVILEGES]` is every privilege of the level except `GRANT OPTION`; `USAGE` is none. A privilege at a level covers everything beneath it.

What a statement needs: `SELECT` on every table it reads (every table in `FROM` and `JOIN`); `INSERT`, `UPDATE`, `DELETE` on the target, with `SELECT` as well when the statement reads column values; `ANALYZE TABLE` needs `SELECT` and `INSERT`. `USE db` and a login naming a database need some privilege on it (ERROR 1044 without); `SHOW DATABASES` and `SHOW TABLES` list only what the account holds a privilege on. `SELECT` with no table, session settings, transactions and `SHOW GRANTS` for oneself need nothing. Refusals use MySQL's codes: 1142 for a table, 1044 for a database, 1227 for a global privilege. An account that logs in to a server whose starting database (`--serve FILE`) it has no privilege on starts with no database selected.

Not supported: host patterns (`'ana'@'10.0.0.%'`), column privileges, roles, password expiry and `caching_sha2_password` accounts, and lists of accounts in one statement.

## Watching locks and deadlocks

Start the server as above and open two `mysql.exe` windows on it. Shorten the lock wait in both, so a forgotten wait ends in 10 seconds instead of 50 (`innodb_lock_wait_timeout` is per session):

```
-- window 1
mysql> USE demo;
mysql> CREATE TABLE acct (id INT PRIMARY KEY, balance INT);
mysql> INSERT INTO acct VALUES (1, 100), (2, 100);
mysql> SET innodb_lock_wait_timeout = 10;

-- window 2
mysql> USE demo;
mysql> SET innodb_lock_wait_timeout = 10;
```

**A locking read blocks a writer.** Window 1 locks row 1 with `FOR UPDATE`; window 2's `UPDATE` of the same row waits until window 1 commits. A plain `SELECT` in window 2 would not wait: it reads the last committed version.

```
-- window 1
mysql> BEGIN;
mysql> SELECT * FROM acct WHERE id = 1 FOR UPDATE;
+----+---------+
| id | balance |
+----+---------+
|  1 |     100 |
+----+---------+

-- window 2: hangs here...
mysql> UPDATE acct SET balance = balance + 5 WHERE id = 1;

-- window 1
mysql> COMMIT;

-- window 2: ...and returns once window 1 commits
Query OK, 1 row affected (4.12 sec)
```

Had window 1 not committed within 10 seconds, window 2 would have got `ERROR 1205 (HY000): Lock wait timeout exceeded; try restarting transaction`, with its transaction still open.

**A deadlock.** Each window updates one row, then the other's. Window 1's second update waits for window 2; window 2's second update would wait for window 1, closing a cycle, so it fails at once and its whole transaction is rolled back. That lets window 1's update through. (The victim is the transaction that has done the least work, here a tie, which goes against the one whose request closed the cycle.)

```
-- window 1
mysql> BEGIN;
mysql> UPDATE acct SET balance = balance - 10 WHERE id = 1;

-- window 2
mysql> BEGIN;
mysql> UPDATE acct SET balance = balance - 20 WHERE id = 2;

-- window 1: hangs here...
mysql> UPDATE acct SET balance = balance + 10 WHERE id = 2;

-- window 2
mysql> UPDATE acct SET balance = balance + 20 WHERE id = 1;
ERROR 1213 (40001): Deadlock found when trying to get lock; try restarting transaction

-- window 1: ...and returns
Query OK, 1 row affected (2.87 sec)
mysql> COMMIT;
```

Window 2 is no longer in a transaction: its first update is gone too, and the application should retry the whole transaction. The same happens to a second session inserting a key that a first session has inserted but not committed: it waits, then gets `ERROR 1062` if the first commits, or inserts if the first rolls back.
