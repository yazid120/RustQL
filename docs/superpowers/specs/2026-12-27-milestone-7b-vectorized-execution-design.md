# Milestone 7b: vectorized (column-batch) execution — design

## Intent

RustQL is a learning and portfolio DBMS modelled on InnoDB. Milestone 7 was split into 7a, a
cost-based optimizer with a benchmark (done; branch `milestone-7a-optimizer`), and 7b, this
milestone. 7b changes how the executor runs a plan. Today it pulls one row per call. With 7b it
pulls column batches of up to 1,024 rows and runs filters, projections, aggregates and hash-join
probes as tight loops over typed arrays, in the style of MonetDB/X100 and DuckDB. There are two
goals. One is to learn how a vectorized engine is built. The other is to show the gain on the
7a comparison benchmark: 7a row mode, 7b vectorized, MySQL and SQLite.

## Current state (what 7b builds on)

- **Executor** (`crates/engine/src/query/exec.rs`): volcano-style operators behind
  `trait Operator { fn next(&mut self) -> Result<Option<Row>>; fn reject_last(..) }`, with
  `Row = Vec<Value>`. `build` / `build_counted` turn a `Plan` (in `query/plan.rs`) into an
  operator tree. `build_counted` wraps nodes in `Counted` for EXPLAIN ANALYZE.
- **Expressions** (`eval.rs`): `eval(expr, scope, row)` walks the AST for every row. It resolves
  each `Expr::Column` by name through `Scope::lookup` on every evaluation. `AND`/`OR`
  short-circuit: the right side is not evaluated when the left side decides the result.
- **Values** (`value.rs`): `enum Value { Null, Int(i64), Double(f64), Text(String), Date(i32),
  DateTime(i64) }`. TINYINT, BOOLEAN, INT and BIGINT are all `Int`.
- **Storage**: a table is a clustered B+tree of encoded rows (`encoding::decode_row`).
  `BTree::rows` returns a `RowIter` over a `RangeIter`. The `RangeIter` copies one leaf's
  qualifying entries at a time into a buffer, with MVCC versions resolved through the
  `ReadMode`. A secondary-index scan looks up each clustered row (`index::entry_row`).
- **Aggregates** (`query/aggregate.rs`): `AggState` holds the accumulators (COUNT, SUM with
  Int/Double, AVG, MIN, MAX, each optionally DISTINCT). Its overflow errors are 1690. The
  `Aggregate` operator emits its groups in key order.
- **Locking reads** (`SELECT ... FOR UPDATE/SHARE`) use `LockingScan`/`LockingCursor`, lock row
  by row, and rely on `reject_last` for READ COMMITTED unlocks.

## Goals

1. Add a column-batch execution path for non-locking `SELECT`s. It covers table and index scans,
   filter, project, hash aggregate, and the probe side of the hash join. Plans are unchanged:
   7b changes only how a plan runs.
2. Results, row order, errors and warnings are identical to the row path for every query.
3. Add a session switch to compare both paths with one binary.
4. Extend the comparison benchmark with scan-and-aggregate queries and publish a 7b comparison.

## Non-goals

- Columnar storage, compression, or any change to the on-disk format (it stays v5).
- Vectorizing sort, distinct, limit, the index nested-loop join, the plain nested-loop join, or
  DML (`INSERT/UPDATE/DELETE` scans). These stay row operators behind adapters.
- SIMD intrinsics or `unsafe` code. Loops over plain slices are written so the compiler can
  auto-vectorize them, and that is all.
- Parallel (multi-threaded) execution.
- Changing the optimizer or its cost model. The cost model ignores execution mode.

## Anti-goals (failure even if it "works")

- Any query returns different rows, a different order, a different error, or an error the row
  path would not raise (or misses one it would). This includes errors raised on rows the row
  path never evaluated, for example behind a `LIMIT` or a short-circuited `AND`.
- Locking reads go through the batch path.
- Plain `EXPLAIN` output changes.
- Any external crate (the project is std-only).

## Approaches considered

1. **Batches of rows**: `next_batch() -> Vec<Row>`. It is cheap and removes per-call virtual
   dispatch, but values stay boxed enums and expressions still walk the AST per row. The gain
   is small, and it isn't what "vectorized" means.
2. **True column batches** (chosen by the user): one typed array per column, a null mask, and
   a selection vector. Expressions are compiled once and evaluated over whole columns. It is
   the most work, but it is where the speedup is, and it teaches the real technique.
3. **Compiled expressions only**: resolve column positions once, but stay row at a time. It
   fixes the name lookups but teaches nothing about vectorization. Folded into 2 (expressions
   are compiled as part of it) rather than done on its own.

## Design

### Batch layout (new module `crates/engine/src/vector/`)

- `Batch { columns: Vec<Column>, len: usize, sel: Option<Vec<u32>> }`. `len` counts the
  physical rows. `sel`, when present, lists the active row positions in ascending order. A
  filter narrows `sel` instead of copying columns. Operators that need dense input compact it.
- `Column { data: ColumnData, nulls: Option<Vec<bool>> }`. `nulls[i] == true` means row `i` is
  NULL, and `None` means no NULLs. A `Vec<bool>` rather than a bitmap is my call, for clarity;
  a bitmap is allowed if the builder prefers.
- `ColumnData` is one of: `Int(Vec<i64>)`, `Double(Vec<f64>)`, `Text(Vec<String>)`,
  `Date(Vec<i32>)` and `DateTime(Vec<i64>)`. The value in a NULL slot is unspecified and never
  read. (My call: there is no `Mixed` variant. The engine has no scalar functions at run time,
  because `check_columns` rejects them with 1305 at bind time. Every expression form has a fixed
  result type given its input column types. If an expression's result type genuinely depends on
  the data, for example arithmetic that can produce Int or Double, the builder may add a
  value-holding variant then.)
- The batch size is a session variable, `rustql_batch_size`: default **1024**, range
  **1..=65536**. Tests run with small sizes (1, 2, 3, 7) to hit batch boundaries.

### Expression compilation

- `compile(expr, scope) -> Result<CExpr>` resolves every `Expr::Column` to a column index once,
  raising the same 1054/1052 errors the row path raises, at the point the row path would raise
  them. If the row path raises a column error only when a row is evaluated, compilation must
  not raise it eagerly on an empty input. The builder matches the row path's timing. The
  differential tests (below) catch any difference.
- `CExpr` evaluates over a `Batch` and its selection, producing a `Column`.
- **Vector kernels** (typed loops) cover: column references, literals, comparisons
  (`= <> < <= > >= <=>`) on Int/Double/Date/DateTime/Text, arithmetic `+ - * /` and the integer
  operators the row path supports, `AND`/`OR`/`NOT`, `IS [NOT] NULL`, `IS [NOT] TRUE/FALSE`,
  `BETWEEN`, `IN (list)`, and `LIKE` on Text.
- **Mixed-type comparisons and conversions** (Int vs Double, temporal vs text, text vs number)
  must give exactly what `eval::compare` / `eval::arithmetic` give. Where a typed kernel would
  have to replicate a subtle rule, falling back to per-row `eval` semantics on that pair of
  columns is acceptable. Correctness wins over speed.
- **Kernel coverage is complete.** The engine's expression forms are literal, column, unary,
  binary, IS NULL, IS TRUE/FALSE, LIKE, IN, BETWEEN and aggregate, and all of them have kernels.
  The per-row fallback exists only for subtle mixed-type pairs. It applies the row path's
  value-level rules to gathered values. It must reuse `eval.rs`'s logic, not copy it.
  Refactoring `eval.rs` to expose value-level helpers (for example a binary operator applied to
  two `Value`s) is allowed, provided the row path's results are unchanged. Scalar functions are
  not in scope. When they land later they will get their own kernels or fallback.
- **Short-circuit rule:** a sub-expression is evaluated only on rows where the row evaluator
  would evaluate it. For `a AND b`, `b` is evaluated only on the active rows where `a` is not
  FALSE. For `a OR b`, only where `a` is not TRUE.
- **Error rule (truncate and defer):** if evaluation fails at an active row `i`, the operator
  emits the rows before `i` that it would have emitted, then returns the error on the next pull.
  So a pipeline of filters and projections raises exactly the error the row path raises, after
  exactly the rows the row path returned. "First" error means the lowest active row position.
  Where several sub-expressions could fail on the same row, the row evaluator's left-to-right
  order decides which error is raised.

### Operators

- `trait BatchOperator { fn next_batch(&mut self) -> Result<Option<Batch>>; }`. An empty batch
  is never returned (`None` ends the input).
- **Scans:** `TableScan` and `IndexScan` (non-locking) gain batch forms that decode rows
  straight into columns. Storage gains a way to take up to N already-resolved entries from a
  `RowIter`/`RangeIter` in one call, without re-allocating per entry where the buffer already
  owns them. The exact API is the builder's call. Secondary-index scans gather their clustered
  rows into batches, with lookups still one by one.
- **Filter:** evaluates the condition and narrows `sel` to the rows where it is TRUE.
- **Project:** evaluates each expression into an output column.
- **Hash aggregate:**
  - Group keys hash through the same key encoding the row path uses (`keys::hash_key`).
  - Typed accumulator kernels cover COUNT, SUM, AVG, MIN and MAX on Int and Double columns.
    DISTINCT aggregates and other types update the existing `AggState` per row.
  - Accumulation order equals input order, so floating-point sums and overflow points match the
    row path.
  - Groups are emitted in the same key order as the row path.
  - Aggregating zero input rows gives the same result as the row path (one row for an aggregate
    with no GROUP BY, none otherwise).
- **Hash join** (inner and LEFT, the right input is the build side as in 7a):
  - The build side is drained as today.
  - Left rows are probed in batches.
  - Output is in exactly the row path's order: each left row in left order, its matches in
    build-insertion order, and a NULL-extended row for a LEFT join with no match.
  - The residual condition is evaluated vectorized over the joined candidates, and a left row
    whose candidates all fail the residual gets its NULL-extended row in a LEFT join.
  - NULL keys never match, as today.
- **Adapters:**
  - `RowsToBatches` gathers rows from a row operator into batches.
  - `BatchesToRows` turns batches back into rows (`Operator`), honouring `sel`.
  - Sort, Distinct, Limit, the nested-loop joins and SingleRow stay row operators fed through
    `BatchesToRows`. Their vectorized inputs are wrapped by `RowsToBatches` where needed.
  - A `Limit` above a batch pipeline may cause up to one batch of extra rows to be read and
    evaluated. Under the error rule, any error on a row past the limit is never raised. The
    batch is simply dropped. (My call: there is no limit pushdown. Over-reading by at most one
    batch is how vectorized engines behave. Pushdown would thread a row budget through the
    operator trait, the scans and the storage API for a small gain.)
- **Choosing the path:** at build time, when the switch is ON and the statement is not a locking
  read, a node runs as a batch operator only if its input is itself batched. Batch chains start
  at a scan (`TableScan`/`IndexScan`). Filter, Project and Aggregate extend a chain when their
  input is a batch operator. A HashJoin runs as a batch operator when its left (probe) input is
  a batch operator. Its build side may be a row or batch operator and is drained either way.
  A batch-capable node over a row-only child (for example a Filter or Aggregate over an index
  nested-loop join) stays a row operator. So there are no row→batch→row round trips for a
  single node. `RowsToBatches` is then needed only where the builder finds a concrete use, and
  it may be omitted. (My call: this keeps conversion overhead out of the benchmark and makes the
  ` batches=` suffix appear only on nodes that really ran vectorized.) The top of the tree is always a
  row `Operator`, so callers (`query/mod.rs`) are unchanged. With the switch OFF, or for a
  locking read, the operator tree is exactly the current one.

### Switch

- `rustql_vectorized`: a session system variable, `ON`/`OFF` (also `1`/`0`), default **ON**.
  It is set with `SET [SESSION] rustql_vectorized = ...` and read with `@@rustql_vectorized`.
  `@@global.rustql_vectorized` reads the default. It is not global-settable, following the
  existing rule in `sysvars.rs`.
- `rustql_batch_size` follows the same rules (session, default 1024, range 1..=65536).
  Out-of-range values get the same error class the existing integer sysvars use.

### EXPLAIN

- Plain `EXPLAIN`: unchanged.
- `EXPLAIN ANALYZE`: `rows` and `loops` mean what they mean today and must equal the row path's
  figures, with one exception. Below a `Limit`, a batch node's `rows` may exceed the row path's
  by up to one batch, because of the over-read described under Adapters. The `Limit` node
  itself and every node above it still match. Each node that ran as a batch operator appends ` batches=B` inside its
  `(actual ...)` parentheses, where B is the number of batches it returned. Existing
  EXPLAIN ANALYZE tests are updated for the new suffix under the default ON. Timings are
  measured per batch call.

### Benchmark

- `rustql-bench compare run` gains a repeatable `--init "SQL"` option, sent once on the
  connection before timing. This is how `rustql_vectorized = OFF` gives the "7b row" engine
  label. The `rustql-7b-vec` label runs with the default.
- Add 3 scan-and-aggregate queries (`Q8`–`Q10`) to `queries.rs` over the existing generated
  schema. They should exercise vectorized filter plus arithmetic, grouped aggregation over a
  full table scan, and a hash join with aggregation. Every engine must return the same checksum,
  so they select integers and strings only, as Q1–Q7 do.
- Publish `docs/benchmarks/7b-compare.md`: 7a (row mode, at the 7a commit), 7b with the switch
  OFF, 7b vectorized, MySQL, SQLite, on Q1–Q10 at scale 1, using the 7a document's method.
  The README milestone line is updated.
- The report states the measured numbers as they are, gains or not.

### Testing

- **Differential tests (the main safety net):** a test module runs a corpus of SELECTs against
  the same database with the switch ON and OFF, and with batch sizes 1, 3, 7 and 1024. It
  asserts identical result sets and order, or identical error code and message. The corpus
  covers:
  - NULLs in every type;
  - mixed-type comparisons;
  - integer overflow and divide-by-zero;
  - short-circuited errors (`FALSE AND <error>`);
  - an error behind a `LIMIT`;
  - an empty table;
  - LEFT JOINs with residuals;
  - grouped and ungrouped aggregates, including DISTINCT;
  - floating-point sums;
  - text with LIKE;
  - dates.
- **Existing suite:** the existing suite runs under the default ON, so all current tests
  exercise the batch path. The OFF path is covered by the differential tests.
- **Unit tests** for the kernels, the adapters, selection-vector handling, and batch-boundary
  cases.
- **Locking reads:** a test asserts that `FOR UPDATE` still builds row operators (and that
  READ COMMITTED unlock behaviour is unchanged).

## Constraints

- Rust std only. No `unsafe` unless the builder can justify it in a comment and a test; prefer
  none.
- `cargo test --workspace`, `cargo clippy --workspace --all-targets -- -D warnings` and
  `cargo fmt --check` stay clean. Tests run through WSL (see the project's build notes).
- No on-disk format change. 7a's stats, cost model and plans are untouched.
- The branch is `milestone-7b-vectorized`, stacked on `milestone-7a-optimizer` (7a's PR is not
  merged yet).

## Left to the builder

- The exact storage API for taking entries in bulk.
- Whether `nulls` is `Vec<bool>` or a bitmap.
- Which mixed-type pairs get typed kernels versus the per-row fallback.
- How compiled expressions are represented.
- The concrete SQL of Q8–Q10.
- Module layout under `vector/`.
