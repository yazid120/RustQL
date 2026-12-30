# Milestone 10: subqueries and qualified table names

## Intent

RustQL's SQL has no subqueries and no `db.table` names. `WHERE id IN
(SELECT …)`, `EXISTS (…)`, `FROM (SELECT …) AS d` and `INSERT … SELECT`
are syntax errors, and a table in another database can't be named at all
(`SELECT … FROM mysql.user` fails even with the privilege to read it). For a
MySQL-like engine these are the most visible gaps left; RustQL Admin's own
integration tests ran into the second one.

This milestone adds MySQL's subqueries (scalar, `IN`, `EXISTS`,
`ANY`/`ALL`, derived tables, `INSERT … SELECT`) executed the way MySQL
executes them, and `[db.]table` names everywhere a table is named, with
reads allowed across databases and writes kept to the current database.

Why: RustQL is a learning and portfolio DBMS modelled on InnoDB and MySQL;
this is the next piece of real MySQL behaviour, and the piece users notice
first.

## Goals

- **Scalar subqueries** `(SELECT …)` wherever a value expression is allowed:
  select list, `WHERE`, `HAVING`, `ON`, `GROUP BY`, `ORDER BY`, `UPDATE …
  SET`, `INSERT … VALUES`.
- **Predicates:** `expr [NOT] IN (SELECT …)`, `[NOT] EXISTS (SELECT …)`,
  `expr op ANY|SOME|ALL (SELECT …)` for `= <> != < <= > >=`.
- **Correlation:** a subquery may refer to columns of any enclosing query,
  to any depth.
- **Derived tables:** `FROM (SELECT …) [AS] alias`, joinable like a table.
- **`INSERT INTO t [(cols)] SELECT …`.**
- **Qualified names:** `[db.]table` in every statement that names a table,
  and `db.table.column` in expressions.
- **Cross-database reads:** queries and subqueries may read tables in any
  database the account can read; writes stay in the current database.
- MySQL's semantics (three-valued `IN`/`ANY`/`ALL` with NULLs), MySQL's
  error codes, and MySQL-style EXPLAIN output for subqueries.
- Row and vectorized execution give identical results.

## Non-goals

- **Semijoin/antijoin flattening.** MySQL can turn `IN`/`EXISTS` in `WHERE`
  into joins chosen by the optimizer (FirstMatch, LooseScan, materialization
  lookup, duplicate weedout). Here subqueries keep their own execution
  strategies (below). Flattening is a later milestone.
- **Merging derived tables** into the outer query (MySQL's
  `derived_merge`). Derived tables are always materialized.
- `LATERAL` derived tables; a derived table can't refer to outer columns.
- Row constructors and row subqueries (`(a, b) IN (SELECT x, y …)`,
  `(a, b) = (SELECT …)`).
- `UNION`/`INTERSECT`/`EXCEPT`, common table expressions (`WITH`),
  `REPLACE … SELECT`, `CREATE TABLE … SELECT`, multi-table `UPDATE`/`DELETE`.
- A column list on a derived table alias (`AS d(x, y)`).
- `EXPLAIN` of anything but `SELECT` (an `INSERT … SELECT` can't be
  explained, as today).
- **Writes to another database** (`INSERT INTO other.t`, `UPDATE other.t`,
  `CREATE TABLE other.t`, `ANALYZE TABLE other.t`, ...): refused. Cross-
  database transactions need one shared transaction system for all
  databases (MySQL's model); that's a possible later milestone.
- Locking reads of tables in another database.
- One consistent snapshot across several databases (see Reads).
- `information_schema`.
- Spilling materialized subquery results to disk; they live in memory.

## Anti-goals

- Wrong answers: NULL handling in `IN`, `NOT IN`, `ANY` and `ALL` must match
  MySQL exactly. A faster plan that changes a result is a bug.
- Row and vectorized execution disagreeing on any query.
- Any change to the plans, EXPLAIN output or results of queries that have no
  subquery and no qualified name (apart from the 1146 text, see Unknown
  names).
- A partly applied `INSERT … SELECT` after an error.
- A write landing in another database by any path.
- A subquery or derived table reaching a table the account can't read.

## Approaches

**Subqueries.**

1. *Uncorrelated only, by rewriting.* Run every subquery before the outer
   query and substitute its result as a literal (a list for `IN`). Cheap,
   but correlated subqueries, the common case for `EXISTS`, are
   impossible, and large `IN` results become huge expressions.
2. *MySQL's execution strategies (chosen).* Subqueries become their own
   planned queries attached to the expression that uses them. An
   uncorrelated one runs once and its result is kept (a hash set for
   `IN`); a correlated one re-runs for each outer row, with its results
   cached by the outer values it uses. Derived tables are materialized. This
   is what MySQL does for subqueries it doesn't flatten, and EXPLAIN can
   show it the same way.
3. *Full flattening.* Turn `IN`/`EXISTS` into semijoins/antijoins planned by
   the cost-based optimizer. Closest to MySQL 8, but large, and it rests on
   approach 2 anyway for the cases flattening can't handle. Left for later.

**Qualified names** (user chose B).

- A. `db.t` only when `db` is the current database. Small, mostly cosmetic.
- B. *Read anywhere, write here (chosen).* Reads can name any database,
  writes are refused outside the current one. Each database keeps its own
  transaction system, so reads of another database use that database's own
  snapshot.
- C. One shared log and transaction system for all databases, so writes can
  span databases atomically. A change to the storage layer and file format;
  its own milestone if wanted.

## Design

### Grammar

- `primary` gains `( select )` as a scalar subquery and `EXISTS ( select )`.
- After an expression: `[NOT] IN ( select )` beside the existing `IN (list)`
  (decided by `SELECT` after the parenthesis), and `op ANY|SOME|ALL (
  select )`.
- `table_ref` gains `( select ) [AS] alias`. A derived table with no alias
  is error 1248 `Every derived table must have its own alias`.
- `INSERT INTO table [(cols)] select` beside `VALUES`. `select` here may
  also be parenthesized.
- `SELECT`, `EXISTS`, `ANY`, `SOME`, `ALL` are reserved where needed so
  that `EXISTS (…)` is not read as a function call.
- **Qualified table names:** one `table_name` rule, `ident [. ident]`, used
  by every statement that names a table:
  - FROM/JOIN, `INSERT INTO`, `UPDATE`, `DELETE FROM`;
  - `CREATE TABLE`, `DROP TABLE`, `CREATE INDEX … ON`, `DROP INDEX … ON`;
  - `DESCRIBE`, `SHOW INDEX FROM`, `ANALYZE TABLE`, `EXPLAIN`;
  - every other place a table is named today.
- **Column references** become `[[db.]table.]column`; `db.table.*` is
  allowed in the select list.
- The AST carries table names as a struct with an optional database, not a
  bare string. The existing `PrivLevel` parsing in `GRANT` is unchanged.
- Parser limits apply per subquery: the operator-count budget
  (`MAX_EXPR_NODES`) is per expression, saved and restored around a nested
  `SELECT`. The nesting depth (`MAX_DEPTH`) is shared, so deep nesting
  stays an error, not a crash.

### Names and scopes

- Each query level has its own scope. A column name resolves in the
  innermost scope that has it; if none does, the enclosing scopes are tried
  in order outward. Ambiguity (1052) is judged within the scope that matched.
  Unknown names are 1054, as today.
- A reference that resolves in an enclosing scope makes the subquery
  correlated, and every subquery between that use and that scope is
  correlated too.
- A derived table sees only its own `FROM`. A reference to an outer column
  in a derived table is 1054.
- An aggregate inside a subquery aggregates over the subquery's rows. An
  aggregate whose arguments are all outer columns (MySQL attaches those to
  the outer query) is refused with 1235 `This version of RustQL doesn't yet
  support 'aggregate of outer columns in a subquery'`.
- **Table labels are database-qualified.** `FROM shop.t` has the label
  `t` in database `shop`. Two tables with the same name from different
  databases may both appear without aliases; `t.c` is then ambiguous (1052)
  and `shop.t.c` is not. Two tables with the same label in the same database
  still give 1066. An alias replaces the label as today.
- **Grouped outer queries** (`ONLY_FULL_GROUP_BY`, already enforced with
  1055) reach into subqueries, as in MySQL:
  - A subquery in the select list, `HAVING` or `ORDER BY` of a grouped or
    aggregated query may refer to an outer column only if that column is a
    `GROUP BY` column (or the reference sits inside an aggregate of the
    subquery). Otherwise it is 1055, with the existing message.
  - Such a subquery's parameters are bound from the group's values.
  - A subquery in the outer `WHERE` or `ON` sees the input rows, before
    grouping.
- A derived table's columns are the subquery's output names, in order. Two
  outputs with the same name are 1060 `Duplicate column name '{name}'`. Their
  types come from the subquery's result types.

### Subquery semantics

- **Scalar:** more than one column is 1241 `Operand should contain 1
  column(s)`. More than one row is 1242 `Subquery returns more than 1 row`.
  No rows gives NULL.
- **`IN`, `NOT IN`, `ANY`, `ALL`:** the subquery must return one column
  (1241 otherwise). Three-valued results, as MySQL:
  - `x IN S`: TRUE if some `s = x` is TRUE. Otherwise NULL if `x` is NULL and
    S is not empty, or if S contains a NULL. Otherwise FALSE.
  - `x NOT IN S` is `NOT (x IN S)`.
  - `x op ANY S`: TRUE if some `x op s` is TRUE. Otherwise NULL if some
    comparison is NULL. Otherwise FALSE (so FALSE for an empty S).
  - `x op ALL S`: FALSE if some `x op s` is FALSE. Otherwise NULL if some is
    NULL. Otherwise TRUE (so TRUE for an empty S).
  - `= ANY` is `IN`; `<> ALL` is `NOT IN`.
  - Comparisons use the same type rules as the existing `=`/`<` operators.
- **`EXISTS`:** TRUE if the subquery returns at least one row; its select
  list is not evaluated.
- **`LIMIT` inside an `IN`/`ANY`/`ALL`/`SOME` subquery** is 1235 `This
  version of RustQL doesn't yet support 'LIMIT & IN/ALL/ANY/SOME
  subquery'`, as MySQL. `LIMIT` is allowed in scalar, `EXISTS` and derived
  subqueries. `ORDER BY` without `LIMIT` in a subquery has no effect.
- A subquery may have its own `GROUP BY`, `HAVING`, `DISTINCT`, joins, and
  further subqueries.

### Execution

- **Plans.** Each subquery is planned as a query of its own (the cost-based
  optimizer runs for it with the usual stats rules), and attached to the
  expression that uses it. A correlated subquery's outer references are
  parameters, filled from the current outer row at each run.
- **Evaluation context.** Expression evaluation gains access to an
  execution context that can run attached subquery plans in the
  statement's transaction and read mode. Expressions without subqueries
  evaluate exactly as today.
- **Uncorrelated subqueries** run at most once per statement, on first
  use, and their result is kept:
  - scalar: the value;
  - `EXISTS`: a boolean (stops at the first row);
  - `IN`/`= ANY`/`<> ALL`: a hash set of the non-NULL values plus a "has
    NULL" flag;
  - other `ANY`/`ALL` comparisons: the values needed to decide them (for
    example min, max, has NULL, count).
- **Correlated subqueries** re-run for each outer row. Results are cached
  by the tuple of outer values the subquery uses, in a bounded cache. The
  bound is the builder's choice, with a sensible default such as 1024
  entries per subquery per statement. `EXISTS` stops at the first row, `IN`
  stops at the first match, and scalar reads at most two rows.
- **Derived tables** are materialized in memory before the outer query reads
  them, once per statement. The planner treats a derived table as a leaf
  with an exact row count (its materialized size) and no indexes; it can be
  joined by nested loop or hash join.
- **Vectorized execution.** Any plan containing a subquery, or reading a
  derived table, runs on the row path. The two paths must give identical
  results, as now; adding vectorized subqueries is later work.
- **Outer cost estimates.** An `IN`/`EXISTS`/`ANY`/`ALL` predicate in
  `WHERE` gets a fixed selectivity in the cost model, chosen by the builder
  and documented. Correlated subqueries are not costed for join ordering
  beyond that.

### Reads and locks

- **Plain `SELECT`:** subqueries and derived tables read with the
  statement's snapshot, the same consistent read as the outer query.
- **`SELECT … FOR UPDATE / FOR SHARE`:** the lock clause applies to the
  tables of the query it is written on, not to tables in nested subqueries,
  as MySQL documents. A subquery may carry its own lock clause, and then
  locks its own tables.
- **Write statements** (`INSERT … SELECT`, `UPDATE`/`DELETE` with
  subqueries):
  - Under REPEATABLE READ, tables in the current database read by the
    source `SELECT` or by subqueries are read with shared next-key locks, as
    InnoDB does, so the statement's result can't be changed by a concurrent
    insert.
  - Under READ COMMITTED they use consistent reads.
- **Reading the write target.** A subquery in `UPDATE` or `DELETE` that
  reads the table being written is 1093 `You can't specify target table '{t}'
  for update in FROM clause`, as MySQL. Wrapping it in a derived table
  (materialized first) is allowed. `INSERT INTO t SELECT … FROM t` is
  allowed: the source is read in full before the first row is inserted, so
  it never sees its own rows.
- **`INSERT … SELECT`** feeds the selected rows into the existing two-phase
  insert:
  - column count must match (1136 `Column count doesn't match value count at
    row 1`);
  - values are coerced as `VALUES` rows are;
  - auto-increment, duplicate checks and the statement-level rollback on
    error behave as for `VALUES`.
  - The affected-row count is the number of rows inserted. `LAST_INSERT_ID()`
    follows `VALUES` rules.

### Qualified names and other databases

- **`db.t` where `db` is the current database** means `t`, in every
  statement.
- **Reads of another database** are allowed in queries, subqueries, derived
  tables, `INSERT … SELECT` sources, `DESCRIBE`, `SHOW INDEX`, and
  `UPDATE`/`DELETE` subqueries:
  - For each other database a statement names, the connection takes a lease
    on it for the statement, so it can't be dropped or renamed mid-statement.
    It reads through that database's own snapshot.
  - Under REPEATABLE READ, the snapshot of another database is created at the
    first read of it in the current transaction and kept until the
    transaction ends, so repeated reads are stable. Under READ COMMITTED a
    new one is taken per statement.
  - **What a held snapshot keeps.** For as long as the connection holds
    another database's snapshot, it also holds:
    - the lease on that database;
    - the shared schema lock of each table it read there.

    This is the rule that already applies to readers in the current database,
    and it works like MySQL's metadata locks. So under REPEATABLE READ these
    are held until the transaction ends, and under READ COMMITTED until the
    statement ends.
  - **Consequences:**
    - DDL on a table another transaction has read waits for that transaction,
      exactly as it waits for readers in its own database, and times out the
      same way.
    - `DROP DATABASE` and `RENAME DATABASE` of a database that is read this
      way behave as they do today against a leased database.
  - Snapshots of different databases are taken at different moments; a
    statement reading two databases is consistent within each, not across
    them. This is documented.
  - Tables in other databases are always read with consistent reads, never
    locks, even in a write statement under REPEATABLE READ.
  - A lock clause covering a table in another database is 1235 `This version
    of RustQL doesn't yet support 'locking reads of another database'`.
- **Writes to another database** are refused before anything runs: `INSERT
  INTO`, `UPDATE`, `DELETE FROM`, `CREATE TABLE`, `DROP TABLE`, `CREATE INDEX`,
  `DROP INDEX`, `ANALYZE TABLE` naming a database other than the current one
  give 1235 `This version of RustQL doesn't yet support 'writing to another
  database'`.
- **Unknown names:**
  - An unknown database is 1049 `Unknown database '{db}'`.
  - An unknown table is 1146 `Table '{db}.{t}' doesn't exist`, naming the
    database written or the current one, as MySQL always does. This changes
    today's `Table '{t}' doesn't exist` text for unqualified names too.
    Existing tests that expect the old text are updated. This is the one
    deliberate change in error output for old SQL.
- **No current database:** a statement with only qualified names needs no
  current database. A statement with an unqualified table name and no
  current database is 1046, as today.
- **The `mysql` database:** reading `mysql.user` and the other grant tables
  with privileges works like any other database. Writes stay refused, now
  also by the write rule, and the M9 protections (3552) stay in force.
- **The single-database shell** (`rustql FILE`, `-e`) has no other
  databases: `db.t` works when `db` is its own database name and is 1049
  otherwise.

### Privileges

- Every table a statement reads anywhere needs `SELECT` on `(db, table)`,
  with `db` the written database or the current one. That includes:
  - `FROM`/`JOIN`, subqueries at any depth, and derived tables;
  - `INSERT … SELECT` sources;
  - subqueries in `UPDATE`/`DELETE`/`INSERT … VALUES`.
- The privilege walk covers expressions as well as `FROM`.
- Writes need the existing write privileges on the current-database target.
- Denials use the M9 errors (1142 names the table, as now).

### EXPLAIN

EXPLAIN keeps its tree format. Subquery plans are printed under the node
that evaluates them, headed with MySQL's tree-format wording:

```
-> Filter: (o.total > (select #2))
    -> Table scan on o
    -> Select #2 (subquery in condition; run only once)
        -> Aggregate: avg(orders.total)
            -> Table scan on orders
```

- The kinds are "subquery in condition", "subquery in projection" and so
  on, with `run only once` for uncorrelated and `dependent` for correlated.
- A derived table shows as `Table scan on d` over `Materialize`, with the
  derived query's plan under it.
- Subqueries are numbered `#2`, `#3`, … in the order they appear in the
  statement text.
- `EXPLAIN ANALYZE` reports, for each subquery, the number of times it ran
  (`loops`) and its rows, as for other nodes.
- Plans of queries without subqueries print exactly as today.

### Errors summary

| Code | Message (as MySQL) | When |
|---|---|---|
| 1241 | `Operand should contain 1 column(s)` | scalar/IN/ANY/ALL subquery with more than one column |
| 1242 | `Subquery returns more than 1 row` | scalar subquery returns more than one row |
| 1248 | `Every derived table must have its own alias` | derived table with no alias |
| 1060 | `Duplicate column name '{c}'` | derived table with two outputs of the same name |
| 1093 | `You can't specify target table '{t}' for update in FROM clause` | UPDATE/DELETE subquery reads the target |
| 1136 | `Column count doesn't match value count at row 1` | INSERT … SELECT column mismatch |
| 1235 | `This version of RustQL doesn't yet support '{what}'` | LIMIT & IN/ALL/ANY/SOME subquery; aggregate of outer columns in a subquery; writing to another database; locking reads of another database |
| 1049 | `Unknown database '{db}'` | qualified name with an unknown database |
| 1146 | `Table '{db}.{t}' doesn't exist` | unknown table |
| 1052, 1054, 1066 | as today | ambiguous, unknown column, duplicate label |

If RustQL already uses 1235 with a different wording, keep its existing
wording form and use these `{what}` strings.

### Compatibility

- No file format change.
- Existing statements parse and behave as before. `(SELECT …)` and `db.t`,
  formerly syntax errors, now work. The only changed error text for old SQL
  is 1146, which now names the database (see Unknown names).
- The wire protocol is unchanged; column metadata for subquery results
  follows the existing result-type rules.

## Testing

- **Parser unit tests** for every new form:
  - nesting depth and node budget around nested `SELECT`s, including a deep
    nesting that must be an error, not a crash;
  - qualified names in each statement;
  - `db.t.c` and `db.t.*`;
  - `EXISTS (…)` not taken as a function.
- **sqllogictest files:**
  - `subqueries.slt`: scalar, IN, NOT IN, EXISTS, ANY/ALL, correlation at
    several depths;
  - `subquery_nulls.slt`: the NULL truth tables for IN, NOT IN, ANY and ALL,
    with empty sets;
  - `derived.slt`;
  - `insert_select.slt`;
  - `qualified_names.slt` in instance mode: cross-database reads, refused
    writes, unknown database/table, two same-named tables, the single-DB
    shell rule.
- **Error tests** for every row in the errors table.
- **Row versus vectorized parity:** queries with subqueries give the same
  results with `rustql_vectorized` on and off (subquery plans fall back to
  rows).
- **Locking and MVCC:**
  - `INSERT … SELECT` takes shared next-key locks on its source under
    REPEATABLE READ (a concurrent insert into the source range waits) and
    not under READ COMMITTED;
  - a plain SELECT's subquery sees the transaction's snapshot;
  - an UPDATE with a subquery under REPEATABLE READ locks the subquery's rows;
  - a lock clause on the outer query doesn't lock subquery tables;
  - another database's snapshot is stable within a REPEATABLE READ
    transaction.
- **Privileges:** a subquery, derived table or `INSERT … SELECT` source on a
  table without SELECT is 1142; a cross-database read without privilege on
  the other database is 1142.
- **EXPLAIN** golden tests for once-only, dependent and derived subqueries,
  and EXPLAIN ANALYZE loop counts.
- **Unchanged plans:** the existing EXPLAIN tests and benchmark queries keep
  their output (anti-goal check).
- **Server:** one end-to-end test through the wire protocol running a
  correlated subquery and a cross-database join.

## Rules settled (my calls)

- MySQL's strategies without flattening (approach 2). Flattening, derived
  merge and vectorized subqueries are later.
- `LIMIT` in `IN`/`ANY`/`ALL` subqueries is refused (1235), for MySQL
  parity, though RustQL could support it.
- Aggregates of only outer columns are refused (1235), not attached to the
  outer query.
- Same-named tables from two databases may appear unaliased, as MySQL.
- Tables in other databases are always read without locks. If wrong, an
  `INSERT … SELECT` from another database doesn't block concurrent writers on
  its source, where MySQL would.
- Writes to another database are refused with 1235, including DDL and
  `ANALYZE TABLE`.
- A subquery's own lock clause is honoured; the outer clause doesn't reach
  into subqueries, as MySQL documents.
- The correlated-result cache is bounded (default around 1024 entries).
- **Another database's snapshot** holds that database's lease and the read
  tables' shared schema locks for as long as the snapshot lives: until the
  transaction ends under REPEATABLE READ, the statement under READ COMMITTED.
  This is MySQL's metadata-lock behaviour. If wrong, DDL in a database waits
  on long transactions that only read it.
- **1146 always names the database**, as MySQL does, even for unqualified
  names. If wrong, old SQL's error text changes for no gain.
- **`ONLY_FULL_GROUP_BY` reaches into subqueries** (1055 for an ungrouped
  outer column). Parameters come from the group's values in the select list,
  `HAVING` and `ORDER BY`, and from input rows in `WHERE` and `ON`. This is
  MySQL's behaviour.

## Left to the builder

- Data structures for kept results and the correlated cache; where the
  execution context lives and how it reaches operators and DML evaluation.
- How a derived table appears in the plan: a new leaf, or a variant of the
  bound table.
- The fixed selectivity for subquery predicates, documented in the cost
  module.
- The exact EXPLAIN line for each subquery kind, within the wording above.
- How leases and per-database snapshots are held for a statement and a
  transaction; how execution reaches another database from a session.
- How `INSERT … SELECT` reuses the read path, including hidden `ORDER BY`
  columns.
