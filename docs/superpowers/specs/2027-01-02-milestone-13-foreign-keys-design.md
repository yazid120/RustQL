# Milestone 13: Foreign keys

## Intent

RustQL has no way to say that a row in one table belongs to a row in
another. An `orders.customer_id` can point at a customer that never
existed, or one deleted a minute ago, and nothing notices.

This milestone adds InnoDB's foreign keys, following MySQL 8.0:
- `FOREIGN KEY … REFERENCES …` in `CREATE TABLE` and `ALTER TABLE`;
- `ON DELETE` / `ON UPDATE` with `RESTRICT`, `NO ACTION`, `CASCADE` and
  `SET NULL`;
- checks and cascades that run row by row, inside the statement, with
  InnoDB's locks on the rows they look at;
- the `foreign_key_checks` session variable;
- the `REFERENCES` privilege;
- `SHOW CREATE TABLE`, which prints a table's full definition, foreign keys
  included.

Why:
- Foreign keys are the InnoDB signature feature RustQL is still missing. The
  interesting part is how they meet the lock manager (M5b): a child insert
  share-locks its parent row, a parent delete locks the child rows it checks
  or cascades to, and a cascade is a nested change inside one statement.
- RustQL Admin shows a table's foreign keys, lets you add and drop them, and
  links a foreign-key value to its parent row. The admin half has its own
  spec in the rustql-admin repo:
  `docs/superpowers/specs/2027-01-02-foreign-keys-design.md`. It reads
  foreign keys back through `SHOW CREATE TABLE`.

## Goals

- Table-level `[CONSTRAINT [name]] FOREIGN KEY [index_name] (cols)
  REFERENCES parent (cols) [ON DELETE action] [ON UPDATE action]` in
  `CREATE TABLE`, and as `ALTER TABLE … ADD` of the same clause.
- `ALTER TABLE … DROP FOREIGN KEY name`.
- Every child write is checked against its parent, and every parent delete
  or key change is checked against, or cascaded to, its children. This
  holds for every path that writes rows: `INSERT`, `INSERT … SELECT`,
  `UPDATE` and `DELETE`.
- MySQL's error codes and messages for every refusal listed below.
- Crash safety and statement atomicity: a statement whose check or cascade
  fails changes nothing, in any table, and a crash at any point leaves
  either all of a statement's cascaded changes or none.
- `SHOW CREATE TABLE [db.]t` with MySQL's two columns and layout, for every
  table, with or without foreign keys.
- `DESCRIBE`, `SHOW INDEX`, statistics, both execution engines (row and
  vectorized) and the wire protocol keep working unchanged on tables with
  foreign keys.

## Non-goals

- **Foreign keys across databases.** The parent must be in the same
  database as the child. A cascade would otherwise write to another
  database, which M10 does not allow. `REFERENCES otherdb.t` is refused
  with ERROR 1235 (`… doesn't yet support 'foreign keys to another
  database'`). `REFERENCES currentdb.t` is accepted.
- **`information_schema`** (`KEY_COLUMN_USAGE`, `REFERENTIAL_CONSTRAINTS`).
  `SHOW CREATE TABLE` is the only way to read foreign keys back.
- **`ON DELETE/UPDATE SET DEFAULT`.** InnoDB rejects it too. It is refused
  with ERROR 1235 (`… 'SET DEFAULT'`).
- **`MATCH FULL` / `MATCH PARTIAL`.** Refused with 1235. `MATCH SIMPLE` is
  what InnoDB does and what RustQL does: a child row with any NULL in its
  foreign-key columns is not checked.
- **Non-unique parent keys.** The parent columns must be exactly the
  columns of the parent's primary key or of one of its `UNIQUE` indexes.
  MySQL 8.0 also accepts any index that merely starts with those columns;
  8.4 refuses that by default, as here. See "Approaches considered".
- **Deferred checks.** Checks run immediately, row by row, as in InnoDB,
  not at the end of the statement or transaction.
- **Triggers, `CHECK` constraints, `TRUNCATE`.** None exist in RustQL yet.
- **Table options in `SHOW CREATE TABLE`** (`ENGINE=`, `CHARSET=`,
  `AUTO_INCREMENT=`). RustQL's `CREATE TABLE` accepts none of them, and the
  output must be valid RustQL.

## Anti-goals

- **An orphan row while checks are on.** With `foreign_key_checks = 1`, no
  sequence of statements, in any number of concurrent sessions at either
  isolation level, may commit a child row whose non-NULL key has no parent.
- **A check that trusts a stale read.** Parent and child lookups are current
  reads with locks, never MVCC snapshot reads. A snapshot can show a parent
  that another session has just deleted.
- **A failed statement that leaves part of a cascade behind.**
- **A definition that silently drifts.** After any rename, drop or alter,
  `SHOW CREATE TABLE` of every table involved prints foreign keys that name
  real tables and columns, or the statement was refused. The one allowed
  exception is a foreign key made dangling on purpose with
  `foreign_key_checks = 0` (see below).

## Syntax

```
-- inside CREATE TABLE, as a table element, or after ALTER TABLE t ADD
[CONSTRAINT [symbol]] FOREIGN KEY [index_name] (col [, col ...])
    REFERENCES [db.]parent (col [, col ...])
    [ON DELETE ref_action] [ON UPDATE ref_action]

ref_action: RESTRICT | CASCADE | SET NULL | NO ACTION | SET DEFAULT

ALTER TABLE t DROP FOREIGN KEY symbol

SHOW CREATE TABLE [db.]t

SET [SESSION] foreign_key_checks = {0 | 1 | ON | OFF}
SELECT @@foreign_key_checks
```

- `ON DELETE` and `ON UPDATE` may come in either order, each at most once
  (a repeat is a parse error, 1064).
- The column counts must match (ERROR 1239 `Incorrect foreign key
  definition for 'symbol': Key reference and table reference don't
  match`).
- A `REFERENCES` clause written inside a column definition
  (`pid INT REFERENCES p(id)`) is parsed and ignored, exactly as MySQL
  does. It creates no constraint.
- `CONSTRAINT`, `FOREIGN` and `REFERENCES` become reserved words, as in
  MySQL. `CASCADE`, `RESTRICT`, `ACTION` and `NO` stay usable as
  identifiers.
- `GRANT REFERENCES ON … TO …` and `REVOKE REFERENCES …` become valid.

## Semantics

### Definitions

A foreign key has:
- a **name** (the symbol), unique within the database, compared without
  case (ERROR 1826 `Duplicate foreign key constraint name 'x'`);
- **child columns** in the table that declares it;
- a **parent table** in the same database, possibly the same table (a
  self-reference);
- **parent columns**, as many as child columns;
- an `ON DELETE` and an `ON UPDATE` action. An omitted action is
  `NO ACTION`, which behaves exactly like `RESTRICT` (as in InnoDB).

Without a symbol, the name is `<table>_ibfk_<n>`: n is one more than the
highest n already used in a generated name for that table, starting at 1
(MySQL's rule).

### Rules checked when a foreign key is created

Checked in `CREATE TABLE`, in `ALTER TABLE … ADD`, and when a table that
dangling foreign keys point at is created or renamed into place (see
`foreign_key_checks`):

| Rule | Error |
|---|---|
| Child and parent column lists have the same length | 1239 |
| Every child column exists | 1072 `Key column 'c' doesn't exist in table` |
| Every parent column exists | 3734 `Failed to add the foreign key constraint. Missing column 'p' for constraint 'fk' in the referenced table 'parent'` |
| The parent table exists (unless checks are off) | 1824 `Failed to open the referenced table 'p'` |
| The parent columns are exactly the columns, in order, of the parent's primary key or of one of its `UNIQUE` indexes | 1822 `Failed to add the foreign key constraint. Missing index for constraint 'fk' in the referenced table 'p'` |
| Each child column's type matches its parent column's type: the same type, except that `VARCHAR` lengths may differ | 3780 `Referencing column 'c' and referenced column 'p' in foreign key constraint 'fk' are incompatible.` |
| No child column is listed twice | 1060 `Duplicate column name 'c'` |
| `SET NULL` is not used on a child column declared `NOT NULL` | 1830 `Column 'c' cannot be NOT NULL: needed in a foreign key constraint 'fk' SET NULL` |
| A child column is not `AUTO_INCREMENT` with `ON UPDATE CASCADE` or `SET NULL` | 1235 (RustQL: rare, and its interplay with the counter is not worth it) |
| The name is unique in the database | 1826 |
| `SET DEFAULT`, `MATCH` clause, a parent in another database | 1235 |

### The child index

The child columns need an index whose leading columns are exactly the child
columns, in order. The primary key counts. This is what makes a parent's
delete check cheap, and InnoDB requires it too.
- If one exists, it is used, and `index_name` is ignored.
- Otherwise, an ordinary (non-unique) index is created with the foreign
  key. Its name is `index_name` if given, else the symbol if given, else the
  usual automatic name (the first column's name, then `_2`, `_3`).
- An index that a foreign key relies on cannot be dropped while no other
  index can take its place (ERROR 1553 `Cannot drop index 'i': needed in a
  foreign key constraint`). The same applies to the parent's unique index or
  primary key that a foreign key references.
- Dropping the foreign key does not drop the index (as in MySQL).

### Checks on child writes

When a row is inserted into a child table, or an `UPDATE` changes any of a
row's child columns, and the new values have no NULL:
1. The parent's matching unique index is searched for the new values with a
   **current read and a shared lock**:
   - a live match takes an S record-only lock on that parent index record
     (and, through the secondary-index rule of M5b, on its clustered
     record);
   - no match, under REPEATABLE READ, takes an S gap lock where the value
     would be, as `locking_scan` does for an `eq_unique` miss. Under READ
     COMMITTED, no lock is kept on a miss.
2. No live match is ERROR 1452:
   ``Cannot add or update a child row: a foreign key constraint fails
   (`db`.`child`, CONSTRAINT `fk` FOREIGN KEY (`c`) REFERENCES `parent`
   (`p`) ON DELETE CASCADE)``. The clause is printed the way
   `SHOW CREATE TABLE` prints it.

The S lock is what prevents an orphan: a concurrent delete of that parent
needs an X lock, and waits for this transaction to end (or fails 1205/1213
as usual).

A value equal to one the statement itself inserted earlier, into the same
table (self-reference) or the parent, is found: the statement's own
uncommitted rows are visible to a current read.

Values compare the way the parent's unique index compares them, so
`VARCHAR` trailing-space and case rules are whatever that index already
does.

### Checks and actions on parent writes

When a row is deleted from a parent table, or an `UPDATE` changes any of a
row's referenced columns, and the old values have no NULL, each foreign key
that references the table is handled in turn, in the order the foreign keys
were created:

1. The child's foreign-key index is scanned for the old values with a
   current read:
   - `RESTRICT` / `NO ACTION`: S locks (next-key under REPEATABLE READ,
     record-only under READ COMMITTED). Any live child row is ERROR 1451:
     ``Cannot delete or update a parent row: a foreign key constraint fails
     (`db`.`child`, CONSTRAINT `fk` FOREIGN KEY (`c`) REFERENCES `parent`
     (`p`))``.
   - `CASCADE` and `SET NULL`: X locks, with the same next-key or
     record-only rule.
2. `ON DELETE CASCADE` deletes each matching child row. `ON UPDATE CASCADE`
   sets the child columns to the parent's new values. `SET NULL` sets the
   child columns to NULL. Each of these is an ordinary row change of the
   child table:
   - it writes undo, redo and index entries the same way a `DELETE` or
     `UPDATE` does;
   - it runs the child row's parent-side work in turn (its own children),
     so a cascade can chain;
   - an `ON UPDATE CASCADE` or `SET NULL` change runs the child's checks
     against only its *other* foreign keys whose columns the cascade
     changed, but not against the foreign key that triggered it, as InnoDB
     does. (A cascaded value equals the parent's new key or is NULL, so that
     check could only fail on write order. An unchanged key is not checked
     either: it may point at the parent row this statement has just removed
     or moved, as when two keys of the child reference the same parent.)
   - it is not counted in the statement's affected rows (as in MySQL).
3. **Depth.** A chain deeper than 15 levels is ERROR 3008 `Foreign key
   cascade delete/update exceeds max depth of 15.`
4. **Update cycles.** If an `ON UPDATE CASCADE` or `SET NULL` would update
   a row of a table that is already being updated higher up the chain, it
   acts like `RESTRICT` (ERROR 1451), as InnoDB does. The statement's own
   `UPDATE` counts as the top of the chain. So a self-referencing foreign
   key with `ON UPDATE CASCADE` or `ON UPDATE SET NULL` refuses an update of
   a referenced key that has children, exactly as in MySQL. Deletes higher
   up the chain do not count: `ON DELETE CASCADE` and `ON DELETE SET NULL`
   work on self-referencing tables, and a self-referencing tree is deleted
   whole.
5. No privilege is checked on child tables that a cascade changes (as in
   MySQL).

A parent `UPDATE` that leaves the referenced columns unchanged does no
foreign-key work.

### Order of work inside one statement

InnoDB checks each row as it writes it, and its scan skips rows that a
cascade has already removed. RustQL's `DELETE` and `UPDATE` first collect
and X-lock every matching row, then write them, and `UPDATE` writes in
phases (delete-mark moved rows, write in-place rows, insert moved rows, fix
indexes). To give InnoDB's results:

- **Collected rows are re-read before they are written.** A cascade earlier
  in the same statement can delete or change a row the statement has
  already collected (a `DELETE` on a self-referencing table with `ON DELETE
  CASCADE` or `SET NULL`). Before writing a collected row, the statement
  reads its latest version: a row that is now deleted is skipped (and not
  counted), and a changed row is written from its current values, so index
  entries and undo use what is really there. Today's `1105 row to delete is
  gone` must not be reachable this way.
- **A parent-side action runs after the row's own change is written.** For
  an `UPDATE` that moves a row to a new key, the children are cascaded once
  the new version exists (after the insert phase for moved rows), so
  nothing can observe the parent missing. `RESTRICT` checks may run
  earlier, since they read only the old value.
- **Child-side checks run when the row's new version is written**, and see
  every change the statement wrote before it.

An `UPDATE` cannot loop back into its own table through a cascade (the
update-cycle rule refuses it), so a collected `UPDATE` image can never be
stale. Only `DELETE` needs the re-read to matter, but it is done for both.

### foreign_key_checks

A session variable, default 1, settable with `SET [SESSION]` only (`SET
GLOBAL` is refused with 1227, as for other session-only variables).
It survives `USE`. With 0:
- child writes are not checked, and parent writes neither check nor
  cascade;
- `ALTER TABLE … ADD FOREIGN KEY` does not read existing rows (and is
  INPLACE, below);
- a foreign key may reference a table that does not exist yet (a
  **dangling** foreign key). Only the rules that need the parent are
  skipped; the rest still apply;
- `DROP TABLE` of a referenced parent is allowed and leaves its children's
  foreign keys dangling.

This is what lets a dump create children before their parents.

A dangling foreign key is resolved by name every time it is used:
- with checks on, a child write with non-NULL values fails 1452, because no
  parent row can exist;
- when a table gets that name later (`CREATE TABLE`, `RENAME TABLE` or
  `ALTER … RENAME`), with checks on, it is
  validated against every foreign key pointing at it (1822, 3780). With
  checks off it is not validated, and a later child write finds whatever
  index the new table has, or fails 1452 if it has no suitable unique
  index.

Turning checks back on does not re-check existing rows (as in MySQL).

### DDL on tables with foreign keys

- **DROP TABLE** of a parent with checks on is ERROR 3730 `Cannot drop
  table 'p' referenced by a foreign key constraint 'fk' on table 'c'.`,
  unless every referencing table is dropped by the same statement or is the
  parent itself. Dropping a child needs nothing special.
- **DROP DATABASE** drops everything, as now.
- **RENAME TABLE / ALTER … RENAME** of a parent rewrites every child's
  parent table name in the same transaction. Renaming a child renames its
  generated names `old_ibfk_n` to `new_ibfk_n`, as MySQL does; explicit
  names are kept.
- **RENAME COLUMN / CHANGE** of a column used by a foreign key, on either
  side, rewrites the foreign key to the new name.
- **DROP COLUMN** of a child column: ERROR 1828 `Cannot drop column 'c':
  needed in a foreign key constraint 'fk'`. Of a referenced parent column:
  ERROR 1829 `Cannot drop column 'p': needed in a foreign key constraint
  'fk' of table 'c'`. Dropping the foreign key in the same `ALTER` first
  allows it.
- **MODIFY / CHANGE** a column's type so that a foreign key's types no
  longer match: 3780. Making a `SET NULL` child column `NOT NULL`: 1830.
- **DROP INDEX / DROP PRIMARY KEY** of an index a foreign key relies on:
  1553 (see "The child index").
- **ALTER … ADD FOREIGN KEY** with checks on is **COPY** in MySQL's
  algorithm table, and every existing child row is checked (1452, naming
  the constraint). With checks off it is **INPLACE**. A missing child index
  is built either way. `ALGORITHM=INSTANT` is 1846.
- **ALTER … DROP FOREIGN KEY** is **INPLACE**: only the definition
  changes. An unknown name is ERROR 1091 `Can't DROP 'x'; check that
  column/key exists`.
- A COPY rebuild of a table with foreign keys, on either side, runs no
  foreign-key checks or cascades while it copies rows: the rows are the
  same rows.
- One `ALTER` may drop a foreign key and add one with the same name.

### Privileges (M9)

- A new privilege, `REFERENCES`, at global, database and table level.
  `ALL [PRIVILEGES]` includes it. `SHOW GRANTS` lists it
  after `INDEX`. RustQL already lists `INDEX` after `ALTER`, unlike MySQL;
  appending keeps existing output unchanged.
- Creating a foreign key (`CREATE TABLE` or `ALTER … ADD`) needs
  `REFERENCES` on the parent table, in addition to the usual `CREATE` or
  `ALTER` on the child (ERROR 1142 naming `REFERENCES` and the parent).
- Dropping a foreign key needs only `ALTER` on the child.
- Row checks and cascades need no privilege on the other table.
- `SHOW CREATE TABLE` needs any privilege on the table, as `DESCRIBE` does.

### Grant tables

- `mysql.user` and `mysql.db` gain a `References_priv VARCHAR(1)` column,
  after `Grant_priv`, default `'N'`. Existing instances get it at open by
  an instant `ADD COLUMN` (M12), done once, before accounts are loaded.
- The grant loader reads privilege columns by name, not position.
- `tables_priv.Table_priv` lists may contain `References`.

### SHOW CREATE TABLE

Two text columns, `Table` and `Create Table`. The layout follows MySQL:

```
CREATE TABLE `child` (
  `id` int NOT NULL AUTO_INCREMENT,
  `pid` int DEFAULT NULL,
  `note` varchar(20) NOT NULL DEFAULT 'it''s',
  PRIMARY KEY (`id`),
  UNIQUE KEY `note` (`note`),
  KEY `fk_parent` (`pid`),
  CONSTRAINT `fk_parent` FOREIGN KEY (`pid`) REFERENCES `parent` (`id`) ON DELETE CASCADE
)
```

- Columns in table order, with the type as `DESCRIBE` prints it, then
  `NOT NULL`, then `DEFAULT …` (`DEFAULT NULL` for a nullable column with
  no default, nothing for a `NOT NULL` column with no default), then
  `AUTO_INCREMENT`. Defaults are printed as quoted literals, as MySQL does
  (`DEFAULT '0'`).
- Then `PRIMARY KEY`, then indexes in creation order (`UNIQUE KEY` or
  `KEY`), then foreign keys in creation order.
- A foreign-key line omits `ON DELETE NO ACTION` / `ON UPDATE NO ACTION`
  and prints every other action, `ON DELETE` first.
- Identifiers are backquoted with doubled backquotes inside; strings use
  doubled single quotes.
- The table has no table options line (see Non-goals).
- **Round trip:** running the output as a statement, in an empty database
  with the same parents, creates a table whose `SHOW CREATE TABLE` prints
  the same text. Tests pin this.
- Readable for tables of other databases (`SHOW CREATE TABLE db.t`), like
  `DESCRIBE`. A missing table is 1146.

### Transactions

- DDL commits any open transaction first, as now.
- DML checks and cascades run in the statement's transaction and
  savepoint. A failure rolls the statement back (`rollback_to`), cascaded
  changes included; 1213 rolls the whole transaction back as now; 1205
  keeps the locks as now.

## Approaches considered

- **A. Full InnoDB foreign keys (chosen by the user, "engine and admin").**
  Per-row immediate checks with locks, cascades as nested row changes,
  `foreign_key_checks`, the `REFERENCES` privilege, `SHOW CREATE TABLE`, and
  the admin tool showing and editing foreign keys.
- **B. Checks only.** `RESTRICT` with no cascades and no locks: simpler,
  but it would let orphans in under concurrency, and it skips the part that
  teaches how InnoDB's locks and cascades work.
- **C. Statement-end checks** (the SQL standard's `NO ACTION`). Simpler
  ordering, but not how InnoDB behaves.

Within A, parent keys: MySQL 8.0 accepts a parent index that only starts
with the referenced columns, even a non-unique one. A delete of one of two
parent rows with the same value then cascades to children that still have a
parent. 8.4 refuses such keys by default. RustQL follows 8.4 here (my call):
the parent columns must be exactly a primary or unique key. Cost if wrong:
schemas with a non-unique parent key are refused with 1822.

## Design

### Parser (crates/sql)

- `ForeignKeyClause { name: Option<String>, index_name: Option<String>,
  columns: Vec<String>, parent: TableName, parent_columns: Vec<String>,
  on_delete: RefAction, on_update: RefAction }` with
  `RefAction { Restrict, Cascade, SetNull, NoAction, SetDefault }`.
  `SetDefault` and a `MATCH` clause parse, so the engine can refuse them
  with 1235.
- `CreateTable` gains `foreign_keys: Vec<ForeignKeyClause>`.
- `AlterItem::AddForeignKey(ForeignKeyClause)` and
  `AlterItem::DropForeignKey(String)`, with display round-trips.
- `Statement::ShowCreateTable(TableName)`.
- `Privilege::References`.
- The column-level `REFERENCES` clause is consumed and dropped.

### Engine (crates/engine)

- **Catalog.** `TableDef` gains `foreign_keys: Vec<ForeignKeyDef>`, the
  foreign keys this table declares (the child side), with child columns as
  column positions and the parent table and parent columns by (lowercased)
  name. A table with foreign keys is written as catalog entry version 4:
  the version 3 layout followed by a foreign-key section. A table with none
  is written exactly as today (version 2, or 3 when it has instant
  columns), byte for byte. The data-file format (v5) does not change.
- **Reverse lookup.** "Which foreign keys reference table P" comes from a
  per-database map built from the catalog and kept beside the definition
  cache, invalidated on every DDL that touches a foreign key or a table
  name.
- **A new module `foreign.rs`** holds the checks, the cascade walk, the
  depth and cycle tracking, the error texts and the clause printer shared
  by errors and `SHOW CREATE TABLE`.
- **DML hooks** in `dml.rs`: child checks where a row is inserted or its
  child columns change; parent checks and actions where a row is
  delete-marked or its referenced columns change. Cascades reuse the same
  row-writing primitives (`delete_mark`, `put_version`, `insert_row`,
  `add_entries`, `leave_entries`) and locks (`locking_scan`, `lock_row`).
- **DDL** in `ddl.rs` and `alter.rs`: the creation rules, automatic child
  index, 1553/1828/1829/3730, renames rewriting references, and the
  algorithm rules for ADD and DROP FOREIGN KEY. The foreign-key rules join
  `validate_table` so that `CREATE TABLE` and `ALTER` share them.
- **`SHOW CREATE TABLE`** in `ddl.rs`, next to `describe` and `show_index`,
  and dispatched the same way for other databases.
- **`foreign_key_checks`** follows the `rustql_vectorized` pattern in
  `sysvars.rs` and `session.rs`.
- **Errors.** New codes 1239, 1451, 1553, 1822, 1824, 1826, 1828, 1829,
  1830, 3008, 3730, 3734, 3780. 1451 maps to SQLSTATE 23000 like 1452; the rest
  are HY000.

### Statistics

Unchanged, except that an automatically created child index gets
statistics like any new index, and stats changes still wait for the commit
(M12).

## Testing

- **sqllogictest.** New files:
  - `foreign_keys.slt`: every creation rule and its error, generated names,
    the automatic index, `SHOW CREATE TABLE` output, `DROP FOREIGN KEY`;
  - `foreign_key_actions.slt`: 1452 and 1451, `CASCADE` and `SET NULL` on
    delete and update, chains three deep, a self-referencing tree deleted by
    `ON DELETE CASCADE`, the depth limit (3008, a chain of 16), an update
    cycle acting as `RESTRICT`, composite keys, NULLs skipping checks, and
    affected-row counts that exclude cascaded rows, `ON DELETE SET NULL` on
    a self-referencing table deleting rows whose pointers a cascade has
    just cleared (the re-read rule), and a self-referencing `ON UPDATE
    CASCADE` key update refused with 1451;
  - `foreign_key_ddl.slt`: drop, rename and alter rules on both sides,
    `ALTER … ADD FOREIGN KEY` over existing rows (valid and invalid), the
    algorithm rules, `foreign_key_checks = 0` with a dangling reference,
    a child created before its parent, and validation when the parent is
    created later or renamed into place.
- **Atomicity.** A multi-row `DELETE` whose third row hits 1451 after the
  first two cascaded: every table reads exactly as before.
- **Locking** (`concurrency_tests.rs`), at both isolation levels:
  - a child insert holds an S lock: a concurrent parent delete waits, then
    fails 1451 once the insert commits, or succeeds once it rolls back;
  - a parent delete with `CASCADE` holds X locks on the child rows: a
    concurrent child update of one of them waits;
  - a concurrent insert of a child for a parent being deleted cannot commit
    an orphan (the anti-goal), over many runs;
  - a deadlock between a child insert and a parent delete ends in 1213 for
    one side with no orphan.
- **Crash.** A crash in the middle of a cascading delete across two tables,
  at several seeds, with the existing crash harness: after recovery, either
  every cascaded change is there or none.
- **Catalog.** Version 4 round-trips; a table without foreign keys is byte
  for byte what the M12 writer wrote; version 2 and 3 entries still read.
- **Grant tables.** An instance created before this milestone opens, gains
  `References_priv`, keeps every existing grant, and `GRANT REFERENCES`
  then works. `REFERENCES` is needed to create a foreign key, and not to
  drop one.
- **Parity.** Row and vectorized engines give identical results on tables
  with foreign keys (`vector_tests.rs`).
- **Round trip.** `SHOW CREATE TABLE` output for a spread of tables
  (every type, defaults with quotes, keys, composite foreign keys, every
  action) recreates identical tables.
- **Server.** `SHOW CREATE TABLE` over the wire returns two text columns;
  1451 and 1452 arrive with SQLSTATE 23000.
- **README.** A section "Foreign keys": syntax, actions, locking,
  `foreign_key_checks`, the differences from MySQL 8.0 (unique parent key
  required; same database only; no `SET DEFAULT`), the self-reference
  update rule (`ON UPDATE CASCADE` on a self-referencing key refuses with
  1451, as in MySQL), and `SHOW CREATE TABLE` moved out of "Not supported".

## Calls made after review

Settled without asking, each with what it costs if wrong:
1. **Rows a cascade already removed are skipped**, by re-reading each
   collected row before writing it (InnoDB's result). Cost: a small extra
   read per row in `DELETE` and `UPDATE`.
2. **A cascaded change skips the check of the foreign key that caused it**
   and checks only the child's other foreign keys whose columns it changed
   (InnoDB). Cost: none known.
3. **The statement's own `UPDATE` counts for the update-cycle rule**, so a
   self-referencing `ON UPDATE CASCADE` refuses key changes with children,
   as MySQL does. Cost: such updates need `foreign_key_checks = 0` or a
   delete-and-insert.
4. **Renaming a table into a dangling foreign key's parent name validates
   it** with checks on, as MySQL does. Cost: none.
5. **A missing parent column is 3734**, MySQL 8.0's code, not 1822.
6. **`REFERENCES` is listed after `INDEX` in `SHOW GRANTS`**, appended to
   RustQL's existing order rather than moved to MySQL's. Cost: grant lists
   differ from MySQL's order, as they already do.
7. **The parent key must be a primary or unique key** (MySQL 8.4's default,
   stricter than 8.0). Cost: see "Approaches considered".
8. **`SHOW CREATE TABLE` prints no table options**, so its output is valid
   RustQL. Cost: it differs from MySQL's last line.
9. **Foreign keys stay inside one database.** Cost: cross-database
   references are refused with 1235.

## Left to the builder

- The exact shape of `ForeignKeyDef` and the version 4 section, as long as
  versions 2 and 3 stay readable and unchanged on write.
- How the reverse-lookup map is cached and invalidated.
- How the cascade walk tracks depth and already-updated tables (recursion
  or an explicit stack; the 64 MB statement stack from M3b is available).
- Where exactly each check sits inside `insert`, `update` and `delete`, as
  long as the semantics above hold.
- The order of work inside `ALTER … ADD FOREIGN KEY` COPY, as long as crash
  and rollback behave as M12 describes.

## Errors summary

| Code | When |
|---|---|
| 1060 | A child column listed twice |
| 1072 | Child column doesn't exist |
| 1091 | DROP FOREIGN KEY of an unknown name |
| 1142 | Missing `REFERENCES` (or `CREATE`/`ALTER`) privilege |
| 1146 | SHOW CREATE TABLE of a missing table |
| 1235 | `SET DEFAULT`, `MATCH`, parent in another database, AUTO_INCREMENT child with ON UPDATE CASCADE/SET NULL |
| 1239 | Column counts differ |
| 1451 | Parent delete/update with child rows (RESTRICT/NO ACTION, or an update cycle) |
| 1452 | Child write with no parent |
| 1553 | Dropping an index a foreign key needs |
| 1822 | No matching primary/unique key in the parent |
| 1824 | Parent table missing with checks on |
| 1826 | Duplicate foreign key name in the database |
| 1828 | Dropping a child column |
| 1829 | Dropping a referenced parent column |
| 1830 | `SET NULL` on a `NOT NULL` column |
| 3734 | A parent column doesn't exist |
| 1846 | `ALGORITHM=INSTANT` for ADD FOREIGN KEY |
| 3008 | Cascade deeper than 15 |
| 3730 | Dropping a referenced table with checks on |
| 3780 | Incompatible column types |
- 1451 and 1452 use SQLSTATE 23000; every other code uses the SQLSTATE the server already maps it to, or HY000.
