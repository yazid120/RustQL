# Milestone 13: Foreign keys Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Add InnoDB's foreign keys (MySQL 8.0 syntax, `RESTRICT`/`NO ACTION`/`CASCADE`/`SET NULL`, row-by-row checks with locks, `foreign_key_checks`), the `REFERENCES` privilege and `SHOW CREATE TABLE`.

**Architecture:**
- Foreign keys are stored on the child's `TableDef` (catalog entry version 4, written only for tables that have any).
- A per-database reverse map answers "which foreign keys reference table P".
- A new module `foreign.rs` holds:
  - the creation rules;
  - the child check (a shared-lock current read of the parent's unique index);
  - the parent-side walk (locking scan of the child's foreign-key index, then restrict, cascade or set null, recursing with a depth and update-cycle tracker);
  - the clause printer shared by error messages and `SHOW CREATE TABLE`.
- `dml.rs` exposes single-row write helpers, so `UPDATE`, `DELETE` and cascades write rows the same way. Collected rows are re-read before they are written.

**Tech Stack:** Rust, std only. Changes go in the `rustql-sql` crate (AST, parser, display) and the `rustql-engine` crate (catalog, ddl, alter, dml, sysvars, session, privcheck, accounts, grants). Wire tests go in `rustql-server`.

**Spec:** `docs/superpowers/specs/2027-01-02-milestone-13-foreign-keys-design.md`

## Global Constraints

- **Dependencies:** std only, no new crates.
- **Running cargo:** cargo-built exes are blocked on Windows, so run every cargo command through WSL. WSL's `/tmp` is wiped between `wsl.exe` calls, so keep the target dir in the WSL home. Below, `CARGO …` means:
  `wsl.exe -e bash -lc 'export PATH=$HOME/.cargo/bin:$PATH; cd /mnt/c/laragon/www/RustQL && cargo … --target-dir $HOME/rustql-target'`
- **Before every commit:**
  - `CARGO test --workspace` passes;
  - `CARGO clippy --workspace --all-targets -- -D warnings` is clean;
  - `CARGO fmt --all -- --check` is clean.
- **Commit messages** end with a blank line and then `Co-Authored-By: Claude Opus 5.5 <noreply@anthropic.com>`.
- **Untracked files:** never touch `data/`, `test.sql` or `.superpowers/` in the repo root. Branch: `milestone-13-foreign-keys`.
- **The clause text** is used verbatim in 1451, 1452 and `SHOW CREATE TABLE`. Call it `CLAUSE`:
  - format: ``CONSTRAINT `fk` FOREIGN KEY (`a`,`b`) REFERENCES `parent` (`x`,`y`)``;
  - then ` ON DELETE <action>` unless the action is NO ACTION;
  - then ` ON UPDATE <action>` unless the action is NO ACTION;
  - actions print as `RESTRICT`, `CASCADE` or `SET NULL`;
  - column lists are joined by `,` with no space, as MySQL prints them;
  - identifiers are backquoted, with a backquote inside doubled.
- **Error texts are exactly these** (spec's table). `{db}` is the child's database, lowercased, as stored.
  - 1060 `Duplicate column name '{col}'` (existing helper)
  - 1072 `Key column '{col}' doesn't exist in table` (existing helper)
  - 1091 `Can't DROP '{name}'; check that column/key exists` (existing)
  - 1235: the existing `unsupported(feature)` helper, with these features:
    - `foreign keys to another database`
    - `SET DEFAULT`
    - `MATCH`
    - `AUTO_INCREMENT column in a foreign key with ON UPDATE CASCADE or SET NULL`
  - 1239 `Incorrect foreign key definition for '{fk}': Key reference and table reference don't match`
  - 1451 ``Cannot delete or update a parent row: a foreign key constraint fails (`{db}`.`{child}`, CLAUSE)``, SQLSTATE 23000
  - 1452 ``Cannot add or update a child row: a foreign key constraint fails (`{db}`.`{child}`, CLAUSE)``, SQLSTATE 23000
  - 1553 `Cannot drop index '{index}': needed in a foreign key constraint`
  - 1822 `Failed to add the foreign key constraint. Missing index for constraint '{fk}' in the referenced table '{parent}'`
  - 1824 `Failed to open the referenced table '{parent}'`
  - 1826 `Duplicate foreign key constraint name '{fk}'`
  - 1828 `Cannot drop column '{col}': needed in a foreign key constraint '{fk}'`
  - 1829 `Cannot drop column '{col}': needed in a foreign key constraint '{fk}' of table '{child}'`
  - 1830 `Column '{col}' cannot be NOT NULL: needed in a foreign key constraint '{fk}' SET NULL`
  - 1846: the existing M12 helper (`ALGORITHM=INSTANT is not supported for this operation. Try ALGORITHM=…`)
  - 3008 `Foreign key cascade delete/update exceeds max depth of 15.`
  - 3730 `Cannot drop table '{parent}' referenced by a foreign key constraint '{fk}' on table '{child}'.`
  - 3734 `Failed to add the foreign key constraint. Missing column '{col}' for constraint '{fk}' in the referenced table '{parent}'`
  - 3780 `Referencing column '{c}' and referenced column '{p}' in foreign key constraint '{fk}' are incompatible.`
  - Every new code other than 1451/1452 uses HY000, unless `error.rs` already maps it.
- **Constants:** maximum cascade depth 15, so a chain of 16 fails. Generated names are `{table}_ibfk_{n}`. `foreign_key_checks` defaults to 1.
- **Unchanged behaviour:**
  - every existing statement keeps its results, errors and EXPLAIN;
  - a table without foreign keys is written to the catalog byte for byte as today (version 2, or version 3 with instant columns);
  - the data-file format stays v5;
  - `CONSTRAINT`, `FOREIGN` and `REFERENCES` become reserved words. This is the one intended parser change: any existing test that uses them as identifiers must be updated, and the report must say so.
- **Row and vectorized execution agree** on tables with foreign keys.

## Review Focus

1. **Composite foreign key with one NULL column.** The child row is not checked (MATCH SIMPLE), and deleting a parent neither restricts nor cascades to it. (Task 4 test `composite_partial_null_not_checked`; Task 5 test `partial_null_child_untouched_by_parent_delete`.)
2. **One statement that inserts a parent and its child.** `INSERT INTO t VALUES (1,NULL),(2,1)` on a self-referencing table, and `INSERT INTO t VALUES (1,1)` pointing at its own row, both succeed. So does `INSERT INTO child SELECT … FROM parent`. (Task 4 tests `multi_row_insert_parent_then_child`, `self_reference_to_same_row`, `insert_select_from_parent`.)
3. **The same transaction with autocommit off:** insert a parent, then a child; then try to delete the parent. The child insert succeeds, because its own uncommitted parent is visible. The delete fails with 1451. (Task 5 test `same_txn_parent_child_then_delete`.)
4. **A restart.** Foreign keys created, the database closed and reopened, then a violating insert still fails with 1452 and a cascade still runs: the version 4 catalog and the reverse map are rebuilt from disk. (Task 3 test `foreign_keys_survive_reopen`; Task 5 test `cascade_after_reopen`.)
5. **VARCHAR foreign key whose lengths differ** (child `VARCHAR(10)`, parent `VARCHAR(50)`). It is accepted, and a value is found exactly when the parent's unique index finds it. (Task 4 test `varchar_lengths_differ`.)

---

## File Structure

- `crates/sql/src/ast.rs`: `RefAction`, `ForeignKeyClause`, `CreateTable::foreign_keys`, `AlterItem::{AddForeignKey, DropForeignKey}`, `Statement::ShowCreateTable`, `Privilege::References`.
- `crates/sql/src/parser.rs`, `crates/sql/src/display.rs`: grammar, reserved words, round-trip printing.
- `crates/engine/src/catalog.rs`: `ForeignKeyDef`, `TableDef::foreign_keys`, entry version 4.
- `crates/engine/src/database.rs`: the reverse map beside the definition cache.
- `crates/engine/src/foreign.rs` (new): creation rules, `CLAUSE` printer, errors, the child check, the parent walk.
- `crates/engine/src/ddl.rs`: `CREATE TABLE` with foreign keys, the automatic child index, `SHOW CREATE TABLE`, `DROP TABLE` 3730.
- `crates/engine/src/alter.rs`: ADD and DROP FOREIGN KEY, the rules for columns, indexes and renames.
- `crates/engine/src/dml.rs`: single-row write helpers, re-read before write, and hook calls.
- `crates/engine/src/sysvars.rs`, `session.rs`: `foreign_key_checks`, dispatch of `SHOW CREATE TABLE`.
- `crates/engine/src/grants.rs`, `accounts.rs`, `privcheck.rs`: `REFERENCES`.
- `crates/engine/src/error.rs`: SQLSTATE for 1451.
- Tests:
  - `crates/engine/tests/slt/{foreign_keys, foreign_key_actions, foreign_key_ddl, show_create_table}.slt`;
  - unit tests in `foreign.rs`, `catalog.rs`, `dml.rs`;
  - `concurrency_tests.rs`, `crash_tests.rs`, `vector_tests.rs`;
  - `crates/engine/tests/accounts.rs`;
  - `crates/server/tests/queries.rs`.
- `README.md`: section "Foreign keys".

---

### Task 1: Parser, AST and display

**Files:**
- Modify: `crates/sql/src/ast.rs`, `crates/sql/src/parser.rs`, `crates/sql/src/display.rs`
- Modify (exhaustive matches and placeholders only): `crates/engine/src/session.rs`, `privcheck.rs`, `names.rs`, `alter.rs`, `accounts.rs`
- Test: parser unit tests in `parser.rs`

**Interfaces:**
- Produces, in `ast.rs` (derive `Debug, Clone, PartialEq`; `RefAction` also `Copy, Eq`):

```rust
pub enum RefAction { Restrict, Cascade, SetNull, NoAction, SetDefault }
pub struct ForeignKeyClause {
    pub name: Option<String>,        // CONSTRAINT symbol
    pub index_name: Option<String>,  // FOREIGN KEY index_name
    pub columns: Vec<String>,
    pub parent: TableName,
    pub parent_columns: Vec<String>,
    pub on_delete: RefAction,        // NoAction when omitted
    pub on_update: RefAction,
    pub has_match: bool,             // a MATCH clause was written
}
CreateTable { …, pub foreign_keys: Vec<ForeignKeyClause> }
AlterItem::AddForeignKey(ForeignKeyClause)
AlterItem::DropForeignKey(String)
Statement::ShowCreateTable(TableName)
Privilege::References
```

- **Parser rules:**
  - In `CREATE TABLE` elements, and after `ALTER TABLE t ADD`: `[CONSTRAINT [symbol]] FOREIGN KEY [index_name] (cols) REFERENCES tbl (cols)`, then `[MATCH FULL|PARTIAL|SIMPLE]`, then `ON DELETE` and `ON UPDATE` in either order.
  - A repeated `ON DELETE` or `ON UPDATE` is 1064.
  - `CONSTRAINT symbol` followed by anything other than `FOREIGN KEY` is 1064. (There are no `CHECK` or `UNIQUE` constraints via `CONSTRAINT`.)
  - `ALTER TABLE t DROP FOREIGN KEY symbol`.
  - A column-level `REFERENCES tbl (cols) [MATCH …] [ON …]` is consumed and dropped.
  - `SHOW CREATE TABLE [db.]t`.
  - `GRANT`/`REVOKE REFERENCES`.
  - Add `CONSTRAINT`, `FOREIGN` and `REFERENCES` to `RESERVED`.
- `Display` for the new `AlterItem`s prints the clause in the parsed form, so the existing ALTER round-trip test covers them.

- [ ] **Step 1: Write the failing parser tests** `foreign_key_clauses`, `show_create_table_form` and `references_privilege`. Assert the AST of:
  - `CREATE TABLE c (id INT, pid INT, CONSTRAINT fk FOREIGN KEY ix (pid) REFERENCES p (id) ON UPDATE SET NULL ON DELETE CASCADE)`
  - `CREATE TABLE c (a INT, b INT, FOREIGN KEY (a, b) REFERENCES db.p (x, y))`: name `None`, both actions `NoAction`
  - `CREATE TABLE c (pid INT REFERENCES p(id) ON DELETE CASCADE)`: `foreign_keys` empty
  - `ALTER TABLE c ADD CONSTRAINT FOREIGN KEY (pid) REFERENCES p (id) ON DELETE SET DEFAULT, DROP FOREIGN KEY old`: `name: None` (symbol omitted after CONSTRAINT), `SetDefault`
  - `ALTER TABLE c ADD FOREIGN KEY (pid) REFERENCES p (id) MATCH FULL`: `has_match: true`
  - `SHOW CREATE TABLE db.t`
  - `GRANT REFERENCES ON db.* TO 'u'@'%'`

  Also assert 1064 for:
  - `… ON DELETE CASCADE ON DELETE RESTRICT`
  - `CREATE TABLE constraint (a INT)`
  - `CREATE TABLE c (a INT, CONSTRAINT x CHECK (a > 0))`
- [ ] **Step 2:** Run `CARGO test -p rustql-sql foreign_key_clauses`. Expected: FAIL to compile.
- [ ] **Step 3:** Implement the AST, the parser and `Display`. Extend `alter_display_round_trips` with both new items.
- [ ] **Step 4: Engine placeholders.**
  - `ShowCreateTable` is classified and dispatched like `Describe` (a read), returning `Err(unsupported("SHOW CREATE TABLE"))` for now.
  - A non-empty `CreateTable::foreign_keys`, `AddForeignKey` and `DropForeignKey` return `unsupported("FOREIGN KEY")`.
  - `privcheck`: `ShowCreateTable` needs what `Describe` needs.
  - `Privilege::References` maps to an error until Task 7: `unsupported("REFERENCES privilege")`.
  - Add `ShowCreateTable` to the name scans exactly as `Describe`.
- [ ] **Step 5:** Run `CARGO test --workspace`. Expected: PASS, apart from existing tests that use the three new reserved words. Fix those, and list them in the report.
- [ ] **Step 6:** Commit `feat(sql): FOREIGN KEY, SHOW CREATE TABLE and REFERENCES syntax`.

### Task 2: Catalog version 4 and the reverse map

**Files:**
- Modify: `crates/engine/src/catalog.rs`, `crates/engine/src/database.rs`, and every `TableDef { … }` literal (`ddl.rs`, `alter.rs`, `database.rs`, `coltype.rs`, `alter_tests.rs`)
- Test: unit tests in `catalog.rs` and `database.rs`

**Interfaces:**
- Produces, in `catalog.rs`:

```rust
pub struct ForeignKeyDef {
    pub name: String,               // as written; compared case-insensitively
    pub columns: Vec<usize>,        // child column positions
    pub parent: String,             // lowercased table name, same database
    pub parent_columns: Vec<String>,// as written; compared case-insensitively
    pub on_delete: RefAction,       // rustql_sql::ast::RefAction, never SetDefault
    pub on_update: RefAction,
}
TableDef { …, pub foreign_keys: Vec<ForeignKeyDef> } // in creation order
```

- Produces, on the per-database `Shared` (`database.rs`):

```rust
pub struct Referrer { pub child: String /* lowercased */, pub fk: usize /* index into child's foreign_keys */ }
impl Shared { pub fn referencing(&self, parent: &str) -> Result<Arc<Vec<Referrer>>>; }
```

  It is built lazily from `Catalog::tables()` and cleared whenever `forget_def` runs for any table. Referrers are ordered by child name, then by `fk`. That is the order the parent walk handles them in.

  Note: the spec says "in the order the foreign keys were created". No creation timestamp exists, so a stable name-then-position order stands in for it. The executor ledgers this ruling.
- **Format:**
  - Version 4 is written if and only if `foreign_keys` is non-empty.
  - Layout: the version 3 layout, including its per-column presence byte, followed by `u16` count and, for each foreign key: name, `u16` n plus n × `u16` column positions, parent name, `u16` m plus m strings, then `on_delete` and `on_update` as one byte each (0 Restrict, 1 Cascade, 2 SetNull, 3 NoAction).
  - `decode` accepts versions 1 to 4. An unknown action byte is `corrupt`.

- [ ] **Step 1: Write the failing tests.**
  - `fk_entry_round_trips`: a def with two foreign keys, one composite, round-trips equal.
  - `fk_entry_with_instant_columns_round_trips`.
  - `no_fk_entry_unchanged`: a def without foreign keys encodes to the same bytes as `encode_v2` (and as the version 3 writer, for a def with instant columns).
  - `referencing_lists_children`: create tables `p`, `c1` (two foreign keys to `p`) and `c2` through the catalog; `referencing("p")` returns `[c1#0, c1#1, c2#0]`; after a `forget_def`, a newly stored child shows up.
- [ ] **Step 2:** Run `CARGO test -p rustql-engine fk_entry referencing`. Expected: FAIL to compile.
- [ ] **Step 3:** Implement. Add `foreign_keys: Vec::new()` to every existing literal.
- [ ] **Step 4:** Run `CARGO test --workspace`. Expected: PASS.
- [ ] **Step 5:** Commit `feat(engine): store foreign keys in the catalog`.

### Task 3: CREATE TABLE with foreign keys, foreign_key_checks, SHOW CREATE TABLE

**Files:**
- Create: `crates/engine/src/foreign.rs`
- Modify: `ddl.rs`, `session.rs`, `sysvars.rs`, `lib.rs`
- Test: `crates/engine/tests/slt/foreign_keys.slt`, `crates/engine/tests/slt/show_create_table.slt`, unit tests in `foreign.rs`

**Interfaces:**
- Consumes: Task 2's `ForeignKeyDef`, `referencing`.
- Produces, in `foreign.rs`:

```rust
pub fn clause_text(fk: &ForeignKeyDef, child: &TableDef) -> String;       // CLAUSE
pub fn child_violation(db: &str, child: &TableDef, fk: &ForeignKeyDef) -> Error;  // 1452
pub fn parent_violation(db: &str, child: &TableDef, fk: &ForeignKeyDef) -> Error; // 1451
/// The creation rules of the spec's table, in the table's order, for `fks`
/// declared on `child` (already otherwise valid). `lookup` resolves a parent
/// by lowercased name; `child` itself resolves to `child` (self-reference).
/// With `checks` false, a missing parent skips the rules that need it.
pub fn validate_foreign_keys(child: &TableDef, fks: &[ForeignKeyDef],
    lookup: &dyn Fn(&str) -> Result<Option<Arc<TableDef>>>, checks: bool,
    taken_names: &dyn Fn(&str) -> bool) -> Result<()>;
/// Validates every dangling FK pointing at `parent` (Task 6 calls this on rename too).
pub fn validate_new_parent(parent: &TableDef, referrers: &[(Arc<TableDef>, usize)]) -> Result<()>;
pub fn next_generated_name(table: &str, existing: &[ForeignKeyDef]) -> String; // {table}_ibfk_{max+1}
/// Index positions (into `def.indexes`, or None for the primary key) usable as the child index / parent key.
pub fn child_index(def: &TableDef, cols: &[usize]) -> Option<Option<usize>>;
pub fn parent_key(def: &TableDef, cols: &[usize]) -> Option<Option<usize>>;
```

  Type compatibility: the same `DataType`, except any two `Varchar(_)`.
- Produces, in `ddl.rs`: `Exec::show_create_table(&self, def: &TableDef) -> Result<QueryResult>`. It returns two `Text` columns, `Table` and `Create Table`, in the spec's layout:
  - a two-space indent;
  - lines separated by `,\n`;
  - last line `)`;
  - key column lists joined by `,`;
  - defaults printed as the existing string-literal form, with `'` doubled and `\` doubled.
- Produces: `SessionState.foreign_key_checks: bool` (default true), following the `rustql_vectorized` pattern: `SessionSettings`, `read_var`, `SetAction`, `set_variables`. Exec code reads it as `self.st.foreign_key_checks`.
- **CREATE TABLE behaviour:**
  1. Build the `TableDef` as today.
  2. Resolve each clause: 1235 for `SetDefault`, `has_match` or a parent in another database; 1239; 1060 for a repeated child column; 1072. Name it: symbol, else `next_generated_name`.
  3. Run `validate_foreign_keys`. Names are checked for uniqueness against every foreign key in the database (1826).
  4. Add an automatic child index where `child_index` is `None`. Its name is `index_name`, else the symbol, else the usual automatic name.
  5. If checks are on, also run `validate_new_parent` for dangling foreign keys of other tables whose parent is the new name.

- [ ] **Step 1: Write the failing tests.**
  - Unit tests `clause_text_forms`: composite, every action, NO ACTION omitted, a backquote in a name.
  - Unit tests `generated_names`: `t_ibfk_1`; after `t_ibfk_7` comes `t_ibfk_8`; explicit names are ignored.
  - `foreign_keys.slt`:
    - every row of the spec's creation-rule table, with its exact error;
    - the automatic index visible in `SHOW INDEX` under each of the three naming rules;
    - an existing suitable index reused, with no new index;
    - 1826 across two tables;
    - `REFERENCES currentdb.p` accepted;
    - `SET foreign_key_checks = 0` then a child of a missing parent created; `SELECT @@foreign_key_checks` gives `0`;
    - `SET GLOBAL foreign_key_checks = 0` gives 1227;
    - the dangling parent then created with checks on, but without a unique key: 1822.
  - `show_create_table.slt`:
    - the spec's example table, exactly;
    - a table of every type with defaults `'it''s\'`, `NULL`, `0` and `''`;
    - a hidden-row-id table (no primary key line);
    - `SHOW CREATE TABLE db.t` of another database;
    - 1146.
  - Unit test `show_create_round_trips`: for each table above, run the output in a fresh database (after its parents) and compare the new output to the old.
  - Test `foreign_keys_survive_reopen` (Review Focus 4): create p/c, close, reopen, `SHOW CREATE TABLE c` unchanged.
- [ ] **Step 2:** Run `CARGO test -p rustql-engine --test slt foreign_keys show_create_table`. Expected: FAIL.
- [ ] **Step 3:** Implement. Replace the Task 1 placeholders for `CREATE TABLE` and `SHOW CREATE TABLE`. `SHOW CREATE TABLE` for another database dispatches through the same `Target::Other` path as `DESCRIBE`.
- [ ] **Step 4:** Run `CARGO test --workspace`. Expected: PASS.
- [ ] **Step 5:** Commit `feat(engine): CREATE TABLE foreign keys and SHOW CREATE TABLE`.

### Task 4: Child checks on INSERT and UPDATE

**Files:**
- Modify: `foreign.rs`, `dml.rs`, `error.rs`
- Test: `crates/engine/tests/slt/foreign_key_actions.slt` (child part), unit tests in `dml.rs` or `foreign.rs`

**Interfaces:**
- Produces, in `foreign.rs`:

```rust
impl Exec<'_> {
    /// For every FK of `child` except one named `skip`: if no value of
    /// `row`'s FK columns is NULL, finds the parent row by a current read of
    /// the parent key (`parent_key`) with a Shared lock, through
    /// `locking_scan` with an `eq_unique` Access; no live row is 1452.
    /// A missing parent table (dangling) is 1452. Does nothing when
    /// `self.st.foreign_key_checks` is false.
    pub fn check_parents(&self, child: &TableDef, row: &[Value], skip: Option<&str>) -> Result<()>;
}
```

  Parent values are built from the child row's values coerced to the parent column types. For `Varchar` they are unchanged.
- **Hook points:**
  - `INSERT` (including `INSERT … SELECT`): after each row is written (clustered record and index entries), so a row pointing at itself, or at an earlier row of the same statement, passes.
  - `UPDATE`: after a row's new version is written, only when at least one child column's value changed (`Value` inequality on those positions).
- `error.rs`: 1451 maps to SQLSTATE 23000, like 1452.

- [ ] **Step 1: Write the failing tests.** In `foreign_key_actions.slt`:
  - 1452 with the exact text, for INSERT and for UPDATE;
  - a NULL child value passes;
  - an UPDATE of a non-key column on an orphan row created with checks off passes (no child column changed);
  - checks off lets an orphan in.

  Unit or slt tests:
  - `composite_partial_null_not_checked` (RF 1);
  - `multi_row_insert_parent_then_child` (RF 2);
  - `self_reference_to_same_row` (RF 2);
  - `insert_select_from_parent` (RF 2);
  - `varchar_lengths_differ` (RF 5);
  - `dangling_fk_insert_fails`: 1452 while checks are on.
- [ ] **Step 2:** Run the new tests. Expected: FAIL.
- [ ] **Step 3:** Implement `check_parents` and the hooks.
- [ ] **Step 4:** Run `CARGO test --workspace`. Expected: PASS.
- [ ] **Step 5:** Commit `feat(engine): check child rows against their parents`.

### Task 5: Parent-side restrict, cascade and set null

**Files:**
- Modify: `foreign.rs`, `dml.rs`
- Test: `foreign_key_actions.slt` (parent part), unit tests

**Interfaces:**
- Produces, in `dml.rs`, extracted from the existing `UPDATE`/`DELETE` phase-2 code. They are used by `UPDATE`, `DELETE` and cascades alike:

```rust
impl Exec<'_> {
    /// The latest version of the clustered record `key` (caller holds its X lock); None if delete-marked.
    pub fn current_row(&self, def: &TableDef, key: &[u8]) -> Result<Option<Vec<Value>>>;
    /// Delete-marks the row and leaves its index entries.
    pub fn delete_one(&self, def: &TableDef, key: &[u8], row: &[Value]) -> Result<()>;
    /// Writes `new` over `old` (put_version, or delete-mark + insert_row when the clustered key changes), fixing indexes.
    pub fn update_one(&self, def: &TableDef, key: &[u8], old: &[Value], new: &[Value]) -> Result<()>;
}
```

- Produces, in `foreign.rs`:

```rust
pub struct Chain { depth: usize, updating: Vec<String> /* lowercased tables being updated up the chain */ }
impl Chain { pub fn for_delete() -> Chain; pub fn for_update(table: &str) -> Chain; }
impl Exec<'_> {
    /// Parent `def` row `old` is being deleted: every referrer (Task 2 order) is restricted or acted on.
    pub fn on_parent_delete(&self, def: &TableDef, old: &[Value], chain: &mut Chain) -> Result<()>;
    /// Referenced columns change from `old` to `new`.
    pub fn on_parent_update(&self, def: &TableDef, old: &[Value], new: &[Value], chain: &mut Chain) -> Result<()>;
}
```

- **Walk rules** (the spec's "Checks and actions on parent writes" binds):
  - The child's foreign-key index is scanned for the old values with `locking_scan`: Shared mode for RESTRICT/NO ACTION, Exclusive for CASCADE/SET NULL.
  - RESTRICT/NO ACTION: the first live row gives 1451.
  - CASCADE on delete: `delete_one`, then recurse with `on_parent_delete`.
  - CASCADE on update: `update_one` with the new values.
  - SET NULL: `update_one` with NULLs.
  - After a CASCADE-on-update or SET NULL write, the child's other foreign keys are checked (`check_parents(child, new, skip = Some(fk))`), then the walk recurses with `on_parent_update` if the child's own referenced columns changed.
  - Depth: entering a child when `depth == 15` is 3008.
  - Update cycle: a CASCADE-on-update or SET NULL into a table in `chain.updating` is 1451. Tables are pushed on entry and popped on exit. Deletes push nothing.
  - Only rows whose old values have no NULL trigger the walk. A row with a NULL in the referenced columns triggers nothing.
  - Does nothing when `foreign_key_checks` is false.
  - Cascaded rows are not counted in affected rows.
- **Statement changes:**
  - `DELETE`: for each collected row, `current_row`. A `None` is skipped and not counted. Otherwise `delete_one` with the current values, then `on_parent_delete`.
  - `UPDATE`: the new image is computed from `current_row`. Then the row is written (phases may stay). After its new version exists, `on_parent_update` runs when referenced columns changed, with `Chain::for_update(table)`.
  - `1105 row to delete is gone` must not be reachable through a cascade.

- [ ] **Step 1: Write the failing tests.** In `foreign_key_actions.slt`:
  - 1451 with the exact text for DELETE and UPDATE;
  - ON DELETE CASCADE three levels deep;
  - ON UPDATE CASCADE of a composite key;
  - ON DELETE SET NULL and ON UPDATE SET NULL;
  - a self-referencing tree deleted by `DELETE FROM t` with ON DELETE CASCADE;
  - ON DELETE SET NULL on a self-referencing table while deleting every row;
  - a self-referencing ON UPDATE CASCADE key update with children: 1451;
  - a chain of 16 tables: 3008; of 15: succeeds;
  - affected-row counts exclude cascaded rows;
  - a parent UPDATE that leaves the key unchanged does nothing.

  Unit tests:
  - `partial_null_child_untouched_by_parent_delete` (RF 1);
  - `same_txn_parent_child_then_delete` (RF 3);
  - `cascade_after_reopen` (RF 4);
  - `failed_cascade_changes_nothing`: a multi-row DELETE whose third row hits 1451 after two cascades leaves every table unchanged.
- [ ] **Step 2:** Run the new tests. Expected: FAIL.
- [ ] **Step 3:** Extract the helpers with no behaviour change, and run `CARGO test --workspace` (PASS). Then implement the walk and the statement changes.
- [ ] **Step 4:** Run `CARGO test --workspace`. Expected: PASS.
- [ ] **Step 5:** Commit in two commits:
  - `refactor(engine): single-row write helpers for UPDATE and DELETE`
  - `feat(engine): restrict, cascade and set null on parent writes`

### Task 6: DDL on tables with foreign keys

**Files:**
- Modify: `alter.rs`, `ddl.rs`, `foreign.rs`
- Test: `crates/engine/tests/slt/foreign_key_ddl.slt`, `alter_tests.rs`

**Interfaces:**
- Consumes: `validate_foreign_keys`, `validate_new_parent`, `child_index`, `parent_key` (Task 3); `check_parents` (Task 4).
- **`Work` (alter.rs)** gains foreign keys by column name. The existing `rename_refs` and `drop_refs` handle them:
  - a child column rename rewrites `columns`;
  - a parent column rename is applied to every referrer's `parent_columns`, written in the same transaction;
  - a drop is 1828 (child) or 1829 (parent), unless the foreign key is dropped by the same statement.
- **`AddForeignKey`** resolves its clause exactly as Task 3's CREATE TABLE steps 2 to 4 do, sharing that code: the same errors, generated name and automatic child index, where the index is built INPLACE inside the statement.
- **Algorithms** (extending M12's `need()`):
  - `AddForeignKey` is COPY when `foreign_key_checks` is on, INPLACE when off;
  - `DropForeignKey` is INPLACE;
  - `ALGORITHM=INSTANT` with either is 1846.
  - With checks on, ADD checks every existing child row with `check_parents(…, skip = None)` restricted to the new foreign key. The first failure is 1452 and the table is unchanged.
  - The COPY row copy itself runs no foreign-key work.
- **Rules:**
  - `MODIFY`/`CHANGE` that breaks type compatibility, on either side: 3780.
  - Making a SET NULL child column `NOT NULL`: 1830.
  - `DROP INDEX`/`DROP PRIMARY KEY` of the only index satisfying `child_index`, or of the key found by `parent_key`: 1553.
  - `DROP FOREIGN KEY` of an unknown name: 1091. The index stays.
  - A drop and an add of the same name in one statement works.
- **Renames:**
  - `RENAME TABLE`/`ALTER … RENAME` of a parent rewrites every referrer's `parent`.
  - Renaming a child renames `{old}_ibfk_{n}` to `{new}_ibfk_{n}`.
  - Renaming any table to a name that dangling foreign keys point at runs `validate_new_parent` when checks are on.
- **`DROP TABLE`** of a parent with checks on: 3730, unless every referrer's child is in the same statement or is the parent itself.

- [ ] **Step 1: Write the failing tests** in `foreign_key_ddl.slt`, one block per rule above with its exact error, plus:
  - ADD over valid rows succeeds; over an orphan row fails with 1452, and `SHOW CREATE TABLE` is unchanged;
  - `ALGORITHM=INPLACE` with ADD gives 1846 with checks on and succeeds with checks off;
  - rename parent, then `SHOW CREATE TABLE child` shows the new name;
  - rename child, then the generated names follow and explicit names don't;
  - a rename into a dangling name with an incompatible type: 3780;
  - `DROP TABLE p, c` succeeds; `DROP TABLE p` gives 3730; `DROP TABLE p` with checks off succeeds and leaves `c`'s foreign key dangling in `SHOW CREATE TABLE`;
  - after `ALTER TABLE p ALGORITHM=COPY`, the children still cascade.
- [ ] **Step 2:** Run `CARGO test -p rustql-engine --test slt foreign_key_ddl`. Expected: FAIL.
- [ ] **Step 3:** Implement, replacing the Task 1 ALTER placeholders.
- [ ] **Step 4:** Run `CARGO test --workspace`. Expected: PASS.
- [ ] **Step 5:** Commit `feat(engine): ALTER, RENAME and DROP with foreign keys`.

### Task 7: The REFERENCES privilege

**Files:**
- Modify: `grants.rs`, `accounts.rs`, `privcheck.rs`, the instance-open path that loads accounts (`instance.rs`)
- Test: `crates/engine/tests/accounts.rs`

**Interfaces:**
- `Priv::References`, name `"REFERENCES"`, placed right after `Index` in `ALL_PRIVS`. That order is `SHOW GRANTS`'s order; the enum's bit value is free.
- Grant tables:
  - `References_priv VARCHAR(1)` is appended after `Grant_priv` in `user` and `db`, in the `CREATE TABLE` text used for new instances;
  - the `tables_priv` list word is `References`;
  - the loader looks privilege columns up by name.
- **Upgrade at open:**
  - Runs before accounts load, once, in its own transaction, bypassing the grant-table guard (3552).
  - If `mysql.user` or `mysql.db` lacks `References_priv`, it adds the column by instant `ADD COLUMN`, then sets `References_priv = Create_priv` on every row (MySQL's upgrade rule, so accounts with `ALL` keep `ALL`).
  - Idempotent.
- `privcheck`:
  - `CREATE TABLE` with foreign keys needs `Create` on the table and `References` on each distinct parent;
  - `ALTER` with `AddForeignKey` needs `Alter` on the table and `References` on the parent;
  - `DropForeignKey` needs `Alter`;
  - a missing privilege is 1142 naming `REFERENCES` and the parent table.

- [ ] **Step 1: Write the failing tests** in `tests/accounts.rs`:
  - `references_needed_for_foreign_key`: a user with `CREATE` only on db gets 1142 on a foreign key; after `GRANT REFERENCES ON db.p` it succeeds; `DROP FOREIGN KEY` needs only `ALTER`;
  - `show_grants_lists_references`: it is placed after `INDEX`;
  - `grant_tables_upgraded_at_open`: build an instance with the pre-milestone `CREATE TABLE` text, with a user holding `ALL` on a db and another holding `SELECT`; reopen; the column exists, the first user has `REFERENCES` and the second does not, and a second reopen changes nothing.
- [ ] **Step 2:** Run `CARGO test -p rustql-engine --test accounts references`. Expected: FAIL.
- [ ] **Step 3:** Implement, replacing the Task 1 placeholder.
- [ ] **Step 4:** Run `CARGO test --workspace`. Expected: PASS.
- [ ] **Step 5:** Commit `feat(engine): REFERENCES privilege`.

### Task 8: Locking, crash, parity and wire tests

**Files:**
- Test: `crates/engine/src/concurrency_tests.rs`, `crash_tests.rs`, `vector_tests.rs`, `crates/server/tests/queries.rs`

No new interfaces. Fix any bug the tests expose in the owning code, and say so in the report.

- [ ] **Step 1: Locking tests.** Each runs at REPEATABLE READ and at READ COMMITTED, using the existing two-session helpers:
  - `child_insert_blocks_parent_delete`: session A inserts a child in an open transaction, and session B's delete of the parent waits. After A commits, B gets 1451; after A rolls back, B succeeds.
  - `cascade_locks_child_rows`: A deletes a parent with CASCADE in an open transaction, and B's update of one of the children waits until A ends.
  - `no_orphan_under_race`: 200 rounds of A inserting a child while B deletes its parent, each committing. After every round, no orphan exists (`SELECT … LEFT JOIN … WHERE p.id IS NULL` is empty).
  - `child_parent_deadlock`: a cycle between a child insert and a parent delete ends in 1213 for one side, with no orphan.
- [ ] **Step 2: Crash test** `crash_during_cascade`: a parent with 500 children across several pages, then `DELETE` with CASCADE, crashing at several seeds. After recovery, either the parent and all its children are there, or none of them.
- [ ] **Step 3: Parity test:** the row and vectorized engines return identical results for joins and aggregates over tables changed by cascades.
- [ ] **Step 4: Wire tests:** `SHOW CREATE TABLE` returns two text columns; 1451 and 1452 arrive with SQLSTATE `23000`.
- [ ] **Step 5:** Run `CARGO test --workspace`. Expected: PASS. Commit `test: foreign key locking, crash safety, parity and wire`.

### Task 9: README

**Files:**
- Modify: `README.md`

- [ ] **Step 1:** Add a section "Foreign keys" after "Changing tables" with:
  - the syntax;
  - the actions;
  - how locking works (S lock on the parent, S or X on the children);
  - `foreign_key_checks` and dangling foreign keys;
  - `SHOW CREATE TABLE`;
  - the `REFERENCES` privilege;
  - the differences from MySQL 8.0:
    - a primary or unique parent key is required;
    - same database only;
    - no `SET DEFAULT`/`MATCH`;
    - a self-referencing `ON UPDATE CASCADE` refuses key changes with children;
    - no table options in `SHOW CREATE TABLE`.

  Remove foreign-key clauses and `SHOW CREATE TABLE` from the "Not supported" line. Add `REFERENCES` to the privilege table in "Users and privileges".
- [ ] **Step 2:** Check that every SQL example in the section runs as written: paste each into an slt block in `show_create_table.slt` or `foreign_keys.slt`, then run `CARGO test --workspace`. Expected: PASS.
- [ ] **Step 3:** Commit `docs: foreign keys`.
