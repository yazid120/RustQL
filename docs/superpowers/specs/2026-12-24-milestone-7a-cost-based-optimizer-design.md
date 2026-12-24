# Milestone 7a — Cost-Based Optimizer (InnoDB/MySQL style)

Branch `milestone-7a-optimizer`, cut from `origin/milestone-1-storage` at `68959e5` (5c merged as PR #10).

## Intent

RustQL is a learning/portfolio DBMS that hand-writes every InnoDB-style layer. The roadmap's
milestone 7 ("advanced / beyond MySQL") holds three milestone-sized projects; the user split it
and chose the **cost-based optimizer first, with its benchmark** (7a). Column-batch (vectorized)
execution is a later milestone (7b). The point is to learn how a real optimizer works and to
show, with numbers, that it picks better plans than today's rules, and how RustQL compares with
SQLite and MySQL on the same queries.

The user chose **approach A, the MySQL/InnoDB way** (below).

## Today

- Access paths are fixed rules with no row counts (`choose_access`, `crates/engine/src/query/access.rs`):
  full primary-key equality, then full unique-index equality, then the longest equality prefix
  (ties: usable range on the next column, then primary, unique, creation order), else a table scan.
- Joins run in `FROM` order (`plan_from`, `crates/engine/src/query/plan.rs`). Per join, the method
  is a rule: index nested-loop (INLJ) when the right table has an index on the join key of the
  same type family, else hash join on equality, else nested loop.
- `EXPLAIN` prints a MySQL `FORMAT=TREE`-style text tree with no estimates
  (`crates/engine/src/query/explain.rs`).
- The catalog is one B+tree keyed by the lowercased table name (`crates/engine/src/catalog.rs`).
- `rustql-bench` (`crates/bench`) measures write and point-select throughput only.
- Data format is v4 (`crates/storage/src/disk.rs`).

## Goals

1. **Persistent statistics, InnoDB-style.**
   - Per table: estimated row count, clustered-index leaf page count.
   - Per index: `n_diff` for each key prefix (distinct values of the first 1..k columns), leaf pages.
   - Gathered by sampling leaf pages: `ANALYZE TABLE t [, t2 ...]` samples 20 leaf pages per index
     (InnoDB's `innodb_stats_persistent_sample_pages` default), or reads every leaf when the index
     has 20 or fewer. Result set shaped like MySQL's (`Table | Op | Msg_type | Msg_text`, `status OK`).
   - Saved durably and survive restart; not part of user transactions (never rolled back, as in InnoDB).
   - Auto-recalculation: an in-memory per-table change counter (rows inserted/updated/deleted);
     when it passes 10% of the estimated rows (plus a minimum), the table is re-analyzed in the
     background, as InnoDB's `innodb_stats_auto_recalc` does. Counters reset on restart.
   - `DROP TABLE` removes the table's statistics; `CREATE INDEX`/`DROP INDEX` refresh them.
2. **Histograms on demand, MySQL 8-style.**
   - `ANALYZE TABLE t UPDATE HISTOGRAM ON c1[, c2...] [WITH n BUCKETS]` (default 100, max 1024) and
     `ANALYZE TABLE t DROP HISTOGRAM ON c1[, ...]`.
   - Singleton histogram when distinct values fit in the buckets, else equi-height; records the
     NULL fraction. Built from a full scan. Not auto-refreshed (MySQL parity).
   - Used for the selectivity of predicates on columns that no index can estimate.
3. **Cost model.**
   - Row estimates: unique full-key equality = 1 row; equality on an index prefix = rows / n_diff;
     ranges on indexed columns estimated by **index dives** (descend the tree to both bounds and
     estimate the rows between, InnoDB's `records_in_range`). Every candidate range gets its dives,
     as in MySQL; `eq_range_index_dive_limit` only matters for multi-range `IN`/`OR` access, which is
     a non-goal, so there is no dive budget.
   - Unestimable predicates use histograms if present, else MySQL's fixed guesses
     (equality 10%, range 1/3, `BETWEEN` 1/9; the rest of the table is the builder's, following
     MySQL's `COND_FILTER_*` values).
   - Cost = pages read × io cost + rows evaluated × row cost, plus a clustered lookup per row for
     non-covering secondary access. Constants are MySQL 8.0's defaults
     (`io_block_read_cost` 1.0, `memory_block_read_cost` 0.25, `row_evaluate_cost` 0.1,
     `key_compare_cost` 0.05), held in one place.
   - Access path per table chosen by lowest cost among table scan, primary/secondary range scan,
     equality lookup. Applies wherever `choose_access` is used today (SELECT, and UPDATE/DELETE
     row finding). For UPDATE/DELETE and locking reads this can change which records get locked
     (a scan locks every record it visits): accepted, as in MySQL, with no lock-footprint penalty.
4. **Join ordering.**
   - Left-deep orders: exhaustive search (with pruning on cost so far) for up to 7 tables in a join
     block, greedy beyond that.
   - Only inner joins (explicit `JOIN`/`INNER JOIN` and comma joins) are reordered. Each `LEFT JOIN`
     is a barrier: the tables before it are reordered among themselves, the `LEFT JOIN` then applies
     to that whole result as written, and the inner joins after it are reordered among themselves
     on top. (So `A LEFT JOIN B ON .. JOIN C ON C.x = B.y` never moves C ahead of B.) MySQL-style
     join nests that reorder across outer joins are a follow-up.
   - Join method per step chosen by cost: INLJ, hash join (build side = smaller estimate), or nested
     loop for non-equality conditions. The existing type-family rule still gates INLJ and hash keys.
5. **`EXPLAIN` estimates.** Every tree line gains MySQL's `(cost=X rows=Y)` suffix, e.g.
   `-> Table scan on o  (cost=102.5 rows=1000)`.
6. **`EXPLAIN ANALYZE`** (MySQL 8.0.18-style): runs the query and adds
   `(actual time=first..last rows=R loops=L)` per line, so estimates can be checked against reality.
7. **Comparison benchmark.**
   - A deterministic data generator (fixed seed) and a fixed set of analytic queries, each built to
     exercise one optimizer decision: a join written in a bad order; a low-selectivity secondary
     index the rules would use where a scan is cheaper; a range whose index dive decides
     scan-vs-range; a 3-4 table star join; GROUP BY over a join; a histogram on an unindexed column
     changing join order.
   - Run against: RustQL at the baseline commit `68959e5` (rules), RustQL 7a (costs), SQLite, MySQL
     8.0.30 (Laragon). Same data, same queries.
   - Each engine gets its best statistics after loading: `ANALYZE TABLE` on RustQL 7a and MySQL with
     the same histograms on both, `ANALYZE` on SQLite (its own stats; it has no MySQL-style
     histograms, which the write-up notes). The baseline has no statistics to gather.
   - Every engine's result per query must match (row count + order-independent checksum) before its
     time is reported.
   - Output: Markdown tables of per-query times (median of repeats) and the plan each RustQL version
     chose next to MySQL's `EXPLAIN FORMAT=TREE`, written to `docs/benchmarks/7a-*.md` and
     summarized in the README. No speedup threshold; MySQL will likely still win on raw speed and
     the write-up says so plainly.

## Non-goals

- Bushy join trees; subquery decorrelation or semi-join rewrites (each subquery is planned on its
  own with the same optimizer); covering-index scans; using index order to skip a sort;
  `optimizer_switch`/hints; cost-constant tables (`mysql.server_cost`); `SHOW INDEX` cardinality.
- Vectorized execution (7b). Window functions, CTEs, JSON.

## Anti-goals

- **A plan change must never change a query's result.** Same rows for every chosen plan; `SELECT *`
  keeps `FROM` column order whatever the join order; only the order of rows a query did not
  `ORDER BY` may change.
- Statistics work must not block DML or take the schema lock exclusively; a failed or interrupted
  `ANALYZE` must not corrupt anything (stats are advisory; missing or unreadable stats fall back to
  defaults, never an error to the query).
- Non-deterministic plans in tests: sampling is deterministic (seeded per table/index) so `EXPLAIN`
  output in tests is stable.
- External crates (std only, zero dependencies, as every milestone so far).

## Constraints

- Std only, no crates. Tests run under WSL (Windows Smart App Control blocks cargo-built exes).
- Concurrency rules from 5c hold: latch order (`crates/storage/src/latch.rs` levels), bounded joins
  in tests (`test_util::join_within`), no wall-clock speed assertions in tests.
- Behaviour on tables with no statistics (never analyzed, new, tiny): the planner uses fixed
  default estimates (not live tree reads) chosen so today's rule-based plans come out, and ties
  break toward `FROM` order and today's index rank. After a bulk load, auto-recalc (or `ANALYZE`)
  supplies real statistics. This keeps existing plan-shape tests meaningful;
  tests whose plans change get updated only where the new plan is cheaper under the model, and slt
  queries that relied on unordered row order get `rowsort`.

## Approaches considered

- **A. MySQL/InnoDB way (chosen).** Sampled persistent stats, on-demand histograms, index dives,
  MySQL cost constants, exhaustive-then-greedy left-deep join search, `(cost rows)` in `EXPLAIN`.
  Matches the InnoDB-style design since M1 and makes plans comparable with MySQL's. Less general:
  no bushy plans.
- B. Textbook System R / PostgreSQL. Full-scan exact stats, histograms on every column, DP over all
  subsets incl. bushy plans, tunable page costs. Classic, finds plans A can't; drifts from
  InnoDB-style, `ANALYZE` scans everything.
- C. Cascades framework (memo + transformation rules). Most powerful; roughly double the work and a
  rewrite of a working planner, the big-bang the roadmap rules out.

## My calls (correctable)

- **Where stats live:** a separate statistics B+tree, its meta page id stored in a reserved catalog
  record (a key that cannot be a table name, skipped by table listing). Pre-7a binaries would read
  that record as a corrupt table definition, so the format honestly becomes **v5**, with a one-way
  upgrade: 7a opens v4 files and rewrites the header version to v5 at open (nothing else changes);
  older binaries then refuse the file with the ordinary version error instead of a corruption
  error. `demo.db` does not need recreating; it just cannot go back to an older binary.
- **Background recalculation:** one background statistics thread per `Database`, woken by the change
  counters, stopped on close. On by default (InnoDB parity) behind a `StorageOptions`-style switch;
  the test helpers open databases with it **off**, so a test's plan can only change through an
  explicit `ANALYZE TABLE`. Tests of auto-recalc itself turn it on and wait for it with bounded
  waits. The benchmark uses explicit `ANALYZE`.
- **Benchmark harness:** `rustql-bench` gains a compare mode with a small MySQL text-protocol client
  (handshake with `mysql_native_password`, `COM_QUERY`, text result sets), so the RustQL server
  (`crates/server`) at both commits and MySQL are timed the same way, over TCP. SQLite runs through
  a Python stdlib (`sqlite3`) script reading the same generated SQL and query files. The MySQL
  account for the benchmark uses `mysql_native_password` (one-time setup, documented). Everything
  runs from WSL; MySQL is the Laragon one on Windows, reached via the Windows host address (a few
  tenths of a millisecond per query, negligible for analytic queries, disclosed in the write-up).
- **Data sizes** are fixed by the builder so the slowest RustQL query takes seconds, not minutes,
  in a release build.
- `EXPLAIN` keeps its single `EXPLAIN` column; estimates go in the text, as MySQL's tree format does.

## Left to the builder

- Exact statistics record encoding, the auto-recalc minimum, the seeding scheme, the fixed
  selectivity table, the pruning rule in join search, how the executor counts for `EXPLAIN ANALYZE`,
  the generated schema and query texts, and repeat counts.
