# RustQL Milestone 2 — Basic SQL: Design

Parent spec: `docs/superpowers/specs/2026-12-05-rustql-design.md` (milestone 2).
Builds on the finished `rustql-storage` crate (DiskManager, BufferPool, B+tree).

## Intent

Milestone 2 is where RustQL starts behaving like a database: you type SQL and get rows
back. It is a learning/portfolio project, so every layer (lexer, parser, catalog, row
format, executor) is hand-written and kept readable. MySQL is the reference for syntax,
NULL semantics, output format and error wording.

## Goals

- `CREATE TABLE [IF NOT EXISTS]`, `DROP TABLE [IF EXISTS]`, `INSERT`, `SELECT ... WHERE`,
  `UPDATE`, `DELETE`, plus `SHOW TABLES` and `DESCRIBE t` / `DESC t`.
- A persistent catalog: tables survive closing and reopening the database file.
- A `rustql` command-line program with MySQL-style output.
- An end-to-end SQL test harness (`.slt` files), as the parent spec's testing strategy says.

## Non-goals (Milestone 3 or later)

Indexes, joins, `ORDER BY`, `GROUP BY`/aggregates, `LIMIT`, `EXPLAIN`, `ALTER TABLE`,
transactions, concurrent access, the wire protocol, `DECIMAL`/`BLOB`/`ENUM`, functions
(`NOW()`, `CONCAT()`...), subqueries.

## Anti-goals

- Using a parser library or any external crate.
- Silently changing data: values that do not fit a column are an error (MySQL strict mode),
  not truncated.

## Constraints

- **Zero external crates** in every crate, including dev-dependencies. Windows Smart App
  Control blocks cargo-built executables, so any build script or proc-macro breaks even
  `cargo check`.
- Verification on this machine is check-only: `cargo check --workspace --all-targets`,
  `cargo clippy --workspace --all-targets -- -D warnings`, `cargo fmt --all -- --check`.
  Tests are written to compile and be desk-checked; they run once a Linux toolchain exists.
- Edition 2024, workspace resolver 3, same style as `crates/storage`.
- The on-disk format stays at version 1: existing files stay readable.

## Approaches

| Approach | Trade-off | Decision |
|---|---|---|
| Hand-written lexer + recursive-descent/Pratt parser, engine over the existing B+tree | Most code to write; maximum learning; no dependencies | **Chosen** |
| Borrow `sqlparser-rs` | Fast and complete, but contradicts "every layer hand-written" and breaks the build here | Rejected |
| Parser generator (lalrpop, pest) | Needs a build script/proc-macro, which cannot run on this machine | Rejected |

## Architecture

Three new workspace members:

- **`crates/sql`** (`rustql-sql`, no dependencies): lexer, AST, parser.
- **`crates/engine`** (`rustql-engine`, depends on `rustql-storage` and `rustql-sql`):
  types and values, key/row encoding, catalog, expression evaluation, statement execution.
- **`crates/cli`** (`rustql-cli`, binary named `rustql`): REPL and result formatting.

### Storage change: a root pointer in the file header

The catalog needs a fixed entry point. The header page has spare room after byte 28:

- Bytes 28..36 hold `root_pointer: u64` (little-endian). `0` means "not set". Old files have
  zeros there, so no version bump is needed.
- `DiskManager::root_pointer() -> u64`, `DiskManager::set_root_pointer(u64) -> Result<()>`
  (writes the header immediately). `BufferPool` passes both through.
- The engine stores the catalog B+tree's meta page id there.

Also new in storage: `BTree::destroy(self) -> Result<()>`, which frees every page of the
tree, including its meta page (needed by `DROP TABLE`).

### SQL crate

- **Lexer.** Keywords are case-insensitive. Identifiers: `[A-Za-z_][A-Za-z0-9_$]*` or
  backtick-quoted (`` `my col` ``, with ```` `` ```` as an escaped backtick). Strings in
  single or double quotes, with doubled quotes and the backslash escapes `\n \t \\ \' \" \0`.
  Integers, decimals and exponents (`1.5e3`). Comments: `-- ` to end of line, `#` to end of
  line, `/* ... */`. Every token carries its byte offset, line and column.
- **Parser.** Recursive descent for statements, precedence climbing for expressions.
  Precedence, lowest to highest: `OR`/`||`; `AND`/`&&`; `NOT`; comparison
  (`= <=> <> != < <= > >= IS LIKE IN BETWEEN`); `+ -`; `* / DIV %` (also `MOD`); unary `-`/`+`; primary.
  `parse(sql) -> Result<Vec<Statement>, ParseError>` handles several statements separated
  by `;`.
- **Errors** look like MySQL's:
  `You have an error in your SQL syntax near 'FORM t' at line 1` with a column number,
  so the CLI can point at the problem.

Statements:

```
CREATE TABLE [IF NOT EXISTS] t (
  col TYPE [NOT NULL | NULL] [DEFAULT literal] [AUTO_INCREMENT] [PRIMARY KEY], ...
  [, PRIMARY KEY (col, ...)]
)
DROP TABLE [IF EXISTS] t [, t2 ...]
INSERT INTO t [(col, ...)] VALUES (expr, ...) [, (expr, ...)] ...
SELECT * | expr [[AS] alias], ... [FROM t [WHERE expr]]      -- SELECT 1+1 has no FROM
UPDATE t SET col = expr [, col = expr] ... [WHERE expr]
DELETE FROM t [WHERE expr]
SHOW TABLES
DESCRIBE t  |  DESC t
```

`t.*` and `t.col` are accepted when `t` names the table in `FROM`.

### Types and values

| SQL type | Stored as | Rules |
|---|---|---|
| `TINYINT` | i64 | range -128..=127 |
| `INT` / `INTEGER` | i64 | range of i32 |
| `BIGINT` | i64 | range of i64 |
| `BOOLEAN` / `BOOL` | alias of `TINYINT(1)`, as in MySQL | `TRUE` = 1, `FALSE` = 0 |
| `DOUBLE` / `REAL` / `FLOAT` | f64 | NaN and infinity rejected |
| `VARCHAR(n)` | UTF-8 string | at most `n` characters (chars, not bytes) |
| `TEXT` | UTF-8 string | at most 65,535 bytes |
| `DATE` | days since 1970-01-01 (i32) | `'YYYY-MM-DD'`, years 1000..=9999 |
| `DATETIME` | seconds since epoch (i64) | `'YYYY-MM-DD HH:MM:SS'`; a bare date means midnight |

The runtime value is `Value { Null, Int(i64), Double(f64), Text(String), Date(i32), DateTime(i64) }`.
Display widths like `INT(11)` are parsed and ignored, except `TINYINT(1)`, which `DESCRIBE`
shows as `tinyint(1)`.

**Assigning a value to a column** (INSERT and UPDATE) follows MySQL strict mode:
integers out of range, strings too long, or strings that are not a valid number or date
are errors (`Out of range value for column 'x' at row 1`, `Data too long for column 'x'
at row 1`, `Incorrect integer value: 'abc' for column 'x' at row 1`). A double assigned
to an integer column rounds half away from zero. A number assigned to a string column
is formatted as text.

### Expressions and NULL

- Three-valued logic: comparisons with NULL give NULL; `NULL AND FALSE` is FALSE,
  `NULL OR TRUE` is TRUE. `WHERE` keeps a row only when the condition is TRUE
  (a non-NULL, non-zero number).
- Comparisons return `Int(1)`/`Int(0)`/`Null`. `<=>` is NULL-safe equality.
- Arithmetic: integer `+ - *` stays integer and errors on overflow
  (`BIGINT value is out of range`). `/` always returns a double. `DIV` is integer division.
  Division or modulo by zero gives NULL, as in MySQL.
- Mixed comparisons: number vs number compares numerically; text vs text compares
  byte-wise (binary collation, our call: simpler and predictable; MySQL's default is
  case-insensitive); text vs number converts the text to a number using its leading
  numeric prefix (non-numeric → 0), as MySQL does; date/datetime vs text parses the text
  as a date/datetime (an unparseable string compares as NULL).
- `LIKE` with `%` and `_` and backslash escape, byte-wise and case-sensitive (same
  binary-collation call). `IN (list)`, `BETWEEN a AND b`, `IS [NOT] NULL`,
  `IS [NOT] TRUE/FALSE`.
- Column names are case-insensitive; table names are case-insensitive and stored
  lowercased.

### Tables on disk

- **Catalog**: one B+tree, key = lowercased table name (UTF-8), value = an encoded table
  definition: columns (name as written, type, nullable, default, auto_increment flag),
  primary-key column indexes, the table's B+tree meta page id, the next AUTO_INCREMENT
  value, the next hidden row id. Encoding: a version byte then length-prefixed fields
  (builder's choice of exact layout).
- **Each table is one B+tree clustered on its primary key**, as in InnoDB.
  - With a primary key (single or composite): key = order-preserving encoding of the
    PK columns.
  - Without one: a hidden 6-byte big-endian row id taken from a per-table counter.
- **Key encoding** (order-preserving, so byte order equals value order): one type-tag
  byte per column, then integers as 8-byte big-endian with the sign bit flipped;
  doubles as the standard sortable encoding (flip all bits if negative, else flip the
  sign bit); text with each `0x00` written as `0x00 0xFF` and terminated by `0x00 0x00`;
  dates and datetimes like integers. PK columns are implicitly NOT NULL.
- **Row encoding** (the B+tree value): the full row, column count u16, a NULL bitmap,
  then each non-NULL value in column order (integers 8 bytes LE, doubles 8 bytes,
  text u32 length + bytes, dates 4 bytes, datetimes 8 bytes). Rows larger than the
  B+tree's 4000-byte entry limit are rejected with
  `Row size too large` (overflow pages are a later milestone).
- **AUTO_INCREMENT**: at most one column per table, must be an integer column and part
  of the primary key (MySQL requires it be a key). Inserting NULL or omitting the column
  uses the counter; inserting an explicit value `v` sets the counter to
  `max(counter, v + 1)`. The counter is stored in the catalog entry.

### Execution

- `Database::open(path) -> Result<Database>` opens or creates the file, loads or creates
  the catalog. `Database::execute(&mut self, sql: &str) -> Result<Vec<QueryResult>>`
  runs each statement in order and stops at the first error.
  `QueryResult` is `Rows { columns: Vec<String>, rows: Vec<Vec<Value>> }` or
  `Affected { rows: u64 }`. `Database::close(self)` flushes and syncs.
- **SELECT** is a pipeline: full scan of the table's B+tree (rows come out in
  primary-key order) → filter by `WHERE` → project the select list. Without `FROM`, one
  empty row is projected. Column headers are the alias, or the expression's source text
  as written (as MySQL does).
- **UPDATE / DELETE** first scan and collect the keys (and new rows) of matching rows,
  then apply the changes, so a scan never sees its own writes. An UPDATE that changes
  primary-key columns deletes the old key and inserts the new one.
- **Statement atomicity without a WAL**: every row of an INSERT/UPDATE is evaluated and
  checked (types, NOT NULL, duplicate keys inside the batch and against the table) before
  anything is written, so constraint errors change nothing. An I/O error in the middle of
  writing can still leave a partial statement; Milestone 4 (WAL) fixes that.
- **Errors** use MySQL's wording and numbers, e.g.
  `ERROR 1146 (42S02): Table 'shop.t' doesn't exist` is shortened to
  `ERROR 1146: Table 't' doesn't exist`; `ERROR 1062: Duplicate entry '1' for key 'PRIMARY'`;
  `ERROR 1054: Unknown column 'x' in 'field list'`; `ERROR 1048: Column 'x' cannot be null`;
  `ERROR 1050: Table 't' already exists`; `ERROR 1064` for syntax errors.

### CLI

- `rustql [DB_FILE]` (default `rustql.db`), and `rustql DB_FILE -e "SQL"` to run one
  string and exit. Input from a pipe works (`rustql db < script.sql`); the prompt
  `rustql> ` (continuation `    -> `) is printed only when stdin is a terminal
  (`std::io::IsTerminal`).
- Input is accumulated until a `;` outside quotes and comments, then executed. `exit`,
  `quit` and `\q` leave.
- Output mimics the mysql client:

```
+----+-------+
| id | name  |
+----+-------+
|  1 | alice |
+----+-------+
1 row in set (0.00 sec)

Query OK, 2 rows affected (0.01 sec)
Empty set (0.00 sec)
```

  Numbers are right-aligned, text left-aligned, NULL prints as `NULL`. Doubles print in
  the shortest form that round-trips (Rust's `{}`), dates as `YYYY-MM-DD`, datetimes as
  `YYYY-MM-DD HH:MM:SS`.

## Testing

- Unit tests per module (lexer, parser, encodings, evaluator).
- `crates/engine/tests/slt.rs`: a small harness that runs every file in
  `crates/engine/tests/slt/*.slt` against a fresh database. Format:

```
statement ok
CREATE TABLE t (id INT PRIMARY KEY, name VARCHAR(10))

statement error Duplicate entry
INSERT INTO t VALUES (1, 'a'), (1, 'b')

query
SELECT id, name FROM t WHERE id > 0
----
1|a
2|NULL
```

  Records are separated by blank lines; result rows join values with `|` in the order
  the engine returns them.
- A persistence test: create, insert, close, reopen, select.

## Settled after the builder check

- **Several trees, one pool.** `BTree` handles are independent; each is identified only by
  its meta page, and any number can share one `Arc<BufferPool>`. A tree's meta page id
  never changes after `create` (root changes are recorded inside the meta page), so the
  catalog entry stays valid. `BufferPool::delete_page` evicts the cached frame before the
  page goes onto the free list, so `DROP TABLE` then `CREATE TABLE` needs nothing beyond
  `BTree::destroy`.
- **Primary-key size** (our call). The B+tree caps keys at 1024 bytes (`MAX_KEY`). At
  `CREATE TABLE`, compute the PK's worst-case encoded length (1 tag byte per column; 8 for
  numbers and dates; `VARCHAR(n)`: `4n + 2`) and reject a total above 1024 with
  `ERROR 1071: Specified key was too long; max key length is 1024 bytes`. `TEXT` in a
  primary key is `ERROR 1170: BLOB/TEXT column 'x' used in key specification without a key length`.
- **Scans.** `RangeIter` holds no page guards between `next()` calls; it re-seeks from the
  root. The executor may stream, but SELECT simply collects results into `QueryResult::Rows`.
  `UPDATE` and `DELETE` collect before writing, as described above.
- **`DESCRIBE t`** returns columns `Field, Type, Null, Key, Default, Extra`. `Type` is the
  lowercase MySQL spelling: `tinyint`, `tinyint(1)` for BOOLEAN, `int`, `bigint`, `double`,
  `varchar(10)`, `text`, `date`, `datetime`. `Null` is `YES` or `NO`. `Key` is `PRI` for PK
  columns, otherwise empty. `Default` is the default value or NULL. `Extra` is
  `auto_increment` or empty.
- **`SHOW TABLES`** returns one column `Tables_in_<db>`, where `<db>` is the database file's
  stem (`shop.db` → `Tables_in_shop`), with names in sorted order.
- **slt formatting.** NULL prints as `NULL`, the empty string as `(empty)`, and numbers and
  dates as the CLI prints them. Rows are compared in the order returned, which is primary-key
  order for a table scan.
- **Dates** (our call). DATE vs DATETIME compares by promoting the date to midnight.
  Arithmetic on dates is unsupported: `+`, `-`, `*` or `/` with a date
  operand is an error, `Incorrect arguments to date arithmetic` (date functions come later).
- **Booleans** have no separate value; `TRUE`/`FALSE` and comparison results are `Int(1)`/`Int(0)`
  and print as `1`/`0`, as in MySQL.

## Left to the builder

Exact AST type names, catalog-entry byte layout, internal module boundaries inside
`engine`, the evaluator's internal structure, and the precise wording of errors not
listed above (follow MySQL's where it has one).
