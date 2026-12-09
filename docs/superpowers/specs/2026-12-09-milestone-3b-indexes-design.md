# RustQL Milestone 3b — Secondary Indexes: Design

Parent roadmap: `docs/superpowers/specs/2026-12-05-rustql-design.md` (Milestone 3).
Builds on 3a: `docs/superpowers/specs/2026-12-08-milestone-3a-queries-design.md`.

## Intent

RustQL is a learning and portfolio project: a MySQL-like database whose every core layer is
hand-written, modelled on InnoDB. Milestone 3a gave `SELECT` a planner and an executor, but
every query still reads whole tables — even `WHERE id = 5`. Milestone 3b adds secondary
indexes the InnoDB way, keeps them correct on every write, enforces `UNIQUE`, and teaches the
planner to use an index (or the primary key) instead of a full scan, visibly in `EXPLAIN`.

The user chose to include `UNIQUE` indexes ("your call" after the trade-off was laid out).

## Goals

- `CREATE [UNIQUE] INDEX name ON t (col, ...)`, `DROP INDEX name ON t`.
- In `CREATE TABLE`: column-level `UNIQUE [KEY]`, table-level `UNIQUE [INDEX|KEY] [name] (cols)`
  and `INDEX|KEY [name] (cols)`.
- Indexes kept in step with every `INSERT`, `UPDATE` and `DELETE`; `UNIQUE` enforced with
  Milestone 2's all-or-nothing statement rule.
- `SHOW INDEX FROM t`; `DESCRIBE` shows `UNI` / `MUL`.
- Planner access paths: primary-key lookup and range scan, secondary-index lookup and range
  scan, index nested-loop join; all shown in `EXPLAIN`.
- Files written by Milestones 2 and 3a open unchanged.

## Non-goals (later)

Prefix indexes (`col(10)`), `FULLTEXT`, `SPATIAL`, descending index columns, functional
indexes; `ALTER TABLE ... ADD/DROP INDEX`; index-only (covering) scans; `IN (...)` lists and
`OR` as index lookups; using an index to satisfy `ORDER BY` or `GROUP BY`; using indexes in
`UPDATE`/`DELETE` (they keep Milestone 2's full scan); statistics and cost-based choice
(Milestone 7); crash-atomic multi-tree writes (Milestone 4, WAL).

## Anti-goals

- Any external crate.
- A query that returns different rows because an index was used. An index changes speed,
  never results (row order of unordered queries may differ, as in MySQL).
- An index that disagrees with its table after a statement that returned an error.

## Constraints

- Zero external crates; verification on the dev machine is check/clippy/fmt plus whatever
  test binaries Windows Smart App Control lets start (see the 3a plan's constraints).
- No storage-crate change: each index is an ordinary `BTree` in the same file. The file
  header's format version stays 1.
- The B+tree limits keys to 1024 bytes (`MAX_KEY`).

## Approaches

| Approach | Trade-off | Decision |
|---|---|---|
| Each index is its own B+tree; key = indexed columns + the row's clustered key; value = the clustered key. Lookups go index → table (InnoDB) | Two B+tree reads per row found; simplest correct design; same as InnoDB | **Chosen** |
| Index stores a full copy of the row | One read per row, but space and every write multiply by the number of indexes | Rejected |
| Index maps each value to a list of clustered keys | Compact for repeated values, but one hot value outgrows a page; delete/update must rewrite lists | Rejected |

## Architecture

### On disk

- An index entry is a B+tree entry whose **key** is `encode_key(indexed values) ++ ck` and
  whose **value** is `ck`, where `ck` is the row's clustered key — the encoded primary key, or
  the hidden 6-byte row-id key for tables without one. Appending `ck` makes every key unique
  even for repeated values and NULLs; storing it again as the value saves decoding it out of
  the key. `encode_key` concatenates self-delimiting per-value encodings, so
  `encode_key(prefix values)` is a byte prefix of every matching entry and prefix/range
  scans work directly on bytes. (Builder: confirm `TAG_NULL` sorts lowest, as NULL must.)
- **Catalog entries get format version 2**, which appends the table's indexes after the
  existing fields: u16 count, then per index: name (string), unique flag (u8), u16 column
  count and u16 column positions, tree meta page id (u64). Decoding accepts version 1 (no
  indexes) and version 2; encoding always writes version 2. Files from Milestones 2/3a
  therefore open, and gain version-2 entries as their tables change. Older RustQL binaries
  cannot read version-2 entries; that is acceptable.
- `TableDef` gains `indexes: Vec<IndexDef { name, unique, columns: Vec<usize>, tree_meta }>`
  in creation order.

### SQL

```
CREATE [UNIQUE] INDEX name ON t (col [, col] ...)
DROP INDEX name ON t
CREATE TABLE t (
  col TYPE ... [UNIQUE [KEY]] ...,
  [UNIQUE [INDEX|KEY] [name] (col, ...)],
  [{INDEX|KEY} [name] (col, ...)]
)
SHOW {INDEX|INDEXES|KEYS} FROM t
```

`INDEX` and `UNIQUE` become reserved words; `KEY` already is.

### Index rules and errors

| Situation | Result |
|---|---|
| Name omitted | Name of the first column; if taken, `<col>_2`, `<col>_3`, ... (MySQL) |
| Name already used on the table (case-insensitive), or `PRIMARY` | `ERROR 1061: Duplicate key name 'x'`; `PRIMARY` gives `ERROR 1280: Incorrect index name 'PRIMARY'` |
| Unknown column | `ERROR 1072: Key column 'x' doesn't exist in table` |
| Same column twice | `ERROR 1060: Duplicate column name 'x'` |
| `TEXT` column | `ERROR 1170: BLOB/TEXT column 'x' used in key specification without a key length` |
| Worst-case key (index columns + clustered key, sizes as for primary keys) over 1024 bytes | `ERROR 1071: Specified key was too long; max key length is 1024 bytes` |
| More than 64 indexes on a table | `ERROR 1069: Too many keys specified; max 64 keys allowed` |
| `DROP INDEX` of an unknown name | `ERROR 1091: Can't DROP 'x'; check that column/key exists` |
| Unknown table | `ERROR 1146` (Milestone 2 text) |

Creating an index on a table with rows scans the table and fills the new tree. If a
`UNIQUE` index meets a duplicate, the new tree is destroyed, the catalog is untouched, and
the statement fails with 1062.

### UNIQUE and writes

- A `UNIQUE` index allows any number of rows whose indexed values contain a NULL (MySQL).
  Otherwise two rows may not share the indexed values.
- Duplicate error: `ERROR 1062: Duplicate entry '<values joined by ->' for key '<index name>'`
  — unqualified, matching Milestone 2's `for key 'PRIMARY'` (MySQL 8.0.19+ prefixes the table
  name; RustQL keeps the shorter form for both, our call).
- **INSERT:** phase 1 (validation) also checks each new row against every unique index — both
  against existing entries (a prefix probe) and against the other rows of the same statement.
  Phase 2 writes the row, then one entry per index.
- **UPDATE:** phase 1 computes the final state of each unique index: existing entries, minus
  the entries of the rows being updated, plus their new entries; any non-NULL repeat is 1062
  and nothing is written. Phase 2 removes each changed row's old index entries and writes the
  new ones (an index entry changes when an indexed column or the clustered key changes).
- **DELETE:** removes each row's index entries with the row.
- **DROP TABLE** destroys the index trees as well as the table tree (same catalog-first order
  as Milestone 2). **DROP INDEX** removes the catalog entry, flushes, then destroys the tree.
- Writes still flush after every statement. A crash in the middle of a statement can leave a
  table and its indexes out of step; Milestone 4's WAL fixes that, as it does for tables today.

### SHOW INDEX and DESCRIBE

- `SHOW INDEX FROM t` returns columns `Table, Non_unique, Key_name, Seq_in_index,
  Column_name, Null, Index_type` (a subset of MySQL's, our call): one row per index column,
  `PRIMARY` first, then indexes in creation order; `Non_unique` 0/1; `Null` is `YES` or empty;
  `Index_type` is `BTREE`. A table without a primary key shows no `PRIMARY` rows.
- `DESCRIBE` `Key` column: `PRI` for primary-key columns; else `UNI` if the column is the only
  column of a unique index; else `MUL` if it is the first column of any index; else empty.

### Access paths in the planner

A new plan node replaces `TableScan` when an index applies:

```
IndexScan { table, label, index: Primary | Secondary(i), eq: Vec<Expr>, range: Option<Range> }
```

`eq` are values for the index's leading columns; `range` bounds the next column
(`lower: Option<(Expr, inclusive)>`, `upper: Option<(Expr, inclusive)>`).

- **Usable conjuncts** are the ones pushed onto that table (3a's pushdown, including a left
  join's right-only `ON` conjuncts): `col = c`, `c = col`, `col <op> c` with `< <= > >=`,
  `col BETWEEN c1 AND c2`, and `col IS NULL` (as `= NULL` on the index), where `col` is a
  plain column of this table and `c` contains no column reference.
- **Constants must convert exactly** to the column's type, or the conjunct is not used for
  the index (it stays a filter): integers for TINYINT/INT/BIGINT (BOOLEAN too); integers or
  doubles for DOUBLE; text for VARCHAR/TEXT; DATE/DATETIME values, or text that parses as one,
  for temporal columns (a DATETIME constant on a DATE column only if it is midnight). For a
  range, a constant that does not convert exactly is not used (e.g. `int_col > 2.5`). This
  keeps byte order equal to SQL order: an index never changes results.
- **Choice, by rule, per table** (deterministic; Milestone 7 replaces it with costs):
  1. Equality on every primary-key column → single-row primary lookup.
  2. Equality on every column of a unique index, no NULL constant → single-row lookup on it.
  3. Otherwise the index (primary key counted as an index) with the longest equality prefix;
     ties: primary key, then unique before non-unique, then creation order. A range on the
     next column is added when present.
  4. Otherwise a range on the first column of the primary key, then of each index in
     creation order.
  5. Otherwise `TableScan`.
- Conjuncts used for the index are removed from the table's `Filter`; the rest stay.
- Constants are evaluated once when the operator opens.

### Index nested-loop join

For an inner or left join whose right input is a single table: if a join key `l = r` (from
3a's hash-key detection) has `r` as the first column of the right table's primary key or of
one of its indexes, the planner chooses an **index nested-loop join** instead of a hash join
(MySQL 8 prefers an index lookup to a hash join, our call to follow it). Several keys on
consecutive leading columns of the same index are all used. For each left row the right side
is looked up through the index with the left values converted as above (a value that does
not convert exactly finds nothing — e.g. 2.5 in an INT index); right-only filters apply to
the found rows; the remaining join conjuncts are the join condition. Left joins NULL-fill as
before. Plan node:

```
IndexNestedLoopJoin { left, table, label, index, keys: Vec<Expr /* left exprs */>,
                      right_filter: Option<Expr>, kind, cond: Option<Expr> }
```

### Execution

- `IndexScan` on `Primary`: a range over the table tree with bounds built from
  `encode_key(eq ++ bound)`; rows decode as in `TableScan`.
- `IndexScan` on `Secondary`: a range over the index tree; each entry's value is a clustered
  key; the row is fetched with `BTree::get` on the table tree. A missing row is an error
  (`ERROR 1105: Unknown error: index entry without row`), not a silent skip.
- Range bounds on encoded bytes: equality prefix `p` → `[p, successor(p))`; inclusive /
  exclusive bounds on the next column map to the matching byte bounds (the builder writes a
  small helper with unit tests; NULL never satisfies a range: lower bounds start above the
  NULL tag).
- Output order is index order; queries without `ORDER BY` may return rows in a different
  order than before, as in MySQL. Primary-key scans keep primary-key order. Some 3a plan
  shapes do change (see "Settled after the builder check").

### EXPLAIN

| Node | Line |
|---|---|
| single-row lookup | `-> Single-row index lookup on <label> using <index> (<col> = <c>, ...)` |
| lookup | `-> Index lookup on <label> using <index> (<col> = <c>, ...)` |
| range | `-> Index range scan on <label> using <index> over (<range>)` |
| index nested loop | `-> Nested loop inner join` / `left join` (+ ` (<cond>)`), children: left input, then the right lookup line (with `(<col> = <left expr>)`), under a `-> Filter:` line when there is a right filter |

`<index>` is `PRIMARY` or the index name. `<range>` prints MySQL-style: equality prefix as
`<col> = <c>` joined by ` AND `, then the bound as `<lo> < <col>`, `<col> <= <hi>`, or
`<lo> <= <col> < <hi>` (the operators as given). Columns print qualified, as in 3a.

## Testing

- Unit tests: catalog v1 → v2 decode; index naming; byte-bound helper (prefix successor,
  inclusive/exclusive, NULL exclusion); exact constant conversion; access-path choice for each
  rule; uniqueness checks for INSERT and UPDATE (including swaps such as
  `UPDATE t SET u = 3 - u` over `u` in {1, 2}, which must succeed).
- slt files: `indexes.slt` (DDL, errors, SHOW INDEX, DESCRIBE), `unique.slt` (1062 cases,
  NULLs, multi-row and UPDATE atomicity), `index_scans.slt` (results and `EXPLAIN` for every
  access path and the index nested-loop join, inner and left).
- **Index consistency check** (test helper): for a table, every row has exactly one entry in
  each index and every entry points to an existing row with matching values; run it after
  every write in the slt-style unit tests.
- **Same results with and without indexes**: a test builds two copies of a table with the same
  random rows, one with indexes, runs a fixed set of `WHERE` and join queries on both, and
  compares sorted results.
- Persistence: create indexes, close, reopen, query through them; open a file whose catalog
  entries are version 1.

## Settled after the builder check

All our calls; none changes what the user asked for.

- **Which constants can drive an index: literals only.** `c` qualifies when it is a literal,
  a literal under unary minus, or `NULL` (for `IS NULL`) — decided at plan time from the
  literal itself, so plans stay plain data and `EXPLAIN` is exact. Anything else (`5/2`,
  `1 + 1`) stays a filter. The exact-conversion rule applies to the literal's value.
  Index nested-loop joins convert the left value at run time, per probe.
- **Index nested-loop joins also use the primary key** (MySQL's `eq_ref`), so several 3a
  expectations change: `explain.slt` and the `explain.rs` unit test (`o JOIN u ON o.uid = u.id`
  becomes an index nested-loop join on `u`'s primary key) and the `plan.rs` shape tests
  `hash_join_from_on` and the `JOIN s ON s.code = u.name` case. Those tests are rewritten,
  and hash-join coverage is kept by joining on columns that have no index. Exception: when
  the right table's own pushed conjuncts already give it a single-row lookup (rules 1–2),
  the join keeps 3a's method over that lookup instead of an index nested-loop join.
- **Size limits.** At most 16 columns per index:
  `ERROR 1070: Too many key parts specified; max 16 parts allowed`. Before any tree is
  created, the new table definition is encoded and checked against the catalog's entry size
  limit; too large gives Milestone 2's error for oversized definitions (1118), and nothing
  changes. The 64-index limit stays.
- **Creation order inside `CREATE TABLE`** is source order: a column-level `UNIQUE` counts at
  its column's position, table-level clauses where they appear. This order drives automatic
  names, `SHOW INDEX` row order and tie-breaks.
- **`DROP INDEX `PRIMARY` ON t`** is `ERROR 1091` (dropping the primary key would rebuild the
  table; not in 3b).

## Left to the builder

Exact type and module names (an `index` module in `engine` is suggested); how the
byte-bound helper is shaped; whether the access-path chooser lives in `plan.rs` or its own
file; the exact text of errors this document does not quote (follow MySQL).
