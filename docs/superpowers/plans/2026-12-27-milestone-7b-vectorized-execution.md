# Milestone 7b: Vectorized Execution Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Run non-locking `SELECT` plans over column batches (scans, filter, project, hash aggregate, hash-join probe) with results identical to the row executor, behind a session switch, and publish a benchmark against 7a, MySQL and SQLite.

**Architecture:** A new `crates/engine/src/vector/` module holds the batch types, the compiled expressions and the batch operators. `exec::build` decides, per plan subtree, whether it can run as a batch chain (rooted at a scan). If so, it builds batch operators and puts a `BatchesToRows` adapter on top. Every other node stays a row `Operator` exactly as today. Expressions are compiled once to column positions and evaluated over whole columns. A generic per-row path reuses `eval.rs`'s value-level rules, and typed kernels give the speed.

**Tech Stack:** Rust (std only, zero external crates), the existing `rustql-engine`, `rustql-storage` and `rustql-bench` crates.

**Spec:** `docs/superpowers/specs/2026-12-27-milestone-7b-vectorized-execution-design.md`

## Global Constraints

- Rust std only: no new crates. No `unsafe`.
- Every query gives identical rows, row order, error code and message with `rustql_vectorized` ON or OFF, at every batch size. This includes errors on rows the row path never evaluates (none may be raised).
- Locking reads (`FOR UPDATE` / `FOR SHARE`), DML, and plain `EXPLAIN` output are unchanged.
- No on-disk format change (stays v5). 7a's statistics, cost model and plans are untouched.
- Sysvar `rustql_vectorized`: session, `ON`/`OFF`/`1`/`0`/`TRUE`/`FALSE`, default ON. `SET GLOBAL` → ERROR 1227. `@@global.` reads the default.
- Sysvar `rustql_batch_size`: session, integer, default **1024**, range **1..=65536**. A bad value → ERROR 1231 (same as the other integer sysvars). `SET GLOBAL` → 1227.
- EXPLAIN ANALYZE: a node that ran as a batch operator prints ` (actual time=A..B rows=R loops=L batches=B)`. Row nodes print exactly as today. `rows` and `loops` equal the row path's, except below a `Limit`, where a batch node's rows may exceed them by up to one batch.
- Short-circuit rule: `b` in `a AND b` is evaluated only on rows where `a` is not FALSE. In `a OR b`, only where `a` is not TRUE. Every other sub-expression is evaluated exactly when and in the order `eval` evaluates it (IN evaluates every list item before comparing; BETWEEN evaluates expr, low, high).
- Error rule (truncate and defer): an evaluation error at active row `i` (the lowest failing row; on a tie, the left-to-right first sub-expression) makes the operator emit what it would have emitted for rows before `i`, then return the error on the next pull.
- A batch is never empty (`None` ends a stream). Output batches hold at most `batch_size` active rows.
- Test command (cargo-built exes are blocked on Windows; run in WSL):
  `wsl.exe -e bash -lc 'export PATH=$HOME/.cargo/bin:$PATH; cd /mnt/c/laragon/www/RustQL && cargo test --target-dir /tmp/rustql-target -p rustql-engine <filter>'`
  Before each commit: `cargo test --workspace`, `cargo clippy --workspace --all-targets -- -D warnings`, `cargo fmt --check`, all with `--target-dir /tmp/rustql-target` where applicable, all clean.
- Commits end with `Co-Authored-By: Claude Opus 5.5 <noreply@anthropic.com>`. Never touch the untracked `demo.db`, `demo.db.wal` or `test.sql`. Branch `milestone-7b-vectorized`.

## Review Focus

1. Numeric strings in arithmetic and comparisons (`'10' > 9`, `'1e2' + 1`, `'abc' = 0`): the result type depends on the data. The answers must equal the row path's. Pinned in Task 5 and Task 7.
2. Batch boundaries: a table with exactly `batch_size` and `batch_size + 1` rows, and a filter that rejects whole batches. No empty batch, no lost or duplicated row. Pinned in Task 6.
3. MVCC snapshots: a vectorized scan inside a REPEATABLE READ transaction must not see another session's later commit. Pinned in Task 4.
4. Stale secondary-index entries (an indexed column updated, before purge): a vectorized index scan returns each row once, with current values. Pinned in Task 4.
5. Aggregate overflow and DISTINCT: `SUM` overflowing BIGINT gives the same 1690 message, and `COUNT(DISTINCT x)` / `SUM(DISTINCT x)` over NULLs and duplicates give the same values. Pinned in Task 8.

---

### Task 1: Session switch and executor options

**Files:**
- Modify: `crates/engine/src/sysvars.rs` (read_var, set_action, SetAction, SessionCtx, apply loop, tests)
- Modify: `crates/engine/src/session.rs` (SessionState fields)
- Modify: `crates/engine/src/query/exec.rs` (ExecOptions; `build`/`build_counted` signatures)
- Modify: `crates/engine/src/query/mod.rs` (`run_read` passes options), `crates/engine/src/query/explain.rs` (test call site)

**Interfaces:**
- Produces:
  - `pub(crate) struct ExecOptions { pub vectorized: bool, pub batch_size: usize }` in `query/exec.rs`, with `ExecOptions::ROW` (vectorized false, batch_size 1024), and `pub(crate) const DEFAULT_BATCH_SIZE: usize = 1024; pub(crate) const MAX_BATCH_SIZE: usize = 65536;`.
  - `build(plan, db, mode, lock, opts: ExecOptions)` and `build_counted(plan, db, mode, lock, counts, opts: ExecOptions)`. A `lock.is_some()` call forces row operators whatever `opts` says.
  - `SessionState { vectorized: bool, batch_size: usize, .. }`, defaults true / 1024.
  - `Exec::exec_options(&self) -> ExecOptions`, which reads the session state.

- [ ] **Step 1: Write the failing tests** in `sysvars.rs` tests:
  - `vectorized_switch_reads_and_sets`:
    - `SELECT @@rustql_vectorized` gives `Int(1)`; `SET rustql_vectorized = OFF` then reading it gives `Int(0)`.
    - `SET rustql_vectorized = 1` gives `Int(1)`; `SET rustql_vectorized = 'maybe'` fails with code 1231.
    - `SET GLOBAL rustql_vectorized = OFF` fails with 1227; `SELECT @@global.rustql_vectorized` gives `Int(1)`.
  - `batch_size_reads_sets_and_bounds`: the default is `Int(1024)`; `SET rustql_batch_size = 7` gives `Int(7)`; values `0` and `65537` fail with 1231; `65536` and `1` succeed; `SET GLOBAL rustql_batch_size = 2` fails with 1227.
  - `switch_is_per_session`: session A sets OFF and session B (`db.session()`) still reads 1.
- [ ] **Step 2: Run them** with filter `sysvars`. Expected: FAIL (ERROR 1193, unknown variable).
- [ ] **Step 3: Implement.**
  - Add the two variables to `read_var`, `set_action` (new `SetAction::Vectorized(bool)` and `SetAction::BatchSize(usize)`), `SessionCtx` and the apply loop. `bool_value` already parses ON/OFF.
  - Add `ExecOptions`, thread it through `build`/`build_counted`/`build_with`/`build_node` (unused by the operators yet), and pass `self.exec_options()` from `run_read`.
- [ ] **Step 4: Run** the `sysvars` filter, then the whole workspace. Expected: PASS, no behaviour change elsewhere.
- [ ] **Step 5: Commit** `feat(engine): rustql_vectorized and rustql_batch_size session variables`.

### Task 2: Batch types and the batch-to-row adapter

**Files:**
- Create: `crates/engine/src/vector/mod.rs` (module root, re-exports), `crates/engine/src/vector/batch.rs`
- Modify: `crates/engine/src/lib.rs` (`mod vector;`)

**Interfaces:**
- Produces (all `pub(crate)`, in `vector::batch`):
  - `enum ColumnData { Int(Vec<i64>), Double(Vec<f64>), Text(Vec<String>), Date(Vec<i32>), DateTime(Vec<i64>), Values(Vec<Value>) }`.
    - `Values` is the value-holding variant the spec allows for results whose type depends on the data. Generic evaluation produces it, and kernels that don't know it fall back per row.
    - TINYINT/BOOLEAN/INT/BIGINT map to `Int`, VARCHAR/TEXT to `Text`.
  - `struct Column { pub data: ColumnData, pub nulls: Option<Vec<bool>> }` with:
    - `Column::len(&self) -> usize`;
    - `Column::get(&self, i: usize) -> Value` (`Value::Null` when `nulls[i]`);
    - `Column::is_null(&self, i: usize) -> bool`;
    - `Column::from_values(values: Vec<Value>) -> Column`, which picks a typed variant when every non-NULL value has the same variant and `Values` otherwise (all-NULL → `Int` with every row NULL).
  - `struct ColumnBuilder` with:
    - `ColumnBuilder::for_type(ty: &DataType, capacity: usize) -> ColumnBuilder`;
    - `push_null(&mut self)`, `push_int(i64)`, `push_double(f64)`, `push_text(String)`, `push_date(i32)`, `push_datetime(i64)`;
    - `push_value(&mut self, v: &Value)` (a mismatched variant converts the builder to `Values`);
    - `finish(self) -> Column`.
  - `struct Batch { pub columns: Vec<Column>, pub len: usize, pub sel: Option<Vec<u32>> }` with:
    - `Batch::active(&self) -> usize` (`sel.len()` or `len`);
    - `Batch::rows_iter(&self) -> impl Iterator<Item = usize>` (the active positions, ascending);
    - `Batch::row(&self, i: usize) -> Row` (all columns at position `i`);
    - `Batch::compact(self) -> Batch` (drops inactive rows, `sel = None`);
    - `Batch::from_rows(rows: &[Row], width: usize) -> Batch` (via `from_values` per column).
  - `trait BatchOperator { fn next_batch(&mut self) -> Result<Option<Batch>>; }` and `type BOp<'a> = Box<dyn BatchOperator + 'a>;`.
  - `struct BatchesToRows<'a> { .. }` implementing `exec::Operator`, built by `BatchesToRows::new(input: BOp<'a>)`. It pulls the next batch only once the current one is exhausted.

- [ ] **Step 1: Write the failing tests** in `vector/batch.rs`:
  - `builder_round_trips_each_type`: one column per `DataType` with NULLs at positions 0 and 2. `get(i)` equals the pushed value.
  - `mixed_values_fall_back`: `from_values(vec![Int(1), Text("a"), Null])` is `ColumnData::Values` and `get(1) == Text("a")`.
  - `selection_and_compact`: a 5-row batch with `sel = Some(vec![1, 3])` has `active() == 2`; rows_iter gives 1, 3; `compact()` has len 2 and the same rows.
  - `batches_to_rows_honours_sel_and_stops_pulling`: a stub `BatchOperator` that yields 2 batches and counts pulls. Taking one row pulls once, and draining yields the selected rows of both in order.
- [ ] **Step 2: Run** with filter `vector::batch`. Expected: FAIL (module missing).
- [ ] **Step 3: Implement** the types above.
- [ ] **Step 4: Run** again. Expected: PASS. Clippy clean (allow `dead_code` on the module only until Task 4 wires it, with a comment naming Task 4).
- [ ] **Step 5: Commit** `feat(engine): column batch types and batch-to-row adapter`.

### Task 3: Bulk storage reads and batch scans

**Files:**
- Modify: `crates/storage/src/btree/mod.rs` (`RangeIter::next_batch`, `RowIter::next_batch`)
- Modify: `crates/engine/src/encoding.rs` (`decode_row_into`)
- Create: `crates/engine/src/vector/scan.rs`
- Modify: `crates/engine/src/query/exec.rs` (expose `IndexReader` fields or helpers to `vector::scan`, as `pub(crate)`)

**Interfaces:**
- Consumes: `ColumnBuilder`, `Batch`, `BatchOperator` (Task 2).
- Produces:
  - `RangeIter::next_batch<E: From<rustql_storage::Error>>(&mut self, max: usize, f: impl FnMut(&[u8], &[u8]) -> std::result::Result<(), E>) -> std::result::Result<usize, E>`. It hands up to `max` buffered entries (refilling as `next` does) to `f` and returns how many. 0 means the end. Storage errors surface once, as `next` does. `RowIter::next_batch` has the same signature and forwards to it.
  - `pub(crate) fn decode_row_into(bytes: &[u8], types: &[DataType], out: &mut [ColumnBuilder]) -> Result<()>` in `encoding.rs`, with the same validation and errors as `decode_row`.
  - In `vector::scan`:
    - `pub(crate) struct BatchTableScan`, built by `BatchTableScan::new(iter: RowIter, types: Vec<DataType>, batch_size: usize)`;
    - `pub(crate) struct BatchIndexScan`, built by `BatchIndexScan::new(reader: IndexReader, iter: Entries, batch_size: usize)`. Primary-key ranges decode straight into columns. Secondary ranges call `IndexReader::row` per entry (stale entries skipped) and push values.

- [ ] **Step 1: Write the failing tests.**
  - Storage (`btree` tests), `next_batch_matches_next`: a tree with 1,000 keys. Draining with `next_batch(7, ..)` yields the same `(key, value)` sequence as `next()`, and the last call returns 0.
  - Engine (`vector/scan.rs` tests), `table_scan_batches_equal_rows`:
    - Create `t(id INT PRIMARY KEY, s VARCHAR(10), d DOUBLE, dt DATE)` with 10 rows (NULLs in s and d).
    - For batch sizes 1, 3 and 1024, open a `BatchTableScan` over `db.tree(t).rows(..)`. The batches' rows concatenated equal the row `TableScan`'s rows. Every batch has `1..=batch_size` rows.
  - Engine, `index_scan_secondary_skips_stale`:
    - Use `t2(id INT PRIMARY KEY, k INT)` with an index on `k`, `UPDATE t2 SET k = k + 100 WHERE id = 1`, and no purge.
    - A `BatchIndexScan` over the whole index returns each id exactly once, with current `k`.
- [ ] **Step 2: Run** filters `next_batch` (storage) and `vector::scan`. Expected: FAIL.
- [ ] **Step 3: Implement.**
  - `next_batch` drains `buf` and calls `refill` when it is empty, exactly like `next`.
  - `decode_row_into` shares its byte reader with `decode_row`; refactor so the two can't drift.
- [ ] **Step 4: Run** both filters, then the workspace. Expected: PASS.
- [ ] **Step 5: Commit** `feat(storage,engine): bulk range reads and batch table/index scans`.

### Task 4: Wire batch chains into the executor, EXPLAIN ANALYZE and the differential harness

**Files:**
- Modify: `crates/engine/src/query/exec.rs` (path choice, `CountedBatch`, `Actual.batches`)
- Modify: `crates/engine/src/query/explain.rs` (`actual_text` suffix; update expected strings)
- Modify: `crates/engine/src/mvcc_tests.rs` (EXPLAIN ANALYZE expectations, if any change)
- Create: `crates/engine/src/vector_tests.rs` (registered in `lib.rs` under `#[cfg(test)]`)

**Interfaces:**
- Consumes: `ExecOptions` (Task 1), `BatchesToRows`, `BOp` (Task 2), `BatchTableScan`, `BatchIndexScan` (Task 3).
- Produces:
  - `fn batchable(plan: &Plan) -> bool` in `exec.rs`:
    - `TableScan`/`IndexScan` → true;
    - `Filter`/`Project`/`Aggregate` → `batchable(input)`;
    - `HashJoin` → `batchable(left)`;
    - everything else → false.
    - In this task only scans return true. Task 6 enables Filter/Project, Task 8 Aggregate and Task 9 HashJoin, each by extending this function and `build_batch`.
  - `fn build_batch<'a>(plan, db, mode, opts, counts: Option<&'a NodeCounts>) -> Result<BOp<'a>>`. It registers counted slots in the same pre-order as the row builder, wrapping each batch node in `CountedBatch`.
  - `build_with`: when `opts.vectorized && lock.is_none() && batchable(plan)`, it returns `BatchesToRows::new(build_batch(..))`; otherwise it does exactly what it does today. Row nodes' children still go through `build_with`, so a batchable subtree under a row node gets its own adapter.
  - `Actual { rows, loops, first, last, batches: Option<u64> }`, where `None` means a row node. `NodeCounts::end_batch` already adds rows at once. Add a way for `CountedBatch` to count batches.
  - In `vector_tests.rs`: `pub(crate) fn assert_same(db: &mut Database, sql: &str)`.
    - It runs `sql` with `SET rustql_vectorized = OFF`, then ON with `SET rustql_batch_size =` 1, 3, 7 and 1024.
    - It asserts that every run gives the same `Ok(results)`, or the same error string, as the OFF run, and it restores ON/1024 at the end.
    - Also `pub(crate) fn fixture(db: &mut Database)`, which creates:
      - `t(id INT PRIMARY KEY, i INT, b BIGINT, d DOUBLE, s VARCHAR(20), dt DATE, ts DATETIME)`: 50 deterministic rows, NULLs in every non-key column, `s` values including numeric strings `'10'`, `'1e2'`, `'abc'`, `''`, and `b` values including `9223372036854775807` and `-9223372036854775808`;
      - an index `ti` on `t(i)`;
      - `u(id INT PRIMARY KEY, tid INT, v INT)`: 30 rows, some `tid` NULL or unmatched;
      - an empty `e(id INT PRIMARY KEY, x INT)`.

- [ ] **Step 1: Write the failing tests** in `vector_tests.rs`:
  - `scans_same`: `assert_same` over `SELECT * FROM t`, `SELECT * FROM t WHERE id BETWEEN 5 AND 9` (an index range), `SELECT * FROM t WHERE i = 3` (secondary), `SELECT * FROM e`, `SELECT * FROM t ORDER BY s LIMIT 4`, and `SELECT * FROM t LIMIT 3`.
  - `explain_analyze_marks_batch_scans`: `EXPLAIN ANALYZE SELECT * FROM t`, with time masked as the explain tests do. It contains `rows=50 loops=1 batches=1` with the default size, and `batches=17` after `SET rustql_batch_size = 3`. With `rustql_vectorized = OFF` it contains no `batches=`.
  - `locking_read_stays_row`: a unit test in `exec.rs`. `build(..)` with `Some(lock)` and `ExecOptions { vectorized: true, .. }` builds no batch operator. Add a test-only counter or flag in `build_with` that records when it takes the batch path, and assert it stays unset. Also, with vectorized ON (the default), the existing READ COMMITTED reject-unlock tests in `mvcc_tests.rs` still pass unchanged.
  - `snapshot_respected` (Review Focus 3): session A runs `BEGIN` and `SELECT * FROM t` (50 rows). Session B (`db.session()`) inserts a row and commits. A's repeated `SELECT * FROM t` still returns 50 rows; after A commits, it returns 51.
  - `stale_secondary_once` (Review Focus 4): `UPDATE t SET i = i + 1000 WHERE id <= 5`, then `assert_same(db, "SELECT id, i FROM t WHERE i >= 0")` and the result has 50 distinct ids.
- [ ] **Step 2: Run** with filter `vector_tests`. Expected: FAIL (no `batches=`, function missing).
- [ ] **Step 3: Implement** the path choice, `CountedBatch` and the suffix.
  - Update existing EXPLAIN ANALYZE expected strings (`explain.rs` tests, `mvcc_tests.rs`, `exec.rs`) to the new output under the default ON. Where a test is about row-path counting specifically, set `rustql_vectorized = OFF` in it instead.
  - Add one test asserting the OFF output is byte-identical to the pre-7b format.
- [ ] **Step 4: Run** `vector_tests`, then the whole workspace. Expected: PASS (all ~808 existing tests now run scans vectorized).
- [ ] **Step 5: Commit** `feat(engine): run scan chains as column batches; EXPLAIN ANALYZE batches=`.

### Task 5: Value-level eval helpers and compiled expressions (generic path)

**Files:**
- Modify: `crates/engine/src/eval.rs` (expose value-level helpers; `eval` rewritten on top of them, results unchanged)
- Create: `crates/engine/src/vector/expr.rs`

**Interfaces:**
- Produces:
  - In `eval.rs` (`pub(crate)`), with `eval` reimplemented on them:
    - `binary_values(op: &BinaryOp, l: &Value, r: &Value) -> Result<Value>`, for every op except And/Or;
    - `and_values(l: &Value, r: &Value) -> Value`;
    - `or_values(l: &Value, r: &Value) -> Value`;
    - `unary_value(op: &UnaryOp, v: Value) -> Result<Value>`;
    - `is_bool_value(v: &Value, value: bool, negated: bool) -> Value`;
    - `like_values(v: &Value, p: &Value, negated: bool) -> Value`;
    - `in_values(v: &Value, items: &[Value], negated: bool) -> Value`;
    - `between_values(v: &Value, lo: &Value, hi: &Value, negated: bool) -> Value`;
    - `literal_value(l: &Literal) -> Value`;
    - `decides_and(l: &Value) -> bool`, true when `l` is FALSE, so the right side is skipped;
    - `decides_or(l: &Value) -> bool`, true when `l` is TRUE.
  - In `vector::expr`:
    - `pub(crate) enum CExpr`, which mirrors `Expr` with `Column(usize)` and with `Error(Error)` for anything that fails to compile. An `Error` node raises its error when evaluated on any row, which matches the row path's lazy timing; never at compile time.
    - `pub(crate) fn compile(expr: &Expr, scope: &Scope) -> CExpr`.
    - `pub(crate) struct Evaluated { pub column: Column, pub failed: Option<(u32, Error)> }`. `column` has `batch.len` slots, valid at the active rows before the failing row.
    - `impl CExpr { pub(crate) fn eval(&self, batch: &Batch, rows: &[u32]) -> Evaluated }`, where `rows` are the active positions, ascending.
    - The generic evaluation applies the helpers per active row, building results with `Column::from_values`.
    - AND/OR evaluate the right side only on rows the left doesn't decide.
    - When a child fails at row `f`, later children are evaluated only on rows `< f`. That yields the lowest failing row, with ties going to the left-to-right first sub-expression.

- [ ] **Step 1: Write the failing tests** in `vector/expr.rs`. Use a helper `check(expr_sql_fragment, rows)`:
  - It parses `SELECT <expr> FROM x` with `rustql_sql` to get the `Expr`.
  - It builds a `Batch::from_rows` over a scope `(a, b, s)`.
  - It asserts `CExpr::eval` equals, row by row, `eval(expr, scope, row)`, and that the first error row and message are equal.
  Cases:
  - `a + b`, `a * b` with an overflow at row 3, `a / b` (with 0), `-a`;
  - `a = s`, `s > 9`, `s + 1` with `s` in `{'10', '1e2', 'abc', NULL}` (Review Focus 1);
  - `a IS NULL`, `a IS TRUE`, `s LIKE 'a%'`, `a IN (1, b, NULL)`, `a BETWEEN b AND 10`, `NOT a`;
  - `a = 0 AND a + 9223372036854775807 > 0` with `a = 0` at the overflow row, so there's no error;
  - `a = 1 OR a + 9223372036854775807 > 0` with `a = 1` there, so there's no error;
  - `(a + 9223372036854775807) + (1 / 0)`, so the error is at the first overflow row;
  - a `rows` subset `[1, 4]` evaluates only those rows (row 2 would overflow and must not fail).
  - Plus `eval.rs`: all existing eval tests still pass unchanged.
- [ ] **Step 2: Run** filters `vector::expr` and `eval`. Expected: FAIL.
- [ ] **Step 3: Implement** the refactor, then `compile` and the generic `eval`.
- [ ] **Step 4: Run** both filters, then the workspace. Expected: PASS.
- [ ] **Step 5: Commit** `feat(engine): value-level eval helpers and compiled batch expressions`.

### Task 6: Batch Filter and Project

**Files:**
- Create: `crates/engine/src/vector/ops.rs` (BatchFilter, BatchProject)
- Modify: `crates/engine/src/query/exec.rs` (`batchable` and `build_batch` gain Filter and Project)
- Modify: `crates/engine/src/vector_tests.rs`

**Interfaces:**
- Consumes: `CExpr`, `compile`, `Evaluated` (Task 5), `build_batch`, `batchable` (Task 4).
- Produces:
  - `BatchFilter::new(input: BOp<'a>, cond: CExpr)`. It keeps the active rows where the condition is TRUE (`is_true`) by narrowing `sel`. It skips batches that end up empty. On `failed = Some((i, e))` it emits the passing rows before `i` (if any), then returns `Err(e)` on the next call.
  - `BatchProject::new(input: BOp<'a>, exprs: Vec<CExpr>)`. It produces one output column per expression over the active rows, with a dense output (`sel = None`). On failure at `i` it emits the rows before `i`, then the error. When several expressions fail, the lowest row wins, and on a tie the leftmost expression.

- [ ] **Step 1: Write the failing tests** in `vector_tests.rs`:
  - `filters_and_projects_same`: `assert_same` over WHERE and SELECT-list cases across every fixture type:
    - comparisons with mixed types (`i > d`, `s = 10`, `dt > '2024-01-01'`, `ts < dt`);
    - LIKE, IN, BETWEEN, IS NULL;
    - `s + 1` (numeric strings);
    - `NOT (i > 3)`.
  - `errors_same`: `assert_same` (which compares error strings) over:
    - `SELECT b + 1 FROM t`, an overflow at the max-BIGINT row;
    - `SELECT id FROM t WHERE b + 1 > 0`;
    - `SELECT b + 1 FROM t LIMIT 2` with the overflow row after row 2. Both paths succeed with 2 rows, which shows the error behind the limit is not raised;
    - `SELECT id FROM t WHERE i = -999 AND b + 1 > 0`, which short-circuits, so there's no error.
  - `batch_boundaries` (Review Focus 2):
    - Create `w(id INT PRIMARY KEY)` with exactly 1024 rows, then 1025.
    - `assert_same` over `SELECT id FROM w WHERE id > 0`, `SELECT id FROM w WHERE id > 1020`, and `SELECT id FROM w WHERE id < 0` (empty result).
    - Also with `SET rustql_batch_size = 1024` directly: `EXPLAIN ANALYZE SELECT id FROM w WHERE id > 1020` shows the filter with `rows=4` and the scan with `batches=1` (1024 rows) or `batches=2` (1025 rows).
  - `explain_filter_is_batch`: `EXPLAIN ANALYZE SELECT i + 1 FROM t WHERE i > 3` shows `batches=` on the Filter line. This is the test that fails first, because the `assert_same` tests already pass through the row Filter.
- [ ] **Step 2: Run** with filter `vector_tests`. Expected: FAIL on `explain_filter_is_batch`.
- [ ] **Step 3: Implement** the operators and enable them in `batchable`/`build_batch`.
- [ ] **Step 4: Run** `vector_tests`, then the workspace. Expected: PASS.
- [ ] **Step 5: Commit** `feat(engine): batch filter and project with the deferred-error rule`.

### Task 7: Typed kernels

**Files:**
- Create: `crates/engine/src/vector/kernels.rs`
- Modify: `crates/engine/src/vector/expr.rs` (dispatch to kernels before the generic path)

**Interfaces:**
- Consumes: `CExpr::eval` (Task 5).
- Produces: the same `CExpr::eval` contract (identical results and errors), served by typed loops for:
  - column and literal operands of type `Int`/`Double`/`Date`/`DateTime`/`Text`;
  - comparisons `= <> < <= > >= <=>` between the same type, plus Int-vs-Double;
  - `+ - * /` and the other integer operators the row path supports on Int/Int (checked; an overflow gives the same 1690 message from the same helper), Double/Double and Int/Double;
  - `AND`/`OR`/`NOT` on Int results;
  - `IS [NOT] NULL`, `IS [NOT] TRUE/FALSE`;
  - `BETWEEN` and `IN` with literal bounds and items of the operand's type;
  - `LIKE` with a Text column and a literal pattern (the pattern compiled once).
  - Any other combination, including every `Values` or Text-vs-number pair, takes the generic path.
  - Loops run over the active rows. Where `sel` is `None` and there are no nulls, they run over plain slices, written so the compiler can auto-vectorize.

- [ ] **Step 1: Write the failing tests** in `kernels.rs`. `kernel_matches_generic` runs the expression list from Task 5 plus typed cases over deterministic pseudo-random 2,000-row batches (seeded LCG; NULL density 10%; Int values including ±max) with and without `sel`. For each expression it asserts that the kernel dispatch result equals the generic-only result (a test-only `CExpr::eval_generic`), including `failed`.
  Make the test fail first by asserting `CExpr::uses_kernel()` (a test-only introspection returning whether dispatch picked a kernel) is true for `a + b` over Int columns.
- [ ] **Step 2: Run** with filter `vector::kernels`. Expected: FAIL.
- [ ] **Step 3: Implement** the kernels.
- [ ] **Step 4: Run** the filter, then `vector_tests`, then the workspace. Expected: PASS.
- [ ] **Step 5: Commit** `perf(engine): typed vector kernels for comparisons, arithmetic and predicates`.

### Task 8: Batch hash aggregate

**Files:**
- Modify: `crates/engine/src/vector/ops.rs` (BatchAggregate)
- Modify: `crates/engine/src/query/aggregate.rs` (typed accumulator entry points on `AggState`, if needed)
- Modify: `crates/engine/src/query/exec.rs` (`batchable`/`build_batch` gain Aggregate)
- Modify: `crates/engine/src/vector_tests.rs`

**Interfaces:**
- Consumes: `CExpr` (Tasks 5 and 7), `AggState` (`new`, `update`, `finish`), `keys::hash_key`.
- Produces: `BatchAggregate::new(input: BOp<'a>, group: Vec<CExpr>, aggs: Vec<Expr>, arg_exprs: Vec<Option<CExpr>>, batch_size: usize)`. `arg_exprs[k]` is the compiled argument of aggregate `k`; `None` for `COUNT(*)`.
  - It drains its input.
  - Group key = `hash_key` of the group values.
  - Groups are emitted in ascending key byte order. A group row is the first row's group values followed by the finished aggregates, exactly as the row `Aggregate` does.
  - With no GROUP BY there is exactly one group even on empty input.
  - Output goes out as batches of at most `batch_size` rows.
  - Accumulators update in input order.
  - Fast paths (no DISTINCT): `COUNT(*)`, `COUNT(x)`, `SUM`/`MIN`/`MAX`/`AVG` over an `Int` or `Double` argument column. They give identical results and overflow errors, using the same 1690 messages as `AggState`. All other cases call `AggState::update` per row with the evaluated values. Add `AggState::update_values(&mut self, aggs: &[Expr], args: &[Value]) -> Result<()>` so the evaluated argument values are passed in rather than re-evaluated.
  - An evaluation or accumulator error is returned when it occurs; no rows have been emitted by then.

- [ ] **Step 1: Write the failing tests** in `vector_tests.rs`:
  - `aggregates_same`: `assert_same` over:
    - `SELECT COUNT(*), COUNT(i), SUM(i), MIN(s), MAX(dt), AVG(d) FROM t`;
    - `SELECT i % 3, COUNT(*) FROM t GROUP BY i % 3`;
    - `SELECT s, SUM(d) FROM t GROUP BY s` (NULL group, numeric strings);
    - `SELECT COUNT(*) FROM e` and `SELECT i, COUNT(*) FROM e GROUP BY i`;
    - `SELECT SUM(d) FROM t` (floating-point order);
    - `SELECT i, COUNT(*) FROM t GROUP BY i HAVING COUNT(*) > 1 ORDER BY i`.
  - `aggregate_overflow_and_distinct_same` (Review Focus 5):
    - `SELECT SUM(b) FROM t` (overflow → the identical 1690 error);
    - `SELECT COUNT(DISTINCT i), SUM(DISTINCT i), COUNT(DISTINCT s) FROM t`;
    - `SELECT MIN(b), MAX(b) FROM t`.
  - `explain_aggregate_is_batch`: `EXPLAIN ANALYZE SELECT i, COUNT(*) FROM t GROUP BY i` shows `batches=` on the aggregate line.
- [ ] **Step 2: Run** with filter `vector_tests`. Expected: FAIL on `explain_aggregate_is_batch`.
- [ ] **Step 3: Implement** the operator and enable it in `batchable`/`build_batch`.
- [ ] **Step 4: Run** `vector_tests`, then the workspace. Expected: PASS.
- [ ] **Step 5: Commit** `feat(engine): batch hash aggregate`.

### Task 9: Batch hash-join probe

**Files:**
- Modify: `crates/engine/src/vector/ops.rs` (BatchHashJoin)
- Modify: `crates/engine/src/query/exec.rs` (`batchable`/`build_batch` gain HashJoin; share the build-side table code with the row `HashJoin`)
- Modify: `crates/engine/src/vector_tests.rs`

**Interfaces:**
- Consumes: `CExpr`, `build_with` (the row build side), `keys::hash_key`.
- Produces: `BatchHashJoin::new(left: BOp<'a>, right: Op<'a>, left_join: bool, left_keys: Vec<CExpr>, right_keys: Vec<Expr>, right_scope: Scope, residual: Option<CExpr>, right_width: usize, batch_size: usize)`.
  - The right input is drained into the same `HashMap<Vec<u8>, Vec<Row>>` the row `HashJoin` builds (one shared function, so both use identical keys). A NULL key never enters the table or matches.
  - Left keys are evaluated per left batch.
  - Output order: for each left row in order, its bucket's rows in insertion order that pass the residual. In a LEFT join, a left row with no surviving match (no bucket, a NULL key, or every candidate failing the residual) gets one NULL-extended row in its place.
  - The residual is evaluated vectorized over a batch of candidate joined rows.
  - Errors follow the error rule over the row path's evaluation order: left key evaluation at left row `f` means all output for left rows `< f` comes first. A residual error at candidate `c` means all output before `c` comes first, including NULL-extended rows of earlier left rows.
  - Output batches hold at most `batch_size` rows. The probe state carries across calls.

- [ ] **Step 1: Write the failing tests** in `vector_tests.rs`. For the join to be a hash join, use the 7a planner's behaviour: join on an expression with no usable index, `u.tid + 0 = t.id`, and check with EXPLAIN that the plan is `Hash join`. If the planner picks otherwise, pick a condition that EXPLAIN shows as a hash join, and assert that in the test.
  - `hash_join_same`: `assert_same` over:
    - `SELECT t.id, u.v FROM t JOIN u ON u.tid + 0 = t.id`, in both FROM orders;
    - `SELECT t.id, u.v FROM t LEFT JOIN u ON u.tid + 0 = t.id`;
    - `SELECT t.id, u.v FROM t LEFT JOIN u ON u.tid + 0 = t.id AND u.v > 5` (residual; unmatched rows NULL-extended);
    - `SELECT t.id, u.v FROM t JOIN u ON u.tid + 0 = t.id AND t.b + u.v > 0` (a residual overflow error, identical);
    - a join with the empty `e`;
    - `SELECT t.i, COUNT(*) FROM t JOIN u ON u.tid + 0 = t.id GROUP BY t.i` (hash join under a batch aggregate).
    - All of these also run at `rustql_batch_size = 1` through `assert_same`.
  - `explain_hash_join_is_batch`: the hash-join line shows `batches=`.
- [ ] **Step 2: Run** with filter `vector_tests`. Expected: FAIL on `explain_hash_join_is_batch`.
- [ ] **Step 3: Implement** and enable.
- [ ] **Step 4: Run** `vector_tests`, then the workspace. Expected: PASS.
- [ ] **Step 5: Commit** `feat(engine): batch hash-join probe`.

### Task 10: Benchmark and docs

**Files:**
- Modify: `crates/bench/src/compare/mod.rs` (`--init`), `crates/bench/src/compare/queries.rs` (Q8–Q10), `crates/bench/compare_sqlite.py` (only if it needs to know about the new queries; it reads `queries.sql`)
- Create: `docs/benchmarks/7b-compare.md`
- Modify: `README.md` (milestone line and a 7b note)

**Interfaces:**
- Produces: `RunArgs { init: Vec<String>, .. }`, filled from the repeatable `--init "SQL"` flag. Each statement is sent once right after connecting and `USE`, before the load, analyze or timing. A failure aborts the run with the server's message.

- [ ] **Step 1: Write the failing tests** in `compare/mod.rs` tests:
  - `run_args_parse`: two `--init` flags give `init == ["SET a = 1", "SET b = 2"]`.
  - `queries_cover_q8_to_q10`: `QUERIES.len() == 10`, and the ids are Q1..Q10 in order.
  - `emit_then_run_small_scale` (extended): passing `--init "SET rustql_vectorized = OFF"` succeeds against the test server, and the same checksums come back as without it.
- [ ] **Step 2: Run** with filter `compare` (`-p rustql-bench`). Expected: FAIL.
- [ ] **Step 3: Implement.** Add the queries verbatim (integers only, so every engine renders the same text):
  - `("Q8", "vector-filter", "SELECT COUNT(*), SUM(qty * 3 + line) FROM order_items WHERE qty >= 4 AND product_id <> 13 AND line <= 2")`
  - `("Q9", "group-scan", "SELECT status, COUNT(*), SUM(total), MIN(total), MAX(total) FROM orders WHERE total > 500 GROUP BY status")`
  - `("Q10", "hash-join-agg", "SELECT p.category, COUNT(*), SUM(oi.qty) FROM order_items oi JOIN products p ON oi.product_id + 0 = p.id GROUP BY p.category")`
  - Check with `EXPLAIN` on a scale-0.01 load that Q10 plans a hash join with `order_items` on the probe (left) side. If not, record what it plans in the doc rather than rewriting the query.
- [ ] **Step 4: Run** the bench tests, then the workspace. Expected: PASS. Commit `feat(bench): --init option and scan/aggregate queries Q8-Q10`.
- [ ] **Step 5: Run the benchmark.** Use the 7a document's method (scale 1, `--repeat 5`, the same analyze file). There are five engines:
  - `rustql-7a`: a binary built at 7a's tip `c50f6ce`;
  - `rustql-7b-row`: this branch with `--init "SET rustql_vectorized = OFF"`;
  - `rustql-7b-vec`: this branch, default;
  - `mysql`;
  - `sqlite`.
  `compare report` must exit 0 (identical checksums). **The MySQL run needs a temporary MySQL user, as in 7a.** Creating it is an action outside the repo: the controller asks the user before creating it and drops it after. Credentials never enter the repo, docs or commits.
- [ ] **Step 6: Write `docs/benchmarks/7b-compare.md`.**
  - Same structure as `7a-compare.md`: engines, machine and method, the commands, the median-ms table for Q1–Q10, the checksums, the plans.
  - A short "what vectorization changed" section comparing 7b-row and 7b-vec per query, with the measured numbers as they are. It says plainly where there is no gain (the INLJ-heavy Q1/Q5/Q7 are expected to gain little).
  - Update the README milestone line `7b` to checked, with one line on the switch.
- [ ] **Step 7: Commit** `docs: 7b benchmark and README`.
