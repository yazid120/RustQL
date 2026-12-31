# Milestone 11: Built-in Functions Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** MySQL 8's core scalar functions (about 65), with `CASE`, `CAST`/`CONVERT`, `INTERVAL` and `EXTRACT`, behaving like MySQL wherever RustQL has the types.

**Architecture:** A single function table (`crates/engine/src/functions/`) holds each function's arity, plan-time type rule and one value-at-a-time implementation. The binder resolves calls against it. The row engine calls the implementation directly, and the vectorized engine loops it over a batch, so the two engines agree by construction. A complete plan-time typing pass gives every expression a type, so function results are converted to one type per column.

**Tech Stack:** Rust, std only; existing sql crate (parser/AST/display) and engine crate (eval, coltype, vector, query).

**Spec:** `docs/superpowers/specs/2026-12-31-milestone-11-functions-design.md`

## Global Constraints

- **Dependencies:** std only, no new crates, in any crate.
- **Running cargo:** cargo-built exes are blocked on Windows, so run every cargo command through WSL. Below, `CARGO …` means:
  `wsl.exe -e bash -lc 'export PATH=$HOME/.cargo/bin:$PATH; cd /mnt/c/laragon/www/RustQL && cargo … --target-dir /tmp/rustql-target'`
- **Before every commit:**
  - `CARGO test --workspace` passes;
  - `CARGO clippy --workspace --all-targets -- -D warnings` is clean;
  - `CARGO fmt --all -- --check` is clean.
- **Commit messages** end with a blank line and then `Co-Authored-By: Claude Opus 5.5 <noreply@anthropic.com>`.
- **Untracked files:** never touch `data/`, `test.sql` or `.superpowers/` in the repo root.
- **Error texts** are exactly these:
  - 1305 `FUNCTION {name} does not exist` (unchanged);
  - 1582 `Incorrect parameter count in the call to native function '{NAME}'`, with `{NAME}` upper-cased as written;
  - 1235 uses the existing `unsupported(feature)` helper, giving `This version of RustQL doesn't yet support '{feature}'`. The features are `CAST to {TYPE}`, `INTERVAL unit {UNIT}` and `CONVERT ... USING`;
  - 1690 for integer or DOUBLE overflow, as today;
  - 1064 for malformed special syntax.
- **Unchanged behaviour:**
  - queries without the new functions or syntax keep their results, plans, EXPLAIN text and column metadata;
  - dates in arithmetic, `SUM`/`AVG` of dates, and numeric functions given a date stay ERROR 1210;
  - the strict date parser stays for comparisons, INSERT/UPDATE checks and index keys.
- **Time:** all "current time" functions are UTC, one instant per statement.
- **Row and vectorized execution agree** on every function; queries with functions stay vectorized.
- **Rounding:** `ROUND`/`TRUNCATE`/`FORMAT` round half away from zero on the value's shortest decimal representation (`ROUND(2.5)`=3, `ROUND(-2.5)`=-3, `ROUND(2.675, 2)`=2.68).

## Review Focus

1. Functions of grouped columns under ONLY_FULL_GROUP_BY. `SELECT YEAR(d), COUNT(*) FROM t GROUP BY YEAR(d)` and `… GROUP BY 1` both work. A non-grouped column inside a function is still 1055. (Task 7 test `group_by_function`.)
2. `CASE` or `IF` mixing an integer and a text branch, under `DISTINCT` / `ORDER BY` / `GROUP BY`. The column has one type (VARCHAR), so `SELECT DISTINCT IF(a > 1, a, 'x') FROM t ORDER BY 1` gives each value once, in text order. (Task 3 test `mixed_branch_types_sort_as_text`.)
3. Multi-byte UTF-8 in string functions. `LENGTH('é')` = 2 and `CHAR_LENGTH('é')` = 1. `SUBSTRING`, `LEFT`, `RIGHT`, `LPAD`, `REVERSE` and `LOCATE` count characters. `UPPER('é')` = `'É'`. (Task 5 test `string_functions_count_characters`.)
4. A huge `REPEAT`/`LPAD`/`RPAD`/`SPACE` result, e.g. `REPEAT('a', 1000000000000)`. It returns NULL at once, as MySQL does past `max_allowed_packet` (67108864 bytes), and does not exhaust memory. (Task 5 test `oversized_string_results_are_null`.)
5. `NOW()` read in a subquery and across many rows. `SELECT COUNT(DISTINCT NOW()), MIN(NOW() = (SELECT NOW())) FROM big` gives `1|1` on a 5,000-row table, on both engines. (Task 7 test `now_is_one_instant_per_statement`.)

---

## File Structure

- `crates/sql/src/ast.rs`: new `Expr::Case`, `Expr::Cast`, `Expr::Interval`, `Expr::Extract`, `Expr::Trim`, and the enums `CastType`, `IntervalUnit`, `TrimMode`.
- `crates/sql/src/parser.rs`, `crates/sql/src/display.rs`: grammar and round-trip printing.
- `crates/engine/src/functions/mod.rs`: the registry (`FnDef`, `lookup`, arity check, type aggregation).
- `crates/engine/src/functions/{control.rs, convert.rs, string.rs, numeric.rs, datetime.rs}`: implementations, one family per file.
- `crates/engine/src/coltype.rs`: the complete static typing pass.
- `crates/engine/src/eval.rs`: dispatch of the new nodes; the statement clock in `EvalCtx`.
- `crates/engine/src/vector/expr.rs`: `CExpr::Call` and the new nodes.
- `crates/engine/src/query/{bind.rs, explain.rs, subquery.rs}`: binding, EXPLAIN printing, and RAND making a subquery uncacheable.
- Tests: `crates/engine/tests/slt/{functions_control, cast, functions_string, functions_numeric, functions_date}.slt`; unit tests in each functions file; `crates/engine/src/vector_tests.rs`; `crates/server/tests/queries.rs`.

---

### Task 1: Grammar for CASE, CAST, CONVERT, INTERVAL, EXTRACT and the special forms

**Files:**
- Modify: `crates/sql/src/{ast.rs, parser.rs, display.rs}`; `crates/engine/src/eval.rs` (temporary refusal)
- Test: `crates/sql/src/parser.rs` tests

**Interfaces:**
- Produces (in `crates/sql/src/ast.rs`):
  - `Expr::Case { operand: Option<Box<Expr>>, whens: Vec<(Expr, Expr)>, else_: Option<Box<Expr>> }`.
  - `Expr::Cast { expr: Box<Expr>, target: CastType }` for both `CAST(e AS t)` and `CONVERT(e, t)`.
  - `pub enum CastType { Signed, Char(Option<u32>), Date, DateTime, Double }`, where `FLOAT` and `REAL` parse as `Double`, and `SIGNED INTEGER` as `Signed`.
  - `Expr::Interval { value: Box<Expr>, unit: IntervalUnit }`.
  - `pub enum IntervalUnit { Second, Minute, Hour, Day, Week, Month, Quarter, Year }`.
  - `Expr::Extract { unit: IntervalUnit, expr: Box<Expr> }`.
  - `Expr::Trim { mode: TrimMode, remove: Option<Box<Expr>>, expr: Box<Expr> }`, with `pub enum TrimMode { Both, Leading, Trailing }`.
- **Parsing rules:**
  - `SUBSTRING(s FROM p [FOR n])` parses to `Expr::Function { name: "SUBSTRING", args: [s, p, n?] }`.
  - `POSITION(x IN s)` parses to `Function { name: "POSITION", args: [x, s] }`.
  - `CURRENT_DATE`, `CURRENT_TIMESTAMP`, `LOCALTIME` and `LOCALTIMESTAMP` without parentheses parse to `Function { name, args: [] }`.
  - Plain `TRIM(s)` parses to `Expr::Trim { mode: Both, remove: None, expr: s }`.
- **Where `INTERVAL` may appear:**
  - as the right operand of binary `+`/`-`;
  - as the left operand of `+` (`INTERVAL 1 DAY + d`);
  - as a function argument.
  
  Anywhere else it is a parse error.
- **Unsupported forms** set `ParseError.unsupported`, which the engine reports as 1235:
  - an `INTERVAL`/`EXTRACT` unit of `MICROSECOND` or a compound unit (`DAY_HOUR`, …) → `INTERVAL unit {UNIT}`;
  - a cast target of `DECIMAL`, `UNSIGNED`, `TIME`, `BINARY`, `JSON` or `YEAR` → `CAST to {TYPE}`;
  - `CONVERT(e USING x)` → `CONVERT ... USING`.
- **Keywords:** `LEFT`, `RIGHT` and `MOD` stay callable as functions, and `CASE`/`END` must not break existing identifiers.
- **Temporary (until Task 3):** evaluating any of the new nodes gives 1305 `FUNCTION {CASE|CAST|INTERVAL|EXTRACT|TRIM} does not exist`.

- [ ] **Step 1: Tests in `parser.rs`:**
  - `case_searched_and_simple`;
  - `cast_targets` (each supported target, `CHAR(10)`, `SIGNED INTEGER`, `FLOAT` → `Double`);
  - `cast_unsupported_targets_are_1235_features`;
  - `convert_comma_form`;
  - `interval_in_additive_and_args`;
  - `interval_elsewhere_is_parse_error` (`SELECT INTERVAL 1 DAY`);
  - `interval_unsupported_unit`;
  - `extract_units`;
  - `trim_forms` (all three modes, with and without `remove`);
  - `substring_from_for`;
  - `position_in`;
  - `current_keywords_without_parens`;
  - `left_right_mod_still_functions`;
  - `display_round_trips_new_nodes`: parse → display → parse is equal for every new form.
- [ ] **Step 2: Run** `CARGO test -p rustql-sql`. Expected: the new tests fail.
- [ ] **Step 3: Implement** the nodes, the parser branches and Display; add the temporary 1305 arms in `eval.rs` and wherever the compiler requires exhaustive matches.
- [ ] **Step 4: Run** `CARGO test --workspace`; clippy; fmt.
- [ ] **Step 5: Commit** `feat(sql): CASE, CAST, CONVERT, INTERVAL, EXTRACT and special function syntax`

### Task 2: Complete plan-time typing

**Files:**
- Modify: `crates/engine/src/coltype.rs`; callers in `crates/engine/src/query/{plan.rs, bind.rs}` as needed
- Test: `crates/engine/src/coltype.rs` tests, `crates/server/tests/queries.rs`

**Interfaces:**
- Produces: `pub(crate) fn expr_type(e: &Expr, tables: &[BoundTable]) -> ColumnType` gives a type for every expression kind, by these rules:
  - integer `+ - * %` integer → `BigInt`;
  - `/`, or any `Double` operand → `Double`;
  - unary minus keeps the operand's type;
  - comparison and logic → `BigInt`, as today;
  - a scalar subquery → its select item's type;
  - an outer reference → its column's type;
  - `@@var` → the variable's known type (`Text` or `BigInt`);
  - a `NULL` literal → `ty: None`.
- Produces: `pub(crate) fn aggregate_types(tys: &[Option<DataType>]) -> Option<DataType>` (in `crates/engine/src/functions/mod.rs`, created here), by these rules:
  - `None` entries are skipped;
  - all integer → `BigInt`;
  - integer and `Double` → `Double`;
  - a single temporal type → that type;
  - `Date` with `DateTime` → `DateTime`;
  - any text, or temporal mixed with number → `Varchar(n)`, with `n` the largest known length, or `Text` if one is `Text`;
  - all `None` → `Varchar(0)`.
- Metadata for expressions without functions must not change. Where today's metadata came from values (`fill_from_rows`), the static type must equal what the values gave. Keep `fill_from_rows` only for the remaining `None` (all-NULL) case.

- [ ] **Step 1: Tests:**
  - `coltype.rs` units `arithmetic_types`, `unary_minus_type`, `scalar_subquery_type`, `sysvar_type`, `null_literal_has_no_type`;
  - `aggregate_types_rules`: each rule above, as a table of inputs and outputs;
  - a server test `expression_metadata_unchanged`: for `SELECT 1+1, 1/2, -a, (SELECT MAX(a) FROM t), @@wait_timeout FROM t`, the wire type bytes equal those of the pre-change build (record them in the RED run).
- [ ] **Step 2: Run, expect failure.** **Step 3: Implement.** **Step 4: Run** `CARGO test --workspace`, clippy, fmt.
- [ ] **Step 5: Commit** `feat(engine): plan-time types for every expression`

### Task 3: Function registry, control flow, and the vectorized call node

**Files:**
- Create: `crates/engine/src/functions/control.rs`
- Modify: `crates/engine/src/functions/mod.rs`, `crates/engine/src/eval.rs`, `crates/engine/src/vector/expr.rs`, `crates/engine/src/query/bind.rs`, `crates/engine/src/coltype.rs`, `crates/engine/src/query/explain.rs`
- Test: `crates/engine/tests/slt/functions_control.slt` (new), `crates/engine/src/vector_tests.rs`

**Interfaces:**
- Produces (in `functions/mod.rs`):
  - `pub(crate) struct FnDef { pub name: &'static str, pub aliases: &'static [&'static str], pub min_args: usize, pub max_args: Option<usize>, pub ret: fn(&[Option<DataType>]) -> Option<DataType>, pub call: fn(&[Value], &FnCtx) -> Result<Value> }`;
  - `pub(crate) struct FnCtx { pub now: i64, pub rand: Option<RefCell<Rand>> }`, where `now` is epoch seconds, UTC (filled in Task 7; a placeholder clock until then);
  - `pub(crate) fn lookup(name: &str) -> Option<&'static FnDef>`, case-insensitive over names and aliases;
  - `pub(crate) fn check_arity(def: &FnDef, written: &str, n: usize) -> Result<()>`, giving 1582.
- Binding resolves every `Expr::Function`, at plan time:
  - a session function keeps its rewrite;
  - otherwise it is looked up in the registry, with 1305 if it is unknown and 1582 if the argument count is wrong.
- Results are converted to `ret`'s type when the type is known.
- `eval_ctx` evaluates `Function`, `Case` and `Cast` (Cast lands in Task 4); `CASE`, `IF`, `IFNULL` and `COALESCE` evaluate lazily (only the branch taken).
- `CExpr::Call { def: &'static FnDef, args: Vec<CExpr>, ret: Option<DataType> }` and `CExpr::Case { … }` evaluate their arguments as columns and call `def.call` per row. A lazy function evaluates only the rows that need each branch, so a branch error appears only on rows the row engine would evaluate.
- EXPLAIN prints calls as `name(arg,arg)` in lowercase and `case when … then … else … end`, in the existing printer's style.
- The cost model gives a predicate containing a function the existing default selectivity, and never uses an index for it.
- ONLY_FULL_GROUP_BY: a select item that structurally equals a `GROUP BY` expression counts as grouped, and so does a function whose column arguments are all grouped. Task 7's `group_by_function` test pins this once date functions exist.
- This task's functions: `IF`, `IFNULL`, `NULLIF`, `COALESCE`, `ISNULL`, `CASE`. Their result type is `aggregate_types` over the result branches; `NULLIF` and `ISNULL` take the first argument's type and `BigInt` respectively.

- [ ] **Step 1: Tests in `functions_control.slt`:**
  - each function with NULL and non-NULL arguments;
  - `CASE` with no match and no `ELSE` → NULL;
  - simple `CASE` with a NULL operand (matches no `WHEN`);
  - `COALESCE` with one argument;
  - `SELECT FOO(1)` → `ERROR 1305: FUNCTION foo does not exist` (name as written, today's form);
  - `SELECT IFNULL(1)` → `ERROR 1582: Incorrect parameter count in the call to native function 'IFNULL'`;
  - laziness: `SELECT IF(1, 1, 1/0)` and `COALESCE(1, 9223372036854775807 + 1)` give 1, with no 1690;
  - functions in `WHERE`, `ORDER BY`, `GROUP BY` and `HAVING`, wrapping an aggregate (`IFNULL(SUM(a), 0)`) and inside one (`SUM(IF(a > 1, 1, 0))`).
- [ ] **Step 1b:** `mixed_branch_types_sort_as_text` (Review Focus 2): with t rows 1, 2, 3, 10, `SELECT DISTINCT IF(a > 1, a, 'x') FROM t ORDER BY 1` gives `10`, `2`, `3`, `x` (text order). Its column metadata is VARCHAR.
- [ ] **Step 1c:** `vector_tests.rs` `control_flow_parity`: 8 queries over a 3,000-row table give equal results with `rustql_vectorized` 1 and 0, and the vectorized run takes the batch path (assert `batch_paths > 0`).
- [ ] **Step 2: Run, expect failure. Step 3: Implement. Step 4: Run** `CARGO test --workspace`, clippy, fmt. The existing `explain.slt` output is unchanged.
- [ ] **Step 5: Commit** `feat(engine): function registry and control-flow functions`

### Task 4: CAST, CONVERT and relaxed date conversion

**Files:**
- Create: `crates/engine/src/functions/convert.rs`
- Modify: `crates/engine/src/eval.rs`, `crates/engine/src/vector/expr.rs`, `crates/engine/src/coltype.rs`
- Test: `crates/engine/tests/slt/cast.slt` (new)

**Interfaces:**
- Produces (in `convert.rs`):
  - `pub(crate) fn cast(v: &Value, target: &CastType) -> Result<Value>`;
  - `pub(crate) fn to_date_relaxed(v: &Value) -> Value` and `pub(crate) fn to_datetime_relaxed(v: &Value) -> Value`, giving NULL when the value can't be read. Later tasks' date functions convert arguments with these;
  - `pub(crate) fn to_text(v: &Value) -> Option<String>` and `pub(crate) fn to_f64(v: &Value) -> Option<f64>` / `to_i64(v: &Value) -> Result<Option<i64>>`. These apply the existing implicit rules: text gives its leading numeric prefix, else 0; a date given to a number is 1210.
- **Relaxed forms:**
  - `YYYY-MM-DD[ HH:MM:SS]` with any ASCII punctuation as the separator;
  - `YYYYMMDD` and `YYYYMMDDHHMMSS`;
  - a `T` between date and time;
  - out-of-range parts give NULL.
- **Cast rules:**
  - to `Signed` → `BigInt`. Text uses its leading integer prefix, a DOUBLE rounds half away from zero, a date gives `YYYYMMDD` and a datetime `YYYYMMDDHHMMSS`. Overflow is 1690;
  - to `Double` → `Double`, from the same sources;
  - to `Char(n)` → text, truncated to `n` characters;
  - to `Date`/`DateTime` → the relaxed parse, or NULL.
- **Types:** the result type is the target's: `Varchar(n)`, or `Text` for `CHAR` with no length.

- [ ] **Step 1: Tests in `cast.slt`:**
  - every target from every source type, including NULL;
  - `CAST('12abc' AS SIGNED)` = 12, `CAST('abc' AS SIGNED)` = 0, `CAST(2.5 AS SIGNED)` = 3, `CAST(-2.5 AS SIGNED)` = -3;
  - `CAST(DATE '2024-03-15' AS SIGNED)` = 20240315;
  - `CAST('2024/3/5' AS DATE)` = `2024-03-05`, `CAST('20240315' AS DATE)` = `2024-03-15`, `CAST('2024-02-30' AS DATE)` = NULL, `CAST('nope' AS DATETIME)` = NULL;
  - `CAST('abcdef' AS CHAR(3))` = `abc`, `CONVERT(12, CHAR)` = `12`;
  - `CAST(9.3e18 AS SIGNED)` → 1690;
  - `SELECT CAST(1 AS DECIMAL)` → `ERROR 1235: This version of RustQL doesn't yet support 'CAST to DECIMAL'`.
- [ ] **Step 1b:** unchanged strictness: `SELECT * FROM t WHERE d = '2024/03/15'` returns no rows, as today, and `INSERT INTO t (d) VALUES ('2024/03/15')` is still an error.
- [ ] **Step 2: Run, expect failure. Step 3: Implement. Step 4: Run** `CARGO test --workspace`, clippy, fmt.
- [ ] **Step 5: Commit** `feat(engine): CAST and CONVERT`

### Task 5: String functions

**Files:**
- Create: `crates/engine/src/functions/string.rs`
- Modify: `crates/engine/src/functions/mod.rs` (registration), `crates/engine/src/eval.rs` and `crates/engine/src/vector/expr.rs` (the `Trim` node)
- Test: `crates/engine/tests/slt/functions_string.slt` (new)

**Interfaces:**
- Consumes: Task 3's `FnDef`/`lookup`, Task 4's `to_text`/`to_i64`.
- **Functions:**
  - `CONCAT`, `CONCAT_WS` (NULL values after the separator are skipped; a NULL separator gives NULL);
  - `LENGTH`/`OCTET_LENGTH` (bytes), `CHAR_LENGTH`/`CHARACTER_LENGTH` (characters);
  - `UPPER`/`UCASE`, `LOWER`/`LCASE` (Unicode);
  - `SUBSTRING`/`SUBSTR`/`MID` (a 1-based position; negative counts from the end; position 0 gives an empty string);
  - `LEFT`, `RIGHT`, `TRIM`/`LTRIM`/`RTRIM`, `LPAD`, `RPAD` (a result shorter than the input truncates; an empty pad gives NULL when padding is needed);
  - `REPLACE`, `REVERSE`, `REPEAT`, `SPACE`;
  - `LOCATE(sub, s[, pos])`, `INSTR(s, sub)`, `POSITION` (0 when not found; byte-exact, case-sensitive match, consistent with today's comparisons);
  - `STRCMP` (-1, 0 or 1 in byte order), `ASCII` (first byte);
  - `FORMAT(x, d)` (`en_US`: comma thousands separator, `d` decimals rounded by the Global Constraints rule, `d` clamped to 0..=30).
- **Positions and lengths** count characters (Unicode scalar values), except `LENGTH` and `ASCII`.
- `pub(crate) const MAX_ALLOWED_PACKET: usize = 67_108_864`. A string result longer than this many bytes is NULL, and the length is computed before any allocation.
- **Types:** `LENGTH`, `CHAR_LENGTH`, `LOCATE`, `INSTR`, `POSITION`, `STRCMP` and `ASCII` → `BigInt`; every other function → `Varchar(n)` with a computed `n` where the arguments' lengths are known, else `Text`.

- [ ] **Step 1: Tests in `functions_string.slt`:**
  - each function with typical, empty-string and NULL arguments;
  - `SUBSTRING('Quadratically', 5)` = `ratically`, `SUBSTRING('Sakila', -3)` = `ila`, `SUBSTRING('Sakila', 0)` = `(empty)`, `SUBSTRING('Quadratically' FROM 5 FOR 6)` = `ratica`;
  - `LPAD('hi', 4, '??')` = `??hi`, `LPAD('hi', 1, '??')` = `h`;
  - `CONCAT_WS(',', 'a', NULL, 'b')` = `a,b`, `CONCAT('a', NULL)` = NULL;
  - `TRIM(LEADING 'x' FROM 'xxbarxx')` = `barxx`;
  - `LOCATE('bar', 'foobarbar', 5)` = 7;
  - `FORMAT(12332.123456, 4)` = `12,332.1235`, `FORMAT(12332.2, 0)` = `12,332`, `FORMAT(2.675, 2)` = `2.68`;
  - `STRCMP('text', 'text2')` = -1.
- [ ] **Step 1b:** `string_functions_count_characters` (Review Focus 3): `LENGTH('é')` = 2, `CHAR_LENGTH('é')` = 1, `SUBSTRING('héllo', 2, 3)` = `éll`, `LEFT('日本語', 2)` = `日本`, `RIGHT('日本語', 1)` = `語`, `REVERSE('añb')` = `bña`, `LPAD('é', 3, 'ñ')` = `ññé`, `LOCATE('l', 'héllo')` = 3, `UPPER('é')` = `É`.
- [ ] **Step 1c:** `oversized_string_results_are_null` (Review Focus 4): `REPEAT('a', 1000000000000)`, `SPACE(1000000000000)`, `LPAD('a', 1000000000000, 'b')` and `RPAD('a', 1000000000000, 'b')` are each NULL, and the test finishes in well under a second.
- [ ] **Step 1d:** parity: the slt queries above as a `vector_tests.rs` case `string_parity` over a 3,000-row table (both engines equal; batch path taken).
- [ ] **Step 2: Run, expect failure. Step 3: Implement. Step 4: Run** `CARGO test --workspace`, clippy, fmt.
- [ ] **Step 5: Commit** `feat(engine): string functions`

### Task 6: Numeric functions

**Files:**
- Create: `crates/engine/src/functions/numeric.rs`
- Modify: `crates/engine/src/functions/mod.rs`, `crates/engine/src/query/subquery.rs` (RAND makes a subquery uncacheable)
- Test: `crates/engine/tests/slt/functions_numeric.slt` (new); unit tests in `numeric.rs`

**Interfaces:**
- Consumes: Task 3 registry, Task 4 `to_f64`/`to_i64`.
- **Functions:**
  - `ABS`, `SIGN`;
  - `ROUND(x[, d])`, `TRUNCATE(x, d)`: negative `d` rounds or truncates to the left of the point; rounding follows the Global Constraints rule;
  - `FLOOR`, `CEIL`/`CEILING`;
  - `MOD` (`MOD(x, 0)` is NULL);
  - `POW`/`POWER`, `SQRT`, `EXP`, `LN`, `LOG(x)`/`LOG(b, x)`, `LOG2`, `LOG10`: an argument outside the function's domain (`LN(0)`, `LN(-1)`, `SQRT(-1)`, `LOG(1, x)`) gives NULL, and a non-finite result is 1690;
  - `PI` (prints `3.141593`);
  - `RAND([seed])`;
  - `GREATEST`, `LEAST`: NULL if any argument is NULL, compared in the aggregated type.
- `pub(crate) fn round_half_away(x: f64, digits: i32) -> f64` rounds on the shortest decimal representation of `x` (Rust's `{}` formatting of `f64`).
- `RAND`:
  - `pub(crate) struct Rand` is a small std-only PRNG, xorshift64* or similar, keyed by the seed;
  - `RAND()` is seeded once per statement from the clock and a counter; `RAND(n)` with a constant seed gives the same sequence each time the statement runs;
  - it is never constant-folded;
  - a subquery whose expressions contain `RAND` is marked correlated-uncacheable: it re-runs every time it is evaluated (no `kept`, no cache).
- **Types:**
  - `ABS`, `SIGN`, `FLOOR`, `CEIL`, `ROUND`/`TRUNCATE` with integer `x`, `MOD` of integers → `BigInt`;
  - `FLOOR`/`CEIL` of a DOUBLE → `BigInt` when the value fits, else 1690;
  - every other function → `Double`.

- [ ] **Step 1: Tests in `functions_numeric.slt`:**
  - `ROUND(2.5)` = 3, `ROUND(-2.5)` = -3, `ROUND(2.675, 2)` = 2.68, `ROUND(1234.5678, -2)` = 1200, `TRUNCATE(1.999, 1)` = 1.9, `TRUNCATE(-1.999, 1)` = -1.9, `TRUNCATE(122, -2)` = 100;
  - `FLOOR(-1.5)` = -2, `CEIL(1.2)` = 2, `MOD(10, 3)` = 1, `MOD(10, 0)` = NULL, `MOD(-10, 3)` = -1;
  - `POW(2, 10)` = 1024, `SQRT(-1)` = NULL, `LN(0)` = NULL, `LOG(2, 8)` = 3, `LOG10(100)` = 2;
  - `GREATEST(1, 2.5, 'x')` = `2.5` (text type), `LEAST(1, NULL)` = NULL;
  - `ABS(-9223372036854775808)` → 1690, `POW(10, 400)` → 1690;
  - `PI()` = 3.141593;
  - `ABS(DATE '2024-01-01')` → 1210 (unchanged rule).
- [ ] **Step 1b:** RAND tests:
  - `rand_differs_per_row`: `SELECT COUNT(DISTINCT RAND()) FROM t` with 100 rows is > 90;
  - `rand_seed_repeatable`: two runs of `SELECT RAND(7) FROM t LIMIT 3` are equal;
  - `rand_subquery_not_cached`: `SELECT COUNT(DISTINCT (SELECT RAND())) FROM t` over 100 rows is > 90.
- [ ] **Step 1c:** `numeric_parity` in `vector_tests.rs`: both engines equal; batch path taken. RAND is excluded from the parity set.
- [ ] **Step 2: Run, expect failure. Step 3: Implement. Step 4: Run** `CARGO test --workspace`, clippy, fmt.
- [ ] **Step 5: Commit** `feat(engine): numeric functions`

### Task 7: Date and time functions, the statement clock, INTERVAL and EXTRACT

**Files:**
- Create: `crates/engine/src/functions/datetime.rs`
- Modify: `crates/engine/src/functions/mod.rs`, `crates/engine/src/eval.rs` (`Interval`/`Extract` nodes; `FnCtx.now` filled once per statement), `crates/engine/src/vector/expr.rs`, `crates/engine/src/query/mod.rs` or `session.rs` (where the statement starts)
- Test: `crates/engine/tests/slt/functions_date.slt` (new)

**Interfaces:**
- Consumes: Task 4 `to_date_relaxed`/`to_datetime_relaxed`, Task 3 `FnCtx`.
- **Statement clock:**
  - `FnCtx.now` is read once per statement (`SystemTime::now()`, UTC epoch seconds) before planning;
  - one instant is shared by subqueries, derived tables, both engines and every row;
  - statements in an explicit transaction each read their own instant.
- **Functions:**
  - `NOW`/`CURRENT_TIMESTAMP`/`LOCALTIME`/`LOCALTIMESTAMP` and `UTC_TIMESTAMP` → `DateTime`; `CURDATE`/`CURRENT_DATE` and `UTC_DATE` → `Date`;
  - `DATE`, `YEAR`, `MONTH`, `DAY`/`DAYOFMONTH`, `HOUR`, `MINUTE`, `SECOND`;
  - `DAYOFWEEK` (1 = Sunday), `WEEKDAY` (0 = Monday), `DAYOFYEAR`;
  - `DAYNAME`, `MONTHNAME` (English);
  - `LAST_DAY`;
  - `DATE_ADD`/`ADDDATE`, `DATE_SUB`/`SUBDATE` (an `INTERVAL` argument, or a bare number of days for `ADDDATE`/`SUBDATE`);
  - `d + INTERVAL n unit`, `INTERVAL n unit + d`, `d - INTERVAL n unit`;
  - `DATEDIFF(a, b)` (days, the date parts only);
  - `TIMESTAMPDIFF(unit, a, b)` (whole units, truncated toward zero);
  - `DATE_FORMAT(d, fmt)`;
  - `STR_TO_DATE(s, fmt)` → `DateTime` when the format has time parts, else `Date`; NULL when the string doesn't match;
  - `UNIX_TIMESTAMP()` and `UNIX_TIMESTAMP(d)` → `BigInt`;
  - `FROM_UNIXTIME(n[, fmt])`;
  - `EXTRACT(unit FROM d)` → `BigInt`.
- **Interval arithmetic:**
  - `MONTH`/`QUARTER`/`YEAR` clamp the day to the target month's last day (`2024-01-31 + INTERVAL 1 MONTH` = `2024-02-29`);
  - adding a time unit to a `Date` gives a `DateTime`, and a day-or-larger unit keeps `Date`;
  - a result outside year 1000..=9999 is NULL.
- **Format specifiers:** `%Y %y %m %c %d %e %H %k %h %I %l %i %s %S %p %W %a %M %b %j %w %T %r %f %%`. Any other `%x` prints `x`, and `%f` prints `000000`.
- **Arguments:** text arguments go through the relaxed parse; a non-date argument that doesn't parse gives NULL.

- [ ] **Step 1: Tests in `functions_date.slt`:**
  - `DATE_ADD('2024-01-31', INTERVAL 1 MONTH)` = `2024-02-29`;
  - `DATE '2024-03-15' + INTERVAL 1 DAY` = `2024-03-16`;
  - `DATE '2024-03-15' - INTERVAL 1 HOUR` = `2024-03-14 23:00:00`;
  - `INTERVAL 2 WEEK + DATE '2024-01-01'` = `2024-01-15`;
  - `DATEDIFF('2024-03-15 23:00:00', '2024-03-14')` = 1;
  - `TIMESTAMPDIFF(MONTH, '2024-01-31', '2024-02-29')` = 0, `TIMESTAMPDIFF(MONTH, '2024-01-15', '2024-03-15')` = 2;
  - `DATE_FORMAT('2024-03-05 14:07:09', '%W %M %e %Y %H:%i:%s %p %j')` = `Tuesday March 5 2024 14:07:09 PM 065`;
  - `STR_TO_DATE('05/03/2024', '%d/%m/%Y')` = `2024-03-05`, `STR_TO_DATE('nope', '%Y')` = NULL;
  - `UNIX_TIMESTAMP('1970-01-02 00:00:00')` = 86400, `FROM_UNIXTIME(86400)` = `1970-01-02 00:00:00`;
  - `EXTRACT(QUARTER FROM '2024-05-01')` = 2;
  - `DAYOFWEEK('2024-03-17')` = 1, `WEEKDAY('2024-03-17')` = 6;
  - `LAST_DAY('2024-02-10')` = `2024-02-29`;
  - `YEAR('nope')` = NULL;
  - `DATE '9999-12-31' + INTERVAL 1 DAY` = NULL;
  - `DATE '2024-01-01' + 1` → 1210 (unchanged).
- [ ] **Step 1b:** `now_is_one_instant_per_statement` (Review Focus 5): on a 5,000-row table `big`, `SELECT COUNT(DISTINCT NOW()), MIN(NOW() = (SELECT NOW())) FROM big` gives `1|1` with `rustql_vectorized` both 1 and 0. Also `SELECT NOW() = UTC_TIMESTAMP()` gives 1.
- [ ] **Step 1c:** `group_by_function` (Review Focus 1): `SELECT YEAR(d), COUNT(*) FROM t GROUP BY YEAR(d)` and `… GROUP BY 1` give per-year counts, and `SELECT YEAR(d), MONTH(e) FROM t GROUP BY YEAR(d)` → 1055.
- [ ] **Step 1d:** `date_parity` in `vector_tests.rs`: both engines equal; batch path taken.
- [ ] **Step 2: Run, expect failure. Step 3: Implement. Step 4: Run** `CARGO test --workspace`, clippy, fmt.
- [ ] **Step 5: Commit** `feat(engine): date and time functions`

### Task 8: Server metadata, EXPLAIN goldens, README

**Files:**
- Modify: `crates/server/tests/queries.rs`, `crates/engine/tests/slt/explain.slt`, `README.md`
- Test: as listed

- [ ] **Step 1: Tests:**
  - server test `function_column_metadata`: over the wire, the type bytes are BIGINT (0x08) for `LENGTH(s)` and `COALESCE(1, 2)`; DOUBLE (0x05) for `ROUND(1.5, 1)` and `SQRT(2)`; VARCHAR (0xFD) or TEXT (0xFC), following the existing text rule, for `CONCAT(s, 'x')` and `IF(1, 'a', 2)`; DATE (0x0A) for `CURDATE()`; DATETIME (0x0C) for `NOW()`. Each value arrives as text as today;
  - `explain.slt` goldens: a `Filter` with `coalesce(...)`, a `CASE` in the select list, and `DATE_ADD` with `INTERVAL` print in the existing style.
- [ ] **Step 2: Run, expect failure** (goldens new). **Step 3: Fix any gap.**
- [ ] **Step 4: README:** in the SQL support section, list the function families and their functions. State the known differences:
  - no DECIMAL, so rounding is decimal-style on DOUBLE;
  - dates in arithmetic are 1210 (use `INTERVAL`);
  - relaxed date parsing applies only inside functions and `CAST`;
  - times are UTC;
  - comparisons are byte order, with no collations;
  - there are no warnings;
  - results longer than 64 MiB are NULL.
  
  Remove "functions other than the five aggregates" from the not-supported list, and list the out-of-scope functions.
- [ ] **Step 5: Run** `CARGO test --workspace`, clippy, fmt. **Commit** `test(server): function metadata; docs: built-in functions`
