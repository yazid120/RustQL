# Milestone 12: ALTER TABLE Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Add MySQL 8.0's `ALTER TABLE` (columns, indexes, primary key, rename, `AUTO_INCREMENT`, `ALGORITHM`/`LOCK`) and `RENAME TABLE`. Each change takes InnoDB's instant, in-place or copy path, and is atomic across crashes.

**Architecture:**
- A pure planner, `alter::plan_alter`, applies the items to a working copy of the `TableDef`. It validates the result with checks shared with `CREATE TABLE` and classifies the algorithm.
- An executor then takes one of three paths, all inside the existing DDL transaction:
  - **definition only:** INSTANT and INPLACE, with INPLACE also building any new index trees;
  - **COPY:** a new clustered tree, converted rows and rebuilt indexes.
- Old trees are freed at commit. Stats changes are queued until after the commit.
- Instant `ADD COLUMN` relies on the row's stored column count. A new `RowShape` lets every decoder fill a short row's missing columns with their catalog-stored instant defaults.

**Tech Stack:** Rust, std only. Changes go in the existing `rustql-sql` crate (AST, parser, display) and `rustql-engine` crate (catalog, encoding, ddl, session, privcheck, connection, stats).

**Spec:** `docs/superpowers/specs/2027-01-01-milestone-12-alter-table-design.md`

## Global Constraints

- **Dependencies:** std only, no new crates in any crate.
- **Running cargo:** cargo-built exes are blocked on Windows, so run every cargo command through WSL. Below, `CARGO …` means:
  `wsl.exe -e bash -lc 'export PATH=$HOME/.cargo/bin:$PATH; cd /mnt/c/laragon/www/RustQL && cargo … --target-dir /tmp/rustql-target'`
- **Before every commit:**
  - `CARGO test --workspace` passes;
  - `CARGO clippy --workspace --all-targets -- -D warnings` is clean;
  - `CARGO fmt --all -- --check` is clean.
- **Commit messages** end with a blank line and then `Co-Authored-By: Claude Opus 5.5 <noreply@anthropic.com>`.
- **Untracked files:** never touch `data/`, `test.sql` or `.superpowers/` in the repo root. Branch: `milestone-12-alter-table`.
- **Error texts are exactly these.** Existing helpers keep their texts.
  - 1054 `Unknown column '{col}' in '{table}'`
  - 1060 `Duplicate column name '{col}'` (existing)
  - 1061 `Duplicate key name '{name}'`
  - 1090 `You can't delete all columns with ALTER TABLE; use DROP TABLE instead`
  - 1091 `Can't DROP '{name}'; check that column/key exists` (existing)
  - 1138 `Invalid use of NULL value`
  - 1176 `Key '{name}' doesn't exist in table '{table}'`
  - 1050 `Table '{name}' already exists` (existing)
  - 1292 for a `NOT NULL DATE`/`DATETIME` added without a default to a non-empty table: `Incorrect date value: '0000-00-00' for column '{col}' at row 1`. DATETIME uses `datetime` and `'0000-00-00 00:00:00'`.
  - 1846 `ALGORITHM={ASKED} is not supported for this operation. Try ALGORITHM={NEEDED}.`
  - 1846 `LOCK={NONE|SHARED} is not supported. Reason: RustQL runs ALTER TABLE with an exclusive lock. Try LOCK=EXCLUSIVE.`
  - 1235 uses the existing `unsupported(feature)` helper for ALTER clauses that are recognised but not supported.
  - 3552 uses the existing `system_schema_error()`.
  - Conversion errors are `types::coerce`'s own (1264, 1366, 1292, 1406). The row number counts from 1 in old clustered-key order.
- **Algorithm order:** INSTANT < INPLACE < COPY. A statement uses the highest algorithm any of its items needs. The spec's algorithm table binds, line for line.
- **Affected rows:** rows copied for COPY, and 0 for INSTANT and INPLACE.
- **Unchanged behaviour:**
  - every existing statement keeps its results, errors and EXPLAIN;
  - databases written before this milestone open unchanged, because catalog entries of version 1 and 2 stay readable;
  - the data-file format stays v5.
- **Row and vectorized execution agree** on altered tables, including tables with short rows.

## Review Focus

1. **`UPDATE … WHERE indexed_col = …` on an old short row of a table with a secondary index.** Index maintenance reads the short row and sees the instant default, and the row is rewritten full. `check_indexes` passes. (Task 2 test `update_short_row_through_index`.)
2. **`MODIFY` of an indexed column whose type change reorders its keys** (INT → VARCHAR: `9` sorts after `10`). The index is rebuilt with the new encoding, and `WHERE c = '9'` and `ORDER BY c` through the index are right. (Task 5 test `modify_reencodes_index_keys`.)
3. **`ALTER` issued inside an open transaction** (`BEGIN; INSERT …; ALTER …`). The `INSERT` is committed first, the `ALTER` applies, and a later `ROLLBACK` has nothing to undo. (Task 4 test `alter_commits_open_transaction`.)
4. **Another session reading the table by its old name after `RENAME TABLE`.** It gets 1146 for the old name, the rows under the new name, and no stale cached definition. (Task 4 test `rename_seen_by_other_session`.)
5. **Dropping a column that narrows a composite `UNIQUE (a, b)` to `UNIQUE (a)` while existing rows repeat `a`.** The statement fails with 1062, and the table is unchanged with both index trees intact. (Task 5 test `drop_column_narrowing_unique_fails`.)

---

## File Structure

- `crates/sql/src/ast.rs`: `Statement::AlterTable`, `Statement::RenameTable`, and the new types `AlterItem`, `ColumnPosition`, `AlterAlgorithm`, `AlterLock`.
- `crates/sql/src/parser.rs`, `crates/sql/src/display.rs`: grammar and round-trip printing.
- `crates/engine/src/encoding.rs`: `RowShape`; the decoders accept short rows.
- `crates/engine/src/catalog.rs`: `Column::instant`; entry format v3.
- `crates/engine/src/ddl.rs`: the `CREATE TABLE` checks pulled out into reusable functions.
- `crates/engine/src/alter.rs` (new):
  - `plan_alter` (pure);
  - the executors `Exec::alter_table` and `Exec::rename_tables`;
  - the COPY rebuild.
- `crates/engine/src/session.rs`: classification as DDL, dispatch, and the `stats_at_commit` queue.
- `crates/engine/src/stats/mod.rs`, `stats/store.rs`: `StatsChange` and how it is applied.
- `crates/engine/src/privcheck.rs`, `names.rs`, `connection.rs`: privileges, write targets, and the grant-table guard.
- Tests:
  - `crates/engine/tests/slt/{alter_table, alter_algorithm, rename_table}.slt`;
  - unit tests in `alter.rs`, `encoding.rs` and `catalog.rs`;
  - `crates/engine/src/database.rs` (crash tests);
  - `crates/engine/src/vector_tests.rs`;
  - `crates/server/tests/queries.rs`;
  - `README.md`.

---

### Task 1: Parser, AST and display

**Files:**
- Modify: `crates/sql/src/ast.rs`, `crates/sql/src/parser.rs`, `crates/sql/src/display.rs`
- Modify (exhaustive matches only): `crates/engine/src/session.rs`, `crates/engine/src/privcheck.rs`, `crates/engine/src/names.rs`
- Test: parser unit tests in `crates/sql/src/parser.rs`; display round-trip tests wherever the existing ones live.

**Interfaces:**
- Produces, in `ast.rs`:

```rust
pub enum ColumnPosition { First, After(String) }
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum AlterAlgorithm { Default, Instant, Inplace, Copy }
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AlterLock { Default, None, Shared, Exclusive }
pub enum AlterItem {
    AddColumn { def: ColumnDef, position: Option<ColumnPosition> }, // None = at the end
    DropColumn(String),
    ModifyColumn { def: ColumnDef, position: Option<ColumnPosition> }, // None = stays in place
    ChangeColumn { old: String, def: ColumnDef, position: Option<ColumnPosition> },
    RenameColumn { from: String, to: String },
    SetDefault { column: String, default: Expr },
    DropDefault(String),
    AddIndex { name: Option<String>, unique: bool, columns: Vec<String> },
    AddPrimaryKey(Vec<String>),
    DropIndex(String),
    DropPrimaryKey,
    RenameIndex { from: String, to: String },
    RenameTable(TableName),
    AutoIncrement(u64),
    Algorithm(AlterAlgorithm),
    Lock(AlterLock),
}
Statement::AlterTable { table: TableName, items: Vec<AlterItem> }
Statement::RenameTable(Vec<(TableName, TableName)>)
```

  Derive the same traits as `ColumnDef` and `Statement` (`Debug, Clone, PartialEq`).
- **Parser rules:**
  - `ADD (a INT, b INT)` expands into one `AddColumn` per column, each with position `None`.
  - A column-level `UNIQUE` in an `ADD`/`MODIFY`/`CHANGE` definition becomes an extra `AddIndex { name: None, unique: true, columns: [col] }` right after that item. `column_def` already pushes an `IndexClause`; convert it.
  - A column-level `PRIMARY KEY` stays as `ColumnDef::primary_key = true`, and the engine reads it.
  - A second `ALGORITHM` or a second `LOCK` in one statement is a parse error, 1064.
  - `ALTER TABLE t` with no items parses to `items: vec![]`.
  - `ALTER` currently parses only `USER`. Extend `Parser::alter` to accept `TABLE`.
  - `Parser::rename` accepts `TABLE a TO b [, c TO d]`.

- [ ] **Step 1: Write the failing parser tests** `alter_table_forms` and `rename_table_forms`. Assert the AST of at least these statements:
  - `ALTER TABLE t ADD COLUMN c INT NOT NULL DEFAULT 0 AFTER b`
  - `ALTER TABLE t ADD (x INT, y TEXT)`
  - `ALTER TABLE db.t DROP c, MODIFY d VARCHAR(10) FIRST`
  - `ALTER TABLE t CHANGE COLUMN a b BIGINT UNIQUE`: gives `ChangeColumn` followed by `AddIndex{unique:true, columns:["b"]}`
  - `ALTER TABLE t RENAME COLUMN a TO b, ALTER COLUMN c SET DEFAULT 'x', ALTER d DROP DEFAULT`
  - `ALTER TABLE t ADD INDEX (a), ADD UNIQUE KEY u (a, b), ADD PRIMARY KEY (id), DROP KEY k, DROP PRIMARY KEY, RENAME INDEX i TO j`
  - `ALTER TABLE t RENAME TO u`, `ALTER TABLE t RENAME AS u` and `ALTER TABLE t RENAME u`
  - `ALTER TABLE t AUTO_INCREMENT = 100, ALGORITHM=INPLACE, LOCK EXCLUSIVE`
  - `ALTER TABLE t`
  - `RENAME TABLE a TO b, c TO d`

  Also assert parse errors (1064) for `ALTER TABLE t ALGORITHM=COPY, ALGORITHM=COPY`, `ALTER TABLE t ADD FULLTEXT (a)` and `ALTER TABLE t ENGINE=InnoDB`.
- [ ] **Step 2:** Run `CARGO test -p rustql-sql alter_table_forms rename_table_forms`. Expected: FAIL to compile (types missing).
- [ ] **Step 3:** Implement the AST types, the parser and `Display`. `Display` must round-trip: `parse(display(stmt)) == stmt` for every statement above. Add that as the test `alter_display_round_trips`.
- [ ] **Step 4: Engine placeholders.**
  - Classify `AlterTable` and `RenameTable` as `Kind::Ddl` in `session.rs`.
  - Dispatch both to `Err(unsupported("ALTER TABLE"))` / `unsupported("RENAME TABLE")` for now.
  - Add both to `names::write_targets`. For `RenameTable`, add every source and target. For `AlterTable`, add the table and any `RenameTable` target.
  - Add both to the `names` table scan, so `require_local` gives 1049 for another database.
  - In `privcheck`, require `Need::Table{Alter}` on the table for now. Task 6 finalises the privileges.
- [ ] **Step 5:** Run `CARGO test --workspace`. Expected: PASS.
- [ ] **Step 6:** Commit `feat(sql): ALTER TABLE and RENAME TABLE syntax`.

### Task 2: Instant defaults in the catalog, and short rows in every decoder

**Files:**
- Modify: `crates/engine/src/encoding.rs`, `crates/engine/src/catalog.rs`, and every caller of `decode_row`/`decode_row_into`: `catalog.rs`, `ddl.rs`, `dml.rs`, `index.rs`, `locking_scan.rs`, `query/exec.rs` and `vector/scan.rs`.
- Test: unit tests in `encoding.rs` and `catalog.rs`; `crates/engine/src/index_tests.rs` (or `database.rs` tests) for the Review Focus test.

**Interfaces:**
- Produces, in `catalog.rs`:
  - `Column` gains `pub instant: Option<Value>`. `Some(v)` means the column was added instantly, and a stored row that ends before it reads `v`. `None` means a regular column.
  - **Invariant:** the columns with `instant: Some` form a suffix of `columns`. Decoding a catalog entry that breaks this is `corrupt`.
  - The spec's "column count before the first instant add" is therefore the position where that suffix starts, computed rather than stored. It is equivalent to storing it, because only an instant add at the end creates instant columns, and every COPY clears them.
  - Catalog entries are written as `FORMAT_VERSION = 3`, with the instant default after each column's existing fields: one presence byte, then the value in `encode_row`'s single-value form. Versions 1 and 2 still decode, with `instant: None`.
  - Every existing `Column { … }` literal gets `instant: None`.
- Produces, in `encoding.rs`:

```rust
pub(crate) struct RowShape { types: Vec<DataType>, fill: Vec<Value> }
impl RowShape {
    pub(crate) fn of(def: &TableDef) -> RowShape; // fill = the instant suffix's values
    pub(crate) fn plain(types: Vec<DataType>) -> RowShape; // no short rows allowed
    pub(crate) fn types(&self) -> &[DataType];
    pub(crate) fn min(&self) -> usize; // types.len() - fill.len()
}
pub fn decode_row(bytes: &[u8], shape: &RowShape) -> Result<Vec<Value>>;
pub(crate) fn decode_row_into(bytes: &[u8], shape: &RowShape, out: &mut [ColumnBuilder]) -> Result<()>;
```

- **Decoding rules:**
  - A stored count `n` with `min ≤ n ≤ types.len()` decodes columns `0..n` from the bytes, then appends `fill[i - min]` for each `i` in `n..types.len()`.
  - Any other `n` is `corrupt("row column count does not match the table")`, as today.
  - `encode_row` is unchanged. Writers always pass full rows.
- Callers that build `types` from a `TableDef` switch to `RowShape::of(def)`. Only `catalog.rs`'s single-value decode uses `RowShape::plain`.
- Readers that hold a `types: Vec<DataType>` field (`locking_scan`, `query/exec`, `vector/scan`, `index.rs`) hold a `RowShape` instead.

- [ ] **Step 1: Write the failing unit tests.**
  - `encoding::tests::short_row_reads_fill`: encode a 2-value row. Decode it with a 4-type shape whose fill is `[Int(7), Null]`, and expect `[a, b, 7, NULL]`.
  - `encoding::tests::row_shorter_than_min_is_corrupt` and `row_longer_than_types_is_corrupt`.
  - `decode_row_into_fills_short_rows`: the same check through `decode_row_into`.
  - `catalog::tests::instant_default_round_trips`: put and get a def whose last two columns have `instant: Some(Int(0))` and `Some(Text(""))`.
  - `catalog::tests::v2_entry_still_decodes`: hand-encode a version 2 entry with the old writer's layout, kept as a test helper.
  - `catalog::tests::instant_columns_must_be_suffix`: a middle instant column decodes as corrupt.
- [ ] **Step 2:** Run `CARGO test -p rustql-engine short_row instant_default v2_entry`. Expected: FAIL to compile.
- [ ] **Step 3:** Implement `RowShape`, the decoder changes, `Column::instant` and the catalog v3 codec, and switch every caller.
- [ ] **Step 4: Write the failing Review Focus test** `update_short_row_through_index`. No `ALTER` exists yet, so build the short-row state directly:
  - create `t (id INT PRIMARY KEY, k INT, KEY (k))`;
  - insert 3 rows;
  - then, in test code, rewrite the catalog entry with an extra column `c INT` whose `instant: Some(Int(5))`, calling `catalog().put` in a transaction and then `forget_def`.

  Then assert:
  - `SELECT id, k, c FROM t ORDER BY id` shows `c = 5` on every row, with `rustql_vectorized` both ON and OFF;
  - `UPDATE t SET c = 9 WHERE k = 2` changes 1 row;
  - `SELECT c FROM t WHERE k = 2` returns 9;
  - `crate::index::check_indexes(&db, "t")` is OK.

  Put this helper in `test_util.rs` as `pub(crate) fn add_instant_column_for_test(db: &mut Database, table: &str, col: Column)`. Task 4 replaces its use with real SQL in slt, but the test stays.
- [ ] **Step 5:** Run `CARGO test --workspace`. Expected: PASS.
- [ ] **Step 6:** Commit `feat(engine): instant column defaults and short rows`.

### Task 3: The pure planner: apply items, validate, classify

**Files:**
- Create: `crates/engine/src/alter.rs`, registered in `lib.rs`.
- Modify: `crates/engine/src/ddl.rs`. Extract the `CREATE TABLE` checks so that both use them.
- Test: unit tests in `alter.rs`.

**Interfaces:**
- Consumes:
  - `AlterItem`, `ColumnPosition`, `AlterAlgorithm` and `AlterLock` (Task 1);
  - `Column::instant` (Task 2).
- Produces, in `ddl.rs` (extracted; `create_table` calls them, and its behaviour and errors are unchanged):

```rust
pub(crate) fn column_from_def(c: &ColumnDef, in_primary_key: bool) -> Result<Column>; // default coercion, 1067
pub(crate) fn validate_table(def: &TableDef) -> Result<()>; // 1068, 1075, 1071, 1170, 1060, index checks, check_def_size
```

- Produces, in `alter.rs`:

```rust
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum Algorithm { Instant, Inplace, Copy }
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum ColumnSource { Old(usize), Added }
#[derive(Debug)]
pub(crate) struct AlterPlan {
    pub def: TableDef,                 // the new definition; indexes to build have tree_meta PageId(0)
    pub algorithm: Algorithm,
    pub sources: Vec<ColumnSource>,    // one per new column, for COPY
    pub build_indexes: Vec<usize>,     // positions in def.indexes to build (INPLACE)
    pub drop_trees: Vec<PageId>,       // index trees to free at commit (INPLACE)
    pub new_name: Option<String>,      // RENAME TO, lowercased
    pub auto_increment: Option<u64>,
    pub stats: Vec<StatsChange>,       // applied after commit (Task 4)
}
pub(crate) fn plan_alter(old: &TableDef, items: &[AlterItem], table_is_empty: bool) -> Result<AlterPlan>;
```

  `StatsChange` is defined in `stats/mod.rs` in this task, so that the type exists; Task 4 applies it:

```rust
pub(crate) enum StatsChange {
    RenameTable { from: String, to: String },
    RenameColumn { table: String, from: String, to: String },
    RenameIndex { table: String, from: String, to: String },
    DropHistogram { table: String, column: String },
    Refresh { table: String },
}
```

- **Rules** (from the spec's Semantics):
  - Items apply in order to the working def, and later items see earlier ones.
  - **Each item's cost is decided by effect.** A `MODIFY` identical to the current column is INSTANT. A `CHANGE` whose only difference is the name is INSTANT.
  - **Instant add conditions:** no position other than after the last column; not `AUTO_INCREMENT`; not `primary_key`. The added column gets `instant: Some(default)`, where `default` is its `DEFAULT`, else NULL if nullable, else the implicit value. The implicit value is `Int(0)` for integer types, `Double(0.0)` for DOUBLE and `Text("")` for text types. `DATE`/`DATETIME` has none: on a non-empty table this is the 1292 from Global Constraints, and on an empty table it is `Some(Null)`.
  - **A COPY plan clears every `instant`** (the rebuild writes full rows). INSTANT and INPLACE plans keep them.
  - Index and primary-key column positions are recomputed from names after the column list changes. A dropped column leaves every index, and an index left empty is dropped. An emptied primary key means a hidden row id.
  - `ALGORITHM`: if the requested algorithm is lower than needed, return the 1846 text. If it is higher, raise the plan's algorithm to it, so `ALGORITHM=COPY` makes a null rebuild. `LOCK=NONE|SHARED` gives its 1846.
  - **Stats changes to queue:**
    - `RenameTable`;
    - `RenameColumn` per column rename;
    - `RenameIndex` per index rename;
    - `DropHistogram` per dropped column, and per column whose type changes;
    - `Refresh` when the algorithm is COPY or an index is added or dropped.

- [ ] **Step 1: Write the failing unit tests** in `alter.rs`. Each builds a `TableDef` in code and calls `plan_alter`.
  - `algorithm_table`: one assertion per line of the spec's algorithm table, giving the expected `Algorithm`. For example:
    - `ADD COLUMN c INT` → Instant;
    - `ADD COLUMN c INT FIRST` → Copy;
    - `ADD COLUMN c INT AUTO_INCREMENT PRIMARY KEY` → Copy;
    - `MODIFY v VARCHAR(20)` from `VARCHAR(10)` → Inplace;
    - `MODIFY v VARCHAR(5)` → Copy;
    - `MODIFY v TEXT` → Inplace;
    - `MODIFY n INT NULL` from `NOT NULL` → Inplace;
    - `MODIFY n INT NOT NULL` from nullable → Copy;
    - the same `MODIFY` as the current column → Instant;
    - `RENAME INDEX` → Instant;
    - `DROP INDEX` → Inplace;
    - `ADD PRIMARY KEY` → Copy;
    - `AUTO_INCREMENT = 5` → Inplace;
    - `RENAME TO u` → Instant;
    - `ADD COLUMN c INT, ADD INDEX (c)` → Inplace.
  - `requested_algorithm_checks`: `ALGORITHM=INSTANT` with `DROP COLUMN` gives 1846 with the text `ALGORITHM=INSTANT is not supported for this operation. Try ALGORITHM=COPY.` `ALGORITHM=COPY` alone gives Copy. `ALGORITHM=INPLACE, RENAME COLUMN a TO b` gives Inplace.
  - `lock_checks`: `LOCK=NONE` gives the 1846 LOCK text, and `LOCK=EXCLUSIVE` is OK.
  - `items_see_earlier_items`: `ADD COLUMN c INT, ADD INDEX (c)` and `RENAME COLUMN a TO b, MODIFY b BIGINT` both succeed. `MODIFY b BIGINT, RENAME COLUMN a TO b` gives 1054 `Unknown column 'b' in 't'`.
  - `positions`: `ADD x INT FIRST` and `ADD x INT AFTER a` give the expected column order and `sources`. `AFTER nope` gives 1054.
  - `instant_defaults`: the nullable, `DEFAULT 3`, `NOT NULL INT`, `NOT NULL VARCHAR` and `NOT NULL DATE` cases, on an empty and on a non-empty table (the 1292 text).
  - `drop_column_fixes_indexes`:
    - dropping `b` from `KEY (a, b)` leaves `KEY (a)`;
    - dropping the only column of `KEY (b)` removes the index;
    - dropping the primary-key column gives `primary_key` empty;
    - dropping every column gives 1090.
  - `checks`: 1060, 1061, 1068, 1075 (e.g. `DROP PRIMARY KEY` on an `AUTO_INCREMENT` key), 1091 for `DROP INDEX nope` and `DROP PRIMARY KEY` with none, 1176, and 1067.
  - `stats_changes`: rename column and index, drop column, and COPY all queue the listed `StatsChange`s.
- [ ] **Step 2:** Run `CARGO test -p rustql-engine alter::`. Expected: FAIL to compile.
- [ ] **Step 3:** Extract `column_from_def` and `validate_table` from `create_table`, then implement `plan_alter`. Run `CARGO test --workspace` to confirm `CREATE TABLE`'s behaviour is unchanged (its slt files pass as they are).
- [ ] **Step 4:** Run `CARGO test --workspace`. Expected: PASS.
- [ ] **Step 5:** Commit `feat(engine): ALTER TABLE planner`.

### Task 4: Execute INSTANT and INPLACE, RENAME TABLE, and the stats queue

**Files:**
- Modify: `crates/engine/src/alter.rs`, `crates/engine/src/session.rs`, `crates/engine/src/stats/mod.rs`, `crates/engine/src/stats/store.rs`
- Create: `crates/engine/tests/slt/alter_table.slt`, `crates/engine/tests/slt/rename_table.slt`, `crates/engine/tests/slt/alter_algorithm.slt`
- Test: the slt files above, plus session tests in `alter.rs`.

**Interfaces:**
- Consumes: `plan_alter`, `AlterPlan` and `StatsChange` (Task 3); `RowShape` (Task 2).
- Produces:

```rust
impl Exec<'_> {
    pub(crate) fn alter_table(&mut self, table: &str, items: &[AlterItem]) -> Result<QueryResult>;
    pub(crate) fn rename_tables(&mut self, pairs: &[(String, String)]) -> Result<QueryResult>;
}
```

  - The session state gains `pub(crate) stats_at_commit: Vec<StatsChange>`. It is settled exactly like `forget_at_commit`: truncated on statement rollback, and applied after a durable commit by `Shared::apply_stats_change(&self, c: &StatsChange)`. Errors are dropped, because statistics are advisory.
  - `StatsStore` gains `rename(&mut self, from: &str, to: &str) -> Result<()>`.
  - The `RenameColumn`, `RenameIndex` and `DropHistogram` changes rewrite the table's stored `TableStats`.
  - `Refresh` calls `refresh_stats(table, true)`.
- `Exec::alter_table` for INSTANT/INPLACE:
  - build each tree in `build_indexes` with `fill_index`;
  - `drop_tree_at_commit` each tree in `drop_trees`;
  - apply `auto_increment` as `max(n, largest + 1)`, through `with_counters` and then persisting;
  - `RENAME TO`: remove the old catalog key and put under the new one, 1050 if it exists;
  - `catalog().put` the new def;
  - `forget_def` for the old name and the new name;
  - push `plan.stats` onto `stats_at_commit`.

  It returns `Affected { rows: 0 }`. COPY plans return `unsupported("ALTER TABLE ... COPY")` until Task 5. Wire `Statement::AlterTable` and `Statement::RenameTable` dispatch to these methods, resolving names with `names::local`.
- **The emptiness check for `plan_alter`:** the clustered tree has no first entry (`rows(Unbounded, Unbounded, Latest)` yields none).
- `rename_tables` applies the pairs in order, in the one DDL transaction:
  - 1146 (`names::no_such_table`) for a missing source;
  - 1050 for an existing target;
  - per pair, the catalog remove and put, `forget_def` for both names, and a queued `RenameTable`.
- The post-commit `refresh_stats` for `CreateIndex`/`DropIndex` in `session.rs` stays as it is. `ALTER` uses the queue instead.

- [ ] **Step 1: Write the failing slt files.**
  - `alter_table.slt`: each INSTANT and INPLACE action end to end, checking `DESCRIBE` and `SHOW INDEX` output and the data afterwards:
    - add a column at the end; insert rows before and after two instant adds, then `SELECT *`;
    - `SET DEFAULT` after an instant add: old rows keep the instant value, and new rows get the new default;
    - rename a column, then `SELECT` by its new name, with 1054 for the old one;
    - widen a VARCHAR, then insert a longer value;
    - turn NOT NULL into NULL;
    - add and drop an index, then rename one;
    - `AUTO_INCREMENT = 100`, then an insert gets 100; `AUTO_INCREMENT = 1` on a table holding 5 gives 6;
    - `ALTER TABLE t RENAME TO u`;
    - `ALTER TABLE t` with no items succeeds;
    - `ALTER TABLE t LOCK=EXCLUSIVE` alone succeeds and changes nothing.
  - `rename_table.slt`:
    - swap chain `RENAME TABLE a TO tmp, b TO a, tmp TO b` with data checks;
    - 1146 for a missing source; 1050 for an existing target;
    - after a failing second pair, the first pair is undone;
    - `RENAME TABLE other_db.t TO x` gives 1049.
  - `alter_algorithm.slt`: one statement per algorithm-table line with an explicit `ALGORITHM=INSTANT`, expecting success or `1846` with the exact text. Copy-only lines stay pending until Task 5: mark them with the slt runner's existing skip mechanism, or put them in Task 5's section of the file.
- [ ] **Step 2:** Run `CARGO test -p rustql-engine --test slt`. Expected: the new files FAIL.
- [ ] **Step 3:** Implement `alter_table` (INSTANT/INPLACE), `rename_tables`, the dispatch and the stats queue.
- [ ] **Step 4: Write the failing Rust tests** in `alter.rs`'s test module:
  - `alter_commits_open_transaction` (Review Focus 3): `BEGIN; INSERT INTO t VALUES (1); ALTER TABLE t ADD c INT; ROLLBACK;` then `SELECT COUNT(*)` gives 1 and the column `c` exists;
  - `rename_seen_by_other_session` (Review Focus 4): two sessions on one database; session B reads `t`, session A renames `t` to `u`, then B's `SELECT * FROM t` gives 1146 and `SELECT * FROM u` gives the rows;
  - `stats_follow_rename`: `ANALYZE TABLE t`, rename to `u`, and the stats for `u` exist (EXPLAIN shows estimates) while `t` has none;
  - `failed_rename_keeps_stats`: stats under `t` survive a `RENAME TABLE t TO u, x TO y` that fails with 1146.
- [ ] **Step 5:** Run `CARGO test --workspace`. Expected: PASS.
- [ ] **Step 6:** Commit `feat(engine): instant and in-place ALTER TABLE, RENAME TABLE`.

### Task 5: COPY rebuild

**Files:**
- Modify: `crates/engine/src/alter.rs`, `crates/engine/src/database.rs` (counter hand-over, if a helper is needed)
- Modify: `crates/engine/tests/slt/alter_table.slt` and `alter_algorithm.slt` (the COPY sections)
- Test: slt, plus Rust tests in `alter.rs`.

**Interfaces:**
- Consumes: `AlterPlan::sources` (Task 3); `Exec::alter_table` (Task 4); `types::coerce`; `fill_index`; `drop_tree_at_commit`; `with_counters`; `forget_counters`.
- Produces: `fn copy_rebuild(&mut self, old: &TableDef, plan: &mut AlterPlan) -> Result<u64>`, private to `alter.rs`, returning the number of rows copied.
- **Steps, all in the DDL transaction:**
  1. `BTree::create` the new clustered tree.
  2. Read the old tree with `ReadMode::Latest`, decoding with `RowShape::of(old)`, in clustered-key order, with a row counter starting at 1.
  3. Map each row by `sources`:
     - `Old(i)` → `coerce(v, &new_ty, &col.name, row)`, except that a NULL into a `NOT NULL` column is 1138;
     - `Added` → its `DEFAULT`, else NULL if nullable, else the implicit value. DATE/DATETIME use the same 1292 as Task 3.
  4. AUTO_INCREMENT: if the new def has an `AUTO_INCREMENT` column that the old def did not (an added column, or `auto_increment` turned on), run the spec's counter: a running value from 1; a `0`/NULL takes it and increments it; a non-zero `v` keeps `v` and moves the counter to at least `v + 1`.
  5. Compute the new clustered key: from the new `primary_key` columns, or the next hidden row id from 1 when `primary_key` is empty. Insert; a key that exists is 1062 `Duplicate entry '…' for key '{table}.PRIMARY'`, in the existing message format.
  6. Rebuild every secondary index of the new def into a new tree with `fill_index`, with 1062 on `UNIQUE` violations.
  7. Carry the counters over:
     - read the old table's live counters with `with_counters(old)`;
     - set `def.next_auto_inc` to the larger of the old counter and the running AUTO_INCREMENT value;
     - set `def.next_row_id` to the new hidden-id counter;
     - call `forget_counters(old.tree_meta)`.
  8. `catalog().put` the new def with the new tree ids, then `drop_tree_at_commit` the old clustered tree and every old index tree.
  9. Return the count. `alter_table` returns `Affected { rows: count }`.

- [ ] **Step 1: Write the failing slt** in the COPY sections of `alter_table.slt` and `alter_algorithm.slt`:
  - add a column `FIRST` and `AFTER`, and drop a column, checking data order;
  - `MODIFY` INT to BIGINT, VARCHAR to INT (`'12'` → 12; `'x'` gives 1366 at the right row), and narrowing VARCHAR (1406 `at row 2`);
  - NULL to NOT NULL with a NULL present gives 1138;
  - `ADD PRIMARY KEY (k)` with duplicates gives 1062; without duplicates, rows come back in the new key order;
  - `DROP PRIMARY KEY` gives hidden row ids, and the rows stay readable and updatable;
  - `ADD id INT AUTO_INCREMENT PRIMARY KEY FIRST` numbers existing rows 1..n, and the next insert gets n+1;
  - `MODIFY k INT AUTO_INCREMENT` on a primary key holding 0, 5 and 0 gives 1, 5, 6 in key order; a later clash gives 1062;
  - `ALTER TABLE t ALGORITHM=COPY` alone reports the affected count equal to the row count, and every row is unchanged;
  - affected-row counts appear in the slt as `statement ok` count checks, if the runner supports them, or in Rust tests if it does not;
  - every 1846 line for copy-only actions.
- [ ] **Step 2:** Run `CARGO test -p rustql-engine --test slt`. Expected: the COPY sections FAIL.
- [ ] **Step 3:** Implement `copy_rebuild`.
- [ ] **Step 4: Write the failing Rust tests:**
  - `copy_clears_short_rows`:
    - make a table with two instant columns and rows of three widths;
    - run `ALGORITHM=COPY`;
    - check that every stored row's count equals the column count, by reading raw bytes through the tree, and that `instant` is `None` on every column.
  - `failed_copy_leaves_old_trees`:
    - 200 rows; `ALTER TABLE t MODIFY u INT UNIQUE`, where only the last row duplicates;
    - it fails with 1062;
    - the table reads exactly as before, `check_indexes` passes, and the new trees' pages were freed: the pool's page count or free list is back to where it was, using whatever allocation count `storage` exposes, or at least the same `ALTER` without the duplicate succeeds.
  - `modify_reencodes_index_keys` (Review Focus 2):
    - `KEY (c)` on an INT holding 9 and 10; `MODIFY c VARCHAR(5)`;
    - then `SELECT c FROM t ORDER BY c` gives `10, 9`;
    - `WHERE c = '9'` uses the index (EXPLAIN) and returns one row; `check_indexes` passes.
  - `drop_column_narrowing_unique_fails` (Review Focus 5):
    - `UNIQUE (a, b)` with rows (1,1) and (1,2); `DROP COLUMN b` gives 1062;
    - `DESCRIBE` and `SHOW INDEX` are unchanged, and `check_indexes` passes.
  - `copy_counts_rows`: `Affected { rows: 3 }` for a 3-row COPY, and 0 for an instant add.
- [ ] **Step 5:** Run `CARGO test --workspace`. Expected: PASS.
- [ ] **Step 6:** Commit `feat(engine): ALTER TABLE copy rebuild`.

### Task 6: Privileges and the grant-table guard

**Files:**
- Modify: `crates/engine/src/privcheck.rs`, `crates/engine/src/connection.rs`
- Test: `crates/engine/tests/accounts.rs` (or the existing privilege test module), and `connection.rs` tests.

**Interfaces:**
- Consumes: `Statement::AlterTable` and `Statement::RenameTable` (Task 1).
- Produces:
  - `Need::TableAny { privileges: Vec<Priv>, db: String, table: String }`, satisfied when any one of the listed privileges is held at table, database or global level. The 1142 message names the first privilege in the list.
  - The `privcheck` rules:
    - **`AlterTable`:** if every item is `AddIndex`, `DropIndex`, `Algorithm` or `Lock` (with at least one index item), it needs `TableAny { [Alter, Index] }`. Otherwise it needs `Table { Alter }`. If it has a `RenameTable(new)` item, it also needs `Drop` on the old table, and `Create` and `Insert` on `new`.
    - **`RenameTable`:** per pair, `Alter` and `Drop` on the source, and `Create` and `Insert` on the target.
  - `Connection::guard`: `AlterTable` whose table, or whose `RenameTable` target, is a grant table, and `RenameTable` with any grant-table source or target, give `system_schema_error()` (3552). The guard's existing conditions apply: current database `mysql`, accounts enabled.

- [ ] **Step 1: Write the failing tests:**
  - `alter_needs_alter`: an account with only `SELECT` gets 1142 for `ALTER TABLE d.t ADD c INT`; with `ALTER` it succeeds.
  - `index_only_alter_passes_with_index`: an account with `INDEX` can `ALTER TABLE t ADD INDEX (a)` and `DROP INDEX`, but gets 1142 for `ADD c INT`.
  - `rename_needs_four_privileges`: an account missing any one of `ALTER`, `DROP`, `CREATE`, `INSERT` gets 1142. One test case per missing privilege; with all four it succeeds.
  - `grant_tables_refuse_alter`: with accounts enabled and `USE mysql`, each of `ALTER TABLE user ADD c INT`, `ALTER TABLE user RENAME INDEX a TO b`, `RENAME TABLE user TO u`, `RENAME TABLE t TO user`, and `ALTER TABLE t RENAME TO db` (when `db` is a grant table) gives 3552.
- [ ] **Step 2:** Run the new tests. Expected: FAIL.
- [ ] **Step 3:** Implement `Need::TableAny`, the rules and the guard.
- [ ] **Step 4:** Run `CARGO test --workspace`. Expected: PASS.
- [ ] **Step 5:** Commit `feat(engine): ALTER TABLE privileges and grant-table guard`.

### Task 7: Crash safety, engine parity and wire tests

**Files:**
- Modify: `crates/engine/src/database.rs` (tests module), `crates/engine/src/vector_tests.rs`, `crates/server/tests/queries.rs`
- Test: the files above.

**Interfaces:**
- Consumes: everything above; `SimDisk`, `open_sim`, `crash_and_reopen`, `check_indexes` and `ids`, all existing in `database.rs`'s tests.

- [ ] **Step 1: Write the crash tests** in `database.rs`:
  - `alter_copy_crash_is_atomic`:
    - for `n in 0..12` (spread failure points with `n * 7`, so they reach deep into the copy), use a `SimDisk`;
    - a table `t (id INT PRIMARY KEY, v VARCHAR(10), KEY (v))` with 3000 rows, enough for multiple pages, then `close` and reopen through `crash_and_reopen` so the setup is durable;
    - `set_fail_after(Some(n*7))`; run `ALTER TABLE t MODIFY v VARCHAR(20), ADD w INT FIRST`;
    - then `crash_and_reopen`.

    After recovery, either:
    - the ALTER succeeded (`DESCRIBE` shows `w` first and `v varchar(20)`); or
    - it did not (the old definition).

    In both cases all 3000 ids are present, `check_indexes(&db, "t")` is OK, and running the same `ALTER` again succeeds (or is a no-op COPY if it already applied).
  - `instant_add_crash_is_atomic`: the same shape with `ALTER TABLE t ADD c INT DEFAULT 4`. After recovery, either no `c` column, or every row reads `c = 4`.
  - `rename_crash_is_atomic`: `RENAME TABLE a TO tmp, b TO a, tmp TO b` under failure points. After recovery, the two tables hold either their original or their swapped contents, never a missing table.
- [ ] **Step 2: Write the parity test** `altered_tables_scan_same` in `vector_tests.rs`:
  - one table altered by instant add twice with rows between, one altered by COPY, one by INPLACE index add;
  - for each, run `SELECT *`, a filtered `SELECT`, `GROUP BY`, a join between two of them, and `ORDER BY` a new column, with `rustql_vectorized` ON and OFF, and assert identical rows (`rows(…)` helper).
- [ ] **Step 3: Write the wire test** `alter_table_over_the_wire` in `crates/server/tests/queries.rs`:
  - over a client connection, `ALTER TABLE t ADD c INT` returns an OK packet with affected rows 0;
  - `ALTER TABLE t MODIFY c BIGINT FIRST` on 3 rows returns affected rows 3;
  - `SELECT c FROM t` column metadata shows the BIGINT type byte (`08`), using the same assertion style as `function_column_metadata`.
- [ ] **Step 4:** Run `CARGO test --workspace`. Expected: PASS. If a crash test finds a real atomicity bug, fix it in `alter.rs` with the failing seed as the regression test, and note it in the report.
- [ ] **Step 5:** Commit `test: ALTER TABLE crash safety, engine parity and wire`.

### Task 8: README

**Files:**
- Modify: `README.md`

- [ ] **Step 1:** Add a section `### Changing tables` after `### Built-in functions`. It covers:
  - the supported `ALTER TABLE` and `RENAME TABLE` syntax, in short form;
  - the algorithm table, copied from the spec;
  - `ALGORITHM=` and `LOCK=` with an example 1846;
  - instant `ADD COLUMN` and how short rows read instant defaults;
  - the differences from InnoDB:
    - the copy is undo-logged, so its undo log is as big as the table;
    - instant add works only at the end, and instant drop is not supported (8.0.12–8.0.28 behaviour);
    - `LOCK=NONE`/`SHARED` are refused, and other sessions wait;
    - no `KILL QUERY`;
    - table privileges don't move on rename;
  - the privilege rules.

  Add milestone 12 to the Roadmap list.
- [ ] **Step 2:** Run `CARGO test --workspace` (slt files that embed README examples, if any, still pass). Expected: PASS.
- [ ] **Step 3:** Commit `docs: ALTER TABLE`.
