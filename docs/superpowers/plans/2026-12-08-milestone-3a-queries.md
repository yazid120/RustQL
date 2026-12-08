# Milestone 3a — Richer Queries Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Give `SELECT` a planner and a pull-based executor, and use them for joins, `GROUP BY`/aggregates/`HAVING`, `DISTINCT`, `ORDER BY`, `LIMIT` and `EXPLAIN`.

**Architecture:** The parser produces a richer `Select`. A binder resolves names over all `FROM` entries and qualifies every column reference. A planner builds a `Plan` tree (data): left-deep joins, predicate pushdown, hash-or-nested-loop choice, aggregate, project, distinct, sort, limit. An executor turns the tree into boxed operators with `next()`. `EXPLAIN` prints the tree. INSERT/UPDATE/DELETE are untouched.

**Tech Stack:** Rust 2024, std only.

**Spec:** `docs/superpowers/specs/2026-12-08-milestone-3a-queries-design.md` (binding). Background: `docs/superpowers/specs/2026-12-06-milestone-2-sql-design.md`.

## Global Constraints

- ZERO external crates in every crate, including dev-dependencies.
- File format unchanged; files written by Milestone 2 open unchanged. No storage-crate changes.
- `INSERT`, `UPDATE`, `DELETE` keep their Milestone 2 code paths.
- No `unwrap()`/`expect()`/`panic!`/indexing that can panic on paths reachable from SQL text or file contents.
- Shell setup: `export PATH="$HOME/.cargo/bin:$PATH"` (bash).
- Verification on this machine (cargo-built executables are blocked by Windows Smart App Control): every task ends with `cargo check --workspace --all-targets`, `cargo clippy --workspace --all-targets -- -D warnings`, `cargo fmt --all -- --check` all clean. Tests are written anyway and desk-checked: trace each new test against the code by hand before committing. `cargo test` runs on Linux later. "Run the test" steps below mean: run it if you can, otherwise desk-check it.
- Error text: MySQL wording and numbers exactly as the spec quotes them; engine errors display as `ERROR <code>: <message>`.
- Rows flow one at a time between operators; only Sort, the hash-join build side, the nested-loop right side, Aggregate and Distinct hold rows in memory.
- Every existing `.slt` file and unit test keeps passing unchanged.
- Commit messages end with `Co-Authored-By: Claude Opus 5.5 <noreply@anthropic.com>`.

## Review Focus

1. **`ORDER BY` a name that is both a selected column and ambiguous in `FROM`**: `SELECT u.id FROM u JOIN o ON o.uid = u.id ORDER BY id` sorts by the select-list column, no 1052 (MySQL resolves `ORDER BY` against the select list first). (Task 5 test `order_by_name_prefers_select_list`)
2. **Aggregates over a LEFT JOIN's NULL rows**: for a user with no orders, `COUNT(*)` is 1 and `COUNT(o.id)` is 0. (Task 6 slt in `group.slt`)
3. **`ORDER BY` position after `*` expansion**: `SELECT * FROM t ORDER BY 2` sorts by the table's second column. (Task 5 slt in `order_limit.slt`)
4. **Hash join with an empty build side**: `LEFT JOIN` an empty table yields every left row NULL-filled; `INNER JOIN` yields nothing. (Task 4 slt in `joins.slt`)
5. **Duplicate join keys on both sides** produce every pair (2 × 3 = 6 rows). (Task 4 slt in `joins.slt`)

---

## File Structure

```
crates/sql/src/ast.rs            Select gains distinct/from/group_by/having/order_by/limit/offset; TableRef, Join, JoinKind,
                                 TableWithJoins, OrderItem, AggFunc; Expr::Aggregate, Expr::Function; Statement::Explain
crates/sql/src/parser.rs         new clauses, joins, aliases, aggregate/function calls, EXPLAIN
crates/sql/src/display.rs        impl Display for Expr (the one expression printer)
crates/engine/src/eval.rs        Scope over several tables; Scope::lookup; 1052; aggregate/function eval errors
crates/engine/src/query/mod.rs   Database::select / Database::explain entry points
crates/engine/src/query/bind.rs  FROM entries, scope, column qualification, `*` expansion
crates/engine/src/query/plan.rs  Plan enum, planner (joins, pushdown, join method, project/sort/limit/distinct)
crates/engine/src/query/aggregate.rs  aggregate binding rules and accumulators
crates/engine/src/query/exec.rs  Operator trait and operators
crates/engine/src/query/keys.rs  hash_key (normalized encode_key) and sort_cmp (total order)
crates/engine/src/query/explain.rs  plan tree printer
crates/engine/src/dml.rs         old select + select_without_from removed (moved into query/)
crates/engine/tests/slt.rs       `query rowsort`
crates/engine/tests/slt/{joins,group,order_limit,explain}.slt
crates/cli/src/main.rs           statements run on a 64 MB-stack worker thread
README.md                        new query features in "Using the SQL shell"
```

---

### Task 1: SQL syntax and the expression printer

**Files:**
- Modify: `crates/sql/src/ast.rs`, `crates/sql/src/parser.rs`, `crates/sql/src/lib.rs`
- Create: `crates/sql/src/display.rs`
- Modify: `crates/engine/src/dml.rs`, `crates/engine/src/database.rs` (compile shim only)

**Interfaces:**
- Produces (all `pub`, `#[derive(Debug, Clone, PartialEq)]`):
  ```rust
  pub struct TableRef { pub name: String, pub alias: Option<String> }
  pub enum JoinKind { Inner, Left, Cross }
  pub struct Join { pub kind: JoinKind, pub table: TableRef, pub on: Option<Expr> } // on is None only for Cross
  pub struct TableWithJoins { pub base: TableRef, pub joins: Vec<Join> }
  pub struct OrderItem { pub expr: Expr, pub desc: bool }
  pub enum AggFunc { Count, Sum, Avg, Min, Max }
  pub struct Select {
      pub distinct: bool,
      pub items: Vec<SelectItem>,
      pub from: Vec<TableWithJoins>,   // comma-separated chains; empty = no FROM
      pub selection: Option<Expr>,
      pub group_by: Vec<Expr>,
      pub having: Option<Expr>,
      pub order_by: Vec<OrderItem>,
      pub limit: Option<u64>,
      pub offset: Option<u64>,
  }
  // new Expr variants
  Expr::Aggregate { func: AggFunc, distinct: bool, arg: Option<Box<Expr>> } // arg None = COUNT(*)
  Expr::Function { name: String, args: Vec<Expr> }                         // any other name(...); engine rejects with 1305
  Statement::Explain(Select)
  impl std::fmt::Display for Expr   // in display.rs
  ```
- `JOIN` binds tighter than `,`; `INNER JOIN`/`JOIN` without `ON` is a syntax error; `CROSS JOIN` with `ON` is a syntax error. `LIMIT a, b` sets `offset = a, limit = b`. `LIMIT`/`OFFSET` values must be integer literals ≥ 0 (else 1064). `DISTINCT` inside an aggregate sets `distinct`; `COUNT(DISTINCT *)` and `SUM(*)` are 1064.
- The new keywords (spec "SQL crate") are reserved: unquoted they cannot be an alias or a bare identifier; backtick-quoted they can.
- Printer rules (spec "EXPLAIN"): every `Binary` prints as `(<l> <op> <r>)` with ops `or and = <=> <> < <= > >= + - * / DIV %`; `Unary` as `-x`, `+x`, `(not x)`; `IsNull` `(x is null)` / `(x is not null)`; `IsBool` `(x is true)` etc.; `Like` `(x like p)`; `InList` `(x in (a,b))`; `Between` `(x between a and b)`; negated forms insert `not`. Columns `qualifier.name` or `name`. Literals: ints/doubles by `Display`, strings in single quotes with `'` doubled, `NULL`, `true`/`false`. Aggregates `count(*)`, `count(distinct t.x)`, `sum(t.x)`. Functions `name(a,b)`.
- Engine shim: until Task 4, `Database::select` accepts only `from.len() <= 1` with no joins, no alias, and none of the new clauses (then runs the old code); otherwise returns `Error::sql(1235, "This version of RustQL doesn't yet support '<feature>'")`. `Statement::Explain` returns the same 1235. Task 4 removes the shim.

- [ ] **Step 1: Write failing parser tests** in `parser.rs` tests:
  - `select_full_clauses`: `SELECT DISTINCT a, COUNT(*) AS n FROM t WHERE a > 1 GROUP BY a HAVING n > 2 ORDER BY n DESC, a LIMIT 5 OFFSET 2` → `distinct == true`, `group_by == [col a]`, `having` is `(n > 2)`, `order_by == [{n, desc: true}, {a, desc: false}]`, `limit == Some(5)`, `offset == Some(2)`.
  - `limit_comma_form`: `SELECT a FROM t LIMIT 3, 10` → `offset == Some(3)`, `limit == Some(10)`.
  - `joins_and_aliases`: `SELECT * FROM a x JOIN b AS y ON x.id = y.aid LEFT OUTER JOIN c ON c.k = y.k, d CROSS JOIN e` → `from.len() == 2`; chain 0 base `{a, Some(x)}` with joins `[Inner b/y on .., Left c on ..]`; chain 1 base `d`, joins `[Cross e, on: None]`.
  - `join_errors`: `SELECT * FROM a JOIN b`, `SELECT * FROM a CROSS JOIN b ON 1`, `SELECT a FROM t LIMIT -1`, `SELECT a FROM t LIMIT 1.5`, `SELECT SUM(*) FROM t`, `SELECT a FROM t order` each → `Err` (1064 text).
  - `aggregates_and_functions`: `COUNT(*)` → `Aggregate{Count, false, None}`; `count(DISTINCT x)` → `Aggregate{Count, true, Some(x)}`; `max(a+1)`; `foo(1, b)` → `Function{name: "foo", args: [1, b]}`.
  - `explain_select`: `EXPLAIN SELECT 1` → `Statement::Explain(..)`; `EXPLAIN DELETE FROM t` → `Err`.
  - `keywords_quoted_still_identifiers`: ``SELECT `order`, `limit` FROM `group` `` parses.
- [ ] **Step 2: Write failing printer tests** in `display.rs`: parse `a.x + 1 * 2 > 3 AND b IS NOT NULL` and print exactly `"(((a.x + (1 * 2)) > 3) and (b is not null))"`; `'it''s'` prints `'it''s'`; `COUNT(*)` → `count(*)`; `SUM(DISTINCT t.x)` → `sum(distinct t.x)`; `x NOT IN (1,2)` → `(x not in (1,2))`.
- [ ] **Step 3: Run** `cargo test -p rustql-sql` — expect FAIL (types missing).
- [ ] **Step 4: Implement** AST, parser, printer, and the engine shim. Existing parser tests that build `Select` literals are updated to the new fields (`from: vec![]` etc.).
- [ ] **Step 5: Run** `cargo test -p rustql-sql` and the workspace check/clippy/fmt — expect PASS/clean. Existing slt files must still pass through the shim.
- [ ] **Step 6: Commit** `feat(sql): joins, grouping, ordering, limit, aggregates, EXPLAIN syntax; expression printer`

---

### Task 2: Scope over several tables and the binder

**Files:**
- Modify: `crates/engine/src/eval.rs`, `crates/engine/src/dml.rs` (adapt `table_scope`/`empty_scope`)
- Create: `crates/engine/src/query/mod.rs`, `crates/engine/src/query/bind.rs`; `mod query;` in `lib.rs`

**Interfaces:**
- Produces in `eval.rs`:
  ```rust
  pub struct ScopeColumn { pub table: Option<String>, pub name: String } // table = lowercased alias or table name
  pub struct Scope { pub columns: Vec<ScopeColumn> }
  pub enum Lookup { Found(usize), Missing, Ambiguous }
  impl Scope {
      pub fn single(table: Option<&str>, names: &[String]) -> Scope;
      pub fn concat(&self, other: &Scope) -> Scope;
      pub fn lookup(&self, table: Option<&str>, name: &str) -> Lookup; // case-insensitive
      pub fn resolve(&self, table: Option<&str>, name: &str) -> Option<usize>; // Found only
  }
  ```
  `check_columns` maps `Ambiguous` to `ERROR 1052: Column '<name>' in <clause> is ambiguous` (clause unquoted, e.g. `in field list`, `in where clause`), `Missing` to the existing 1054. `eval` of `Expr::Aggregate` → `ERROR 1111: Invalid use of group function`; of `Expr::Function` → `ERROR 1305: FUNCTION <name> does not exist`. `check_columns` also rejects `Function` with 1305.
- Produces in `query/bind.rs`:
  ```rust
  pub(crate) struct BoundTable { pub def: TableDef, pub label: String } // label = lowercased alias, else table name
  pub(crate) struct BoundFrom {
      pub tables: Vec<BoundTable>,          // FROM order, all chains flattened
      pub joins: Vec<BoundJoin>,            // joins[i] attaches tables[i+1]; len = tables.len()-1
      pub scope: Scope,                     // concat of all tables' columns, labelled
  }
  pub(crate) struct BoundJoin { pub kind: JoinKind, pub on: Option<Expr> } // a comma becomes Cross
  impl Database { pub(crate) fn bind_from(&self, from: &[TableWithJoins]) -> Result<BoundFrom>; }
  pub(crate) fn qualify(expr: &Expr, scope: &Scope, clause: &str) -> Result<Expr>;
  // checks columns (1052/1054) and returns a copy with every Column's table set to its label
  pub(crate) fn expand_items(items: &[SelectItem], from: &BoundFrom) -> Result<Vec<(Expr, String)>>;
  // `*`/`t.*` → qualified column exprs with bare-name headers; expr items → (qualified expr, header via M2 `header` rules)
  ```
- Rules: duplicate label → `ERROR 1066: Not unique table/alias: '<label>'`; unknown table → 1146 (M2 text); an `ON` is qualified against the scope of the tables up to and including the joined one in its own chain (clause `on clause`); with an alias, the real name no longer qualifies (it is just a missing qualifier → 1054 `Unknown column 'orders.x' in ...`). `t.*` with unknown `t` → 1051. `*` with no `FROM` → 1096 (M2).

- [ ] **Step 1: Failing unit tests** in `eval.rs`: `lookup_ambiguous` (two tables both with `id`: `lookup(None,"id") == Ambiguous`, `lookup(Some("b"),"id") == Found(2)` for scope `a(id,x) ++ b(id)`); `check_columns_reports_1052` (error text `ERROR 1052: Column 'id' in where clause is ambiguous`); `aggregate_eval_is_1111`; `function_is_1305` (`ERROR 1305: FUNCTION foo does not exist`).
- [ ] **Step 2: Failing unit tests** in `bind.rs` (use the engine's cfg(test) temp db helper): `bind_self_join_needs_alias` (`FROM t, t` → 1066 `Not unique table/alias: 't'`; `FROM t a, t b` ok, labels `a`,`b`); `alias_hides_table_name` (`FROM users u` + `users.id` → 1054 `Unknown column 'users.id' in 'field list'`); `on_sees_only_left_tables` (`FROM a JOIN b ON c.x = 1 JOIN c ON 1` → 1054 `in 'on clause'`); `star_expands_all_in_order` (`a(id,x)`, `b(id)` → headers `id,x,id`, exprs `a.id,a.x,b.id`); `qualify_adds_labels` (`x > 1` → printed `(a.x > 1)`).
- [ ] **Step 3: Run** — expect FAIL.
- [ ] **Step 4: Implement.** `Database::select` still uses the shim from Task 1 (now built on the new `Scope`).
- [ ] **Step 5: Run** tests + check/clippy/fmt — PASS/clean.
- [ ] **Step 6: Commit** `feat(engine): multi-table scope and FROM binding`

---

### Task 3: The planner (joins, pushdown, join method)

**Files:**
- Create: `crates/engine/src/query/plan.rs`

**Interfaces:**
- Produces:
  ```rust
  pub(crate) enum Plan {
      SingleRow,
      TableScan { table: TableDef, label: String },
      Filter { input: Box<Plan>, cond: Expr },
      NestedLoopJoin { left: Box<Plan>, right: Box<Plan>, kind: JoinKind, cond: Option<Expr> },
      HashJoin { left: Box<Plan>, right: Box<Plan>, kind: JoinKind, keys: Vec<(Expr, Expr)>, residual: Option<Expr> },
      Aggregate { input: Box<Plan>, group: Vec<Expr>, aggs: Vec<Expr> },   // aggs are Expr::Aggregate
      Project { input: Box<Plan>, exprs: Vec<Expr> },
      Distinct { input: Box<Plan> },
      Sort { input: Box<Plan>, keys: Vec<(Expr, bool)> },                  // bool = desc
      Limit { input: Box<Plan>, count: u64, offset: u64 },
  }
  impl Plan { pub(crate) fn scope(&self) -> Scope; } // output columns (see below)
  pub(crate) fn plan_from(from: BoundFrom, selection: Option<Expr>) -> Plan;
  // `selection` is already qualified; returns the join/filter tree (or SingleRow when no tables)
  pub(crate) fn split_and(e: Expr) -> Vec<Expr>;
  pub(crate) fn tables_of(e: &Expr) -> Vec<String>; // distinct labels referenced
  ```
- Output scopes: TableScan → its columns labelled; Filter/Distinct/Sort/Limit → input's; joins → left ++ right; Aggregate → group keys named `\u{0}g<i>` then aggregates `\u{0}a<i>` (table `None`); Project → `\u{0}c<i>` (table `None`). The `\u{0}` prefix keeps synthetic names from colliding with user identifiers.
- Algorithm (spec "Plan" + "Settled after the builder check"):
  1. Build left-deep: `tables[0]`, then for each join `i` attach `tables[i+1]`.
  2. Pool = `WHERE` conjuncts + `ON` conjuncts of inner/cross joins. For each left join, its `ON` conjuncts that reference only its right table are pushed onto that right table; the rest stay in that join's condition.
  3. A pooled conjunct with exactly one label is pushed to a `Filter` directly above that table's scan **unless** that table is the right side of a left join (then it stays above that left join). Conjuncts with no labels go to a `Filter` on top of the whole join tree. Others attach to the lowest join that sees all their labels — for a left join only if it is above it (a pooled conjunct never becomes part of a left join's condition).
  4. Per join, among its attached conjuncts: `l = r` where `tables_of(l) ⊆ left side`, `tables_of(r) ⊆ right side` (or swapped — normalize to (left, right)), both plain `Column`s, same class (numeric TinyInt/Boolean/Int/BigInt/Double; text Varchar/Text; temporal Date/DateTime) → hash key. Any key → `HashJoin` with remaining conjuncts AND-ed as `residual`; else `NestedLoopJoin` with all conjuncts AND-ed as `cond` (None if none). Kind: `Cross` becomes `Inner` in the plan.
  5. Several pushed filters on one scan combine into one `Filter` with AND, original order.

- [ ] **Step 1: Failing tests** in `plan.rs` (build `BoundFrom` via `bind_from` on a temp db with `u(id INT PK, name VARCHAR(10))`, `o(id INT PK, uid INT, total INT)`, `s(code VARCHAR(5) PK)`; assert on shape with a small helper that renders `Plan` to a compact string, e.g. `HJ[o.uid=u.id](F[(o.total > 100)](S[o]),S[u])` — the helper lives in the test module):
  - `hash_join_from_on`: `FROM o JOIN u ON o.uid = u.id WHERE o.total > 100` → hash join, key `(o.uid, u.id)`, filter pushed onto `o`.
  - `hash_join_from_where_commas`: `FROM o, u WHERE u.id = o.uid` → hash join with key normalized to `(o.uid, u.id)`.
  - `nested_loop_for_non_equality`: `FROM o JOIN u ON o.uid < u.id` → NLJ cond `(o.uid < u.id)`.
  - `nested_loop_for_mixed_class`: `FROM u JOIN s ON u.id = s.code` → NLJ.
  - `left_join_keeps_where_on_right_above`: `FROM u LEFT JOIN o ON o.uid = u.id WHERE o.id IS NULL` → `F[(o.id is null)](HJleft[...](S[u],S[o]))`.
  - `left_join_on_right_only_pushed_to_right`: `FROM u LEFT JOIN o ON o.uid = u.id AND o.total > 5` → right input is `F[(o.total > 5)](S[o])`.
  - `left_join_on_left_only_stays`: `FROM u LEFT JOIN o ON o.uid = u.id AND u.id > 5` → hash join residual `(u.id > 5)`, `u` scan unfiltered.
  - `constant_conjunct_on_top`: `FROM u WHERE 1 = 1 AND u.id > 2` → `F[(1 = 1)](F[(u.id > 2)](S[u]))`.
  - `no_from_is_single_row`: empty `BoundFrom` → `SingleRow` (with WHERE: `Filter` over it).
- [ ] **Step 2: Run** — FAIL. **Step 3: Implement.** **Step 4: Run** + check/clippy/fmt — PASS/clean.
- [ ] **Step 5: Commit** `feat(engine): query planner with pushdown and join-method choice`

---

### Task 4: The executor; SELECT runs through the planner

**Files:**
- Create: `crates/engine/src/query/exec.rs`, `crates/engine/src/query/keys.rs`
- Modify: `crates/engine/src/query/mod.rs`, `crates/engine/src/query/plan.rs` (add `plan_select`), `crates/engine/src/dml.rs` (remove old select path and shim), `crates/engine/src/database.rs`
- Modify: `crates/engine/tests/slt.rs`; Create: `crates/engine/tests/slt/joins.slt`

**Interfaces:**
- Produces:
  ```rust
  // keys.rs
  pub(crate) fn hash_key(values: &[Value]) -> Vec<u8>; // integral Double → Int, Date → DateTime(midnight), then encode_key
  pub(crate) fn sort_cmp(a: &Value, b: &Value) -> std::cmp::Ordering;
  // NULL < everything; else compare(); if None, rank numbers(Int/Double) < Text < temporal
  // exec.rs
  pub(crate) type Row = Vec<Value>;
  pub(crate) trait Operator { fn next(&mut self) -> Result<Option<Row>>; }
  pub(crate) fn build(plan: &Plan, db: &Database) -> Result<Box<dyn Operator>>;
  // plan.rs
  pub(crate) struct Planned { pub plan: Plan, pub headers: Vec<String>, pub visible: usize }
  pub(crate) fn plan_select(db: &Database, sel: &Select) -> Result<Planned>;
  // query/mod.rs
  impl Database { pub(crate) fn select(&self, sel: &Select) -> Result<QueryResult>; }
  // collects build(plan).next() until None, truncating each row to `visible` columns
  ```
- This task's `plan_select` handles: bind, qualify items/WHERE, `plan_from`, `Project`. A query with `GROUP BY`, `HAVING`, aggregates, `DISTINCT`, `ORDER BY` or `LIMIT` returns the 1235 shim error until Tasks 5–6.
- Operators: `SingleRow` (one empty row once); `TableScan` (owns `BTree::iter()`'s `RangeIter`, decodes rows); `Filter` (`is_true(eval(cond, input_scope, row))`); `NestedLoopJoin` (reads right fully on first `next`, then per left row; left kind emits NULL-filled right when no match); `HashJoin` (build `HashMap<Vec<u8>, Vec<Row>>` from right with `hash_key` over right key values, skipping rows with any NULL key; probe per left row in left order, matches in right insertion order; residual checked on the concatenated row; left kind NULL-fills when no match passes); `Project`.
- slt harness: header `query rowsort` sorts both actual and expected formatted lines before comparing. Document it in the file's doc comment.

- [ ] **Step 1: Failing unit tests** in `keys.rs`: `hash_key_normalizes` (`[Int(1)] == [Double(1.0)]`, `[Date(d)] == [DateTime(d*86400)]`, `[Double(1.5)] != [Int(1)]`); `sort_cmp_orders` (`Null < Int(-5) < Double(0.5) < Int(3)`; `Int(1) < Date(0)` by rank).
- [ ] **Step 2: Failing slt** `joins.slt` with tables `u(id INT PRIMARY KEY, name VARCHAR(10))`, `o(id INT PRIMARY KEY, uid INT, total INT)`, `e(id INT PRIMARY KEY)` (empty), `s(code VARCHAR(5) PRIMARY KEY)`, `d(k INT PRIMARY KEY, g INT)` and covering: inner join (comma + `JOIN ... ON`); left join no match NULL-filled; left join `WHERE o.id IS NULL` (anti-join); self-join `FROM u a JOIN u b ON a.id < b.id`; mixed-class join `u JOIN s ON u.id = s.code` with `s` holding `'1'` (matches id 1); `CROSS JOIN` row count; **empty build side** (`u LEFT JOIN e ON e.id = u.id` → all `u` rows with `NULL`; `u JOIN e ...` → no rows); **duplicate keys** (2 rows with `g=7` in `d` joined to 3 rows of `o` with `uid=7` → 6 rows, `query rowsort`); `SELECT *` over a join; errors 1066, 1052 (`Column 'id' in field list is ambiguous`), 1054 `in 'on clause'`, 1051 for `x.*`.
- [ ] **Step 3: Run** — FAIL. **Step 4: Implement**, delete the Task 1 shim's join restriction, keep the 1235 shim for grouping/order/limit/distinct. All M2 slt files pass (single-table scans keep PK order; `SELECT` without `FROM` with `WHERE` still works).
- [ ] **Step 5: Run** + check/clippy/fmt — PASS/clean.
- [ ] **Step 6: Commit** `feat(engine): pull-based executor with nested-loop and hash joins`

---

### Task 5: ORDER BY, LIMIT, DISTINCT

**Files:**
- Modify: `crates/engine/src/query/plan.rs`, `crates/engine/src/query/exec.rs`
- Create: `crates/engine/tests/slt/order_limit.slt`

**Interfaces:**
- Consumes: `Plan::{Project, Distinct, Sort, Limit}`, `sort_cmp`, `hash_key`, `Planned.visible`.
- Plan shape above the FROM tree: `Project` → `Distinct`? → `Sort`? → `Limit`?. `Project` exprs = visible select items, then hidden `ORDER BY` expressions not already selected; `visible` = number of select items. Sort keys reference project outputs (`\u{0}c<i>`).
- `ORDER BY` item resolution, in order: integer literal → 1-based select position (out of range → `ERROR 1054: Unknown column '<n>' in 'order clause'`); unqualified name equal (case-insensitive) to a select alias or to the bare header of a selected plain column → that output; otherwise an expression, qualified against the FROM scope (clause `order clause`), matched structurally against selected expressions, else hidden.
- With `DISTINCT`, a hidden key → `ERROR 3065: Expression #<n> of ORDER BY clause is not in SELECT list, references column '<db>.<table>.<col>' which is not in SELECT list; this is incompatible with DISTINCT` (`<db>` = `self.name`, `<table>` = real table name, `<col>` = first column referenced).
- Operators: `Sort` (collect, stable sort with `sort_cmp`, `DESC` reverses per key); `Limit` (skip `offset`, stop after `count` without pulling further; `count == 0` never pulls); `Distinct` (`HashSet<Vec<u8>>` of `hash_key(row)`, first occurrence wins).

- [ ] **Step 1: Failing unit test** `order_by_name_prefers_select_list` (Review Focus 1) in `plan.rs`: `SELECT u.id FROM u JOIN o ON o.uid = u.id ORDER BY id` plans without error and sorts on output 0; plus `limit_stops_early` in `exec.rs`: a counting test operator under `Limit{count:2, offset:1}` has been pulled exactly 3 times after the limit is drained.
- [ ] **Step 2: Failing slt** `order_limit.slt`: ASC/DESC with NULLs (NULL first ASC, last DESC); multi-key; by alias; by position; **`SELECT * FROM t ORDER BY 2`** (Review Focus 3); by a non-selected column (hidden, not in output); position 0 and 9 → 1054 `Unknown column '9' in 'order clause'`; `LIMIT 0` empty; `LIMIT 2`; `LIMIT 1, 2`; `LIMIT 2 OFFSET 1`; LIMIT past the end; `SELECT DISTINCT` with NULLs (one NULL row) and with `1`/`1.0` (one row); DISTINCT + ORDER BY non-selected → 3065.
- [ ] **Step 3: Run** — FAIL. **Step 4: Implement**, removing the shim for these clauses. **Step 5: Run** + check/clippy/fmt.
- [ ] **Step 6: Commit** `feat(engine): ORDER BY, LIMIT and DISTINCT`

---

### Task 6: GROUP BY, aggregates, HAVING

**Files:**
- Create: `crates/engine/src/query/aggregate.rs`, `crates/engine/tests/slt/group.slt`
- Modify: `crates/engine/src/query/plan.rs`, `crates/engine/src/query/exec.rs`

**Interfaces:**
- Produces:
  ```rust
  pub(crate) struct AggState { /* one accumulator per aggregate */ }
  impl AggState {
      pub(crate) fn new(aggs: &[Expr]) -> AggState;
      pub(crate) fn update(&mut self, aggs: &[Expr], scope: &Scope, row: &[Value]) -> Result<()>;
      pub(crate) fn finish(self, aggs: &[Expr]) -> Result<Vec<Value>>;
  }
  pub(crate) fn contains_aggregate(e: &Expr) -> bool;
  ```
- Planning (spec "Aggregates" + "GROUP BY, ORDER BY, HAVING references" + settled HAVING rule):
  - Aggregate query iff `group_by` non-empty or any aggregate in items/HAVING/ORDER BY.
  - Aggregate in `WHERE`/`ON` or nested in an aggregate → 1111; in `GROUP BY` → `ERROR 1056: Can't group on '<printed expr>'`.
  - `GROUP BY` item: integer literal → select position (out of range: 1054 `'group statement'`); a name resolves to a FROM column first, else to a select alias; else expression (clause `group statement`).
  - Collect distinct aggregate calls (structural equality) from items, HAVING and ORDER BY; then rewrite those expressions: aggregate call → `Column{None, "\u{0}a<i>"}`, a subexpression structurally equal to group key `i` → `Column{None, "\u{0}g<i>"}`. Any column reference left after rewriting violates ONLY_FULL_GROUP_BY → 1055 (with GROUP BY) or 1140 (without), wording from the spec, `#N` = 1-based select-list position after `*` expansion; HAVING/ORDER BY use `HAVING clause`/`ORDER BY clause` in place of `SELECT list`.
  - HAVING may name select aliases: an alias is replaced by its (rewritten) item expression before the check.
  - Plan: `FROM tree` → `Aggregate{group, aggs}` → `Filter{having}`? → `Project` → … (Task 5 chain).
  - Non-aggregate `HAVING` (no GROUP BY, no aggregates): aliases replaced by their expressions, qualified (clause `having clause`), then a `Filter` directly below `Project`.
- Aggregate operator: groups in `BTreeMap<Vec<u8>, (Row /*key values*/, AggState)>` keyed by `hash_key(group values)`; output row = group values ++ finished aggregates, in key order. No `GROUP BY`: exactly one row, even with no input.
- Accumulators (spec table): COUNT(*) counts rows; COUNT(x) non-NULL; SUM Int while every input converts to an integer (`Int`, or text whose numeric prefix is an integer), `checked_add` overflow → `ERROR 1690: BIGINT value is out of range in '<printed agg>'`, switches to f64 at the first non-integer input; AVG f64 sum / count; MIN/MAX by `sort_cmp` over non-NULL; DISTINCT filters by `hash_key([v])`; date/datetime input to SUM/AVG → `Error::sql(1210, "Incorrect arguments to sum")` / `... to avg`; empty → COUNT 0, others NULL.

- [ ] **Step 1: Failing unit tests** in `aggregate.rs`: `sum_ints_stays_int` (`1,2,NULL` → `Int(3)`); `sum_switches_to_double` (`1, 2.5` → `Double(3.5)`); `sum_overflow_is_1690` (`i64::MAX, 1` → text `ERROR 1690: BIGINT value is out of range in 'sum(t.x)'`); `avg_is_double` (`1,2` → `Double(1.5)`); `count_distinct` (`1,1.0,2,NULL` → `Int(2)`); `min_max_text` (`'b','a','c'` → `'a'`,`'c'`); `empty_input` (COUNT 0, SUM/AVG/MIN/MAX NULL).
- [ ] **Step 2: Failing slt** `group.slt`: `COUNT(*)` on empty table → one row `0`; GROUP BY with NULLs grouping together; GROUP BY alias and position; HAVING on aggregate not in select list; HAVING with alias; non-aggregate `SELECT a AS x FROM t HAVING x > 1`; aggregate over a join; **LEFT JOIN counts** (Review Focus 2: user without orders → `COUNT(*)` 1, `COUNT(o.id)` 0); `SUM` overflow 1690; ORDER BY an aggregate; `COUNT(DISTINCT ...)`; errors 1111 (aggregate in WHERE), 1056 (`Can't group on 'count(*)'`), 1055, 1140, 1305 (`SELECT foo(1)`).
- [ ] **Step 3: Run** — FAIL. **Step 4: Implement**, removing the last 1235 shim. **Step 5: Run** + check/clippy/fmt.
- [ ] **Step 6: Commit** `feat(engine): GROUP BY, aggregates and HAVING`

---

### Task 7: EXPLAIN

**Files:**
- Create: `crates/engine/src/query/explain.rs`, `crates/engine/tests/slt/explain.slt`
- Modify: `crates/engine/src/query/mod.rs`, `crates/engine/src/database.rs`

**Interfaces:**
- Produces: `pub(crate) fn explain_lines(plan: &Plan) -> Vec<String>`; `impl Database { pub(crate) fn explain(&self, sel: &Select) -> Result<QueryResult> }` returning `Rows { columns: ["EXPLAIN"], rows: one Text per line }`. `Statement::Explain` is read-only (add it to the read-only match in `database.rs` so it does not flush).
- Line texts and indentation exactly per the spec's EXPLAIN table and settled rules: four spaces per depth; `Project` is skipped (its child takes its depth); `HashJoin` prints the left child, then a `-> Hash` line with the right child under it; hash keys print `(<l> = <r>)` joined by `, `; residual appended as `, extra conditions: <expr>`; nested loop prints `-> Nested loop inner join (<cond>)` or without ` (...)` when `cond` is None; Sort keys print `<expr>` plus ` DESC` when descending. Inside the plan, synthetic names print as what they stand for: `\u{0}g<i>` → the group expression, `\u{0}a<i>` → the aggregate, `\u{0}c<i>` → the projected expression (the printer resolves them by walking down to the producing node).

- [ ] **Step 1: Failing unit test** `explain_spec_example` in `explain.rs`: tables `u`, `o` as in Task 3; `SELECT u.name, o.total FROM o JOIN u ON o.uid = u.id WHERE o.total > 100 ORDER BY u.name, o.total DESC LIMIT 10` gives exactly:
  ```
  -> Limit: 10 row(s)
      -> Sort: u.name, o.total DESC
          -> Inner hash join (o.uid = u.id)
              -> Filter: (o.total > 100)
                  -> Table scan on o
              -> Hash
                  -> Table scan on u
  ```
- [ ] **Step 2: Failing slt** `explain.slt`: the example above; nested loop with condition; left hash join; residual `extra conditions`; `Group aggregate: count(*)` and `Aggregate: sum(o.total)`; `Remove duplicates`; `Limit/Offset: 2/1 row(s)`; `EXPLAIN SELECT 1` → `-> Rows fetched before execution`; `EXPLAIN` of a query with an unknown column → same 1054 as running it.
- [ ] **Step 3: Run** — FAIL. **Step 4: Implement.** **Step 5: Run** + check/clippy/fmt.
- [ ] **Step 6: Commit** `feat(engine): EXPLAIN as a plan tree`

---

### Task 8: CLI stack, docs

**Files:**
- Modify: `crates/cli/src/main.rs`, `README.md`

**Interfaces:**
- `main` spawns one worker thread with `std::thread::Builder::new().stack_size(64 * 1024 * 1024)` that runs the whole session (argument parsing stays on the main thread; the `Database` moves into the worker); the exit code is returned through `join()`. A failed spawn or a panicked worker prints `ERROR: <reason>` to stderr and exits 1.
- README "Using the SQL shell": add a short example of a join with `GROUP BY`/`ORDER BY`/`LIMIT` and of `EXPLAIN`, and list the 3a non-goals that users will hit (`RIGHT JOIN`, subqueries, functions other than the five aggregates).

- [ ] **Step 1: Implement** (no new unit test: the CLI's behaviour is unchanged; desk-check that `-e`, piped and interactive modes still return the same exit codes).
- [ ] **Step 2: Run** check/clippy/fmt — clean.
- [ ] **Step 3: Commit** `feat(cli): run statements on a 64 MB stack; document 3a queries`
