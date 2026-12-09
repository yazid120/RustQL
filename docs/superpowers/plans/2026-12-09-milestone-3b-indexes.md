# Milestone 3b — Secondary Indexes Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Secondary and `UNIQUE` indexes stored as B+trees, maintained on every write, and used by the planner (primary-key and index lookups, range scans, index nested-loop joins), visible in `EXPLAIN`.

**Architecture:** An index is a B+tree whose key is `encode_key(indexed values) ++ ck` and whose value is `ck` (the row's clustered key). Catalog entries move to format version 2 with an index list. DDL builds/destroys index trees; DML keeps them in step inside its existing validate-then-write phases. The planner gains an `IndexScan` access path and an `IndexNestedLoopJoin`.

**Tech Stack:** Rust 2024, std only.

**Spec:** `docs/superpowers/specs/2026-12-09-milestone-3b-indexes-design.md` (binding, including "Settled after the builder check"). Background: `docs/superpowers/specs/2026-12-08-milestone-3a-queries-design.md`.

## Global Constraints

- ZERO external crates in every crate, including dev-dependencies.
- No storage-crate change. File header format version stays 1. Catalog entries: decode versions 1 and 2, always encode version 2.
- No `unwrap()`/`expect()`/`panic!`/indexing that can panic on paths reachable from SQL text or file contents.
- Error text: MySQL wording and numbers exactly as the spec quotes them; engine errors display as `ERROR <code>: <message>`. Duplicate key text: `Duplicate entry '<values joined by ->' for key '<index name>'` (unqualified, like the existing `'PRIMARY'`).
- An index never changes query results; only literals (optionally under unary minus) that convert exactly to the column type drive an index.
- Every existing `.slt` file and unit test keeps passing, except the 3a plan-shape expectations the spec names as changing (`explain.slt`, the `explain.rs` unit test, `plan.rs` `hash_join_from_on` and the `JOIN s ON s.code = u.name` case) — those are rewritten in Task 6 with hash-join coverage kept.
- Shell setup: `export PATH="$HOME/.cargo/bin:$PATH"` (bash).
- Verification: every task ends with `cargo check --workspace --all-targets`, `cargo clippy --workspace --all-targets -- -D warnings`, `cargo fmt --all -- --check` clean, and `cargo test --workspace --no-fail-fast`. Windows Smart App Control intermittently blocks test binaries (os error 4551); retry with a fresh `--target-dir` (e.g. `/c/temp/rql-<n>`) until the engine lib and slt binaries have run on the final tree, and report exactly what ran. Desk-check anything that could not run.
- Commit messages end with `Co-Authored-By: Claude Opus 5.5 <noreply@anthropic.com>`.

## Review Focus

1. **UPDATE that changes a primary key of a row with secondary indexes**: the index entries must follow the row (new `ck`), so lookups still find it and the consistency check passes. (Task 4 unit test `pk_change_moves_index_entries`)
2. **Text range bounds and prefixes**: `WHERE name >= 'a' AND name < 'b'` through an index returns `'a'`, `'ab'`, `'a\0'`-free strings like `'az'`, and excludes `'b'`; `WHERE name = 'a'` does not return `'ab'`. (Task 5 slt in `index_scans.slt`)
3. **Temporal literals**: `WHERE d = '2024-01-01'` on an indexed DATE column uses the index and finds the row; on an indexed DATETIME column it finds midnight rows only. (Task 5 slt)
4. **Tables without a primary key**: an index on a table with the hidden row id finds the right rows, and `DELETE` removes their entries. (Task 4 unit test `hidden_row_id_index`)
5. **Drop and recreate**: `DROP TABLE t` then `CREATE TABLE t` with indexes, insert, reopen the file — no stale index entries, queries correct. (Task 7 persistence test `drop_recreate_reopen_with_indexes`)

---

## File Structure

```
crates/sql/src/ast.rs          CreateIndex, IndexClause; CreateTable.indexes; Statement::{CreateIndex, DropIndex, ShowIndex}
crates/sql/src/parser.rs       CREATE [UNIQUE] INDEX, DROP INDEX, inline/table-level UNIQUE/INDEX/KEY, SHOW INDEX; reserve INDEX, UNIQUE
crates/engine/src/catalog.rs   IndexDef, TableDef.indexes, catalog format v2 (reads v1)
crates/engine/src/index.rs     index keys and entries, byte bounds, exact value conversion, consistency check (test helper)
crates/engine/src/ddl.rs       index validation/naming, CREATE/DROP INDEX, DROP TABLE frees index trees, SHOW INDEX, DESCRIBE UNI/MUL
crates/engine/src/dml.rs       index maintenance and UNIQUE checks in INSERT/UPDATE/DELETE
crates/engine/src/query/access.rs  access-path choice for one table
crates/engine/src/query/plan.rs    Plan::IndexScan, Plan::IndexNestedLoopJoin wiring
crates/engine/src/query/exec.rs    IndexScan and IndexNestedLoopJoin operators
crates/engine/src/query/explain.rs new EXPLAIN lines
crates/engine/tests/slt/{indexes,unique,index_scans}.slt
crates/engine/tests/slt.rs or src tests  equivalence + persistence tests
README.md
```

---

### Task 1: Catalog v2 and the index key module

**Files:**
- Modify: `crates/engine/src/catalog.rs`, `crates/engine/src/lib.rs`
- Create: `crates/engine/src/index.rs`

**Interfaces:**
- Produces in `catalog.rs`:
  ```rust
  #[derive(Debug, Clone, PartialEq)]
  pub struct IndexDef { pub name: String, pub unique: bool, pub columns: Vec<usize>, pub tree_meta: PageId }
  // TableDef gains: pub indexes: Vec<IndexDef>   (creation order)
  ```
  `FORMAT_VERSION` becomes 2; `encode` appends `u16 count`, then per index: name (string), unique (u8 0/1), `u16` column count + `u16` positions, tree meta (u64 LE). `decode` accepts 1 (indexes empty) and 2; out-of-range column positions → the existing `corrupt(...)` error. Every existing constructor of `TableDef` gets `indexes: Vec::new()`.
- Produces in `index.rs` (`pub(crate)`):
  ```rust
  pub(crate) fn index_values(idx: &IndexDef, row: &[Value]) -> Vec<Value>;
  pub(crate) fn entry_key(idx: &IndexDef, row: &[Value], ck: &[u8]) -> Vec<u8>; // encode_key(index_values) ++ ck
  pub(crate) fn has_null(values: &[Value]) -> bool;
  pub(crate) fn prefix_successor(p: &[u8]) -> Option<Vec<u8>>; // smallest byte string > every string starting with p; None if p is all 0xFF
  pub(crate) fn exact(v: &Value, ty: &DataType) -> Option<Value>;
  // exact conversion: Int → Int for TinyInt/Boolean/Int/BigInt (range-checked like coerce) and → Double for Double;
  // Double → Double for Double, → Int for integer types only if integral and in range; Text → Text for Varchar/Text;
  // Date/DateTime/Text-that-parses → Date for Date (DateTime only at midnight) and → DateTime for DateTime; Null → Null; else None
  pub(crate) struct KeyRange { pub lower: Bound<Vec<u8>>, pub upper: Bound<Vec<u8>> }
  pub(crate) fn key_range(eq: &[Value], lower: Option<(&Value, bool)>, upper: Option<(&Value, bool)>) -> KeyRange;
  // byte bounds over entries whose leading values equal `eq` and whose next value is within the bounds (bool = inclusive).
  // With no bound on a side, that side is the eq-prefix bound. A lower bound never admits NULL (start above the NULL tag).
  ```
- `key_range` rules (encoded bytes, `p = encode_key(eq)`, `b = encode_key(eq ++ [v])`): inclusive lower `Included(b)`; exclusive lower `Included(prefix_successor(b))`; inclusive upper `Excluded(prefix_successor(b))` (Unbounded if None); exclusive upper `Excluded(b)`; no lower → `Included(p ++ [TAG_NULL+1])` when an upper exists (exclude NULL), else `Included(p)`; no upper → `Excluded(prefix_successor(p))`. Expose `TAG_NULL` from `encoding.rs` as `pub(crate)` if needed.

- [ ] **Step 1: Failing tests** in `catalog.rs`: `v2_roundtrip_with_indexes` (two indexes, one unique multi-column → decode(encode) equal); `decodes_v1_entries` (hand-build v1 bytes by encoding a def with no indexes, set byte 0 to 1, drop the trailing `u16 0` count → decodes with `indexes == []`); `bad_index_column_is_corrupt`.
- [ ] **Step 2: Failing tests** in `index.rs`: `entry_key_is_prefix_ordered` (for idx on text col: `entry_key("a",ck1) < entry_key("ab",ck0)`; `encode_key(["a"])` is a prefix of `entry_key("a", ck)`); `prefix_successor_cases` (`[1,2] → [1,3]`, `[1,0xFF] → [2]`, `[0xFF] → None`); `exact_conversions` (`Int 3`→INT ok, `Double 2.5`→INT None, `Double 3.0`→INT `Int 3`, `Int 3`→DOUBLE `Double 3.0`, `Text "2024-01-01"`→DATE ok, `Text "2024-01-01 10:00:00"`→DATE None, `Text "x"`→INT None, `Int 300`→TINYINT None); `key_range_contains` (build a sorted list of encoded `entry_key`s for ints `NULL,-5,0,3,7` with ck suffixes and assert which fall in the range for: `= 3`, `> 0`, `>= 0 AND < 7`, `< 3` (NULL excluded), no bounds with `eq=[]`).
- [ ] **Step 3: Run** `cargo test -p rustql-engine --lib catalog index` — FAIL. **Step 4: Implement.** **Step 5: Run** + check/clippy/fmt.
- [ ] **Step 6: Commit** `feat(engine): catalog v2 with index definitions; index key helpers`

---

### Task 2: SQL syntax for indexes

**Files:** Modify `crates/sql/src/ast.rs`, `crates/sql/src/parser.rs`; engine compile shim in `crates/engine/src/database.rs`

**Interfaces:**
- Produces:
  ```rust
  pub struct IndexClause { pub name: Option<String>, pub unique: bool, pub columns: Vec<String> }
  // CreateTable gains: pub indexes: Vec<IndexClause>   — source order; a column-level UNIQUE is pushed
  //   (name None, unique true, columns [col]) when its column definition is parsed.
  pub struct CreateIndex { pub name: String, pub table: String, pub unique: bool, pub columns: Vec<String> }
  Statement::CreateIndex(CreateIndex)
  Statement::DropIndex { name: String, table: String }
  Statement::ShowIndex(String)
  ```
- Grammar: `CREATE [UNIQUE] INDEX name ON t (col, ...)`; `DROP INDEX name ON t`; column constraint `UNIQUE [KEY]` (any order with other constraints); table elements `UNIQUE [INDEX|KEY] [name] (cols)` and `{INDEX|KEY} [name] (cols)`; `SHOW {INDEX|INDEXES|KEYS} {FROM|IN} t`. `INDEX` and `UNIQUE` join the reserved list (`KEY` already is). `INDEXES`, `KEYS` are not reserved.
- Engine shim until Task 3: the three new statements return `Error::sql(1235, "This version of RustQL doesn't yet support 'indexes'")`; `CREATE TABLE` with non-empty `indexes` returns the same.

- [ ] **Step 1: Failing parser tests**: `create_index_forms` (`CREATE UNIQUE INDEX ux ON t (a, b)` → unique, cols `[a,b]`; `CREATE INDEX i ON t (a)`); `drop_index`; `show_index_forms` (`SHOW INDEX FROM t`, `SHOW KEYS IN t`, `SHOW INDEXES FROM t` → `ShowIndex("t")`); `create_table_index_clauses_in_source_order` (`CREATE TABLE t (a INT UNIQUE, b INT, INDEX ib (b), UNIQUE KEY (a, b), KEY (b))` → indexes `[{None,true,[a]}, {Some(ib),false,[b]}, {None,true,[a,b]}, {None,false,[b]}]`); `index_errors` (`CREATE INDEX ON t (a)`, `CREATE INDEX i ON t ()`, `CREATE INDEX i t (a)` → Err); `index_is_reserved` (`CREATE TABLE t (index INT)` → Err; `` `index` `` ok).
- [ ] **Step 2: Run** — FAIL. **Step 3: Implement** (+ shim). **Step 4: Run** + check/clippy/fmt; all existing tests pass.
- [ ] **Step 5: Commit** `feat(sql): CREATE/DROP INDEX, UNIQUE and INDEX clauses, SHOW INDEX`

---

### Task 3: Index DDL, SHOW INDEX, DESCRIBE

**Files:** Modify `crates/engine/src/ddl.rs`, `crates/engine/src/database.rs`, `crates/engine/src/index.rs`; Create `crates/engine/tests/slt/indexes.slt`

**Interfaces:**
- Consumes: Task 1 `IndexDef`, `entry_key`, `has_null`; Task 2 AST.
- Produces:
  ```rust
  impl Database {
      pub(crate) fn create_index(&mut self, ci: &CreateIndex) -> Result<QueryResult>;
      pub(crate) fn drop_index(&mut self, name: &str, table: &str) -> Result<QueryResult>;
      pub(crate) fn show_index(&self, table: &str) -> Result<QueryResult>;
  }
  // index.rs
  pub(crate) fn validate_index(def: &TableDef, name: Option<&str>, unique: bool, cols: &[String]) -> Result<(String, Vec<usize>)>;
  // name resolution + all checks of the spec's "Index rules and errors" table except duplicates-in-data
  pub(crate) fn unique_violation(idx: &IndexDef, row: &[Value]) -> Error; // the 1062 text with idx.name
  #[cfg(test)] pub(crate) fn check_indexes(db: &Database, table: &str) -> Result<()>;
  // every row has exactly one entry per index (key = entry_key(row, ck), value = ck), every entry's ck fetches a row whose values match, unique indexes hold no non-NULL repeats
  ```
- Rules (spec table + settled): auto name = first column's name as written, then `<col>_2`, `_3`…; names compare case-insensitively; `PRIMARY` → 1280; duplicate name → 1061; unknown column → 1072; repeated column → 1060; TEXT → 1170; > 16 columns → 1070 `Too many key parts specified; max 16 parts allowed`; worst-case key = Σ key_size(index cols) + clustered-key size (primary key via existing `key_size`, or 7 for the hidden row id: 1 tag + 6) > 1024 → 1071; > 64 indexes → 1069; encoded definition too large for a catalog entry (check `def.encode().len()` against the same limit the catalog put enforces, before creating any tree) → 1118 (`row_too_large()`).
- `CREATE TABLE`: validate every clause in source order before creating any tree, then create table tree and index trees; on any later failure destroy all of them.
- `CREATE INDEX` on existing rows: create the tree, scan the table inserting `entry_key → ck`; a unique index first checks each row (skip rows with NULL in index values) against a prefix probe and fails with 1062 on the second occurrence (first row in key order wins as "existing"); on failure destroy the new tree, catalog unchanged. Then `catalog.put`, flush.
- `DROP INDEX`: unknown or `PRIMARY` → 1091 `Can't DROP 'x'; check that column/key exists`; remove from def, `catalog.put`, flush, destroy tree. `DROP TABLE`: destroy index trees after the table tree (after the catalog removal + flush, as today).
- `SHOW INDEX` columns and rows exactly per spec; `DESCRIBE` Key: `PRI` > `UNI` (sole column of a unique index) > `MUL` (first column of any index) > empty.
- `CREATE INDEX`/`DROP INDEX` are write statements (flush path); `SHOW INDEX` is read-only.

- [ ] **Step 1: Failing unit tests** (ddl.rs or index.rs): `auto_names` (`CREATE TABLE t (a INT UNIQUE, b INT, KEY (a), INDEX (a))` → names `a`, `a_2`, `a_3`); `index_errors` (one assertion per error row incl. 1070 with 17 columns and 1071 with `VARCHAR(255)` ×2 on a VARCHAR(255) PK table); `create_unique_index_on_duplicates_changes_nothing` (1062, `show_index` unchanged, `reachable_pages` / free list back to before is not required — assert catalog unchanged and `check_indexes` ok); `drop_index_frees_and_forgets`.
- [ ] **Step 2: Failing slt** `indexes.slt`: CREATE TABLE with all clause forms then `SHOW INDEX FROM t` exact rows; `DESCRIBE` PRI/UNI/MUL; every error row of the spec table; `DROP INDEX` then SHOW; `CREATE INDEX` on a populated table then a successful `SELECT` (results unchanged); `DROP INDEX PRIMARY ON t` → 1091; table without PK shows no `PRIMARY` rows.
- [ ] **Step 3: Run** — FAIL. **Step 4: Implement**, removing the Task 2 shim. **Step 5: Run** + check/clippy/fmt.
- [ ] **Step 6: Commit** `feat(engine): CREATE/DROP INDEX, index clauses in CREATE TABLE, SHOW INDEX`

---

### Task 4: Keeping indexes in step; UNIQUE on writes

**Files:** Modify `crates/engine/src/dml.rs`, `crates/engine/src/index.rs`; Create `crates/engine/tests/slt/unique.slt`

**Interfaces:**
- Consumes: Task 1 helpers, Task 3 `unique_violation`, `check_indexes`.
- Produces in `index.rs`:
  ```rust
  pub(crate) fn insert_entries(db: &Database, def: &TableDef, row: &[Value], ck: &[u8]) -> Result<()>;
  pub(crate) fn delete_entries(db: &Database, def: &TableDef, row: &[Value], ck: &[u8]) -> Result<()>;
  pub(crate) fn unique_conflict(db: &Database, idx: &IndexDef, values: &[Value], ignore: &dyn Fn(&[u8]) -> bool) -> Result<bool>;
  // true if a stored entry with these (non-NULL) values exists whose ck is not ignored
  ```
- INSERT phase 1: for each unique index and each new row without NULL index values: conflict with stored entries (`ignore` nothing) or with an earlier row of the same statement → `unique_violation`. Order of checks per row: primary key first (existing behaviour), then unique indexes in creation order. Phase 2: write row, then `insert_entries`.
- UPDATE phase 1 (spec): for each unique index, new values of changed rows must not repeat each other (non-NULL) and must not hit a stored entry whose ck belongs to a row NOT being updated (`ignore` = cks of the updated rows' old keys). Phase 2: for each changed row `delete_entries(old row, old ck)` then, after all old keys are removed and new rows written (existing order), `insert_entries(new row, new ck)`. Only rows whose indexed values or ck changed need touching; touching all changed rows is acceptable.
- DELETE: `delete_entries` per removed row (ck = the stored key).
- Hidden row id tables: ck is the row-id key the row is stored under.

- [ ] **Step 1: Failing unit tests** (dml.rs, each ending with `check_indexes` on every touched table): `insert_maintains_indexes`; `unique_insert_conflict_changes_nothing` (3-row INSERT, row 3 duplicates a stored email → 1062 `Duplicate entry 'a@x' for key 'email'`, table and index unchanged); `unique_within_statement`; `nulls_do_not_conflict` (two rows `NULL` in a unique column ok); `multi_column_duplicate_text` (`Duplicate entry '1-x' for key 'ab'`); `update_swap_succeeds` (`u` in {1,2}, `UPDATE t SET u = 3 - u` ok, values swapped); `update_conflict_changes_nothing`; **`pk_change_moves_index_entries`** (Review Focus 1: `UPDATE t SET id = id + 10`, then index lookup via `check_indexes` and a `WHERE` on the indexed column returns the moved rows); `delete_removes_entries`; **`hidden_row_id_index`** (Review Focus 4: table without PK, index on `b`, insert/delete, `check_indexes` ok).
- [ ] **Step 2: Failing slt** `unique.slt`: inline `UNIQUE` column; duplicate INSERT 1062 exact text; multi-row INSERT atomicity (count unchanged); UPDATE to a duplicate 1062 and unchanged; swap succeeds; NULLs allowed; `CREATE UNIQUE INDEX` over existing duplicates 1062.
- [ ] **Step 3: Run** — FAIL. **Step 4: Implement.** **Step 5: Run** + check/clippy/fmt.
- [ ] **Step 6: Commit** `feat(engine): maintain indexes on INSERT/UPDATE/DELETE; enforce UNIQUE`

---

### Task 5: Index access paths (lookup and range scan)

**Files:** Create `crates/engine/src/query/access.rs`, `crates/engine/tests/slt/index_scans.slt`; Modify `crates/engine/src/query/{plan.rs,exec.rs,explain.rs,mod.rs}`

**Interfaces:**
- Consumes: Task 1 `exact`, `key_range`; `TableDef.indexes`.
- Produces:
  ```rust
  // plan.rs
  pub(crate) enum IndexChoice { Primary, Secondary(usize) }
  pub(crate) struct Bound1 { pub value: Value, pub inclusive: bool }
  Plan::IndexScan { table: TableDef, label: String, index: IndexChoice, single_row: bool,
                    eq: Vec<(String /*column as written*/, Value)>, lower: Option<Bound1>, upper: Option<Bound1> }
  // access.rs
  pub(crate) fn choose_access(table: &BoundTable, conds: Vec<Expr>) -> (Plan /* IndexScan or TableScan */, Vec<Expr> /* remaining conds */);
  ```
  `plan_from` calls `choose_access` for each table's pushed conjuncts in place of building `TableScan` directly, then wraps the remaining conjuncts with `filtered` as today. `Plan::scope()` for `IndexScan` equals the `TableScan` scope.
- Usable conjunct shapes (spec "Access paths"): `col = lit`, `lit = col`, `col < <= > >= lit` (and mirrored), `col BETWEEN lit AND lit` (not negated), `col IS NULL` (eq NULL); `col` a column of this table (qualified by its label); `lit` = `Expr::Literal` or `Unary{Neg, Literal Int|Double}` — anything else is not usable. The literal is turned into a `Value` and passed through `exact(v, column type)`; `None` → not usable. `= NULL` (literal NULL with `=`) is not usable (stays a filter, always false).
- Choice rules 1–5 exactly as the spec; "equality prefix" = leading index columns each having a usable `=`/`IS NULL` conjunct; the range is taken from conjuncts on the next column (combine one lower and one upper; with several, use the first of each in source order; the others stay filters). `single_row` true for rules 1–2. Consumed conjuncts are removed from the returned list.
- Executor `IndexScan`: Primary → `tree.range(key_range(...))` over the table tree, decode rows. Secondary → range over the index tree, for each entry `table_tree.get(value)`; `None` → `Error::sql(1105, "Unknown error: index entry without row")`. Must stream (no materialization).
- EXPLAIN (spec table): `-> Single-row index lookup on <label> using <PRIMARY|name> (<label>.<col> = <lit>, ...)`; `-> Index lookup on ... (...)`; `-> Index range scan on <label> using <index> over (<range>)` with eq parts `<label>.<col> = <lit>` joined by ` AND `, then `<lo> < <label>.<col>`, `<label>.<col> <= <hi>`, or `<lo> <= <label>.<col> < <hi>` (operators per inclusivity). Literals print like the expression printer (`'x'` for text; DATE/DATETIME print quoted). IS NULL prints `= NULL`.

- [ ] **Step 1: Failing unit tests** in `access.rs` (tables: `t(id INT PK, a INT, b VARCHAR(10), d DATE)` with `INDEX ia (a)`, `UNIQUE INDEX ub (b)`, `INDEX iad (a, d)`): `pk_eq_single_row` (`id = 5`); `unique_eq_single_row` (`b = 'x'`); `unique_eq_null_not_single_row` (`b IS NULL` → lookup on `ub`, single_row false); `longest_prefix_wins` (`a = 1 AND d = '2024-01-01'` → `iad` with 2 eq); `prefix_plus_range` (`a = 1 AND d > '2024-01-01'`); `range_on_pk_first` (`id > 3 AND a > 1` → Primary range, `a > 1` remains); `non_literal_stays_filter` (`a = 1 + 1` → TableScan); `inexact_stays_filter` (`a > 2.5` → TableScan; `a = 3.0` → lookup with `Int 3`); `negative_literal` (`a > -5` usable); `no_usable_is_scan`.
- [ ] **Step 2: Failing slt** `index_scans.slt`: for each access path, the query result equals the unindexed answer and `EXPLAIN` shows the expected line; **Review Focus 2** (text range `name >= 'a' AND name < 'b'` over `'a','ab','az','b'` → `a, ab, az`; `name = 'a'` → only `a`); **Review Focus 3** (DATE index `d = '2024-01-01'`; DATETIME index `dt = '2024-01-01'` finds only the midnight row); `id = 2.5` on PK → empty result and TableScan or no-index plan per rules; `BETWEEN`; NULL excluded from `< x` ranges; empty result for a missing key.
- [ ] **Step 3: Run** — FAIL. **Step 4: Implement.** All existing slt and unit tests still pass (3a tests have no secondary indexes; `WHERE id = ...` on PK now uses lookups — results unchanged; update any 3a `EXPLAIN` expectation that now shows a lookup instead of `Filter` + `Table scan`, keeping its intent). **Step 5: Run** + check/clippy/fmt.
- [ ] **Step 6: Commit** `feat(engine): index and primary-key lookups and range scans`

---

### Task 6: Index nested-loop join

**Files:** Modify `crates/engine/src/query/{plan.rs,access.rs,exec.rs,explain.rs}`, `crates/engine/tests/slt/{explain.slt,index_scans.slt}`, `crates/engine/src/query/explain.rs` tests, `crates/engine/src/query/plan.rs` tests

**Interfaces:**
- Produces:
  ```rust
  Plan::IndexNestedLoopJoin { left: Box<Plan>, table: TableDef, label: String, index: IndexChoice,
                              keys: Vec<Expr /* left-side exprs, one per leading index column */>,
                              right_filter: Option<Expr>, kind: JoinKind, cond: Option<Expr> }
  ```
- Choice (spec + settled): in `plan_from`, after hash-key detection for join `j`, if the right input is a single table and the hash keys include `l = r` pairs whose `r` columns cover a leading prefix (≥ 1 column) of the right table's primary key or of one of its indexes (prefer primary key, then unique, then longest prefix, then creation order), AND the right table's own pushed conjuncts did not give it a `single_row` access (rules 1–2), build `IndexNestedLoopJoin`: keys used become the lookup, other hash keys and residual conjuncts become `cond`; the right table's pushed conjuncts become `right_filter` (not used for access). Otherwise keep 3a's choice over the access path from Task 5.
- Executor: for each left row, evaluate `keys` on it, `exact` each against its index column type (any `None` or NULL → no match), build `key_range(eq)`, fetch rows (Primary: table range; Secondary: index range + `get`), apply `right_filter` then `cond` on the joined row; left join NULL-fills when nothing passed. Reuse 3a's `probe_next` pattern / `null_extended` helpers.
- `Plan::scope()` = left scope ++ right table scope.
- EXPLAIN: `-> Nested loop inner join` / `-> Nested loop left join` + ` (<cond>)` when `cond` is Some (one pair of parens, 3a helper); children: left subtree, then (`-> Filter: <right_filter>` with the lookup under it, if any) `-> Index lookup on <label> using <index> (<label>.<col> = <left expr>, ...)` — `Single-row index lookup` when the lookup covers a whole primary key or a whole unique index.
- Rewrite the 3a expectations the spec names (`explain.slt`, `explain.rs` unit test, `plan.rs` `hash_join_from_on` and the `JOIN s ON s.code = u.name` case) to the new plans, and add/keep hash-join cases by joining on non-indexed columns so every hash-join EXPLAIN line form stays covered.

- [ ] **Step 1: Failing unit tests** in `plan.rs`: `inlj_on_primary_key` (`FROM o JOIN u ON o.uid = u.id` → INLJ on u PRIMARY, single-row); `inlj_on_secondary` (index `iu(uid)` on o: `FROM u JOIN o ON o.uid = u.id` → INLJ lookup on o using iu); `hash_join_without_index` (join on unindexed columns stays HashJoin); `single_row_right_keeps_hash` (`FROM o JOIN u ON o.uid = u.id WHERE u.id = 5` → right is a single-row lookup, join stays hash); `left_inlj_null_fills` (exec test).
- [ ] **Step 2: Failing slt** in `index_scans.slt`: inner and left INLJ results equal the unindexed results (same data in a copy without indexes, `query rowsort`); `EXPLAIN` for both; INLJ with a right filter and a residual `cond`; a DOUBLE left value 2.5 probing an INT index finds nothing.
- [ ] **Step 3: Run** — FAIL. **Step 4: Implement** + rewrite the named 3a expectations. **Step 5: Run** + check/clippy/fmt.
- [ ] **Step 6: Commit** `feat(engine): index nested-loop joins`

---

### Task 7: Equivalence, persistence, docs

**Files:** Modify `crates/engine/src/database.rs` (tests) or create `crates/engine/tests/indexes.rs`; Modify `README.md`

- [ ] **Step 1: Write** `same_results_with_and_without_indexes`: a deterministic pseudo-random generator (no crates: an LCG seeded with a constant) fills `t_plain` and `t_idx` (same schema `id INT PK, a INT, b VARCHAR(8), d DATE`, `t_idx` with `INDEX (a)`, `UNIQUE (b)` — generate unique-or-NULL `b`, `INDEX (a, d)`) with the same 300 rows; a fixed list of ≥ 20 `WHERE` queries (equalities, ranges incl. negatives and BETWEEN, IS NULL, combinations, plus joins of each table to a small `g(a INT PK)` table) runs on both; sorted results must be equal; `check_indexes(t_idx)` after a batch of random UPDATE/DELETE statements applied to both, then the queries again.
- [ ] **Step 2: Write** `drop_recreate_reopen_with_indexes` (Review Focus 5) and `reopen_uses_indexes` (create indexes, close, reopen, `EXPLAIN` shows the index, results correct, `check_indexes` ok); `opens_v1_catalog` (write a table def with `FORMAT_VERSION` 1 bytes via the catalog's raw tree, reopen, SELECT works and SHOW INDEX shows only PRIMARY).
- [ ] **Step 3: Run** — must pass (fix any bug found in its owning code, with its own commit).
- [ ] **Step 4: README** "Using the SQL shell": short index example (`CREATE INDEX`, `SHOW INDEX`, an `EXPLAIN` showing an index lookup, a 1062 from a UNIQUE column) generated from a REAL shell run (retry with a fresh `--target-dir` if blocked); update the "not supported" list (prefix/FULLTEXT indexes, `ALTER TABLE`, indexes in UPDATE/DELETE).
- [ ] **Step 5: Run** full verification. **Step 6: Commit** `test(engine): index equivalence and persistence; docs: indexes`
