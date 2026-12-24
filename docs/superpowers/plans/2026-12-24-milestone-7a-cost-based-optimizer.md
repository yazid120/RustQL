# Milestone 7a — Cost-Based Optimizer Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Replace RustQL's rule-based access-path and join choices with an InnoDB/MySQL-style cost-based optimizer fed by sampled persistent statistics and histograms, and show the effect with a benchmark against the rule-based baseline, SQLite and MySQL.

**Architecture:** Storage gains leaf sampling and index dives (`btree/stats.rs`). The engine gains a statistics module (`stats/`: compute, a redo-only statistics B+tree found through a reserved catalog record, histograms, a background recalculation thread) and a cost module (`query/cost.rs`) that estimates any `Plan` as a pure function of plan + statistics. The planner asks the cost module to choose access paths, join methods and join order (`query/join_order.rs`) whenever a table has statistics, and keeps today's rules when none do. `EXPLAIN` prints the estimates; `EXPLAIN ANALYZE` adds measured counts. `rustql-bench compare` drives the benchmark over the MySQL wire protocol.

**Tech Stack:** Rust 2024, std only (zero external crates). Python 3 stdlib (`sqlite3`) for the SQLite side of the benchmark only.

**Spec:** `docs/superpowers/specs/2026-12-24-milestone-7a-cost-based-optimizer-design.md`

## Global Constraints

- Std only, zero external crates in every crate. The only non-Rust code is `crates/bench/compare_sqlite.py` (Python stdlib).
- Tests run in WSL (Windows Smart App Control blocks cargo-built exes):
  `wsl.exe -e bash -lc 'export PATH=$HOME/.cargo/bin:$PATH; cd /mnt/c/laragon/www/RustQL && cargo test --target-dir /tmp/rustql-target <args>'`.
  Each task ends green on `cargo test --workspace` and `cargo clippy --workspace --all-targets -- -D warnings` (same prefix and target dir).
- 5c concurrency rules hold: the latch-order levels in `crates/storage/src/latch.rs`; test thread joins bounded (`test_util::join_within` in storage, `join_in_time`/`wait_for` in engine); no wall-clock speed assertions in tests.
- **A plan change never changes a query's result.** Same rows for every plan; `SELECT *` keeps `FROM` column order whatever the join order; only the row order of queries without `ORDER BY` may change (slt queries relying on it get `rowsort`).
- Statistics are advisory: missing or unreadable statistics fall back to the no-statistics path, never an error to a query. Statistics writes are redo-only (txn `None`), never rolled back, never take the schema lock exclusively.
- Sampling is deterministic: 20 leaf pages per index (`innodb_stats_persistent_sample_pages`), every leaf when the index has 20 or fewer, leaf choice seeded by `fnv1a64("<table>.<index>")` (index `PRIMARY` for the clustered tree).
- Auto-recalc threshold: rows changed since the last analyze > `max(1000, estimated_rows / 10)`.
- Histograms: `WITH n BUCKETS` default 100, max 1024; string values truncated to 42 characters (MySQL); singleton when distinct values ≤ buckets, else equi-height; built from a full scan.
- Cost constants (MySQL 8.0 defaults), in one place (`query/cost.rs`): `IO_BLOCK_READ_COST = 1.0`, `MEMORY_BLOCK_READ_COST = 0.25`, `ROW_EVALUATE_COST = 0.1`, `KEY_COMPARE_COST = 0.05`.
- Default selectivities (MySQL `COND_FILTER_*`): `=` 0.1; `<>` 0.9; `<`,`<=`,`>`,`>=` 1/3; `BETWEEN` 1/9; `LIKE` 1/9; `IS NULL` 0.1; `IS NOT NULL` 0.9; `IN (n values)` min(n × 0.1, 0.5); `NOT x` = 1 − sel(x); `AND` = product; `OR` = a + b − ab; anything else 1.0.
- Join search: left-deep; exhaustive with branch-and-bound pruning for ≤ 7 tables per segment, greedy beyond; each `LEFT JOIN` is a barrier; ties keep `FROM` order.
- Data format v5; v4 files open and are upgraded to v5 in place at open; v1–v3 still refused.
- MySQL-compatible texts: `ANALYZE TABLE` result columns `Table | Op | Msg_type | Msg_text`; `EXPLAIN` line suffix `  (cost=X rows=Y)`; `EXPLAIN ANALYZE` suffix ` (actual time=A..B rows=R loops=L)`.
- Commits end with `Co-Authored-By: Claude Opus 5.5 <noreply@anthropic.com>`. Never touch the untracked `demo.db`, `demo.db.wal`, `test.sql`.

## Review Focus

1. Join reordering with `SELECT *` and with no `ORDER BY`: same rows and same column order as the unanalyzed plan → Task 8 `reorder_keeps_results_and_columns`.
2. Stale statistics after a table is emptied (rows 0, n_diff 0, histogram of a now-empty table): no division by zero, no NaN cost, correct results → Task 6 `zero_row_stats_estimate_finite`, Task 7 `stale_empty_stats_still_correct`.
3. `DROP TABLE` racing a pending background recalculation of the same table: no error surfaces anywhere, statistics end up gone → Task 5 `drop_while_recalc_pending`.
4. Crash in the middle of `ANALYZE TABLE`: reopen succeeds, statistics are the old or the new ones, queries work → Task 3 `crash_during_analyze`.
5. Histograms on degenerate columns (all NULL, single value, empty table, strings over 42 characters) → Task 4 `histogram_degenerate_columns`.

---

### Task 1: Storage — format v5, leaf sampling, index dives

**Files:**
- Modify: `crates/storage/src/disk.rs` (version 5, accept 4, upgrade)
- Modify: `crates/storage/src/buffer.rs` (upgrade at open, after recovery)
- Create: `crates/storage/src/btree/stats.rs` (`impl BTree` for sampling and dives; `mod stats;` in `btree/mod.rs`)
- Modify: `crates/storage/src/lib.rs` (export `LeafSample`)

**Interfaces:**
- Produces:
  ```rust
  pub struct LeafSample {
      pub leaf_pages: u64,           // exact leaf count (from the level above the leaves; no leaf reads)
      pub height: usize,             // levels including the leaf level
      pub leaves: Vec<Vec<Vec<u8>>>, // keys of live records of each sampled leaf, key order; leaves in tree order
      pub all_leaves: bool,          // true when every leaf was read
  }
  impl BTree {
      pub fn sample_leaves(&self, max_pages: usize, seed: u64) -> Result<LeafSample>;
      pub fn estimate_range(&self, start: Bound<&[u8]>, end: Bound<&[u8]>) -> Result<u64>;
  }
  ```
- "Live" uses the liveness test `latest_range` applies (newest version not a delete mark); for trees without delete marks every record is live. Both functions run under the tree S latch with latch coupling, like `seek_leaf`/`next_leaf`.

- [ ] **Step 1: Write failing tests** in `btree/stats.rs` `#[cfg(test)]` (and `disk.rs`/`buffer.rs` for the format):
  - `sample_small_tree_reads_every_leaf`: 50 keys, `sample_leaves(20, 1)` → `all_leaves == true`, flattened keys == all 50 keys in order.
  - `sample_is_deterministic`: tree with > 200 leaves; two calls with seed 7 return equal samples; `leaves.len() == 20`; seed 8 differs in at least one chosen leaf; `leaf_pages` equals the count of leaves reached by `iter` page-walking (use `page_set`/`walk` aid).
  - `sample_skips_delete_marked`: versioned tree, delete-mark half the keys through `delete_mark` → sampled keys exclude them.
  - `estimate_range_same_leaf_exact`: range inside one leaf → exact count.
  - `estimate_range_within_factor_two`: 10 000 sequential keys; for ranges of 100, 1 000 and 5 000 keys, `0.5 * true <= est <= 2.0 * true`; `(Unbounded, Unbounded)` within factor 2 of 10 000; an empty range (start > end) → 0.
  - `v4_file_upgraded_to_v5`: create a database, close, patch the header version bytes to 4, reopen → opens, header version reads 5 after reopen (and after a second reopen); a file patched to 3 is refused with the existing version error.
- [ ] **Step 2: Run them, confirm they fail** (`cargo test -p rustql-storage stats` and the format test names).
- [ ] **Step 3: Implement.**
  - Leaf list: walk internal levels from the root down to level 1 collecting child page ids in order → exact `leaf_pages` and the ordered leaf id list without reading leaves.
  - Leaf choice: xorshift64* seeded with `seed` (0 replaced by a fixed non-zero constant) picks `max_pages` distinct ordinals out of `leaf_pages`, read in ascending order.
  - `estimate_range`: descend once per bound recording `(page, slot, len)` per level. Same leaf → count the slots in range. Otherwise find the deepest level where both paths share a page; estimate = (right slot − left slot) × the product of average entries per page of the levels below (averages taken from the pages on the two paths), clamped to ≥ 0.
  - Format: `FORMAT_VERSION = 5`; `DiskManager` accepts 4 or 5; when the file was v4, `BufferPool::open*` writes version 5 to the header through the same mtr path `set_root_pointer` uses and checkpoints, after recovery and before returning.
- [ ] **Step 4: Run tests, confirm pass;** full workspace suite + clippy green.
- [ ] **Step 5: Commit** `feat(storage): leaf sampling, index dives, format v5 with v4 upgrade`.

### Task 2: SQL — `ANALYZE TABLE` forms and `EXPLAIN ANALYZE`

**Files:**
- Modify: `crates/sql/src/ast.rs`, `crates/sql/src/parser.rs`, `crates/sql/src/display.rs`, `crates/sql/src/lexer.rs` (only if keywords need tokens)
- Modify: every engine match on `Statement::Explain` (compile fix only: plain `EXPLAIN` behaves as before; `analyze: true` returns ERROR 1235 "This version of RustQL doesn't yet support 'EXPLAIN ANALYZE'" until Task 9; `Statement::Analyze` returns 1235 until Task 3)

**Interfaces:**
- Produces:
  ```rust
  pub enum Statement { /* ... */ Explain { analyze: bool, select: Select }, Analyze(Analyze), /* ... */ }
  pub struct Analyze { pub tables: Vec<String>, pub histogram: Option<HistogramOp> }
  pub enum HistogramOp { Update { columns: Vec<String>, buckets: Option<u64> }, Drop { columns: Vec<String> } }
  ```
  Histogram forms take exactly one table (MySQL); `ANALYZE TABLE a, b UPDATE HISTOGRAM ...` is a parse error (1064). `ANALYZE NO_WRITE_TO_BINLOG|LOCAL TABLE` parse and are ignored.

- [ ] **Step 1: Failing parser tests** `analyze_forms`: `ANALYZE TABLE t` → tables `["t"]`, histogram `None`; `ANALYZE TABLE a, b`; `ANALYZE LOCAL TABLE t`; `ANALYZE TABLE t UPDATE HISTOGRAM ON c1, c2 WITH 16 BUCKETS` → `Update { columns: ["c1","c2"], buckets: Some(16) }`; `... UPDATE HISTOGRAM ON c` → `buckets: None`; `ANALYZE TABLE t DROP HISTOGRAM ON c`; `ANALYZE TABLE a, b DROP HISTOGRAM ON c` → error; `EXPLAIN ANALYZE SELECT 1` → `Explain { analyze: true, .. }`; `EXPLAIN SELECT 1` → `analyze: false`; display round-trips each form.
- [ ] **Step 2: Run, confirm fail.**
- [ ] **Step 3: Implement** parsing (keywords `ANALYZE`, `HISTOGRAM`, `BUCKETS` recognised contextually, as other non-reserved words are) and the engine compile fixes.
- [ ] **Step 4: Run, confirm pass;** workspace + clippy green.
- [ ] **Step 5: Commit** `feat(sql): ANALYZE TABLE and EXPLAIN ANALYZE syntax`.

### Task 3: Persistent statistics and `ANALYZE TABLE`

**Files:**
- Create: `crates/engine/src/stats/mod.rs` (types, compute), `crates/engine/src/stats/store.rs` (statistics tree + encoding)
- Modify: `crates/engine/src/encoding.rs` (`key_column_ends`), `crates/engine/src/catalog.rs` (reserved record skipped by `tables`/`list`), `crates/engine/src/database.rs` (create/open store, cache), `crates/engine/src/ddl.rs` (DROP removes stats; ANALYZE statement), `crates/engine/src/session.rs` (dispatch)

**Interfaces:**
- Consumes: `BTree::sample_leaves`, `LeafSample` (Task 1); `Statement::Analyze` (Task 2).
- Produces:
  ```rust
  // encoding.rs: byte offset just past each column of an `encode_key` key.
  pub fn key_column_ends(key: &[u8]) -> Result<Vec<usize>>;

  // stats/mod.rs
  pub(crate) const SAMPLE_PAGES: usize = 20;
  #[derive(Debug, Clone, PartialEq)]
  pub(crate) struct IndexStats { pub name: String, pub leaf_pages: u64, pub height: usize, pub n_diff: Vec<u64> }
  #[derive(Debug, Clone, PartialEq)]
  pub(crate) struct TableStats { pub rows: u64, pub indexes: Vec<IndexStats> } // Task 4 adds `histograms`
  impl TableStats { pub fn index(&self, name: &str) -> Option<&IndexStats>; }
  pub(crate) fn analyze(db: &Shared, def: &TableDef) -> Result<TableStats>; // histograms carried over by the caller
  pub(crate) fn seed(table: &str, index: &str) -> u64; // fnv1a64("<table>.<index>")

  // stats/store.rs
  pub(crate) struct StatsStore { /* BTree */ }
  impl StatsStore {
      pub fn create(pool: Arc<BufferPool>) -> Result<StatsStore>;
      pub fn open(pool: Arc<BufferPool>, meta: PageId) -> Result<StatsStore>;
      pub fn meta_page(&self) -> PageId;
      pub fn get(&self, table: &str) -> Result<Option<TableStats>>;
      pub fn put(&self, table: &str, stats: &TableStats) -> Result<()>;
      pub fn remove(&self, table: &str) -> Result<()>;
  }
  // database.rs (Shared)
  pub(crate) fn table_stats(&self, name: &str) -> Option<Arc<TableStats>>; // cached; any read error → None
  pub(crate) fn save_stats(&self, name: &str, stats: TableStats) -> Result<()>; // store + cache
  pub(crate) fn forget_stats(&self, name: &str);                                // store + cache, errors ignored
  ```
- `IndexStats.name` is `"PRIMARY"` for the clustered tree (also for hidden-row-id tables, with `n_diff = [rows]`). `n_diff[k-1]` counts distinct values of the first `k` index columns (secondary: index columns only, not the appended clustered key).
- Estimates: `rows = round(avg live records per sampled clustered leaf × leaf_pages)` (exact count when `all_leaves`). Per prefix `k`: exact distinct count over the whole ordered key sequence when `all_leaves`; else `d_k` per sampled leaf = 1 + number of positions whose `k`-prefix differs from the previous key in that leaf, and `n_diff_k = round(Σ d_k / sampled × leaf_pages)`, clamped to `[min(1, rows), rows]`.
- Statistics tree: created at database open when the reserved catalog record is absent (redo-only mtrs then a checkpoint, as the catalog itself is created in `with_pool`), its meta page id stored in the catalog under the key `b"\0stats"`. Confirm identifiers cannot contain NUL (MySQL refuses U+0000 in identifiers); if the lexer allows it, make it refuse with ERROR 1064 and test that. Records are split into chunks under the B+tree entry limit (`MAX_ENTRY` 4000 + header); encoding is the builder's, versioned with a leading format byte.
- `ANALYZE TABLE t[, ...]`: implicit commit like other DDL here; takes the schema lock shared; per table one result row `("<db>.<t>", "analyze", "status", "OK")`; a missing table gives two rows `("<db>.<t>", "analyze", "Error", "Table '<db>.<t>' doesn't exist")` and `("<db>.<t>", "analyze", "status", "Operation failed")`. `<db>` is the database name (`Shared::name`).
- `DROP TABLE` forgets the table's statistics where its pages are freed after commit.

- [ ] **Step 1: Failing tests:**
  - `encoding::key_column_ends_roundtrip`: for keys of `[Int, Text("a\0b"), Null, Double, Date]` the offsets split the key exactly into the per-column encodings; truncated key → `Err`.
  - `stats::analyze_exact_small_table`: table `t(a INT PRIMARY KEY, b INT, c INT, INDEX ib(b, c))`, 100 rows with `b = a % 10`, `c = a % 3` → `rows == 100`, `PRIMARY.n_diff == [100]`, `ib.n_diff == [10, 30]`.
  - `stats::analyze_sampled_large_table`: 20 000 rows (enough for > 20 leaves) → `rows` within ±25% of 20 000, `ib.n_diff[0] == 10`-ish (within [8, 12]); two analyzes give identical stats (determinism).
  - `analyze_statement_rows`: `ANALYZE TABLE t, missing` returns columns `["Table","Op","Msg_type","Msg_text"]` and the three rows above, in order.
  - `stats_survive_reopen`: analyze, close, reopen → `table_stats("t")` equal; `SHOW TABLES` does not list the reserved record.
  - `drop_table_forgets_stats`: analyze, `DROP TABLE t`, `CREATE TABLE t (...)` again → `table_stats("t") == None`, also after reopen; a rolled-back `DROP` (in a transaction) keeps them.
  - `analyze_in_transaction_commits`: `BEGIN; INSERT ...; ANALYZE TABLE t;` → the insert is committed (visible to another session).
  - `v4_database_gets_stats_tree`: a database whose catalog lacks `\0stats` (create one, delete the record through `Catalog::remove`, reopen) → reopen creates the store; `ANALYZE` works.
  - `crash_during_analyze` (Review Focus 4): `SimDisk`, analyze once, then crash at each injected point during a second `ANALYZE` (use the existing crash-injection pattern in `crash_tests.rs`), `crash_and_reopen` → opens, `table_stats` equals the first or the second result, `SELECT COUNT(*)` correct.
- [ ] **Step 2: Run, confirm fail.**
- [ ] **Step 3: Implement** per the Interfaces block. `analyze` opens each tree with `BTree::open`/`index::open_tree` under the statement's shared schema lock and calls `sample_leaves(SAMPLE_PAGES, seed(..))`.
- [ ] **Step 4: Run, confirm pass;** workspace + clippy green.
- [ ] **Step 5: Commit** `feat(engine): persistent sampled statistics and ANALYZE TABLE`.

### Task 4: Histograms

**Files:**
- Create: `crates/engine/src/stats/histogram.rs`
- Modify: `crates/engine/src/stats/mod.rs` (`TableStats.histograms`), `stats/store.rs` (encode), `ddl.rs` (histogram forms)

**Interfaces:**
- Produces:
  ```rust
  #[derive(Debug, Clone, PartialEq)]
  pub(crate) enum Histogram {
      /// (value, cumulative fraction of non-NULL rows up to and including it), ascending.
      Singleton { values: Vec<(Value, f64)>, null_fraction: f64 },
      /// (lower, upper, cumulative fraction, distinct values in bucket), ascending.
      EquiHeight { buckets: Vec<(Value, Value, f64, u64)>, null_fraction: f64 },
  }
  impl Histogram {
      pub fn build(values: Vec<Value>, buckets: usize) -> Histogram; // values may contain NULL
      pub fn eq_fraction(&self, v: &Value) -> f64;
      pub fn range_fraction(&self, lower: Option<(&Value, bool)>, upper: Option<(&Value, bool)>) -> f64; // bool = inclusive
      pub fn null_fraction(&self) -> f64;
  }
  pub(crate) const DEFAULT_BUCKETS: usize = 100;
  pub(crate) const MAX_BUCKETS: usize = 1024;
  pub(crate) const MAX_STRING_CHARS: usize = 42;
  ```
  Fractions are of all rows (non-NULL fractions scaled by `1 − null_fraction`). Values compared with `keys::sort_cmp`.
- `ANALYZE TABLE t UPDATE HISTOGRAM ON c [WITH n BUCKETS]`: full scan through a fresh consistent read; result row per column `("<db>.<t>", "histogram", "status", "Histogram statistics created for column '<c>'.")`. `DROP HISTOGRAM` → `"Histogram statistics removed for column '<c>'."`. Unknown column → `("<db>.<t>", "histogram", "Error", "The column '<c>' does not exist.")`. Column that is the only column of a UNIQUE index or the single-column primary key → `"The column '<c>' is covered by a single-part unique index."` (Msg_type `Error`). `n` outside 1..=1024 → `("<db>.<t>", "histogram", "Error", "The number of buckets must be between 1 and 1024.")`. Histograms persist with the table's statistics (a table without statistics gets a stats record whose `rows`/`indexes` come from an `analyze` run at the same time). Plain `ANALYZE TABLE` keeps existing histograms.

- [ ] **Step 1: Failing tests:**
  - `singleton_when_few_distinct`: values `1,1,2,3,3,3` with 10 buckets → `Singleton`, `eq_fraction(3) == 0.5`, `eq_fraction(4) == 0.0`, `range_fraction(None, Some((&2, true))) == 0.5`.
  - `equi_height_fractions`: 1..=10 000 with 100 buckets → `EquiHeight` with 100 buckets; `range_fraction(Some((&2500,true)), Some((&5000,true)))` within ±0.02 of 0.25; `eq_fraction(42)` within [0.00005, 0.0005].
  - `histogram_degenerate_columns` (Review Focus 5): all NULL → `null_fraction == 1.0`, eq/range fractions 0.0; single distinct value; empty input → null_fraction 0.0 and all fractions 0.0 (no NaN anywhere: assert `is_finite`); a 100-character string stored truncated to 42 characters.
  - `histogram_statements`: create/drop result rows and the four error rows above, verbatim; histogram survives reopen and survives a later plain `ANALYZE TABLE`.
- [ ] **Step 2: Run, confirm fail.**
- [ ] **Step 3: Implement.**
- [ ] **Step 4: Run, confirm pass;** workspace + clippy green.
- [ ] **Step 5: Commit** `feat(engine): MySQL-style histograms`.

### Task 5: Change counters and background recalculation

**Files:**
- Create: `crates/engine/src/stats/recalc.rs`
- Modify: `crates/engine/src/database.rs` (`Database.shared: Arc<Shared>`, thread start/stop), `crates/engine/src/sysvars.rs` (`innodb_stats_auto_recalc`), `crates/engine/src/dml.rs` (count changed rows), `crates/engine/src/ddl.rs` (CREATE/DROP INDEX refresh), `crates/engine/tests/slt.rs` (open with auto-recalc off)

**Interfaces:**
- Consumes: `analyze`, `Shared::save_stats/forget_stats/table_stats` (Task 3).
- Produces:
  ```rust
  impl Database { pub fn set_stats_auto_recalc(&self, on: bool); }
  // Shared
  pub(crate) fn note_changes(&self, def: &Arc<TableDef>, rows: u64); // after each successful DML statement, rows affected
  ```
- `Database` holds `Arc<Shared>`; sessions keep borrowing `&Shared`. One thread per `Database`, named `rustql-stats`, holding an `Arc<Shared>`; `close` and `Drop` signal it and join it (it finishes the table in progress first). It receives table names over a channel; per name: take the schema lock shared, look the table up again (gone → skip), `analyze`, keep histograms, `save_stats`. Every error is swallowed (statistics are advisory).
- Counter per table name, in memory, reset on restart and after each analyze; when `note_changes` pushes it past `max(1000, rows / 10)` (`rows` from current stats, 0 if none) and auto-recalc is on, the name is queued once (not again until that analyze ran).
- `@@innodb_stats_auto_recalc` / `SET GLOBAL innodb_stats_auto_recalc = ON|OFF|1|0`: global only (`SET SESSION` → ERROR 1229 "Variable 'innodb_stats_auto_recalc' is a GLOBAL variable and should be set with SET GLOBAL"), default ON. Ruling for tests: the engine crate's own unit tests start with it OFF (`cfg(test)` default), the slt harness's open helper calls `set_stats_auto_recalc(false)`; so test plans change only through explicit `ANALYZE TABLE`.
- `CREATE INDEX` / `DROP INDEX`: after commit, if the table already has statistics, re-analyze it synchronously (histograms kept); tables without statistics stay without.

- [ ] **Step 1: Failing tests:**
  - `auto_recalc_after_threshold`: auto-recalc on; insert 1 500 rows into an unanalyzed table → `wait_for` `table_stats("t").rows == 1500`.
  - `no_recalc_below_threshold`: analyze at 5 000 rows, insert 400 more (< max(1000, 500)) → stats unchanged after the thread has drained (expose a test-only `stats_idle()` used with `wait_for`).
  - `auto_recalc_off_by_sysvar`: `SET GLOBAL innodb_stats_auto_recalc = OFF`, insert 2 000 → no stats; `SELECT @@innodb_stats_auto_recalc` → 0/1 as MySQL prints it; `SET SESSION` → 1229 text above.
  - `drop_while_recalc_pending` (Review Focus 3): queue a recalc (hold the schema lock exclusively from a test hook so the thread waits), `DROP TABLE t`, release → no error from any statement, `table_stats("t") == None`, thread still alive (a later table recalc works).
  - `create_index_refreshes_stats`: analyzed table, `CREATE INDEX` → its `IndexStats` present; unanalyzed table + `CREATE INDEX` → still `None`.
  - `close_joins_stats_thread`: `close()` returns with a recalc queued (bounded by `join_in_time`).
- [ ] **Step 2: Run, confirm fail.**
- [ ] **Step 3: Implement.**
- [ ] **Step 4: Run, confirm pass;** workspace + clippy green.
- [ ] **Step 5: Commit** `feat(engine): change counters and background statistics recalculation`.

### Task 6: Cost model and `EXPLAIN` estimates

**Files:**
- Create: `crates/engine/src/query/cost.rs`
- Modify: `crates/engine/src/query/explain.rs`, `crates/engine/src/query/mod.rs`, explain tests and `crates/engine/tests/slt/{explain,index_scans,locking_sql,server_sql}.slt` (expected text gains suffixes)

**Interfaces:**
- Consumes: `Shared::table_stats`, `TableStats`, `Histogram` (Tasks 3–4); `BTree::estimate_range` (Task 1); `index::key_range` for dive bounds.
- Produces:
  ```rust
  pub(crate) const IO_BLOCK_READ_COST: f64 = 1.0;
  pub(crate) const MEMORY_BLOCK_READ_COST: f64 = 0.25;
  pub(crate) const ROW_EVALUATE_COST: f64 = 0.1;
  pub(crate) const KEY_COMPARE_COST: f64 = 0.05;
  #[derive(Debug, Clone, Copy, PartialEq)]
  pub(crate) struct Estimate { pub rows: f64, pub cost: f64 }
  pub(crate) struct Estimator<'a> { /* db, dive cache */ }
  impl<'a> Estimator<'a> {
      pub fn new(db: &'a Shared) -> Estimator<'a>;
      pub fn has_stats(&self, table: &TableDef) -> bool;
      pub fn estimate(&self, plan: &Plan) -> Estimate;
      pub fn selectivity(&self, cond: &Expr, tables: &[(&str, &TableDef)]) -> f64; // tables = (label, def) in scope
  }
  pub(crate) fn explain_lines(plan: &Plan, est: &Estimator) -> Vec<String>; // replaces the one-argument form
  ```
- No-statistics defaults (a table without stats, or an index missing from its stats): rows 1000, leaf pages 10, height 2, `n_diff_k = max(1, rows / 10^k)`, full unique key → 1.
- Formulas (all `f64`, never NaN; rows clamped ≥ 0, divisions guard 0):
  - `TableScan`: rows = table rows; cost = leaf_pages × IO + rows × ROW_EVAL.
  - `IndexScan` single_row: rows 1; cost = height × IO + ROW_EVAL (+ IO for a secondary index's clustered lookup).
  - `IndexScan` range/ref: rows `r` = index dive (`estimate_range` on the scan's byte bounds) when the table has stats, else `rows / n_diff_k` (× 1/3 when a range bound is present); cost = (height + ceil(r / rows_per_leaf)) × IO + r × ROW_EVAL, plus for a secondary index `min(r, 3 × table leaf_pages) × IO` for clustered lookups. `rows_per_leaf = max(1, rows / leaf_pages)`.
  - `Filter`: rows = input rows × selectivity(cond); cost = input cost.
  - `NestedLoopJoin`: cost = left.cost + left.rows × right.cost; rows = left.rows × right.rows × sel(cond).
  - `IndexNestedLoopJoin`: per lookup r = table rows / n_diff_k (k = keys.len()); cost = left.cost + left.rows × ((height + 1) × IO + r × ROW_EVAL + secondary lookup IO × r); rows = left.rows × r × sel(right_filter) × sel(cond).
  - `HashJoin`: cost = left.cost + right.cost + right.rows × MEMORY_BLOCK_READ_COST (build) + left.rows × ROW_EVAL (probe); rows = left.rows × right.rows × Π over keys 1/max(ndv(l), ndv(r)) × sel(residual). Ruling: the spec's "build side = smaller estimate" is realised through this asymmetric cost plus join-order search (the right input is the build side); inputs are never swapped.
  - `ndv(col)`: histogram distinct count, else `n_diff_1` of an index whose first column is `col`, else rows × 0.1 (≥ 1).
  - `Aggregate`: rows = 1 without GROUP BY, else min(input rows, Π ndv(group col)) for plain columns, else input rows × 0.1; cost = input cost + input rows × ROW_EVAL. `Distinct` likewise with its input rows × 0.1. `Sort`: cost += rows × log2(max(rows, 2)) × KEY_COMPARE. `Limit`: rows = min(count, input rows). `Project`: passes. `SingleRow`: rows 1, cost 0.
  - Selectivity: index/histogram knowledge first (histogram `eq_fraction`/`range_fraction`/`null_fraction`; else `1/n_diff_1` of an index led by the column for `col = const`), else the default table in Global Constraints.
- `EXPLAIN` line format: every line produced from a plan node ends with `  (cost=<cost:.2> rows=<rows>)`, `rows` printed `{:.0}` when ≥ 1 else `{:.2}`; the `-> Hash` helper line and `Rows fetched before execution` carry no suffix. Example: `-> Table scan on o  (cost=110.00 rows=1000)`.

- [ ] **Step 1: Failing tests** in `cost.rs`:
  - `table_scan_estimate`: analyzed 100-row table → `rows == 100.0`, `cost == leaf_pages * 1.0 + 10.0`.
  - `unique_lookup_is_one_row`: `WHERE a = 5` on the primary key → rows 1.
  - `dive_beats_ndiff`: 10 000 rows, `WHERE a BETWEEN 1 AND 100` on the primary key → rows within [50, 200].
  - `default_selectivities`: on an unanalyzed table, `selectivity` of `b = 1` 0.1, `b < 1` 1/3, `b BETWEEN 1 AND 2` 1/9, `b IN (1,2,3)` 0.3, `b IN (1..=9)` 0.5, `NOT (b = 1)` 0.9, `b = 1 AND c = 2` 0.01, `b = 1 OR c = 2` 0.19, `b IS NULL` 0.1.
  - `histogram_selectivity`: histogram on `c` → `c = v` uses `eq_fraction`.
  - `zero_row_stats_estimate_finite` (Review Focus 2): analyze, `DELETE FROM t`, analyze → estimates of scan, ref, join, aggregate all finite, rows ≥ 0.
  - `explain_has_estimates`: the explain spec example from `explain.rs` with the new suffix on each node line (values computed from the defaults), and no suffix on `-> Hash`.
- [ ] **Step 2: Run, confirm fail.**
- [ ] **Step 3: Implement;** update every existing `EXPLAIN` expectation (unit tests and slt) to the new suffixed text. No plan choice changes in this task.
- [ ] **Step 4: Run, confirm pass;** workspace + clippy green.
- [ ] **Step 5: Commit** `feat(engine): cost model and EXPLAIN estimates`.

### Task 7: Cost-based access paths

**Files:**
- Modify: `crates/engine/src/query/access.rs` (`choose_access`), `crates/engine/src/query/plan.rs` (thread the `Estimator`), callers in `access.rs` (UPDATE/DELETE row finding)

**Interfaces:**
- Consumes: `Estimator` (Task 6).
- Produces: `pub(crate) fn choose_access(est: &Estimator, t: &BoundTable, conds: Vec<Expr>) -> (Plan, Vec<Expr>)`; `pub(crate) fn plan_from(est: &Estimator, from: BoundFrom, selection: Option<Expr>) -> Result<Plan>`.
- Table without statistics → today's rules, unchanged. Ruling: this is how the spec's "fixed default estimates chosen so today's rule-based plans come out" is realised (the defaults in Task 6 only feed `EXPLAIN` numbers and tables mixed into an analyzed join); it reproduces today's plans exactly instead of approximately. Table with statistics → candidates: table scan, and per index the plan today's `build` makes for its longest usable equality prefix (+ range on the next column); pick the lowest `Estimator::estimate` of `filtered(candidate, rest)`; a single-row unique lookup still wins outright; ties (within 1e-9 relative) → today's rule order (primary, unique, creation order, scan last).
- UPDATE/DELETE and locking reads use the same choice (spec: a scan may lock more records; accepted).

- [ ] **Step 1: Failing tests:**
  - `low_selectivity_index_loses`: `t(id PK, s INT, INDEX is_(s))`, 20 000 rows, 90% `s = 3`; analyzed → `SELECT * FROM t WHERE s = 3` plans a table scan; `s = 1` (1%) plans the index; unanalyzed → index for both (today's rule).
  - `wide_range_scans`: primary-key range covering 95% of rows → table scan; 1% → range scan.
  - `stale_empty_stats_still_correct` (Review Focus 2): analyze at 1 000 rows, delete all, insert 10 rows without re-analyzing → every query in the test returns the right rows.
  - `update_uses_cost_choice`: analyzed table above, `UPDATE t SET ... WHERE s = 3` updates the right rows (plan observable through a test hook or `EXPLAIN` of the equivalent SELECT).
  - existing `plan.rs`/`access.rs` rule tests stay green unchanged (they use unanalyzed tables).
- [ ] **Step 2: Run, confirm fail.**
- [ ] **Step 3: Implement.**
- [ ] **Step 4: Run, confirm pass;** workspace + clippy green.
- [ ] **Step 5: Commit** `feat(engine): cost-based access path choice`.

### Task 8: Join order and cost-based join methods

**Files:**
- Create: `crates/engine/src/query/join_order.rs`
- Modify: `crates/engine/src/query/plan.rs` (`plan_from` applies the order; `join_plan` chooses by cost)

**Interfaces:**
- Consumes: `Estimator`, `choose_access` (Tasks 6–7).
- Produces: `pub(crate) fn order_tables(est: &Estimator, tables: &[BoundTable], kinds: &[JoinKind], pool: &[Expr]) -> Vec<usize>` — a permutation of `0..tables.len()`; `plan_from` permutes `tables` (and the per-join `ON` lists of inner joins, which are pooled anyway) before its existing conjunct placement.
- Applies only when at least one table of the `FROM` has statistics; else identity (today's order).
- Segments: split at each `LEFT JOIN`; the `LEFT JOIN`'s right table keeps its position; tables of a segment permute only among themselves; earlier segments are a fixed prefix when costing a later one. Per segment of ≤ 7 tables: depth-first over permutations starting from `FROM` order, a prefix is costed by planning the prefix (placement + `join_plan`) and `estimate`, abandoned once its cost ≥ the best complete cost; replace the best only when strictly cheaper. More than 7: greedy, each step appending the table whose prefix plan is cheapest (ties → earliest in `FROM`).
- `join_plan` with statistics in the join: build the INLJ candidate (when today's `join_lookup` + type-family rule allow it) and the hash/nested-loop candidate, pick the lower estimate; without statistics, today's rule.
- Output column order: `SELECT *` and unqualified expansion are bound before planning in `FROM` order, so reordering must not alter `Planned.headers`; verify with the test below.

- [ ] **Step 1: Failing tests:**
  - `bad_from_order_fixed`: `big(id PK, small_id INT)` 20 000 rows, `small(id PK, tag INT)` 100 rows; analyzed; `SELECT COUNT(*) FROM big JOIN small ON big.small_id = small.id WHERE small.tag = 1` → plan drives from `small` (first leaf of the join tree is `small`), joined to `big` by hash or INLJ; unanalyzed → today's plan.
  - `reorder_keeps_results_and_columns` (Review Focus 1): for 4 queries (inner joins of 3 tables, comma joins, `SELECT *`, one with `GROUP BY`), results as sorted row multisets and headers are identical between an analyzed and an unanalyzed copy of the same data.
  - `left_join_is_a_barrier`: `A LEFT JOIN B ON .. JOIN C ON C.x = B.y` with statistics that would favour C first → C stays after B; results equal the unanalyzed plan.
  - `greedy_beyond_seven`: 9-table chain join plans without error and returns the same rows as unanalyzed.
  - `inlj_vs_hash_by_cost`: right table with an index on the join key: a tiny left input picks INLJ, a left input of all rows of a large table picks hash join.
- [ ] **Step 2: Run, confirm fail.**
- [ ] **Step 3: Implement;** add `rowsort` to slt queries without `ORDER BY` only where a plan actually changed.
- [ ] **Step 4: Run, confirm pass;** workspace + clippy green.
- [ ] **Step 5: Commit** `feat(engine): cost-based join order and join methods`.

### Task 9: `EXPLAIN ANALYZE`

**Files:**
- Modify: `crates/engine/src/query/exec.rs` (counting wrapper), `crates/engine/src/query/explain.rs`, `crates/engine/src/session.rs` (dispatch)

**Interfaces:**
- Consumes: `Statement::Explain { analyze: true, .. }` (Task 2), `explain_lines` (Task 6).
- Produces: `pub(crate) fn build_counted<'a>(plan: &Plan, db: &'a Shared, mode: &ReadMode, lock: Option<&'a RowLocking<'a>>, counts: &'a NodeCounts) -> Result<Op<'a>>` where `NodeCounts` holds, per plan node in pre-order, `rows: u64`, `loops: u64`, time to first row and to last row of the last loop. A loop = one (re)start of the node's operator; for a node that is never started, the line prints `(never executed)` (MySQL).
- Runs the query to completion (rows discarded) under the session's normal read rules, then prints each plan line with `explain_lines`' text plus ` (actual time=<first:.3>..<last:.3> rows=<rows per loop, rounded> loops=<loops>)`, times in milliseconds.

- [ ] **Step 1: Failing tests:** `explain_analyze_counts`: 3-row table → `EXPLAIN ANALYZE SELECT * FROM t WHERE a > 1` lines, with times masked by a regex, equal `-> Filter: (t.a > 1)  (cost=.. rows=..) (actual time=T..T rows=2 loops=1)` over `-> Table scan on t ... (actual time=T..T rows=3 loops=1)`; a nested-loop join shows `loops` = left rows on the right input; an INLJ right side with an empty left input prints `(never executed)`; `EXPLAIN ANALYZE` inside a transaction sees that transaction's own rows.
- [ ] **Step 2: Run, confirm fail.**
- [ ] **Step 3: Implement.**
- [ ] **Step 4: Run, confirm pass;** workspace + clippy green.
- [ ] **Step 5: Commit** `feat(engine): EXPLAIN ANALYZE`.

### Task 10: Benchmark harness (`rustql-bench compare`)

**Files:**
- Create: `crates/bench/src/compare/{mod.rs, wire.rs, datagen.rs, queries.rs, report.rs}`, `crates/bench/compare_sqlite.py`
- Modify: `crates/bench/src/main.rs` (subcommand), `crates/bench/Cargo.toml` (depend on `rustql-server` for `packet::PacketIo` and `auth::native_password_response`)

**Interfaces:**
- CLI:
  - `rustql-bench compare emit --scale N --out DIR` writes `schema.sql`, `data.sql` (multi-row `INSERT`s of 500 rows), `analyze-rustql.sql`, `analyze-mysql.sql`, `analyze-sqlite.sql`, `queries.sql` (one query per line preceded by `-- Q<n> <name>`).
  - `rustql-bench compare run --engine NAME --addr HOST:PORT --user U [--password P] --dir DIR [--load] [--analyze FILE] --repeat R --out FILE.tsv`.
  - `rustql-bench compare report FILE.tsv...` prints Markdown tables (median ms per query per engine; the plan each engine chose) and exits non-zero if any engine's row count or checksum differs from the first file's.
  - `python3 crates/bench/compare_sqlite.py DIR --repeat R --out sqlite.tsv` (loads into a fresh temp database, runs `analyze-sqlite.sql`, times the queries).
- TSV line per query: `Q<n>\t<median_ms>\t<rows>\t<checksum>\t<plan>`; `plan` = the engine's plan text with lines joined by ` | ` (RustQL `EXPLAIN`, MySQL `EXPLAIN FORMAT=TREE`, SQLite `EXPLAIN QUERY PLAN`).
- Checksum: wrapping sum over rows of `fnv1a64` of the row's text-protocol rendering (values joined by `\t`, NULL as `\N`), so row order does not matter. Queries select only integers and strings (no AVG, no doubles, no dates in output) so all three engines render identically.
- `wire.rs`: handshake v10, `mysql_native_password` (answering an AuthSwitchRequest for that plugin), `COM_QUERY`, text result sets, OK/ERR packets → `fn connect(addr, user, password) -> io::Result<Client>`, `Client::query(&mut self, sql) -> io::Result<QueryOutcome>` (`Rows { columns, rows: Vec<Vec<Option<String>>> } | Ok { affected } | Err { code, message }`).
- Schema (`datagen.rs`, fixed seed, sizes × `scale`, scale 1 default):
  - `customers(id INT PRIMARY KEY, region INT, segment VARCHAR(10), created DATE, INDEX idx_region(region))` 10 000 rows; region 0..9 uniform; segment in {bronze, silver, gold} (gold 10%); created spread over 2020-01-01..2024-12-31 with the last month holding 2%.
  - `products(id INT PRIMARY KEY, category INT, price INT, INDEX idx_category(category))` 1 000 rows, category 0..49.
  - `orders(id INT PRIMARY KEY, customer_id INT, order_date DATE, status INT, total INT, INDEX idx_customer(customer_id), INDEX idx_status(status), INDEX idx_date(order_date))` 100 000 rows; status 3 for 90%, 0..2 for the rest.
  - `order_items(order_id INT, line INT, product_id INT, qty INT, PRIMARY KEY(order_id, line), INDEX idx_product(product_id))` 300 000 rows.
  - Analyze files: `ANALYZE TABLE` all four, plus `ANALYZE TABLE customers UPDATE HISTOGRAM ON created, segment WITH 100 BUCKETS` (RustQL and MySQL); SQLite `ANALYZE;`.
- Queries (`queries.rs`):
  - Q1 bad-order: `SELECT COUNT(*) FROM order_items oi JOIN orders o ON oi.order_id = o.id JOIN customers c ON o.customer_id = c.id WHERE c.region = 3 AND c.segment = 'gold'`
  - Q2 low-selectivity index: `SELECT COUNT(*), SUM(total) FROM orders WHERE status = 3`
  - Q3 narrow range: `SELECT COUNT(*), SUM(total) FROM orders WHERE order_date BETWEEN '2024-03-01' AND '2024-03-03'`
  - Q4 wide range: `SELECT COUNT(*), SUM(total) FROM orders WHERE order_date >= '2020-02-01'`
  - Q5 star join: `SELECT p.category, COUNT(*) FROM order_items oi JOIN products p ON oi.product_id = p.id JOIN orders o ON oi.order_id = o.id JOIN customers c ON o.customer_id = c.id WHERE p.category = 7 AND c.region = 2 GROUP BY p.category`
  - Q6 group over join: `SELECT c.region, SUM(o.total) FROM customers c JOIN orders o ON o.customer_id = c.id GROUP BY c.region`
  - Q7 histogram-driven: `SELECT COUNT(*) FROM orders o JOIN customers c ON o.customer_id = c.id WHERE c.created >= '2024-12-01'`
- Load: RustQL servers loaded over the wire like MySQL (the baseline binary at `68959e5` runs the same `schema.sql`/`data.sql`; it gets no analyze file).

- [ ] **Step 1: Failing tests:** `datagen_deterministic` (two emits byte-identical; row counts per table match the sizes at scale 1 and 0.1); `checksum_order_independent`; `report_flags_mismatch` (two TSVs differing in one checksum → error naming the query); `wire_client_against_rustql_server` (start the in-process RustQL server the way `crates/server/tests/support` does, connect with `wire::connect`, run DDL, INSERT, SELECT, an ERR case → expected `QueryOutcome`s); `emit_then_run_small_scale` (scale 0.01 emitted and run against an in-process server, all 7 queries return rows, TSV has 7 lines).
- [ ] **Step 2: Run, confirm fail.**
- [ ] **Step 3: Implement;** write the Python script; check it with `python3 crates/bench/compare_sqlite.py` on a scale-0.01 emit in WSL (manual check, recorded in the report).
- [ ] **Step 4: Run, confirm pass;** workspace + clippy green.
- [ ] **Step 5: Commit** `feat(bench): compare mode against baseline, SQLite and MySQL`.

### Task 11: Run the benchmark and document 7a

**Files:**
- Create: `docs/benchmarks/7a-compare.md`
- Modify: `README.md` (7a section: statistics, `ANALYZE TABLE`, histograms, `EXPLAIN` estimates, `EXPLAIN ANALYZE`, `innodb_stats_auto_recalc`, format v5 one-way upgrade, results summary, roadmap line)

- [ ] **Step 1: Build** release binaries in WSL: 7a at HEAD, and the baseline at `68959e5` in a temporary worktree (`git worktree add /tmp/rustql-baseline 68959e5`, removed afterwards).
- [ ] **Step 2: MySQL access:** Laragon MySQL 8.0.30 on Windows, reached from WSL at the Windows host address (`ip route show default` gateway); one-time account `CREATE USER 'bench'@'%' IDENTIFIED WITH mysql_native_password BY '<pw>'; GRANT ALL ON rustql_bench.* TO 'bench'@'%';` and `bind-address` allowing it. If MySQL is not running or not reachable, stop and report BLOCKED with what is missing (starting Laragon is the user's action).
- [ ] **Step 3: Run** `emit --scale 1`, then `run` for: `rustql-baseline` (no analyze), `rustql-7a` (`analyze-rustql.sql`), `mysql` (`analyze-mysql.sql`), and the SQLite script; `--repeat 5`; both RustQL servers run with their default options, recorded in the write-up. Then `report` over the four TSVs; it must exit 0 (all results agree).
- [ ] **Step 4: Write** `docs/benchmarks/7a-compare.md`: machine/OS note, method (wire protocol for RustQL and MySQL, in-process Python for SQLite, WSL→Windows hop for MySQL disclosed), the time table, the plan table (baseline vs 7a vs MySQL per query), per-query notes on which decision the optimizer changed and why, and plainly where MySQL/SQLite remain faster. No speedup threshold; no claims beyond the numbers.
- [ ] **Step 5: Update README;** run the workspace suite + clippy once more; commit `docs: 7a optimizer benchmark and README`.
