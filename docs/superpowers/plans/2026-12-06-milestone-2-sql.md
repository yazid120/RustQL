# Milestone 2: Basic SQL — Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Type SQL into `rustql` and get MySQL-style results: CREATE/DROP TABLE, INSERT, SELECT ... WHERE, UPDATE, DELETE, SHOW TABLES, DESCRIBE, persisted in one database file.

**Architecture:** `rustql-sql` turns text into an AST (hand-written lexer + recursive-descent/precedence-climbing parser). `rustql-engine` keeps a catalog B+tree (found through a new root pointer in the file header) and one B+tree per table clustered on its primary key, with order-preserving key encoding; statements run as scan → filter → project. `rustql-cli` is the REPL.

**Tech Stack:** Rust 1.100, edition 2024, std only.

**Spec:** `docs/superpowers/specs/2026-12-06-milestone-2-sql-design.md` (read it; this plan does not repeat its rules)

## Global Constraints

- ZERO external crates in every crate, including dev-dependencies (no build scripts, no proc-macros).
- New packages: `rustql-sql` (lib `rustql_sql`, `crates/sql`), `rustql-engine` (lib `rustql_engine`, `crates/engine`), `rustql-cli` (`crates/cli`, `[[bin]] name = "rustql"`). Edition 2024; add all three to workspace `members`.
- On-disk format version stays 1. Root pointer: header bytes 28..36, u64 LE, 0 = unset.
- No `unwrap()`/`expect()`/`panic!`/indexing that can panic on paths reachable from SQL text or file contents.
- Shell setup: `export PATH="$HOME/.cargo/bin:$PATH"` (bash).
- Verification on this machine (cargo-built executables are blocked by Windows Smart App Control): every task ends with
  `cargo check --workspace --all-targets`, `cargo clippy --workspace --all-targets -- -D warnings`, `cargo fmt --all -- --check` all clean. Tests are written anyway and desk-checked: trace each new test against the code by hand before committing. `cargo test` runs on Linux later.
- Error text: MySQL wording and numbers exactly as the spec lists them; engine errors display as `ERROR <code>: <message>`.
- Commit messages end with `Co-Authored-By: Claude Opus 5.5 <noreply@anthropic.com>`.

## Review Focus

1. **Text primary keys order like strings**: `'a' < 'ab' < 'b'`, and strings containing `\0`, scan in that order. (Task 4 test `text_keys_sort_like_strings`)
2. **Negative numbers in keys**: `-5, -1, 0, 3` and `-1.5, -0.5, 0.0, 2.25` scan in numeric order. (Task 4 tests `int_keys_sort_numerically`, `double_keys_sort_numerically`)
3. **Multibyte text vs VARCHAR(n)**: `VARCHAR(3)` accepts `'héé'` (3 chars, 5 bytes) and rejects `'abcd'` with `Data too long`. (Task 4 test `varchar_counts_chars`)
4. **A failing multi-row INSERT/UPDATE changes nothing**: duplicate key in row 3 of 3 leaves the table as it was. (Task 8 slt `atomic.slt`)
5. **`;` inside strings or comments in the REPL** does not split the statement. (Task 9 test `splitter_ignores_semicolons_in_strings_and_comments`)

---

## File Structure

```
Cargo.toml                          members += sql, engine, cli
crates/storage/src/disk.rs          root pointer field (bytes 28..36)
crates/storage/src/buffer.rs        root_pointer / set_root_pointer pass-through
crates/storage/src/btree/mod.rs     BTree::destroy
crates/sql/src/lib.rs               pub use ast::*, error::ParseError, parser::parse, lexer::tokenize
crates/sql/src/error.rs             ParseError
crates/sql/src/lexer.rs             Token, Tok, tokenize
crates/sql/src/ast.rs               Statement, Expr, DataType, ...
crates/sql/src/parser.rs            parse
crates/engine/src/lib.rs            pub use Database, QueryResult, Value, Error, Result
crates/engine/src/error.rs          Error
crates/engine/src/value.rs          Value, date/datetime parse+format, Display
crates/engine/src/types.rs          type_name, coerce (assignment rules)
crates/engine/src/encoding.rs       encode_key, encode_row, decode_row, row_id_key
crates/engine/src/catalog.rs        Column, TableDef, Catalog
crates/engine/src/eval.rs           Scope, check_columns, eval, is_true
crates/engine/src/database.rs       Database, QueryResult, statement dispatch
crates/engine/src/ddl.rs            CREATE / DROP / SHOW TABLES / DESCRIBE
crates/engine/src/dml.rs            INSERT / SELECT / UPDATE / DELETE
crates/engine/tests/slt.rs          .slt harness + persistence test
crates/engine/tests/slt/*.slt       end-to-end cases
crates/cli/src/main.rs              args, REPL loop
crates/cli/src/format.rs            render_table, status lines
crates/cli/src/splitter.rs          StatementSplitter
README.md                           M2 usage section
```

---

### Task 1: Storage — root pointer and `BTree::destroy`

**Files:** Modify `crates/storage/src/disk.rs`, `crates/storage/src/buffer.rs`, `crates/storage/src/btree/mod.rs`.

**Interfaces — Produces:**
- `DiskManager::root_pointer(&self) -> u64`, `DiskManager::set_root_pointer(&mut self, v: u64) -> Result<()>` (writes header immediately).
- `BufferPool::root_pointer(&self) -> u64`, `BufferPool::set_root_pointer(&self, v: u64) -> Result<()>`.
- `BTree::destroy(self) -> Result<()>`: frees every page of the tree including the meta page via `BufferPool::delete_page`. Collect all page ids first (walk holding one guard at a time), then delete them, so no guard is held during `delete_page`.

- [ ] **Step 1: Tests** in `disk.rs` tests: `root_pointer_defaults_to_zero` (new file → 0); `root_pointer_persists` (set 42, drop, reopen → 42). In `btree/mod.rs` tests: `destroy_frees_all_pages` — create a pool, create tree A and insert 2000 keys (forces splits), note `pool.page_count()`, `A.destroy()`, create tree B and insert the same 2000 keys, assert `pool.page_count()` did not grow.
- [ ] **Step 2: Implement.** Store `root_pointer` in the `DiskManager` struct; `open` reads bytes 28..36; `write_header` writes them.
- [ ] **Step 3: Verify** (check, clippy, fmt; desk-check the three tests).
- [ ] **Step 4: Commit** `feat(storage): header root pointer and BTree::destroy`.

---

### Task 2: SQL crate — lexer

**Files:** Create `Cargo.toml` entries, `crates/sql/{Cargo.toml,src/lib.rs,src/error.rs,src/lexer.rs}`.

**Interfaces — Produces:**
```rust
pub struct ParseError { pub message: String, pub line: u32, pub col: u32 }  // Display = message
pub enum Tok { Word(String), QuotedIdent(String), Number(String), Str(String), Punct(&'static str), Eof }
pub struct Token { pub tok: Tok, pub offset: usize, pub line: u32, pub col: u32 }  // line/col 1-based, col in chars
pub fn tokenize(sql: &str) -> Result<Vec<Token>, ParseError>   // always ends with Tok::Eof
```
`Word` is any unquoted identifier or keyword (keywords are recognized by the parser, case-insensitively). `Number` keeps the source text (`"12"`, `"1.5e3"`, `".5"`). Punctuation set: `( ) , ; . * + - / % = <=> <> != < <= > >= || &&`.

- [ ] **Step 1: Tests** (in `lexer.rs`):
  - `lexes_select`: `"SELECT a, `b c` FROM t;"` → `Word("SELECT"), Word("a"), Punct(","), QuotedIdent("b c"), Word("FROM"), Word("t"), Punct(";"), Eof`.
  - `string_escapes`: `'it''s'` → `Str("it's")`; `"a\nb"` (backslash-n in source) → `Str("a\nb")` with a real newline; `'\\'` → `Str("\\")`.
  - `numbers`: `1 2.5 1.5e3 .5` → four `Number`s with that text.
  - `comments_skipped`: `"1 -- x\n# y\n/* z */ 2"` → `Number("1"), Number("2"), Eof`; `"1--2"` → `Number("1"), Punct("-"), Punct("-"), Number("2")` (MySQL needs a space after `--`).
  - `multi_char_ops`: `<=> <= <> != >= ||` each one token.
  - `positions`: second-line token reports `line 2`, correct `col`.
  - `unterminated_string_errors`: `"'abc"` → Err whose message contains `near ''abc' at line 1`.
- [ ] **Step 2: Implement.** Error message format for every lexer/parser error:
  `You have an error in your SQL syntax; check the manual that corresponds to your RustQL server version for the right syntax to use near '<rest of input from the bad token, at most 80 chars>' at line <n>`.
- [ ] **Step 3: Verify.** **Step 4: Commit** `feat(sql): lexer`.

---

### Task 3: SQL crate — AST and parser

**Files:** Create `crates/sql/src/ast.rs`, `crates/sql/src/parser.rs`; update `lib.rs`.

**Interfaces — Produces** (all `#[derive(Debug, Clone, PartialEq)]`):
```rust
pub enum DataType { TinyInt, Boolean, Int, BigInt, Double, Varchar(u32), Text, Date, DateTime }
pub enum Literal { Null, Int(i64), Double(f64), Str(String), Bool(bool) }   // integer text beyond i64 → Double
pub enum UnaryOp { Neg, Plus, Not }
pub enum BinaryOp { Or, And, Eq, NullSafeEq, NotEq, Lt, LtEq, Gt, GtEq, Add, Sub, Mul, Div, IntDiv, Mod }
pub enum Expr {
    Literal(Literal),
    Column { table: Option<String>, name: String },
    Unary { op: UnaryOp, expr: Box<Expr> },
    Binary { op: BinaryOp, left: Box<Expr>, right: Box<Expr> },
    IsNull { expr: Box<Expr>, negated: bool },
    IsBool { expr: Box<Expr>, value: bool, negated: bool },
    Like { expr: Box<Expr>, pattern: Box<Expr>, negated: bool },
    InList { expr: Box<Expr>, list: Vec<Expr>, negated: bool },
    Between { expr: Box<Expr>, low: Box<Expr>, high: Box<Expr>, negated: bool },
}
pub struct ColumnDef { pub name: String, pub ty: DataType, pub not_null: bool, pub default: Option<Expr>, pub auto_increment: bool, pub primary_key: bool }
pub struct CreateTable { pub name: String, pub if_not_exists: bool, pub columns: Vec<ColumnDef>, pub primary_key: Vec<String> }
pub enum SelectItem { Wildcard { table: Option<String> }, Expr { expr: Expr, alias: Option<String>, text: String } }
pub struct Select { pub items: Vec<SelectItem>, pub from: Option<String>, pub selection: Option<Expr> }
pub struct Insert { pub table: String, pub columns: Option<Vec<String>>, pub rows: Vec<Vec<Expr>> }
pub struct Update { pub table: String, pub assignments: Vec<(String, Expr)>, pub selection: Option<Expr> }
pub struct Delete { pub table: String, pub selection: Option<Expr> }
pub enum Statement { CreateTable(CreateTable), DropTable { names: Vec<String>, if_exists: bool }, Insert(Insert), Select(Select), Update(Update), Delete(Delete), ShowTables, Describe(String) }
pub fn parse(sql: &str) -> Result<Vec<Statement>, ParseError>
```
Decisions: `CreateTable.primary_key` holds the table-level `PRIMARY KEY (...)` list; column-level `PRIMARY KEY` sets `ColumnDef.primary_key` (the engine merges and rejects both forms together, `ERROR 1068: Multiple primary key defined`). `SelectItem::Expr.text` is the exact source slice of the expression (via token offsets), used as the column header. Empty statements (`;;`, trailing `;`) are skipped. `INT(11)`, `BIGINT(20)` accept and ignore a width; `TINYINT(1)` → `Boolean`; `INTEGER`→Int, `BOOL`→Boolean, `REAL`/`FLOAT`→Double; `VARCHAR` requires `(n)`. Precedence exactly as the spec lists; `||` is OR and `&&` is AND; `!` is not supported. `MOD` is a keyword alias of `%`. `DESC t` and `DESCRIBE t` both give `Describe`.

- [ ] **Step 1: Tests** (in `parser.rs`):
  - `precedence`: `1 + 2 * 3 = 7 AND NOT a OR b` parses as `Or(And(Eq(Add(1, Mul(2,3)), 7), Not(a)), b)`.
  - `unary_minus_binds_tighter`: `-2 * 3` → `Mul(Neg(2), 3)`.
  - `predicates`: `a IS NOT NULL`, `a NOT LIKE 'x%'`, `a NOT IN (1, 2)`, `a NOT BETWEEN 1 AND 5 AND b` (BETWEEN's AND binds first) each produce the expected node with `negated: true`.
  - `create_table_full`: ``CREATE TABLE IF NOT EXISTS `Users` (id INT(11) NOT NULL AUTO_INCREMENT, name VARCHAR(20) DEFAULT 'x', ok BOOLEAN, PRIMARY KEY (id))`` → expected `CreateTable`.
  - `insert_multi_row`: `INSERT INTO t (a, b) VALUES (1, 'x'), (2, NULL)`.
  - `select_forms`: `SELECT * FROM t`, `SELECT t.*, a AS x, b y FROM t WHERE a > 1`, `SELECT 1+1` (no FROM; header text `"1+1"`).
  - `update_delete_show_describe`: one each, plus `DROP TABLE IF EXISTS a, b`.
  - `multiple_statements`: `"SELECT 1; SELECT 2;"` → 2 statements.
  - `syntax_error_points_at_token`: `"SELECT * FORM t"` → message contains `near 'FORM t' at line 1`.
  - `big_integer_literal`: `18446744073709551615` → `Literal::Double`.
- [ ] **Step 2: Implement.** **Step 3: Verify.** **Step 4: Commit** `feat(sql): AST and parser`.

---

### Task 4: Engine — values, types, encodings

**Files:** Create `crates/engine/{Cargo.toml,src/lib.rs,src/error.rs,src/value.rs,src/types.rs,src/encoding.rs}`. Engine depends on `rustql-storage` and `rustql-sql` by path.

**Interfaces — Produces:**
```rust
// error.rs
pub enum Error { Storage(rustql_storage::Error), Parse(rustql_sql::ParseError), Sql { code: u16, message: String } }
// Display: Sql → "ERROR {code}: {message}"; Parse → "ERROR 1064: {message}"; Storage → "ERROR 1030: Got error from storage engine: {e}"
impl Error { pub fn sql(code: u16, message: impl Into<String>) -> Error }
pub type Result<T> = std::result::Result<T, Error>;   // From<storage::Error>, From<ParseError>
// value.rs
#[derive(Debug, Clone, PartialEq)] pub enum Value { Null, Int(i64), Double(f64), Text(String), Date(i32), DateTime(i64) }
impl fmt::Display for Value   // NULL, ints, doubles via `{}`, text raw, YYYY-MM-DD, YYYY-MM-DD HH:MM:SS
pub fn parse_date(s: &str) -> Option<i32>          // "YYYY-MM-DD", years 1000..=9999, real calendar day
pub fn parse_datetime(s: &str) -> Option<i64>      // "YYYY-MM-DD HH:MM:SS" or bare date (midnight)
pub fn format_date(days: i32) -> String
pub fn format_datetime(secs: i64) -> String
// types.rs
pub fn type_name(ty: &DataType) -> String          // DESCRIBE spellings from the spec
pub fn coerce(v: Value, ty: &DataType, column: &str, row: usize) -> Result<Value>   // spec "Assigning a value"; row is 1-based
// encoding.rs
pub fn encode_key(values: &[Value]) -> Vec<u8>
pub fn row_id_key(id: u64) -> Vec<u8>              // 6 bytes big-endian
pub fn encode_row(values: &[Value]) -> Vec<u8>
pub fn decode_row(bytes: &[u8], types: &[DataType]) -> Result<Vec<Value>>   // bad bytes → Storage(Corrupt)
```
Day/civil conversion: use Howard Hinnant's `days_from_civil` / `civil_from_days`. Key tags: Int 0x01, Double 0x02, Text 0x03, Date 0x04, DateTime 0x05. `coerce` error codes: out of range 1264 `Out of range value for column '{c}' at row {r}`; too long 1406 `Data too long for column '{c}' at row {r}`; bad number 1366 `Incorrect integer value: '{v}' for column '{c}' at row {r}` (`Incorrect double value` for DOUBLE); bad date 1292 `Incorrect date value: '{v}' for column '{c}' at row {r}` (`Incorrect datetime value` for DATETIME). `coerce` passes `Null` through (NOT NULL is checked by the caller). Strings assigned to numeric columns must be a whole valid number after trimming spaces (strict mode), unlike comparisons.

- [ ] **Step 1: Tests:**
  - `int_keys_sort_numerically`, `double_keys_sort_numerically`, `text_keys_sort_like_strings` (Review Focus 1–2; include `"a\0b"` vs `"a"` vs `"a\0"`), `composite_keys_sort_lexicographically` (`(1,'b') < (2,'a')`).
  - `row_roundtrip` over every type, with NULLs in first, middle, last positions and a 9-column row (bitmap > 1 byte).
  - `decode_rejects_truncated_row`.
  - `date_roundtrip` (`1970-01-01`→0, `2000-02-29`, `9999-12-31`), `rejects_bad_dates` (`2001-02-29`, `0999-01-01`, `2020-13-01`, `abc`), `datetime_roundtrip`, `bare_date_is_midnight`.
  - `varchar_counts_chars` (Review Focus 3), `tinyint_range` (127 ok, 128 → 1264), `double_rounds_into_int` (2.5 → 3, -2.5 → -3), `string_to_int` (`' 12 '` ok, `'12abc'` → 1366), `int_to_text` (`5` into VARCHAR → `Text("5")`), `rejects_nan`.
- [ ] **Step 2: Implement.** **Step 3: Verify.** **Step 4: Commit** `feat(engine): values, types and encodings`.

---

### Task 5: Engine — catalog, Database, DDL

**Files:** Create `src/catalog.rs`, `src/database.rs`, `src/ddl.rs`.

**Interfaces — Produces:**
```rust
pub struct Column { pub name: String, pub ty: DataType, pub nullable: bool, pub default: Option<Value>, pub auto_increment: bool }
pub struct TableDef { pub name: String, pub columns: Vec<Column>, pub primary_key: Vec<usize>, pub tree_meta: PageId, pub next_auto_inc: u64, pub next_row_id: u64 }
impl TableDef { pub fn encode(&self) -> Vec<u8>; pub fn decode(b: &[u8]) -> Result<TableDef>; pub fn column_index(&self, name: &str) -> Option<usize> /* ASCII case-insensitive */ }
pub struct Catalog { /* BTree */ }
impl Catalog {
  pub fn create(pool: Arc<BufferPool>) -> Result<Catalog>; pub fn open(pool: Arc<BufferPool>, meta: PageId) -> Result<Catalog>;
  pub fn meta_page(&self) -> PageId;
  pub fn get(&self, name: &str) -> Result<Option<TableDef>>;   // key = name.to_ascii_lowercase()
  pub fn put(&mut self, def: &TableDef) -> Result<()>; pub fn remove(&mut self, name: &str) -> Result<()>;
  pub fn list(&self) -> Result<Vec<String>>;                   // sorted, lowercased
}
pub enum QueryResult { Rows { columns: Vec<String>, rows: Vec<Vec<Value>> }, Affected { rows: u64 } }
pub struct Database { pool: Arc<BufferPool>, catalog: Catalog, name: String }
impl Database {
  pub fn open(path: &Path) -> Result<Database>;       // pool of POOL_FRAMES = 1024; root_pointer 0 → create catalog and set it
  pub fn execute(&mut self, sql: &str) -> Result<Vec<QueryResult>>;  // parse all, then run in order, stop at first error
  pub fn close(self) -> Result<()>;                   // flush + sync via BufferPool::close
  pub fn name(&self) -> &str;                         // file stem, used by SHOW TABLES
}
```
`name` in `TableDef` is lowercased. DDL rules (from spec): CREATE merges column-level and table-level PK (both → 1068); unknown PK column → `ERROR 1072: Key column 'x' doesn't exist in table`; duplicate column → `ERROR 1060: Duplicate column name 'x'`; more than one AUTO_INCREMENT, or one that is not an integer column in the PK → `ERROR 1075: Incorrect table definition; there can be only one auto column and it must be defined as a key`; PK size → 1071 / TEXT in PK → 1170 (spec "Primary-key size"); exists → 1050 unless `IF NOT EXISTS` (then `Affected{rows:0}`); DEFAULT must be a literal (negative numbers allowed), coerced to the column type at CREATE (`ERROR 1067: Invalid default value for 'x'`); PK columns become NOT NULL. `next_auto_inc` starts at 1, `next_row_id` at 1. DROP: unknown → `ERROR 1051: Unknown table 'x'` unless `IF EXISTS`; open tree, `destroy`, remove catalog entry. CREATE/DROP return `Affected{rows:0}`. SHOW TABLES → `Rows{columns:["Tables_in_<name>"]}`. DESCRIBE → spec's six columns (unknown table → 1146). Every lookup of a missing table: `ERROR 1146: Table '<name as written>' doesn't exist`.

- [ ] **Step 1: Tests** (unit tests in `database.rs`, using a temp-file helper like storage's `test_util`): `tabledef_roundtrip`; `create_show_describe` (exact DESCRIBE rows for a table with `id INT AUTO_INCREMENT PRIMARY KEY, name VARCHAR(10) NOT NULL DEFAULT 'x', ok BOOLEAN`); `create_twice_errors_1050` and `if_not_exists_ok`; `drop_then_recreate_reuses_pages` (page_count unchanged after drop+create of same table); `catalog_survives_reopen` (create, close, open, SHOW TABLES); each DDL error code above at least once; `table_names_case_insensitive` (`CREATE TABLE Foo`, `DESCRIBE foo`).
- [ ] **Step 2: Implement** (DML statements may return `ERROR 1235: This version of RustQL doesn't yet support '<stmt>'` until Task 7). **Step 3: Verify.** **Step 4: Commit** `feat(engine): catalog, database and DDL`.

---

### Task 6: Engine — expression evaluation

**Files:** Create `src/eval.rs`.

**Interfaces — Produces:**
```rust
pub struct Scope { pub table: Option<String>, pub columns: Vec<String> }   // table lowercased; columns as written
impl Scope { pub fn resolve(&self, table: Option<&str>, name: &str) -> Option<usize> }  // case-insensitive; qualifier must match table
pub fn check_columns(expr: &Expr, scope: &Scope, clause: &str) -> Result<()>  // ERROR 1054: Unknown column '<t.>x' in '<clause>'
pub fn eval(expr: &Expr, scope: &Scope, row: &[Value]) -> Result<Value>
pub fn is_true(v: &Value) -> bool          // non-NULL and numerically non-zero
pub fn compare(a: &Value, b: &Value) -> Option<std::cmp::Ordering>   // None when either side NULL or incomparable
pub fn like(text: &str, pattern: &str) -> bool
```
All semantics from the spec's "Expressions and NULL" and "Dates" sections. Text→number for comparison/arithmetic uses the leading numeric prefix (`'12abc'`→12, `'abc'`→0; a prefix with `.`/exponent → Double). Integer overflow → `ERROR 1690: BIGINT value is out of range`. Date arithmetic → `ERROR 1210: Incorrect arguments to date arithmetic`. `Literal::Bool` evaluates to `Int(1)`/`Int(0)`. `IN` follows MySQL: TRUE if any equal, else NULL if any NULL compared, else FALSE. `LIKE` with a non-text operand formats it as text first.

- [ ] **Step 1: Tests:** `three_valued_logic` (truth table for AND/OR/NOT with NULL), `null_comparisons` (`NULL = NULL` → NULL, `NULL <=> NULL` → 1), `arithmetic` (`7 / 2` → 3.5, `7 DIV 2` → 3, `7 % 0` → NULL, `-7 % 3` → -1), `overflow_errors` (`9223372036854775807 + 1` → 1690), `text_number_compare` (`'10' > 9` → 1, `'abc' = 0` → 1), `text_compare_is_binary` (`'a' < 'b'`, `'B' < 'a'`), `like_patterns` (`%`, `_`, `\%` escape, empty pattern, multibyte `_` matches one char), `in_and_between` (incl. NULL cases), `date_vs_text` (`Value::Date` for 2020-01-02 vs `'2020-01-02'` → equal; vs `'junk'` → NULL), `date_vs_datetime_midnight`, `unknown_column_names_clause`.
- [ ] **Step 2: Implement.** **Step 3: Verify.** **Step 4: Commit** `feat(engine): expression evaluation`.

---

### Task 7: Engine — INSERT, SELECT, UPDATE, DELETE

**Files:** Create `src/dml.rs`; wire into `database.rs`.

**Interfaces — Consumes:** Tasks 4–6. **Produces:** `Database::execute` handles all statements.

Rules (spec "Execution" plus):
- INSERT: column list optional (default all columns in order); unknown column → 1054 in `'field list'`; value count mismatch → `ERROR 1136: Column count doesn't match value count at row {r}`; omitted columns take their default, else NULL; NULL in NOT NULL → `ERROR 1048: Column 'x' cannot be null` (except the AUTO_INCREMENT column, which takes the counter). VALUES expressions are evaluated with an empty scope (column refs → 1054). Duplicate key (in batch or table) → `ERROR 1062: Duplicate entry '<pk values joined with ->' for key 'PRIMARY'`. Row too large (encoded row + key > 4000 bytes) → `ERROR 1118: Row size too large`. Phase 1 builds and checks every row; phase 2 writes; then `catalog.put` if counters changed. Returns `Affected{rows: n}`.
- SELECT: without FROM, evaluate items once against an empty row (`*` → `ERROR 1096: No tables used`). With FROM: `check_columns` for items (`'field list'`) and WHERE (`'where clause'`), scan, filter with `is_true`, project. `*`/`t.*` expand to all columns with their declared names as headers.
- UPDATE: unknown SET column → 1054 `'field list'`. Phase 1 scans and, for each match, computes the new row (expressions see the OLD row), coerces, checks NOT NULL (1048). Phase 2: if any PK column changed, delete all old keys of changed rows first, check new keys against the table and each other (1062, nothing written yet — do this check before the deletes), then insert. Affected rows = rows whose value actually changed (MySQL semantics).
- DELETE: collect matching keys, then delete. Returns count.
- No PK: key is `row_id_key(next_row_id)`, incrementing; UPDATE keeps a row's key.

- [ ] **Step 1: Tests** (in `dml.rs` unit tests): `insert_select_roundtrip`; `select_without_from` (`SELECT 1+1, 'a'` → headers `["1+1", "'a'"]`, row `[Int(2), Text("a")]`); `auto_increment` (NULL/omitted → 1,2; explicit 10 → next 11; survives reopen); `hidden_row_id_table` (no PK, duplicates allowed, scan in insert order); `where_filters`; `update_changes_pk` (`UPDATE t SET id = id + 10`) and `update_pk_conflict_changes_nothing`; `update_counts_changed_rows_only`; `delete_where`; `not_null_and_defaults`; `column_count_mismatch`; `row_too_large`.
- [ ] **Step 2: Implement.** **Step 3: Verify.** **Step 4: Commit** `feat(engine): INSERT, SELECT, UPDATE, DELETE`.

---

### Task 8: Engine — slt harness and end-to-end cases

**Files:** Create `crates/engine/tests/slt.rs`, `crates/engine/tests/slt/{basics,types,nulls,expressions,errors,atomic,ddl}.slt`.

Harness: for each `.slt` file (sorted), open a fresh database in a temp file (std only: `std::env::temp_dir()` + process id + counter; delete on drop), and run records in the spec's format. `statement ok` expects success; `statement error <substring>` expects an error whose `Display` contains the substring; `query` compares rows formatted with `|`, NULL → `NULL`, empty string → `(empty)`, else `Value`'s `Display`. A failure message names file, line and the expected vs actual. Also a test `persistence_across_reopen`: create, insert, `close`, reopen, select.

- [ ] **Step 1: Write the harness and the `.slt` files.** Cover at least: every statement form; every type's round-trip and boundary values; NULL semantics in WHERE; text PK ordering; `atomic.slt` (Review Focus 4: `INSERT ... VALUES (1),(2),(1)` on an empty table → error, then `SELECT` shows no rows; UPDATE with a conflict mid-way leaves data unchanged); every error code listed in Tasks 5–7.
- [ ] **Step 2: Desk-check** each `.slt` expectation against the engine code. **Step 3: Verify.** **Step 4: Commit** `test(engine): slt harness and end-to-end cases`.

---

### Task 9: CLI

**Files:** Create `crates/cli/{Cargo.toml,src/main.rs,src/format.rs,src/splitter.rs}`; update `README.md`.

**Interfaces — Produces:**
```rust
pub struct StatementSplitter { /* buffer + lexical state */ }
impl StatementSplitter { pub fn new() -> Self; pub fn push_line(&mut self, line: &str) -> Vec<String>; pub fn is_empty(&self) -> bool }
pub fn render_table(columns: &[String], rows: &[Vec<Value>]) -> String   // spec's box format; numbers right-aligned
pub fn status_line(result: &QueryResult, secs: f64) -> String            // "1 row in set (0.00 sec)", "2 rows in set", "Empty set (0.00 sec)", "Query OK, 1 row affected (0.00 sec)"
```
Splitter tracks quotes (`'`, `"`, backtick, with doubled-quote and backslash escapes), `--`/`#` line comments and `/* */` block comments across lines; each returned statement excludes the `;`. Width uses `chars().count()`. `main`: args `[DB_FILE] [-e SQL]`; prompt only when `stdin().is_terminal()`; `exit`/`quit`/`\q` (with or without `;`) leave; errors print `Display` of the engine error and the REPL continues (with `-e` or piped input, exit code 1 after the first error). On exit, `Database::close`.

- [ ] **Step 1: Tests:** `splitter_ignores_semicolons_in_strings_and_comments` (Review Focus 5); `splitter_multi_line` (`"SELECT\n"`, `"1;"` → one statement); `splitter_two_per_line`; `render_alignment` (exact expected string for a 2-column table with an int, a text and a NULL); `status_lines` (each form above).
- [ ] **Step 2: Implement; add a README "Using the SQL shell" section** with an example session.
- [ ] **Step 3: Verify.** **Step 4: Commit** `feat(cli): rustql shell`.
