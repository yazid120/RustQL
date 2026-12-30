# Milestone 10: subqueries and qualified table names. Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** MySQL's subqueries (scalar, `IN`, `EXISTS`, `ANY`/`ALL`, correlated, derived tables, `INSERT … SELECT`) and `[db.]table` names, with reads across databases and writes only in the current database.

**Architecture:**
- **Parser:** produces subquery and qualified-name AST nodes.
- **Binder:**
  - resolves names through a chain of query scopes;
  - plans each subquery as its own query, attached to the expression that uses it;
  - uses one database-qualified table identity everywhere.
- **Expression evaluation:** gains an optional execution context that runs subqueries:
  - uncorrelated ones once, with kept results;
  - correlated ones per outer row, with a bounded cache.
- **Derived tables:** materialized into a new plan leaf.
- **Other databases:** reached through the instance, each with a lease, a snapshot and schema locks that live as long as the snapshot.

**Tech Stack:** Rust, std only (zero crates), crates `rustql-sql`, `rustql-engine`, `rustql-server`, `rustql-cli`. Tests: unit tests, sqllogictest files (`crates/engine/tests/slt/*.slt`, harness `crates/engine/tests/slt.rs`), integration tests.

**Spec:** `docs/superpowers/specs/2026-12-30-milestone-10-subqueries-design.md`. Read it with this plan; it is the authority.

## Global Constraints

- **Dependencies:** std only, no new crates, in any crate.
- **Running cargo:** cargo-built exes are blocked on Windows, so run every cargo command through WSL. Below, `CARGO …` means:
  `wsl.exe -e bash -lc 'export PATH=$HOME/.cargo/bin:$PATH; cd /mnt/c/laragon/www/RustQL && cargo … --target-dir /tmp/rustql-target'`
- **Before every commit:**
  - `CARGO test --workspace` passes;
  - `CARGO clippy --workspace --all-targets -- -D warnings` is clean;
  - `CARGO fmt --all -- --check` is clean.
- **Commit messages** end with a blank line and then `Co-Authored-By: Claude Opus 5.5 <noreply@anthropic.com>`.
- **Untracked files:** never touch `demo.db*`, `admin.db*`, `test.sql` or `.superpowers/` in the repo root.
- **Error texts** are verbatim from the spec's Errors summary:
  - 1241 `Operand should contain 1 column(s)`
  - 1242 `Subquery returns more than 1 row`
  - 1248 `Every derived table must have its own alias`
  - 1060 `Duplicate column name '{c}'`
  - 1093 `You can't specify target table '{t}' for update in FROM clause`
  - 1136 `Column count doesn't match value count at row 1`
  - 1049 `Unknown database '{db}'`
  - 1146 `Table '{db}.{t}' doesn't exist`
  - 1235 uses the existing `unsupported(feature)` helper (`crates/engine/src/session.rs`), giving `This version of RustQL doesn't yet support '{feature}'`. The feature strings are exactly:
    - `LIMIT & IN/ALL/ANY/SOME subquery`
    - `aggregate of outer columns in a subquery`
    - `writing to another database`
    - `locking reads of another database`
- **Unchanged behaviour:** queries with no subquery and no qualified name keep their plans, EXPLAIN text and results. The one exception is the 1146 text, which now names the database.
- **Row and vectorized execution agree.** Any plan containing a subquery or a derived table is built with row operators: `batchable` returns false for it.
- **Database names** compare case-insensitively. Table labels are lowercased, as today.
- **Strategies:** no semijoin flattening, no derived merge, no vectorized subqueries.

## Review Focus

1. A correlated subquery whose outer value is NULL, such as `WHERE EXISTS (SELECT 1 FROM t2 WHERE t2.a = t1.a)` with `t1.a` NULL. NULL is a valid cache key and must not reuse another key's result. (Task 5 test `correlated_null_outer_value`.)
2. A scalar subquery that would return two rows, used in the select list over an empty outer table, as in `SELECT (SELECT a FROM two_rows) FROM empty_t`. It returns no rows and no 1242, because subqueries run on first use only. (Task 4 test `unused_subquery_never_runs`.)
3. The same table in the outer query and the subquery, unaliased, as in `SELECT a FROM t WHERE a IN (SELECT a FROM t WHERE a > 1)`. The inner `a` binds to the inner `t`. (Task 5 test `inner_scope_shadows_outer`.)
4. A large uncorrelated `IN`, with 20,000 values. The subquery runs once and the check is a hash lookup: EXPLAIN ANALYZE shows `loops=1` for the subquery. (Task 8 test `in_subquery_runs_once`.)
5. `DROP DATABASE other` while another connection's REPEATABLE READ transaction has read `other.t`. The drop behaves as it does against a leased database today, and after that transaction commits it succeeds. (Task 3 test `drop_waits_for_reader_of_other_db`.)

---

### Task 1: AST and parser

**Files:**
- Modify: `crates/sql/src/ast.rs`, `crates/sql/src/parser.rs`, `crates/sql/src/display.rs`
- Modify (compile fixes only): every engine site that matches on the changed AST nodes:
  - `crates/engine/src/{eval.rs, coltype.rs, privcheck.rs, sysvars.rs, ddl.rs, dml.rs, session.rs, connection.rs}`;
  - `crates/engine/src/query/*`;
  - `crates/engine/src/vector/*`.
- Test: parser unit tests in `crates/sql/src/parser.rs`; `crates/engine/tests/slt/subqueries.slt` (new, temporary refusals only)

**Interfaces:**
- Produces (`rustql_sql::ast`):
  - `pub struct TableName { pub db: Option<String>, pub name: String }`.
  - `pub struct TableRef { pub source: TableSource, pub alias: Option<String> }` and `pub enum TableSource { Named(TableName), Derived(Box<Select>) }`.
  - `Expr::Column { db: Option<String>, table: Option<String>, name: String }`.
  - New `Expr` variants:
    - `Subquery(Box<Select>)`;
    - `Exists { select: Box<Select>, negated: bool }`;
    - `InSubquery { expr: Box<Expr>, select: Box<Select>, negated: bool }`;
    - `Quantified { op: BinaryOp, quantifier: Quantifier, expr: Box<Expr>, select: Box<Select> }`, with `pub enum Quantifier { Any, All }`. `SOME` parses to `Any`.
  - `SelectItem::Wildcard { db: Option<String>, table: Option<String> }`.
  - `Insert { table: TableName, columns: Option<Vec<String>>, source: InsertSource }`, with `pub enum InsertSource { Values(Vec<Vec<Expr>>), Select(Box<Select>) }`.
  - `TableName` replaces the bare `String` table name in `Update.table`, `Delete.table`, `CreateTable.name`, `CreateIndex.table`, `DropTable.names`, `Describe`, `ShowIndex`, `DropIndex`'s table and `Analyze.tables`.
  - `PrivLevel` is unchanged.
- **Engine behaviour after this task:**
  - A `TableName` with `db: Some(_)` is refused with 1235 `qualified table names`.
  - Each new subquery form, derived tables and `INSERT … SELECT` are refused with 1235 `subqueries`.
  - These two refusals are temporary; Tasks 2 and 4 remove them. Everything else behaves exactly as before.

- [ ] **Step 1: Parser tests.** Add these to `crates/sql/src/parser.rs` tests, each asserting the AST built:
  - `scalar_subquery_in_select_list`;
  - `in_and_not_in_subquery` (`a IN (SELECT …)` vs `a IN (1, 2)` stays `InList`);
  - `exists_is_not_a_function` (`EXISTS (SELECT 1)` → `Exists`, `NOT EXISTS` → `Exists { negated: true }`);
  - `quantified_comparisons` (`a > ANY (…)`, `a = SOME (…)` → `Any`, `a <> ALL (…)`);
  - `derived_table_with_alias` (`FROM (SELECT 1 AS x) AS d` and without `AS`);
  - `derived_table_without_alias_is_1248` (parse error `Error 1248: Every derived table must have its own alias`, raised by the parser);
  - `insert_select` (with and without a column list; a parenthesized SELECT);
  - `qualified_table_names` (each statement listed in Interfaces, with `` `my db`.`t` `` quoting);
  - `three_part_column_and_wildcard` (`shop.t.c`, `shop.t.*`);
  - `subquery_nesting_shares_depth` (64 nested `(SELECT (SELECT …))` parse; a nesting past `MAX_DEPTH` is an error, not a crash);
  - `subquery_resets_node_budget` (an outer expression of 900 operators containing a subquery of 900 operators parses);
  - `display_round_trips` (display of each new node re-parses to the same AST).
- [ ] **Step 2: Run, expect failure.** `CARGO test -p rustql-sql` fails: the new types don't exist.
- [ ] **Step 3: Implement.**
  - One `table_name()` rule (`ident [. ident]`) is used in every table position.
  - In `primary`, `( SELECT` starts a subquery. `IN (` followed by `SELECT` is a subquery, otherwise a list.
  - Reserve `EXISTS`, `ANY`, `SOME` and `ALL` only where the parser needs them, so that other existing identifiers keep working.
  - Save `nodes`, set it to 0 and restore it around each nested `select()`. `depth` is shared.
  - The missing derived-table alias is a parse error carrying code 1248. If parse errors carry only 1064 today, give `ParseError` an error code. Then add 1248 where the engine maps parse error codes (`crates/engine/src/error.rs`, the code list near line 35), so the client sees `ERROR 1248 (42000)`.
  - Engine: add the temporary 1235 refusals at the point each statement starts. Every exhaustive `match` on `Expr` gets the new arms. Engine-side, the refusal is raised before any evaluation.
- [ ] **Step 4: slt.** Create `crates/engine/tests/slt/subqueries.slt` with `statement error ERROR 1235` records for one of each new form. Tasks 2, 4, 6 and 7 replace them. `CARGO test --workspace` passes; clippy and fmt are clean.
- [ ] **Step 5: Commit** `feat(sql): subqueries, derived tables, INSERT … SELECT and qualified names in the grammar`

---

### Task 2: Qualified names in the current database, write refusals, 1146 text

**Files:**
- Create: `crates/engine/src/names.rs`
- Modify:
  - `crates/engine/src/{ddl.rs, dml.rs, session.rs, connection.rs, privcheck.rs, sysvars.rs}`;
  - `crates/engine/src/query/{bind.rs, plan.rs, explain.rs}`;
  - `crates/engine/src/eval.rs` (scope labels).
- Test: `crates/engine/tests/slt/qualified_names.slt` (new, `# mode: instance`); `crates/engine/src/names.rs` unit tests; update existing tests that expect the old 1146 text.

**Interfaces:**
- Consumes: Task 1's `TableName` and the three-part `Expr::Column`.
- Produces (`crates/engine/src/names.rs`):
  - `pub(crate) enum Target<'n> { Local(&'n str), Other { db: &'n str, table: &'n str } }`.
  - `pub(crate) fn target<'n>(name: &'n TableName, current: Option<&str>) -> Result<Target<'n>>`:
    - `Local` when `db` is None or equals `current` (case-insensitive);
    - `Other` otherwise;
    - 1046 when `db` is None and there is no current database.
  - `pub(crate) fn no_such_table(db: &str, table: &str) -> Error`, giving 1146 `Table '{db}.{t}' doesn't exist`. It replaces `ddl.rs:39`'s form everywhere.
- **Scope:**
  - `ScopeColumn` gains `db: Option<String>`.
  - Lookup accepts `db.t.c`, `t.c` and `c`.
  - Labels are unique per `(db, label)`: two same-named tables from different databases may coexist, and `t.c` is then 1052.
- **Connection pre-check** (beside `check_privileges`, before anything runs): a write statement whose target is `Other` is 1235 `writing to another database`. Write statements are INSERT, UPDATE, DELETE, CREATE/DROP TABLE, CREATE/DROP INDEX and ANALYZE TABLE.
- **`privcheck::needs`** takes `(db, table)` from each `TableName`, with the current database for a bare name.
- **Single-database shell:** `Other` gives 1049 `Unknown database '{db}'`.
- **Temporary:** a read whose target is `Other` is refused with 1235 `reading another database` until Task 3.

- [ ] **Step 1: Tests.**
  - `names.rs` unit tests: `bare_name_is_local`, `own_db_any_case_is_local`, `other_db_is_other`, `bare_name_without_db_is_1046`.
  - `qualified_names.slt` (instance mode, starting database `qualified_names`, a second database `other` created in the file):
    - `SELECT qualified_names.t.a FROM qualified_names.t` works;
    - `INSERT INTO QUALIFIED_NAMES.t …`, `UPDATE`, `DELETE`, `DESCRIBE` and `SHOW INDEX` with the own-db qualifier work;
    - `INSERT INTO other.t VALUES (1)` → `ERROR 1235: This version of RustQL doesn't yet support 'writing to another database'`;
    - the same for UPDATE, DELETE, CREATE TABLE, DROP TABLE, CREATE INDEX, DROP INDEX and ANALYZE TABLE on `other`;
    - `SELECT * FROM nope.t` → 1049 `Unknown database 'nope'`;
    - `SELECT * FROM qualified_names.nope` → 1146 `Table 'qualified_names.nope' doesn't exist`;
    - `SELECT * FROM nope` → 1146 `Table 'qualified_names.nope' doesn't exist`.
  - Single-database shell test in `crates/engine/src/database.rs` tests, `shell_qualified_names`:
    - `db.t` with the file's own name works;
    - another name → 1049.
  - Privilege test in `crates/engine/tests/accounts.rs`, `qualified_name_checks_written_database`: an account with SELECT on `a.*` only is refused with 1142 on `SELECT * FROM b.t` from database `a`. Until Task 3 the read is refused anyway, so assert the privilege error comes first: privilege checks run before execution.
- [ ] **Step 2: Run, expect failure.** `CARGO test -p rustql-engine names qualified` and `--test slt` fail.
- [ ] **Step 3: Implement.**
  - Route every table lookup through `names::target`.
  - Change the 1146 text and update existing `.slt` and unit expectations that relied on the old text. List them in the report.
  - The privilege walk covers every `TableName`.
- [ ] **Step 4: Run.** `CARGO test --workspace` passes; clippy and fmt are clean.
- [ ] **Step 5: Commit** `feat(engine): qualified table names, write refusals, 1146 names the database`

---

### Task 3: Reads from other databases

**Files:**
- Modify:
  - `crates/engine/src/{instance.rs, session.rs, connection.rs, names.rs}`;
  - `crates/engine/src/query/{mod.rs, bind.rs, plan.rs, exec.rs}`;
  - `crates/engine/src/vector/scan.rs` (scans take their table's database).
- Test: `crates/engine/tests/slt/qualified_names.slt`; `crates/engine/tests/instance.rs`

**Interfaces:**
- Consumes: Task 2's `Target::Other`.
- Produces:
  - **`pub(crate) struct Sources`** (in `crates/engine/src/query/mod.rs`), held by the session for the life of a snapshot:
    - the current database's `&Shared` and `ReadMode`;
    - for each other database read, a `Lease`, its `Arc<Shared>`, its own read view, and the shared schema locks taken there.
    - Operators look up a table's `Shared` and `ReadMode` through it, by the table's database.
  - **`Session::attach_instance(&mut self, instance: Arc<Instance>)`**, called by `Connection` on every session it creates. Without an instance, as in the shell, `Other` stays 1049.
  - **Lifetimes:**
    - Under REPEATABLE READ, another database's entry is created at its first read in the transaction and released when the transaction ends.
    - Under READ COMMITTED, and in autocommit statements, it is released at statement end.
    - Releasing drops the read view, the schema locks and the lease, in that order.
  - **Locking:** a locking clause covering an `Other` table is 1235 `locking reads of another database`. In write statements, `Other` tables are read with consistent reads.
  - **Plan leaves** (`TableScan`, `IndexScan` and so on) carry the table's database. Cost and stats come from that database's stats.

- [ ] **Step 1: Tests.**
  - `qualified_names.slt`: replace the temporary refusal records.
    - `SELECT … FROM other.t`;
    - a join of `qualified_names.t` with `other.t`;
    - two unaliased tables named `t` from both databases, with `t.a` → 1052 and `other.t.a` working;
    - `SELECT * FROM other.t FOR UPDATE` → `ERROR 1235: This version of RustQL doesn't yet support 'locking reads of another database'`;
    - with no current database, `SELECT * FROM other.t` works.
  - `crates/engine/tests/instance.rs`:
    - `other_db_snapshot_stable_in_rr`: connection A, REPEATABLE READ, `BEGIN`, reads `other.t`. B inserts into `other.t` and commits. A's second read sees the old rows; after A commits, a new read sees the insert.
    - `other_db_snapshot_per_statement_in_rc`: the same under READ COMMITTED; A's second read sees the insert.
    - `ddl_waits_for_reader_of_other_db`: A, REPEATABLE READ, reads `other.t`. B's `ALTER`/`CREATE INDEX` on `other.t` waits and times out with the lock-wait error the current-database case gives. After A commits, it succeeds.
    - `drop_waits_for_reader_of_other_db` (Review Focus 5): B's `DROP DATABASE other` behaves exactly as it does against a leased database today. Assert the same code and text as that existing case. After A commits it succeeds.
    - `cross_db_privilege`: an account without SELECT on `other` gets 1142 for `SELECT * FROM other.t`.
    - `mysql_grant_tables_readable`: root reads `SELECT User, Host FROM mysql.user` from database `qualified_names`.
- [ ] **Step 2: Run, expect failure.**
- [ ] **Step 3: Implement**, keeping the release order and the two lifetimes exactly as in Interfaces. The vectorized path may read other databases; scans take their `Shared` from `Sources`.
- [ ] **Step 4: Run.** `CARGO test --workspace` passes; clippy and fmt are clean.
- [ ] **Step 5: Commit** `feat(engine): read tables in other databases`

---

### Task 4: Uncorrelated subqueries in queries

**Files:**
- Create: `crates/engine/src/query/subquery.rs`
- Modify:
  - `crates/engine/src/eval.rs`;
  - `crates/engine/src/query/{bind.rs, plan.rs, exec.rs, mod.rs}`;
  - `crates/engine/src/{privcheck.rs, connection.rs, coltype.rs}`;
  - `crates/engine/src/vector/expr.rs` (subquery arms never compile; `batchable` refuses first).
- Test: `crates/engine/tests/slt/subqueries.slt`, `crates/engine/tests/slt/subquery_nulls.slt` (new); a unit test in `crates/engine/src/vector_tests.rs`

**Interfaces:**
- Consumes: Task 1's AST variants and Task 3's `Sources`.
- Produces (`crates/engine/src/query/subquery.rs`):
  - `pub(crate) enum SubqueryKind { Scalar, Exists, In, Quantified { op: BinaryOp, quantifier: Quantifier } }`.
  - `pub(crate) struct SubqueryPlan { pub id: usize, pub kind: SubqueryKind, pub planned: Planned, pub correlated: bool, pub params: Vec<OuterRef> }`.
    - `id` is the `#N` number: 2, 3, … in text order.
    - `params` stays empty until Task 5.
  - `pub(crate) struct OuterRef { pub depth: usize, pub index: usize }`: a column `depth` scopes out, at row position `index`. It is defined here and filled in Task 5.
  - `pub(crate) struct SubqueryRun<'a>`: runs the plans of one statement and keeps the uncorrelated results:
    - scalar: the value;
    - `EXISTS`: a bool;
    - `IN`, `= ANY`, `<> ALL`: a `HashSet` of non-NULL values plus a has-NULL flag;
    - other quantified comparisons: min, max, has-NULL and count.
  - `pub(crate) struct EvalCtx<'a> { /* SubqueryRun, Sources */ }` and `pub fn eval_ctx(expr: &Expr, scope: &Scope, row: &[Value], ctx: Option<&EvalCtx>) -> Result<Value>` in `crates/engine/src/eval.rs`:
    - `eval(expr, scope, row)` stays and equals `eval_ctx(…, None)`;
    - reaching a subquery with `None` is an internal error;
    - operators that evaluate expressions (Filter, Project, joins, Aggregate, Sort) receive an `Option<&EvalCtx>`.
  - **Binding:** each subquery is planned with `plan_select` against its own scope. A reference that resolves only in an outer scope is refused with 1235 `correlated subqueries` until Task 5 (temporary).
  - **Semantics:** exactly the spec's truth tables. 1241, 1242 and 1235 `LIMIT & IN/ALL/ANY/SOME subquery`. Subqueries run on first use only.
  - **`privcheck`** walks expressions, so a subquery's tables need SELECT. `Connection::needs_database` counts unqualified table names anywhere in the statement.
  - **`batchable(plan)`** returns false when any expression of the plan contains a subquery.

- [ ] **Step 1: Tests.**
  - `subqueries.slt`, replacing Task 1's temporary records:
    - scalar subquery in the select list, `WHERE`, `HAVING`, `ORDER BY` and `GROUP BY`;
    - a scalar with no rows → NULL;
    - a scalar returning two columns → `ERROR 1241: Operand should contain 1 column(s)`;
    - a scalar returning two rows → `ERROR 1242: Subquery returns more than 1 row`;
    - `IN`, `NOT IN`, `EXISTS`, `NOT EXISTS`, `> ANY`, `< ALL`, `= SOME`;
    - `IN (SELECT a FROM t LIMIT 1)` → `ERROR 1235: This version of RustQL doesn't yet support 'LIMIT & IN/ALL/ANY/SOME subquery'`;
    - `LIMIT` allowed in a scalar and an `EXISTS`;
    - nested uncorrelated subqueries, three deep;
    - a subquery reading `other.t` (instance mode is not needed: use a second table).
  - `unused_subquery_never_runs` (Review Focus 2): `SELECT (SELECT a FROM two_rows) FROM empty_t` returns no rows.
  - `subquery_nulls.slt`: the full truth tables from the spec for `IN`, `NOT IN`, `= ANY`, `> ANY`, `> ALL` and `<> ALL`, with left values NULL and non-NULL, over sets that are empty, contain NULL, or contain only non-NULL values, matching and not matching. Write each expected value from the spec's rules. 24 or more rows.
  - `vector_tests.rs` `subquery_parity`: the same 6 subquery queries give equal results with `rustql_vectorized` 1 and 0.
  - `crates/engine/tests/accounts.rs` `subquery_needs_select`: an account with SELECT on `t` only gets 1142 naming `u` for `SELECT * FROM t WHERE a IN (SELECT a FROM u)`.
- [ ] **Step 2: Run, expect failure.**
- [ ] **Step 3: Implement** per Interfaces. Expressions without subqueries take the existing paths unchanged.
- [ ] **Step 4: Run.** `CARGO test --workspace` passes; clippy and fmt are clean. The existing `explain.slt` output is unchanged.
- [ ] **Step 5: Commit** `feat(engine): uncorrelated subqueries`

---

### Task 5: Correlated subqueries

**Files:**
- Modify:
  - `crates/engine/src/eval.rs` (scope chain);
  - `crates/engine/src/query/{bind.rs, subquery.rs, plan.rs, aggregate.rs}`.
- Test: `crates/engine/tests/slt/subqueries.slt`; unit tests in `crates/engine/src/query/subquery.rs`

**Interfaces:**
- Consumes: Task 4's `SubqueryPlan`, `SubqueryRun` and `EvalCtx`.
- Produces:
  - Fills Task 4's `OuterRef`.
  - Binding walks a `ScopeChain` (innermost first). 1052 is judged within the scope that matched. Every subquery between a use and its resolving scope is correlated.
  - A correlated run fills `params` from the current outer rows, then runs. Results are cached per subquery per statement, keyed by the parameter values, with NULL as a normal key. The cache is bounded at `pub(crate) const CORRELATED_CACHE: usize = 1024` entries, evicting the oldest.
  - `EXISTS` stops at the first row, `IN` at the first match, and a scalar reads at most two rows.
  - An aggregate whose arguments are all outer columns is 1235 `aggregate of outer columns in a subquery`.
  - **`ONLY_FULL_GROUP_BY`:**
    - In the select list, `HAVING` and `ORDER BY` of a grouped or aggregated outer query, an outer column must be a `GROUP BY` column, else 1055 with the existing message.
    - Such parameters are bound from the group's values.
    - In `WHERE` and `ON`, parameters come from input rows.
  - The Task 4 temporary 1235 `correlated subqueries` is removed.

- [ ] **Step 1: Tests.**
  - `subqueries.slt`:
    - a correlated `EXISTS`;
    - a correlated scalar in the select list (`SELECT name, (SELECT COUNT(*) FROM o WHERE o.cid = c.id) FROM c`);
    - a correlated `IN`;
    - correlation two levels up (`WHERE EXISTS (SELECT 1 FROM b WHERE EXISTS (SELECT 1 FROM c WHERE c.x = a.x))`);
    - a correlated subquery in `HAVING` using a grouped column;
    - `SELECT g, (SELECT … WHERE x.c = o.v) FROM o GROUP BY g` → 1055;
    - `SELECT (SELECT SUM(o.v)) FROM o` → `ERROR 1235: This version of RustQL doesn't yet support 'aggregate of outer columns in a subquery'`.
  - `inner_scope_shadows_outer` (Review Focus 3): `SELECT a FROM t WHERE a IN (SELECT a FROM t WHERE a > 1)` returns exactly the rows with `a > 1`.
  - `correlated_null_outer_value` (Review Focus 1): t1 rows `(1), (NULL), (2)` and t2 rows `(1), (2)`. `SELECT a FROM t1 WHERE EXISTS (SELECT 1 FROM t2 WHERE t2.a = t1.a)` returns 1 and 2. `SELECT a, a IN (SELECT a FROM t2 WHERE t2.a >= t1.a) FROM t1` gives NULL for the NULL row.
  - `subquery.rs` unit test `cache_is_bounded`: 2,000 distinct outer values keep at most 1024 entries and stay correct.
- [ ] **Step 2: Run, expect failure. Step 3: Implement. Step 4: Run.** `CARGO test --workspace` passes; clippy and fmt are clean.
- [ ] **Step 5: Commit** `feat(engine): correlated subqueries`

---

### Task 6: Derived tables

**Files:**
- Modify:
  - `crates/engine/src/query/{bind.rs, plan.rs, exec.rs, cost.rs, join_order.rs}`;
  - `crates/engine/src/coltype.rs`.
- Test: `crates/engine/tests/slt/derived.slt` (new)

**Interfaces:**
- Consumes: Tasks 4-5.
- Produces:
  - `Plan::Derived { id: usize, label: String, planned: Box<Planned> }`: a leaf. It is materialized once per statement in memory, then scanned.
    - Its scope is the subquery's visible output names, labelled with the alias, with no database.
    - Its column types come from the subquery's result types.
    - Its estimated rows are the materialized count (exact). It has no indexes, and joins pick a nested-loop or hash join.
  - Duplicate output names are 1060 `Duplicate column name '{c}'`. An outer column referenced inside a derived table is 1054.
  - A derived table's own subqueries and joins are planned normally. Locks follow Task 7's rules.

- [ ] **Step 1: Tests.** `derived.slt`:
  - `SELECT d.x FROM (SELECT a AS x FROM t) AS d`;
  - a derived table joined to a base table;
  - a derived table with `GROUP BY` inside, filtered outside;
  - two derived tables joined;
  - a derived table inside a subquery;
  - `SELECT * FROM (SELECT 1 AS a, 2 AS a) d` → `ERROR 1060: Duplicate column name 'a'`;
  - `SELECT * FROM t WHERE EXISTS (SELECT * FROM (SELECT t.a) d)` → 1054;
  - the hidden `ORDER BY` columns of the inner query do not appear in `d.*`;
  - `LIMIT` inside a derived table is honoured.
- [ ] **Step 2: Run, expect failure. Step 3: Implement. Step 4: Run.** `CARGO test --workspace` passes; clippy and fmt are clean.
- [ ] **Step 5: Commit** `feat(engine): derived tables`

---

### Task 7: Subqueries in writes, INSERT … SELECT, and subquery locking

**Files:**
- Modify:
  - `crates/engine/src/dml.rs`, `crates/engine/src/session.rs`;
  - `crates/engine/src/query/{mod.rs, exec.rs, subquery.rs}`;
  - `crates/engine/src/privcheck.rs`.
- Test: `crates/engine/tests/slt/insert_select.slt` (new), `crates/engine/tests/slt/subqueries.slt`, `crates/engine/src/mvcc_tests.rs` (locking tests)

**Interfaces:**
- Consumes: Tasks 3-6.
- Produces:
  - **Subqueries in UPDATE/DELETE and INSERT VALUES:** `UPDATE … SET`, `UPDATE`/`DELETE … WHERE` and `INSERT … VALUES` evaluate subqueries through `EvalCtx`.
    - A subquery reading the write target (same database and table) is 1093 `You can't specify target table '{t}' for update in FROM clause`, naming the target as written.
    - A derived table over the target is allowed, because it is materialized first.
  - **Read mode for tables read by subqueries and `INSERT … SELECT` sources:**
    - In write statements, current-database tables under REPEATABLE READ are read with shared next-key locks, using the existing `RowLocking` with `LockMode::Shared`.
    - Under READ COMMITTED they use consistent reads.
    - `Other`-database tables always use consistent reads.
  - **Lock clauses in SELECT:**
    - An outer `FOR UPDATE`/`FOR SHARE` locks only the outer query's tables.
    - A subquery's own lock clause locks its tables.
    - In a plain `SELECT`, subqueries read with the statement's snapshot.
  - **`INSERT … SELECT`:**
    - The source is planned and run to completion first, so rows from `INSERT INTO t SELECT … FROM t` never feed back.
    - Its visible columns feed the existing two-phase insert.
    - A column count mismatch is 1136 `Column count doesn't match value count at row 1`.
    - Coercion, auto-increment, duplicate errors, the affected-row count and `LAST_INSERT_ID()` follow `VALUES`.
    - Any error rolls back the whole statement.
    - `privcheck` needs INSERT on the target and SELECT on each source table.

- [ ] **Step 1: Tests.**
  - `insert_select.slt`:
    - insert from another table, with and without a column list;
    - `INSERT INTO t SELECT * FROM t` doubles the rows exactly once;
    - an insert from `other.t` (instance-mode file `insert_select_db.slt` if needed);
    - a column count mismatch → `ERROR 1136: Column count doesn't match value count at row 1`;
    - a duplicate key midway → error, and the table is unchanged;
    - auto-increment values and the affected-rows count match the `VALUES` behaviour.
  - `subqueries.slt`:
    - `UPDATE t SET a = (SELECT MAX(b) FROM u)`;
    - `DELETE FROM t WHERE a IN (SELECT a FROM u)`;
    - `UPDATE t SET a = 1 WHERE a IN (SELECT a FROM t)` → `ERROR 1093: You can't specify target table 't' for update in FROM clause`;
    - the same through a derived table works;
    - `INSERT INTO t VALUES ((SELECT MAX(a) FROM u))`.
  - `mvcc_tests.rs`:
    - `insert_select_locks_source_in_rr`: A, REPEATABLE READ, runs `INSERT INTO t2 SELECT * FROM t1 WHERE a < 10` in an open transaction. B's `INSERT INTO t1 VALUES (5)` waits (times out with 1205); after A commits, it succeeds.
    - `insert_select_no_locks_in_rc`: under READ COMMITTED, B's insert does not wait.
    - `update_subquery_locks_in_rr`: the same shape with `UPDATE t2 … WHERE x IN (SELECT a FROM t1 WHERE a < 10)`.
    - `outer_lock_clause_skips_subquery`: A runs `SELECT * FROM t2 WHERE x IN (SELECT a FROM t1) FOR UPDATE`. B can update `t1` rows without waiting, and cannot update the `t2` rows A read.
    - `subquery_own_lock_clause`: a subquery with `FOR SHARE` makes B's update of those `t1` rows wait.
  - `crates/engine/tests/accounts.rs` `insert_select_needs_select_on_source`: an account with INSERT on `t2` only is refused with 1142 on the source.
- [ ] **Step 2: Run, expect failure. Step 3: Implement. Step 4: Run.** `CARGO test --workspace` passes; clippy and fmt are clean.
- [ ] **Step 5: Commit** `feat(engine): subqueries in writes, INSERT … SELECT, subquery locking`

---

### Task 8: EXPLAIN, EXPLAIN ANALYZE, cost

**Files:**
- Modify: `crates/engine/src/query/{explain.rs, exec.rs, cost.rs}`
- Test: `crates/engine/tests/slt/explain.slt`, `crates/engine/tests/slt/subqueries.slt`

**Interfaces:**
- Consumes: Tasks 4-7.
- Produces:
  - **EXPLAIN tree:** subquery plans are printed under the node that evaluates them, one level deeper, after that node's own children. The heading is `-> Select #{id} ({where}; {how})`, where:
    - `{where}` is `subquery in condition` for WHERE, HAVING and ON, `subquery in projection` for the select list, `subquery in order by` and `subquery in group by` for those clauses, and `subquery in values` or `subquery in update` in writes;
    - `{how}` is `run only once` for uncorrelated and `dependent` for correlated subqueries.
  - **Derived tables** print as `-> Table scan on {alias}` over `-> Materialize`, with the derived query's plan under it.
  - **EXPLAIN ANALYZE** registers subquery nodes in the same pre-order as printing. Each subquery line reports its `loops` (times run, counting cache misses only) and its rows.
  - **Cost:** an `IN`/`EXISTS`/`ANY`/`ALL` conjunct in `WHERE` gets `pub(crate) const SUBQUERY_SELECTIVITY: f64 = 0.5` in `crates/engine/src/query/cost.rs`, with a doc comment saying it is a fixed guess, as MySQL uses for unflattened subqueries.

- [ ] **Step 1: Tests.** In `explain.slt` (golden):
  - an uncorrelated scalar in WHERE, matching the spec's example shape;
  - a correlated EXISTS (`dependent`);
  - a subquery in the select list (`subquery in projection`);
  - a derived table (`Materialize`).

  Also:
  - `in_subquery_runs_once` (Review Focus 4): a 20,000-row table `big`. `EXPLAIN ANALYZE SELECT COUNT(*) FROM t WHERE a IN (SELECT a FROM big)` shows the subquery with `loops=1`.
  - A correlated subquery's `loops` equals the number of distinct outer values.
  - All existing `explain.slt` records are unchanged.
- [ ] **Step 2: Run, expect failure. Step 3: Implement. Step 4: Run.** `CARGO test --workspace` passes; clippy and fmt are clean.
- [ ] **Step 5: Commit** `feat(engine): EXPLAIN and EXPLAIN ANALYZE for subqueries`

---

### Task 9: Server end-to-end, README

**Files:**
- Modify: `crates/server/tests/queries.rs`, `README.md`
- Test: `crates/server/tests/queries.rs`

- [ ] **Step 1: Test** `subqueries_and_cross_database_join` in `crates/server/tests/queries.rs`, through the wire protocol with the existing support helpers:
  - create databases `a` and `b` with tables;
  - run a correlated subquery and a join `a.t JOIN b.u`;
  - run `INSERT INTO a.t SELECT … FROM b.u`;
  - check `INSERT INTO b.u …` from `a` → 1235 `writing to another database`;
  - check that result column metadata for a scalar subquery column follows the existing type rules.
- [ ] **Step 2: Run, expect failure. Step 3: Implement** any server-side gap (expected: none beyond the engine).
- [ ] **Step 4: README.** In the SQL support section, describe:
  - subqueries (forms, correlated, derived tables, `INSERT … SELECT`) and their limits: no flattening, no `LATERAL`, no row subqueries, no `UNION`/`WITH`, `LIMIT` in `IN`/`ANY`/`ALL` refused, row path only;
  - qualified names, with reads across databases, writes refused (1235), and per-database snapshots, so a cross-database read is consistent within each database, not across them;
  - the 1146 text change.
- [ ] **Step 5: Run** `CARGO test --workspace`, clippy and fmt. Commit `test(server): subqueries over the wire; docs: subqueries and qualified names`
