# RustQL Milestone 3a — Richer Queries: Design

Parent roadmap: `docs/superpowers/specs/2026-12-05-rustql-design.md` (Milestone 3).
Builds on Milestone 2: `docs/superpowers/specs/2026-12-06-milestone-2-sql-design.md`.

## Intent

RustQL is a learning and portfolio project: a MySQL-like database whose every core layer is
hand-written. Milestone 2 runs one-table `SELECT ... WHERE` as a single loop. Milestone 3a
gives `SELECT` a real query engine — a planner that turns a query into a tree of operators,
and an executor that pulls rows through that tree — and uses it for joins, grouping,
sorting, `LIMIT` and `EXPLAIN`.

Milestone 3 was split in two at the user's request: **3a** (this document: richer queries,
no on-disk change) and **3b** (secondary indexes, index scans, index choice in `EXPLAIN`).
3a must leave a planner that 3b's index scans can plug into.

## Goals

- Joins: `FROM a, b`, `[INNER] JOIN ... ON`, `LEFT [OUTER] JOIN ... ON`, `CROSS JOIN`;
  table aliases; qualified columns `t.col` and `t.*`.
- Hash join when the join condition contains an equality; nested-loop join otherwise.
- `GROUP BY`, `HAVING`, aggregates `COUNT(*)`, `COUNT`, `SUM`, `AVG`, `MIN`, `MAX`, each
  with optional `DISTINCT`; `SELECT DISTINCT`.
- `ORDER BY` expression, alias or column position, `ASC`/`DESC`.
- `LIMIT n`, `LIMIT n OFFSET m`, `LIMIT m, n`.
- `EXPLAIN SELECT ...` printing the plan as a tree.
- Same MySQL behaviour and error numbers as Milestone 2 wherever MySQL defines them.

## Non-goals (3b or later)

Indexes and index scans (3b); `RIGHT JOIN`, `NATURAL JOIN`, `JOIN ... USING`,
parenthesized joins; subqueries, `UNION`, CTEs, window functions; functions other than the
five aggregates; `ORDER BY`/`LIMIT` on `UPDATE`/`DELETE`; `INSERT ... SELECT`;
`EXPLAIN` of non-`SELECT` statements; sorting or hashing more data than fits in memory;
join reordering and cost estimates (Milestone 7).

## Anti-goals

- Any external crate.
- Building each operator's whole result before handing it on. Rows flow one at a time, so
  `LIMIT` stops the scan early.
- A different answer from MySQL without saying so in this document.

## Constraints

- **Zero external crates**, dev-dependencies included (Smart App Control blocks build
  scripts and proc-macros on the dev machine).
- Verification on the dev machine is check-only: `cargo check --workspace --all-targets`,
  `cargo clippy --workspace --all-targets -- -D warnings`, `cargo fmt --all -- --check`.
  Tests are written to compile and be desk-checked; they run on Linux/WSL.
- No change to the file format: files written by Milestone 2 open unchanged.
- `INSERT`, `UPDATE` and `DELETE` keep their Milestone 2 code paths.

## Approaches

| Approach | Trade-off | Decision |
|---|---|---|
| Planner builds a plan tree; executor runs pull-based (Volcano) operators, one row per `next()` | Most structure to write; `EXPLAIN` and 3b's index scans fall out of it; `LIMIT` stops early | **Chosen** (also the roadmap's choice) |
| Each operator materializes its full result into a `Vec` | Simpler, but hides the iterator model this project exists to teach, and `LIMIT` cannot stop a scan | Rejected |
| Grow Milestone 2's single-table loop feature by feature | Least code now; no plan for `EXPLAIN` to show, nowhere for index scans to go | Rejected |

## Architecture

### SQL crate

Grammar additions:

```
SELECT [DISTINCT] select_list
  [FROM from_list]
  [WHERE expr]
  [GROUP BY item, ...]
  [HAVING expr]
  [ORDER BY item [ASC | DESC], ...]
  [LIMIT count | LIMIT count OFFSET skip | LIMIT skip, count]

from_list := join_chain [, join_chain] ...
join_chain := table_ref { [INNER] JOIN table_ref ON expr
                        | LEFT [OUTER] JOIN table_ref ON expr
                        | CROSS JOIN table_ref } ...
table_ref := name [[AS] alias]

EXPLAIN select
```

- `count` and `skip` are non-negative integer literals; anything else is `ERROR 1064`.
- `JOIN` binds tighter than the comma, as in MySQL. Joins associate left to right.
- Aggregate calls: `COUNT(*)`, and `COUNT|SUM|AVG|MIN|MAX ( [DISTINCT] expr )`, names
  case-insensitive. `*` is accepted only inside `COUNT`. Any other `name(` is
  `ERROR 1305: FUNCTION <name> does not exist`.
- New AST pieces (exact names are the builder's): `Select` gains `distinct`, `from` (the
  join tree), `group_by`, `having`, `order_by` (expr + descending flag), `limit`, `offset`;
  `Expr` gains an aggregate variant (function, `DISTINCT` flag, argument or `*`);
  `Statement::Explain(Select)`. Every select-list item keeps its source text (used for
  headers of expressions; see Name resolution).
- New reserved keywords (`JOIN`, `INNER`, `LEFT`, `RIGHT`, `OUTER`, `CROSS`, `NATURAL`,
  `ON`, `USING`, `GROUP`, `BY`, `HAVING`, `ORDER`, `ASC`, `DESC`, `LIMIT`, `DISTINCT`,
  `EXPLAIN`) must not stop working as backtick-quoted identifiers. An unquoted alias that is
  one of these keywords is a syntax error, as in MySQL. `OFFSET` and `FULL` are not reserved
  (as in MySQL): `offset` stays a valid column name.
- `RIGHT [OUTER] JOIN`, `NATURAL [INNER | LEFT [OUTER] | RIGHT [OUTER]] JOIN` and
  `JOIN ... USING (cols)` are valid MySQL but not supported: `ERROR 1235: This version of
  RustQL doesn't yet support 'RIGHT JOIN'` / `'NATURAL JOIN'` / `'JOIN ... USING'`.
  Malformed variants stay 1064.

### Name resolution

- Each `FROM` entry is known by its alias if it has one, otherwise by its table name
  (lowercased). Two entries with the same name: `ERROR 1066: Not unique table/alias: 'x'`.
  Once a table has an alias, its real name no longer qualifies columns.
- The query's scope is the concatenation of every entry's columns, in `FROM` order.
  An unqualified name found in more than one entry:
  `ERROR 1052: Column 'x' in <clause> is ambiguous`. Not found:
  `ERROR 1054: Unknown column 'x' in '<clause>'`, with clause names
  `field list`, `on clause`, `where clause`, `group statement`, `having clause`,
  `order clause`.
- An `ON` condition may only use columns of the entries to its left in the same chain and of
  the entry it joins; anything else is 1054 `in 'on clause'`.
- `*` expands to every column of every entry in `FROM` order; `t.*` to that entry's columns.
  `t.*` with an unknown `t` is `ERROR 1051: Unknown table 't'` (Milestone 2 behaviour).
  Headers are bare column names, so a join may produce duplicate headers, as in MySQL.
- Headers of other select items, as in MySQL: the alias if there is one; else the value of
  a bare string literal; else, for a plain (possibly qualified) column, the column name as
  written without its qualifier (`SELECT u.name` -> `name`, `SELECT u.NaMe` -> `NaMe`);
  else the item's source text (`u.id + 1`).

### Plan

The planner turns a bound `Select` into a tree of plan nodes (plain data, so `EXPLAIN`
can print it without running anything). Node kinds:

| Node | Does |
|---|---|
| `TableScan(table)` | Every row of the table, in primary-key order |
| `Filter(expr)` | Keeps rows where `expr` is true |
| `NestedLoopJoin(kind, condition)` | For each left row, every right row; `kind` is inner or left |
| `HashJoin(kind, keys, residual)` | Builds a hash table from the right input, probes with each left row |
| `Aggregate(group keys, aggregates)` | One output row per group (one row total without `GROUP BY`) |
| `Distinct` | Drops repeated rows |
| `Sort(keys)` | Orders all input rows |
| `Limit(count, offset)` | Skips `offset`, stops after `count` |
| `Project(exprs)` | Computes the select list |
| `SingleRow` | One empty row, for `SELECT` without `FROM` |

Planning steps, in order:

1. **Joins.** A left-deep tree in `FROM` order. The comma and `CROSS JOIN` are inner joins
   with no condition. No reordering.
2. **Predicate pushdown.** `WHERE` is split on `AND`. A conjunct that uses columns of only
   one table moves into a `Filter` directly above that table's scan — unless the table is
   the right side of a `LEFT JOIN` (that would change the result). Conjuncts with no column
   reference stay at the top. The rest stay above the join that first sees all their tables.
3. **Join method.** For an inner join, the `ON` conjuncts plus the `WHERE` conjuncts that sit
   just above it are examined; for a left join, only `ON` conjuncts. Each conjunct of the
   form `left_expr = right_expr`, where one side uses only left-input columns and the other
   only right-input columns, becomes a hash key — **if both sides are plain column
   references of the same class** (numeric: TINYINT/INT/BIGINT/DOUBLE; text:
   VARCHAR/TEXT; temporal: DATE/DATETIME). With at least one key the join is a `HashJoin`
   and the other conjuncts become its residual condition; otherwise it is a
   `NestedLoopJoin`. (The class rule exists because `compare` treats `'1' = 1` as equal;
   a hash on mixed classes would disagree with it.)
4. **Aggregation.** Present if there is a `GROUP BY` or any aggregate in the select list,
   `HAVING` or `ORDER BY`. `HAVING` becomes a `Filter` above it.
5. **Projection, distinct, sort, limit.** `Project`, then `Distinct` if requested, then
   `Sort`, then `Limit`. `ORDER BY` may use columns that are not in the select list (for a
   non-aggregate, non-`DISTINCT` query): the planner sorts before projecting in that case,
   or carries hidden columns — the builder's choice, as long as headers and output columns
   are exactly the select list.

### Execution

- Operators implement one trait, roughly `fn next(&mut self) -> Result<Option<Row>>` with
  `Row = Vec<Value>`. Plan nodes are turned into boxed operators when the query runs.
  `SELECT` still returns `QueryResult::Rows` by collecting the top operator's rows.
- `TableScan` streams from `BTree::range`/`iter` (`RangeIter` holds no page guards between
  calls).
- **Nested-loop join** reads the right input once into memory, then loops. A left join emits
  the left row with NULLs for the right side when nothing matched.
- **Hash join** builds from the right input, probes with the left input, so output follows
  left-input order. A NULL key never matches. Residual conditions are checked per match.
- **Hash keys and group keys** are built by normalizing each value and passing it to the
  existing `encode_key`: an integral `Double` becomes `Int` (so `1` and `1.0` meet), a
  `Date` becomes the `DateTime` of its midnight. NULLs form one group, as in MySQL.
- **Aggregate** keeps groups in a `BTreeMap` keyed by the encoded group key, so output comes
  out in group-key order (deterministic; MySQL does not promise an order).
- **Sort** is stable, in memory. NULL is smaller than every value (first in `ASC`, last in
  `DESC`); otherwise `compare`. Values `compare` cannot order (e.g. a date against a number)
  order by type: numbers, then text, then temporal values.
- **Limit** stops pulling from its input once it has emitted `count` rows; `LIMIT 0` pulls
  nothing.
- Truth of `WHERE`, `ON` and `HAVING` uses Milestone 2's `is_true`.

### Aggregates

| Aggregate | Result | Empty input |
|---|---|---|
| `COUNT(*)` | Int, number of rows | 0 |
| `COUNT(x)` | Int, number of non-NULL `x` | 0 |
| `SUM(x)` | Int if every input is an integer (overflow: `ERROR 1690: BIGINT value is out of range in 'sum(t.x)'`, printed by the expression printer), otherwise Double | NULL |
| `AVG(x)` | Double | NULL |
| `MIN(x)`, `MAX(x)` | the smallest/largest non-NULL value, by the sort order above | NULL |

- NULL inputs are ignored. `DISTINCT` drops repeated inputs (by normalized key) first.
- Text inputs to `SUM`/`AVG` use the numeric prefix, as Milestone 2's arithmetic does; a
  date input is an error, `Incorrect arguments to sum`/`avg` (our call, like M2's date
  arithmetic rule).
- Without `GROUP BY`, an aggregate query returns exactly one row, even on an empty table.
- **Placement errors:** an aggregate in `WHERE`, `ON` or inside another aggregate is
  `ERROR 1111: Invalid use of group function`; in `GROUP BY` it is
  `ERROR 1056: Can't group on '<text>'`.
- **MySQL 8's `ONLY_FULL_GROUP_BY`.** In an aggregate query, every column reference in the
  select list, `HAVING` and `ORDER BY` that is outside an aggregate must be one of the
  `GROUP BY` items (same resolved column), or sit inside an expression that equals a
  `GROUP BY` expression. Otherwise:
  - with `GROUP BY`: `ERROR 1055: Expression #N of SELECT list is not in GROUP BY clause and contains nonaggregated column '<db>.<table>.<col>' which is not functionally dependent on columns in GROUP BY clause; this is incompatible with sql_mode=only_full_group_by`
  - without: `ERROR 1140: In aggregated query without GROUP BY, expression #N of SELECT list contains nonaggregated column '<db>.<table>.<col>'; this is incompatible with sql_mode=only_full_group_by`

  `<db>` is the database file stem (as in `Tables_in_<db>`), `<table>` the real table name.
  For `HAVING`/`ORDER BY` violations use the same text with `HAVING clause`/`ORDER BY clause`
  in place of `SELECT list` (MySQL 1055/1463-style; our call). Difference from MySQL, by
  choice: no functional-dependency detection, so grouping by a primary key does not license
  the table's other columns.

### GROUP BY, ORDER BY, HAVING references

- `GROUP BY` and `ORDER BY` items may be an expression, a select-list alias, or a 1-based
  select-list position. A position out of range is
  `ERROR 1054: Unknown column '<n>' in 'group statement'` / `'order clause'`. A name that is
  both an alias and a column resolves to the column in `GROUP BY` and to the alias in
  `ORDER BY`, as MySQL does.
- `HAVING` may use select-list aliases, grouped columns and aggregates (including
  aggregates not in the select list).
- With `SELECT DISTINCT`, every `ORDER BY` expression must appear in the select list,
  otherwise `ERROR 3065: Expression #N of ORDER BY clause is not in SELECT list, references column '<db>.<table>.<col>' which is not in SELECT list; this is incompatible with DISTINCT`.

### EXPLAIN

`EXPLAIN SELECT ...` plans the query without running it and returns one column named
`EXPLAIN`, one row per line of the tree (one row per line because the CLI escapes newlines
inside a cell). Style follows MySQL 8's `EXPLAIN FORMAT=TREE`, without cost or row estimates:

```
-> Limit: 10 row(s)
    -> Sort: u.name, o.total DESC
        -> Inner hash join (o.user_id = u.id)
            -> Filter: (o.total > 100)
                -> Table scan on o
            -> Hash
                -> Table scan on u
```

Line texts:

| Node | Line |
|---|---|
| TableScan | `-> Table scan on <alias or table>` |
| Filter | `-> Filter: <expr>` |
| NestedLoopJoin | `-> Nested loop inner join` / `-> Nested loop left join`, followed by ` (<cond>)` when it has a condition |
| HashJoin | `-> Inner hash join (<k1>), (<k2>)` / `-> Left hash join (...)`; the right input sits under a `-> Hash` line; residual as `, extra conditions: <expr>` |
| Aggregate | `-> Aggregate: <aggs>` without `GROUP BY`; `-> Group aggregate: <aggs>` with |
| Distinct | `-> Remove duplicates` |
| Sort | `-> Sort: <expr> [DESC], ...` |
| Limit | `-> Limit: <n> row(s)`, or `-> Limit/Offset: <n>/<m> row(s)` |
| SingleRow | `-> Rows fetched before execution` |
| Project | not shown (MySQL does not show it) |

Children are indented four spaces deeper than their parent. Expressions print from the AST
(they have no source text after pushdown): fully parenthesized binary operators,
`qualifier.column` with the qualifier being the alias or table name, aggregates in lowercase
(`count(*)`, `sum(o.total)`), string literals in single quotes. The exact printer is the
builder's, but it is one function, reused for `Can't group on` and the 1690 message.

### CLI

- `EXPLAIN` output prints like any result set.
- Milestone 2's residual risk is fixed here, because the planner adds recursion: the CLI runs
  each statement on a worker thread with a 64 MB stack.

## Testing

- Unit tests for the parser additions, name resolution, the planner (plan shapes, pushdown,
  join-method choice), each operator, and the expression printer.
- New `.slt` files: `joins.slt`, `group.slt`, `order_limit.slt`, `explain.slt`. They must
  cover at least: left join with no match (NULL-filled), left join whose `WHERE` tests the
  right side for NULL (no pushdown), self-join with aliases, a join on mixed-class columns
  (nested loop, `'1' = 1` matches), `COUNT(*)` on an empty table (one row, `0`), `SUM`
  overflow, NULLs grouping together, every new error number above, `ORDER BY` with NULLs
  both directions, `LIMIT 0`, `LIMIT` past the end, `EXPLAIN` showing pushdown and both
  join methods.
- The slt harness gains `query rowsort`: sort the result rows (as formatted text) before
  comparing, for results whose order SQL does not define.
- Existing slt files must pass unchanged.

## Settled after the builder check

All four were our calls; none changes what the user asked for.

- **Pass order: pushdown first, then join method.** For an inner join (including the comma
  and `CROSS JOIN`), `ON` and `WHERE` conjuncts are pooled: an inner join's `ON` means the
  same as a `WHERE`. Each pooled conjunct that uses one table is pushed into a `Filter`
  directly above that table's scan; the rest attach to the lowest join that sees all their
  tables. For a left join, an `ON` conjunct that uses only the right table is pushed onto
  the right input; every other `ON` conjunct stays in the join (it must not drop left rows);
  `WHERE` conjuncts that use the right table stay above the join. Join-method choice then
  looks only at the conjuncts attached to each join. The EXPLAIN example above shows the
  result.
- **Nested-loop condition.** The conjuncts attached to a nested-loop join become its
  condition (no separate `Filter`), printed as `-> Nested loop inner join (<cond>)`.
- **HAVING without grouping** (`SELECT a AS x FROM t HAVING x > 1`) is accepted, as in
  MySQL. With no `GROUP BY` and no aggregate, `HAVING` is a `Filter` placed just below
  `Project`: select-list aliases in it are replaced by their expressions, and it may also
  use any column in scope.
- **One expression printer, qualified names.** Columns always print as
  `qualifier.column` (alias or table name), so messages read `'sum(t.x)'` and
  `Can't group on 'count(*)'`. This differs from MySQL's `` `db`.`t`.`x` `` by choice.

## Left to the builder

Exact AST, plan-node and operator type names; module layout inside `engine` (a `plan`
module and an `exec` module are suggested); whether `ORDER BY` on non-selected columns uses
sort-before-project or hidden columns;
precise wording of errors this document does not quote (follow MySQL where it has one).
