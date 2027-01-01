# Milestone 12: ALTER TABLE

## Intent

RustQL cannot change a table once it exists. The only way to add a column,
widen a `VARCHAR`, rename something or change the primary key is to drop
the table and lose its rows. `CREATE INDEX` and `DROP INDEX` are the only
schema changes available.

This milestone adds MySQL 8.0's `ALTER TABLE` and `RENAME TABLE`. Each
change runs the way InnoDB runs it:
- **instant** when only the definition changes;
- **in place** when only an index has to be built;
- **copy** when every row has to be rewritten.

Why:
- It is the first gap a real user hits after creating a table.
- RustQL Admin's Structure tab needs it to edit columns. The admin half has
  its own spec in the rustql-admin repo:
  `docs/superpowers/specs/2027-01-01-alter-table-structure-tab-design.md`.
- RustQL is a learning and portfolio DBMS modelled on InnoDB. The
  three-algorithm split is how InnoDB actually behaves, and teaches why
  some changes are free and others cost a table copy.

## Goals

- `ALTER TABLE t action [, action ...]`, with every action below, several
  per statement, applied together as one change.
- The `ALGORITHM = {DEFAULT | INSTANT | INPLACE | COPY}` and
  `LOCK = {DEFAULT | NONE | SHARED | EXCLUSIVE}` clauses, with MySQL's
  ERROR 1846 when the requested algorithm or lock cannot be used.
- `RENAME TABLE a TO b [, c TO d ...]`, atomic across all pairs.
- Instant `ADD COLUMN` at the end of the table: no row is read or written,
  however large the table.
- Crash safety. An `ALTER` either happens completely or not at all, after a
  statement failure or a crash of the server process at any point. There
  is no `KILL QUERY` to cancel a running `ALTER` (see Non-goals).
- MySQL's error codes and messages for every refusal listed below.
- `DESCRIBE`, `SHOW INDEX`, statistics, privileges and both execution
  engines (row and vectorized) see the new definition straight away.

## Non-goals

- **Online DDL.** Other sessions cannot read or write the table while an
  `ALTER` runs: they wait, as they do today for `CREATE INDEX`. MySQL's
  `LOCK=NONE` (concurrent DML during a rebuild, with a row log) is a
  feature of its own. `LOCK=NONE` and `LOCK=SHARED` are refused with 1846.
- Instant `ADD COLUMN` anywhere other than the end, and instant
  `DROP COLUMN`. These are MySQL 8.0.29's row versions; we follow 8.0.12
  to 8.0.28, where both copy.
- Moving a table to another database with `RENAME TABLE`. As with other
  writes (M10), only the current database's tables can be altered or
  renamed.
- `SHOW CREATE TABLE`, `CONVERT TO CHARACTER SET`, `ORDER BY`, `FORCE`,
  partitions, `ENGINE=`, table comments, column comments, `CHECK` and
  foreign-key clauses, `ADD FULLTEXT`/`SPATIAL`, index prefixes
  (`col(10)`), and `DISABLE`/`ENABLE KEYS`. Each is refused with ERROR 1064
  (parse error) or ERROR 1235 (`This version of RustQL doesn't yet support
  '…'`), the same way M11 refuses unsupported syntax.
- Moving table-level privileges on rename. MySQL does not move them either.
- `KILL QUERY`, or any other way to cancel a running `ALTER`. RustQL has no
  `KILL` statement, so a long COPY runs until it completes or fails.

## Anti-goals

- **An `ALTER` that changes data in a way MySQL would refuse.** Narrowing a
  column (`VARCHAR(50)` to `VARCHAR(5)`, `BIGINT` to `TINYINT`, text to
  `INT`, nullable to `NOT NULL`) must check every row under the same strict
  rules as `INSERT`. The first row that does not fit fails the whole
  statement, and the table is left unchanged.
- **Any visible difference between instant, in-place and copy results.**
  A table built by instant adds must read, update, index and dump exactly
  like one created with those columns from the start.
- **A crash that leaves a half-altered table**, leaked index trees that
  are still referenced, or a catalog that names a tree that no longer
  exists.

## Syntax

```
ALTER TABLE tbl alter_item [, alter_item] ...

alter_item:
    ADD [COLUMN] col_def [FIRST | AFTER col]
  | ADD [COLUMN] (col_def [, col_def] ...)
  | DROP [COLUMN] col
  | MODIFY [COLUMN] col_def [FIRST | AFTER col]
  | CHANGE [COLUMN] old_col col_def [FIRST | AFTER col]
  | RENAME COLUMN old_col TO new_col
  | ALTER [COLUMN] col {SET DEFAULT literal | DROP DEFAULT}
  | ADD {INDEX | KEY} [name] (col, ...)
  | ADD UNIQUE [INDEX | KEY] [name] (col, ...)
  | ADD PRIMARY KEY (col, ...)
  | DROP {INDEX | KEY} name
  | DROP PRIMARY KEY
  | RENAME {INDEX | KEY} old TO new
  | RENAME [TO | AS] new_tbl
  | AUTO_INCREMENT [=] n
  | ALGORITHM [=] {DEFAULT | INSTANT | INPLACE | COPY}
  | LOCK [=] {DEFAULT | NONE | SHARED | EXCLUSIVE}

RENAME TABLE tbl TO new_tbl [, tbl2 TO new_tbl2] ...
```

- `col_def` is exactly the column definition `CREATE TABLE` accepts today:
  type, `NULL`/`NOT NULL`, `DEFAULT`, `AUTO_INCREMENT`, `PRIMARY KEY`,
  `UNIQUE`.
- `ADD COLUMN … PRIMARY KEY` and `… UNIQUE` add the key too.
- Table names may be qualified with the current database. Any other
  database gives ERROR 1049, exactly as `names::local` does for other
  writes today.
- `ALGORITHM` and `LOCK` may appear anywhere in the list, at most once each
  (a second one is 1064). An `ALTER` with only those clauses is a no-op
  that succeeds, except `ALGORITHM=COPY`. That rebuilds the table, as
  MySQL's null rebuild does, and reports the rows copied. It is also how to
  clear short rows left by instant adds.
- `ALTER TABLE t` with no items at all is a no-op that succeeds, as in
  MySQL.

## Semantics

### How the actions combine

- Actions apply in the order written, to a working copy of the
  definition. That copy is checked once at the end against every
  `CREATE TABLE` rule (see "Checks").
- Later actions see earlier ones. `ADD COLUMN c, ADD INDEX (c)` works, and
  so does `RENAME COLUMN a TO b, MODIFY b BIGINT`.
- An action that names something the working copy does not have fails with
  its error (1054 or 1091), even if a later action would create it.
- A column may be dropped and re-added in the same statement, as in MySQL.
- `FIRST` and `AFTER col` place the column relative to the working copy.
  `AFTER` a column that does not exist gives 1054.

### Choosing the algorithm

Each action has the cheapest algorithm it can use. The statement uses the
most expensive of its actions' algorithms (INSTANT < INPLACE < COPY).

| Action | Algorithm |
|---|---|
| `ADD COLUMN` as the last column (see the conditions below) | INSTANT |
| `ADD COLUMN` anywhere else, or not meeting the conditions | COPY |
| `DROP COLUMN` | COPY |
| `RENAME COLUMN`, and `CHANGE` that only renames | INSTANT |
| `ALTER COLUMN SET DEFAULT` / `DROP DEFAULT`, and `MODIFY`/`CHANGE` that only changes the default | INSTANT |
| `MODIFY`/`CHANGE` that only widens a `VARCHAR(n)` to `VARCHAR(m)` with m ≥ n, or `VARCHAR` to `TEXT` | INPLACE |
| `MODIFY`/`CHANGE` that only turns `NOT NULL` into `NULL` | INPLACE |
| Any other `MODIFY`/`CHANGE`: type change, narrowing, `NULL` to `NOT NULL`, moving the column, adding or removing `AUTO_INCREMENT` | COPY |
| `ADD INDEX`, `ADD UNIQUE` | INPLACE |
| `DROP INDEX` | INPLACE |
| `RENAME INDEX` | INSTANT |
| `ADD PRIMARY KEY`, `DROP PRIMARY KEY`, or any change to a primary-key column's type or nullability | COPY |
| `RENAME TO` | INSTANT |
| `AUTO_INCREMENT = n` | INPLACE |

- **Comparisons are by effect, not syntax.** A `MODIFY` that restates the
  column exactly as it is changes nothing and costs INSTANT.
- **Instant `ADD COLUMN` conditions.** The column:
  - is added after every existing column (no `FIRST`, and no `AFTER` unless
    it names the last column);
  - is not `AUTO_INCREMENT`;
  - is not part of a new primary key.

  It may be `NOT NULL`, with or without `DEFAULT`, and may get a
  secondary index in the same statement (that index makes the statement
  INPLACE).
- **ALGORITHM, when given:**
  - `DEFAULT` picks as above.
  - A requested algorithm cheaper than the one needed is refused with
    ERROR 1846: `ALGORITHM=INSTANT is not supported for this operation.
    Try ALGORITHM=INPLACE.` The "Try" names the algorithm needed.
  - A more expensive one is honoured. `ALGORITHM=COPY` rebuilds the table
    even for a rename, and `ALGORITHM=INPLACE` on an instant-only statement
    runs it in place. The in-place and instant paths both change only the
    definition, so in practice only COPY differs.
- **LOCK:** `DEFAULT` and `EXCLUSIVE` are accepted. `NONE` and `SHARED` give
  ERROR 1846 `LOCK=NONE is not supported. Reason: RustQL runs ALTER TABLE
  with an exclusive lock. Try LOCK=EXCLUSIVE.` (with `SHARED` in place of
  `NONE` when that was asked).
- **Result:** `Affected` with the number of rows copied for COPY, and 0 for
  INSTANT and INPLACE, as MySQL reports it.

### Instant ADD COLUMN

Stored rows already record how many columns they hold (the `u16` count in
`encoding.rs`). Today a row whose count differs from the table's is
reported as corrupt.

- A row that holds fewer columns than the table reads each missing
  column's **instant default**. That is the value an existing row should
  have in that column, fixed at the moment the column was added instantly:
  - the column's `DEFAULT`, if it has one;
  - otherwise `NULL` for a nullable column;
  - otherwise the type's implicit value for a `NOT NULL` column: `0`,
    `0.0` or `''`.
  - `NOT NULL DATE`/`DATETIME` without a default has no implicit value in
    strict mode. On a non-empty table this fails with ERROR 1292
    `Incorrect date value: '0000-00-00' for column 'c' at row 1`; on an
    empty table it succeeds.
- The instant default is stored in the catalog next to the column. It is
  separate from the column's current `DEFAULT`, so a later
  `ALTER COLUMN SET DEFAULT` or `DROP DEFAULT` changes what new rows get,
  not what old short rows read.
- A row holding more columns than the table, or fewer than the count the
  table had before its first instant add, is still corrupt.
- Any write of a row (`INSERT`, `UPDATE`, undo, purge) stores the full
  current column count. A short row therefore becomes full the first time
  it is updated.
- A COPY rebuild writes every row in full and clears every instant default,
  so the table no longer has any short rows.
- Both decoders, `decode_row` and the vectorized `decode_row_into`, must
  follow these rules. So must every other reader of the row format (the
  index maintenance and statistics sampling paths).
- Rows of the same table may hold different column counts, after two
  instant adds with rows inserted in between. Each column beyond a row's
  count reads its own instant default.

### COPY

- Build a new clustered tree. Read every row of the old one (latest
  versions, as `fill_index` does; DDL runs after a full purge with no
  other transaction open). Map each row to the new column list:
  - kept columns are converted to their new type with `types::coerce`;
  - added columns take their `DEFAULT`, else `NULL`, else the implicit
    value, with the same DATE rule as instant add;
  - dropped columns are discarded.

  Then insert the row into the new tree.
- **Conversion errors** are `coerce`'s own (1264, 1366, 1292, 1406),
  reporting the row number. Row numbers count from 1 in clustered-key
  order, as MySQL counts them. A `NULL` going into a column that is now
  `NOT NULL` is ERROR 1138 `Invalid use of NULL value`.
- **New primary key:** rows are inserted under the new key, and a duplicate
  key is ERROR 1062 `Duplicate entry '…' for key 'PRIMARY'` (RustQL's
  existing format). Dropping the
  primary key gives the table a hidden row id, numbered from 1 in the old
  key order.
- **New AUTO_INCREMENT column** (added, or an existing column made
  `AUTO_INCREMENT`): rows get values the way an `INSERT` would, in
  clustered-key order, from a running counter that starts at 1.
  - A row whose value is `0` or `NULL` (every row, for an added column)
    takes the counter's value, and the counter goes up by one.
  - A row with a non-zero value keeps it, and the counter moves to at least
    that value + 1.
  - If a generated value collides with a value a later row already holds,
    the statement fails with 1062, as in MySQL.
  - The table's counter ends at the running counter's final value. It is
    carried over to the new tree, because counters are keyed by tree.
- Every secondary index is rebuilt from the new rows into a new tree. A
  `UNIQUE` index that the change violates gives 1062.
- The catalog entry is replaced with the new definition and the new tree
  ids. The old trees are freed only when the commit is durable
  (`drop_tree_at_commit`), as `DROP TABLE` and `DROP INDEX` do today.
- **Crash safety comes from the existing DDL transaction.** The new trees'
  creation, every insert into them, and the catalog write are undo-logged.
  A failure or crash at any point rolls all of it back, and the old trees
  are untouched until commit.
  - This differs from InnoDB, which copies into a `#sql-…` table and uses a
    DDL log. Here the undo log of a large COPY is as big as the table.
  - That is accepted for this milestone and noted in the README.

### INPLACE and INSTANT

- Adding an index builds only the new index tree, reusing `fill_index`.
  Dropping one frees its tree at commit.
- Every other INSTANT/INPLACE action changes only the catalog entry, in
  the DDL transaction.

### Column references in indexes

- **Dropping a column** removes it from every index that contains it. An
  index left with no columns is dropped, as in MySQL.
- **Dropping a column of the primary key** leaves the remaining key
  columns as the key. If none remain, the table gets a hidden row id.
- **Renaming a column** renames it everywhere: in the indexes, and in the
  statistics' histogram list.
- Index column positions (`IndexDef::columns`, `TableDef::primary_key`) are
  recomputed from names whenever the column list changes order.

### RENAME

- `RENAME TABLE a TO b, c TO d` applies the pairs in order, in one DDL
  transaction, so chains such as `a TO tmp, b TO a, tmp TO b` work.
- A pair whose source does not exist is 1146. A pair whose target exists is
  ERROR 1050 `Table 'b' already exists`. Either error undoes every pair.
- Renaming moves the catalog entry and the persistent statistics (the
  stats store is keyed by table name) to the new name. Trees stay where
  they are.

### Checks

After all actions, the working definition must pass every rule
`CREATE TABLE` enforces. The errors below are added or reused:

| Condition | Error |
|---|---|
| Column not found (DROP, MODIFY, CHANGE, RENAME, ALTER, AFTER, index column) | 1054 `Unknown column 'x' in 't'`; for an index column, 1072 as today |
| Duplicate column name | 1060 |
| Dropping every column | 1090 `You can't delete all columns with ALTER TABLE; use DROP TABLE instead` |
| Duplicate index name | 1061 `Duplicate key name 'x'` |
| Index to drop or rename not found | 1091 `Can't DROP 'x'; check that column/key exists` (for `RENAME INDEX`: 1176 `Key 'x' doesn't exist in table 't'`) |
| A second primary key | 1068 |
| `DROP PRIMARY KEY` with none | 1091 `Can't DROP 'PRIMARY'; check that column/key exists` |
| `AUTO_INCREMENT` column not in the primary key, not an integer, or two of them (RustQL's existing rule) | 1075 |
| Invalid default | 1067 |
| Key too long, or TEXT in a key | 1071 / 1170 as today |
| Definition too large for a catalog entry | as `check_def_size` today |
| `RENAME TO` an existing table | 1050 |
| Duplicate key while building a unique index or key | 1062 |
| Conversion during COPY | `coerce`'s errors, or 1138 |

### AUTO_INCREMENT = n

- Sets the next value to use, as MySQL does: `max(n, largest value + 1)`.
- The setting is ignored on a table without an `AUTO_INCREMENT` column,
  also as MySQL does.

### Privileges (M9)

- `ALTER TABLE` needs `ALTER` on the table.
- Adding or dropping an index also passes with `INDEX`, as in MySQL.
- `RENAME TABLE`, and `ALTER TABLE … RENAME`, need `ALTER` and `DROP` on
  the old name, and `CREATE` and `INSERT` on the new one.
- Refusals use the existing 1142 message, naming the first privilege that
  is missing.

### Grant tables

When accounts are enabled, `ALTER TABLE` and `RENAME TABLE` on a table of
the `mysql` grant database are refused with ERROR 3552. This applies
whether the table is the source or the target, and to every action,
renames included, because the server reads those tables by name and
layout. It extends `Connection::guard`, which already refuses
`DROP TABLE`, `CREATE INDEX` and `DROP INDEX` there.

### Transactions

An `ALTER` and a `RENAME TABLE` are DDL, following the existing rules:
- they commit any open transaction first;
- they wait for the exclusive schema lock;
- they run in a transaction of their own.

## Approaches considered

- **A. Always rebuild.** Every `ALTER` copies the table and rebuilds every
  index. There is one code path, but even a column rename copies every row,
  unlike MySQL.
- **B. MySQL 8.0 algorithms (chosen by the user).** Each action takes the
  cheapest safe path (instant, in place or copy), with `ALGORITHM=` to
  request one and 1846 when it cannot be used. It is more work, but it is
  how InnoDB behaves, which is what this project is for.
- **C. B plus online DDL** (`LOCK=NONE` with a row log for concurrent
  writes). Left out: it is a large feature of its own, and RustQL's DDL
  already blocks all other sessions (see Non-goals).

## Design

### Parser (crates/sql)

- `Statement::AlterTable { table: TableName, items: Vec<AlterItem> }`.
  Each `AlterItem` variant maps one-to-one to a line of the syntax above.
- `Statement::RenameTable(Vec<(TableName, TableName)>)`.
- `ALGORITHM` and `LOCK` become items too, so that ordering and
  duplicates are checked in one place.
- `col_def` reuses the `CREATE TABLE` column parser.
- Display round-trips for the new statements, like the existing ones.

### Engine (crates/engine)

A new module `alter.rs`:
1. Resolves the table and checks privileges.
2. Applies the items to a working `TableDef`.
3. Classifies the needed algorithm and checks `ALGORITHM`/`LOCK`.
4. Validates the result with the checks shared with `create_table`, which
   are pulled out of `ddl.rs` into reusable functions.
5. Runs the INSTANT, INPLACE or COPY path.

Once committed, the definition cache is dropped for that table name, and
for the new name on a rename (`forget_def`).

### Catalog format

- Column entries gain an optional instant default, and table entries gain
  the column count before the first instant add.
- The catalog entry `FORMAT_VERSION` goes from 2 to 3. Version 2 entries
  stay readable, with no instant defaults. Version 3 is written only for a
  table with at least one instant column; any other definition is still
  written as version 2, byte for byte, so it grows by nothing.
- The data-file format version (v5) does not change. Existing databases
  open without an upgrade step.

### Statistics

- After a COPY, or after adding an index, the table's statistics are
  recalculated in the same way the existing automatic recalculation does
  it.
- Rename of a table, column or index renames the entries in the stats
  store. Dropping a column or index removes its entries.
- A `MODIFY` that changes a column's type drops that column's histogram.
- **Stats changes wait for the commit.** The stats store is not
  transactional: it writes outside any transaction and is never undone.
  - Every stats change of an `ALTER` or `RENAME TABLE` is queued and applied
    only after the commit, as `forget_at_commit` does for `DROP TABLE`.
  - A failed statement changes no stats.
  - A crash right after the commit can leave stats under the old name, or
    stale. That is accepted, because statistics are estimates. The renamed
    or rebuilt table simply has no stats until automatic recalculation or
    `ANALYZE TABLE`, the same as a new table.

## Testing

- **sqllogictest.** New files `alter_table.slt`, `alter_algorithm.slt` and
  `rename_table.slt`. Together they cover:
  - every action;
  - combinations of actions;
  - the algorithm table, one row per line, each checked with an explicit
    `ALGORITHM=INSTANT` that succeeds or fails with 1846;
  - every error in "Checks".
- **Instant add.**
  - Insert rows, add column `c1`, insert more, add `c2`. Rows of three
    widths then coexist, and every read path returns the right values:
    full scan, index lookup, vectorized on and off, `UPDATE` of an old row,
    and an instant default after `SET DEFAULT`.
  - Then `ALGORITHM=COPY` with no change returns identical rows with no
    short rows left.
- **Narrowing.** Each of `coerce`'s errors, and 1138, fails the whole
  statement, and the table reads exactly as before.
- **Crash.** A crash during a COPY of a multi-page table, at several seeds,
  using the existing crash harness. After recovery:
  - the old definition and every row are there;
  - `CHECK`-style walks of the trees find no dangling tree ids;
  - the same `ALTER` then succeeds.
  - The same is done for a crash after the catalog write and before the
    commit.
- **Rollback.** A failed COPY in the middle, such as a duplicate on a new
  `UNIQUE` at the last row, leaves the old trees and frees the new ones.
- **Parity.** Row and vectorized engines give identical results on tables
  altered each way (`vector_tests.rs`).
- **Server.** An end-to-end `ALTER` over the wire returns the affected-row
  count for COPY, and column metadata reflects the new types.
- **Privileges.** `ALTER` alone allows an alter. `INDEX` alone allows only
  index changes. A rename needs all four privileges.
- **README.** A section "Changing tables" with the algorithm table and the
  InnoDB differences: undo-logged copy; instant add only at the end;
  `LOCK=NONE` refused.

## Left to the builder

- The exact `AlterItem` shape, and how working-definition edits are
  expressed.
- How the checks shared with `CREATE TABLE` are factored.
- How decoders learn instant defaults (passing the column defs instead of
  bare types is fine).
- The order of the COPY steps inside the transaction, as long as crash and
  rollback behave as described.
- Whether INSTANT and INPLACE share one "definition only" path.

## Errors summary

| Code | When |
|---|---|
| 1049 | Altering or renaming a table of another database |
| 1050 | Rename target exists |
| 1054 | Unknown column |
| 1060 | Duplicate column |
| 1061 | Duplicate key name |
| 1062 | Duplicate entry while building a key |
| 1064 | Syntax, duplicate `ALGORITHM`/`LOCK` |
| 1067 | Invalid default |
| 1068 | Multiple primary key |
| 1072 | Key column doesn't exist |
| 1075 | Bad AUTO_INCREMENT column |
| 1090 | Dropping every column |
| 1091 | Can't DROP index/key/primary |
| 1138 | NULL into a column made NOT NULL |
| 1142 | Missing privilege |
| 1146 | Unknown table |
| 1176 | RENAME INDEX of an unknown key |
| 1235 | Unsupported ALTER clause |
| 1264, 1292, 1366, 1406 | Conversion during COPY or instant add |
| 1846 | ALGORITHM or LOCK not supported for the operation |
| 3552 | ALTER or RENAME of a grant table while accounts are enabled |
