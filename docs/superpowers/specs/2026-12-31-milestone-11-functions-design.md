# Milestone 11: built-in functions

## Intent

RustQL has no built-in functions apart from the five aggregates and six
session functions (`DATABASE()`, `VERSION()`, `USER()`, `CURRENT_USER()`,
`CONNECTION_ID()`, `LAST_INSERT_ID()`). Every other call is ERROR 1305
`FUNCTION x does not exist`, and `CASE` and `CAST` do not even parse. So
`COALESCE(a, 0)`, `CONCAT(first, ' ', last)`, `NOW()`, `DATE_FORMAT(d, …)`
and `CASE WHEN … END`, which ordinary PHP scripts, the `mysql` client and
RustQL Admin users reach for first, all fail.

This milestone adds MySQL 8's core scalar functions, about 60, behaving like
MySQL wherever RustQL has the types to do so.

Why: practical compatibility. RustQL is a learning and portfolio DBMS
modelled on MySQL/InnoDB; this is the gap a user hits in their first few
queries. The aim is the functions real applications call, with MySQL's
NULL and conversion rules, not completeness.

## Goals

- The function set below, callable anywhere an expression is allowed:
  select list, `WHERE`, `ON`, `GROUP BY`, `HAVING`, `ORDER BY`, `UPDATE …
  SET`, `INSERT … VALUES`, `INSERT … SELECT`, subqueries, derived tables.
- New grammar: `CASE` (simple and searched), `CAST(e AS type)`,
  `CONVERT(e, type)`, `INTERVAL n unit` (in `DATE_ADD`/`DATE_SUB` and as
  `d + INTERVAL n unit` / `d - INTERVAL n unit`), `EXTRACT(unit FROM d)`,
  `TRIM([BOTH|LEADING|TRAILING] [r] FROM s)`, `SUBSTRING(s FROM p [FOR n])`,
  `POSITION(x IN s)`, and the parenthesis-free keywords `CURRENT_DATE`,
  `CURRENT_TIMESTAMP`, `LOCALTIME`, `LOCALTIMESTAMP`.
- MySQL 8 semantics: NULL handling, implicit conversions, result types and
  column metadata over the wire, error codes.
- Row and vectorized execution give identical results.

## Non-goals

- Functions that need a type RustQL lacks: anything producing or taking
  DECIMAL, TIME, unsigned integers, YEAR, BLOB/BINARY, JSON or spatial
  values (`TIMEDIFF`, `SEC_TO_TIME`, `CAST(x AS DECIMAL)`,
  `CAST(x AS UNSIGNED)`, `CAST(x AS TIME)`, JSON functions, …).
- Regular expressions (`REGEXP`, `RLIKE`, `REGEXP_*`), `GROUP_CONCAT` and
  other new aggregates, window functions, hashing and encryption (`MD5`,
  `SHA2`, `AES_*`), `UUID()`, full-text, `SOUNDEX`, locale-specific
  formatting beyond `en_US`.
- **Column defaults that are expressions** (`DEFAULT CURRENT_TIMESTAMP`,
  `ON UPDATE CURRENT_TIMESTAMP`, `DEFAULT (expr)`). Defaults are stored as
  constant values in the data file; storing expressions changes the file
  format. Left for a later milestone (with `ALTER TABLE`).
- Warnings and `SHOW WARNINGS`. RustQL has no warning mechanism; MySQL's
  non-strict conversions that warn (bad dates, text that isn't a number)
  give their value with no warning here. `@@sql_mode` stays `''`.
- Collations. Text compares byte by byte, as today (`'a' = 'A'` is false;
  MySQL's default collation says true). `UPPER`/`LOWER` work on Unicode
  characters; comparisons don't change.
- Time zones. `@@time_zone` is `SYSTEM` and `@@system_time_zone` is `UTC`,
  as today: every "current time" function is UTC.
- Functional indexes and index use through a function (`WHERE YEAR(d) =
  2024` scans, as in MySQL without a functional index).
- User-defined and stored functions; `SET` values with functions keep
  today's rules (only literals and session functions; a subquery is 1235).

## The function set

Aliases share one implementation and count once.

**Control flow (6):** `CASE`, `IF(c, a, b)`, `IFNULL(a, b)`, `NULLIF(a, b)`,
`COALESCE(a, …)`, `ISNULL(a)`.

**Conversion (2):** `CAST(e AS type)`, `CONVERT(e, type)` with `type` one
of `SIGNED [INTEGER]`, `CHAR[(n)]`, `DATE`, `DATETIME`, `DOUBLE` (also
`FLOAT`, `REAL`). `DECIMAL`, `UNSIGNED`, `TIME`, `BINARY`, `JSON`, `YEAR`
targets are ERROR 1235 `This version of RustQL doesn't yet support 'CAST to
{type}'`. `CONVERT(e USING charset)` is out of scope (1235).

**String (22):** `CONCAT`, `CONCAT_WS`, `LENGTH` (bytes; `OCTET_LENGTH`),
`CHAR_LENGTH` (`CHARACTER_LENGTH`), `UPPER` (`UCASE`), `LOWER` (`LCASE`),
`SUBSTRING` (`SUBSTR`, `MID`), `LEFT`, `RIGHT`, `TRIM`, `LTRIM`, `RTRIM`,
`LPAD`, `RPAD`, `REPLACE`, `REVERSE`, `REPEAT`, `SPACE`, `LOCATE`,
`INSTR`, `POSITION`, `STRCMP`, `ASCII`, `FORMAT(x, d)` (`en_US` only).

**Numeric (18):** `ABS`, `SIGN`, `ROUND(x[, d])`, `TRUNCATE(x, d)`,
`FLOOR`, `CEIL` (`CEILING`), `MOD` (and the existing `%`), `POW`
(`POWER`), `SQRT`, `EXP`, `LN`, `LOG(x)` / `LOG(b, x)`, `LOG2`, `LOG10`,
`PI`, `RAND([seed])`, `GREATEST`, `LEAST`.

**Date and time (about 25):** `NOW` (`CURRENT_TIMESTAMP`, `LOCALTIME`,
`LOCALTIMESTAMP`), `CURDATE` (`CURRENT_DATE`), `UTC_TIMESTAMP`, `UTC_DATE`,
`DATE`, `YEAR`, `MONTH`, `DAY` (`DAYOFMONTH`), `HOUR`, `MINUTE`, `SECOND`,
`DAYOFWEEK`, `DAYOFYEAR`, `WEEKDAY`, `DAYNAME`, `MONTHNAME`, `LAST_DAY`,
`DATE_ADD` (`ADDDATE`), `DATE_SUB` (`SUBDATE`), `DATEDIFF`,
`TIMESTAMPDIFF(unit, a, b)`, `DATE_FORMAT`, `STR_TO_DATE`,
`UNIX_TIMESTAMP([d])`, `FROM_UNIXTIME(n[, fmt])`, `EXTRACT`.

Interval and extract units: `SECOND`, `MINUTE`, `HOUR`, `DAY`, `WEEK`,
`MONTH`, `QUARTER`, `YEAR` (no `MICROSECOND` and no compound units such as
`DAY_HOUR`: those are 1235). `DATE_FORMAT` and `STR_TO_DATE` specifiers:
`%Y %y %m %c %d %e %H %k %h %I %l %i %s %S %p %W %a %M %b %j %w %T %r %f
%%`; any other `%x` prints `x`, as MySQL does (`%f` prints `000000`: there
are no fractional seconds).

## Semantics

- **NULL:** a NULL argument gives NULL unless the function says otherwise
  (`IFNULL`, `COALESCE`, `ISNULL`, `CONCAT_WS` skipping NULL values after
  the separator, `IF`/`CASE` conditions, `NULLIF`).
- **Implicit conversion** follows the existing rules, extended:
  - text to number: the leading numeric prefix, else 0 (as arithmetic does
    today);
  - number to text: the existing display form (integers as digits; DOUBLE
    as today's display, a known difference from MySQL for very large and
    very small values);
  - text to date/datetime **inside a function argument or a `CAST`**:
    `YYYY-MM-DD[ HH:MM:SS]` and MySQL's relaxed forms (any punctuation as
    separator, `YYYYMMDD[HHMMSS]`); anything else is NULL; out-of-range
    parts (month 13, February 30) are NULL. *(My call.)* The existing
    strict parser stays as it is for comparisons (`d = '…'`), INSERT/UPDATE
    type checks and index keys, so index scans and table scans keep agreeing
    and existing error behaviour (`INSERT` of a bad date is an error) does
    not change;
  - date to datetime: midnight; datetime to date: the date part;
  - date or datetime to number: `YYYYMMDD` / `YYYYMMDDHHMMSS`, **only through
    an explicit `CAST(d AS SIGNED|DOUBLE)`**. *(My call.)* Dates in
    arithmetic stay ERROR 1210 as today, and so do numeric functions given a
    date (`ROUND(d)`, `ABS(d)`, `MOD(d, 2)`) and `SUM`/`AVG` of dates: one
    rule for every numeric context, no existing test changes. Date
    arithmetic is done with `INTERVAL` (`d + INTERVAL 1 DAY`, a separate
    grammar node) and the date functions. MySQL's `d + 1` → `20240316` is a
    known difference.
- **Errors keep today's rules:** integer overflow is 1690 (`ABS(-9223372036854775808)`,
  `POW` beyond DOUBLE); division-like functions give NULL on zero (`MOD(x, 0)`,
  `LOG(0)`, `LN(-1)`, `SQRT(-1)`), as MySQL does.
- **Statement-constant functions:** `NOW()` and its aliases, `CURDATE()`,
  `UTC_*`, and `UNIX_TIMESTAMP()` with no argument read the clock once per
  statement; every call in the statement (subqueries, every row, both
  engines) sees the same instant. In an explicit transaction each
  statement reads its own instant, as MySQL does.
- **`RAND()`** is the one non-deterministic function: evaluated per row,
  never folded into a constant. `RAND(n)` with a constant seed gives a
  repeatable sequence within the statement. A subquery whose expressions
  contain `RAND()` is never kept or cached (it re-runs each time it is
  evaluated).
- **Result types** are decided at plan time from the argument types, as
  MySQL does, and reported in column metadata. Every value a function
  returns is converted to that type. For `CASE`, `IF`, `IFNULL`,
  `COALESCE`, `GREATEST`, `LEAST` the type aggregates the branch types:
  all integer → BIGINT; integer and DOUBLE → DOUBLE; same temporal type →
  that type; DATE with DATETIME → DATETIME; anything with text, or temporal
  with number → VARCHAR. This keeps sorting, grouping, `DISTINCT`, hash
  joins and comparisons on one type per column (the open Milestone 3a
  question about a total sort order once `CASE`/`IF` exist).
- **Static types for every expression** *(my call)*. Today only columns,
  comparisons, some aggregates and literals get a type at plan time;
  arithmetic, unary minus, scalar subqueries, outer references and system
  variables are typed later from the first non-NULL value. This milestone
  adds a complete plan-time typing pass so function type rules always have
  argument types: arithmetic follows the existing operator rules (integer
  op integer → BIGINT, `/` or any DOUBLE → DOUBLE), a scalar subquery takes
  its select item's type, an outer reference its column's type, a system
  variable its known type. A NULL literal takes no part in type aggregation
  (`COALESCE(NULL, 1)` is BIGINT); an expression of only NULLs is VARCHAR.
  Column metadata for expressions without functions must not change.
- **Decimal literals and rounding** *(my call)*. RustQL has no DECIMAL, so
  `2.5` is a DOUBLE literal, where MySQL treats it as DECIMAL. `ROUND`,
  `TRUNCATE` and `FORMAT` follow MySQL's exact-value (DECIMAL) behaviour,
  which is what MySQL users see for literals and decimal columns: round half
  away from zero, on the shortest decimal representation of the value, so
  `ROUND(2.5)` = 3, `ROUND(-2.5)` = -3 and `ROUND(2.675, 2)` = 2.68. The
  result type is DOUBLE (BIGINT for `ROUND(int)` / `ROUND(x)` with no
  digits on an integer argument), not DECIMAL. Expected test values come
  from MySQL's DECIMAL results for these three functions.
- `GREATEST`/`LEAST` compare in the aggregated type and give NULL if any
  argument is NULL.
- **Errors:**
  - unknown function: 1305, as today;
  - wrong number of arguments to a known function: 1582 `Incorrect
    parameter count in the call to native function '{NAME}'`;
  - a function whose required type RustQL lacks, or an unsupported unit or
    cast target: 1235 with the existing `unsupported(feature)` text;
  - malformed special syntax (`CAST(x AS)`, `INTERVAL` without a unit):
    1064.
- **Aggregates and grouping:** functions may wrap aggregates
  (`ROUND(AVG(x), 2)`) and appear inside them (`SUM(IF(ok, 1, 0))`).
  ONLY_FULL_GROUP_BY treats a function of grouped columns as grouped, and a
  `GROUP BY` expression may be repeated in the select list.

## Approaches considered

1. **One function table shared by both engines (chosen).** Each function
   has one entry: name and aliases, argument count, a type rule (argument
   types → result type, at plan time) and one implementation over single
   values. The row engine calls it; the vectorized engine evaluates a
   function node by looping that implementation over the batch. Both
   engines agree by construction and queries with functions stay
   vectorized; the batch engine pays a per-value call for functions.
2. **Separate column-at-a-time versions per function.** Fastest, but about
   60 implementations twice, each pair needing parity tests. No one has
   asked for the speed.
3. **Functions force the row engine**, as subqueries do. Least code, but
   common queries (`COALESCE`, `DATE_FORMAT`) would lose vectorized
   execution.

The user chose approach 1.

## Design

- **Function table** (new `crates/engine/src/functions/` module, split by
  family): the registry is a lookup from upper-cased name to an entry; the
  binder resolves `Expr::Function` against it, checks the argument count
  (1582) and computes the result type. Session functions keep their
  current path (rewritten to literals before planning).
- **Grammar** (sql crate): new expression nodes for `CASE`, `CAST`/
  `CONVERT`, `INTERVAL`, `EXTRACT`, and the special forms of `TRIM`,
  `SUBSTRING`, `POSITION`; `CURRENT_DATE` and friends without parentheses
  parse as calls. Display round-trips, as for every node today.
- **Evaluation:** `eval_ctx` dispatches function nodes to the table; the
  statement clock is carried in the existing evaluation context (or
  rewritten to a literal before planning, like session functions — the
  builder's choice, as long as one instant per statement holds).
- **Vectorized:** compiled expressions gain a function node that evaluates
  its arguments as columns, then calls the shared implementation per row.
  `batchable` needs no new refusal.
- **Column metadata** (`coltype.rs`): each function's result type maps to
  the wire types the existing rules use (BIGINT, DOUBLE, VARCHAR with a
  length when known, DATE, DATETIME).
- **EXPLAIN** prints calls in lowercase with their arguments, like
  existing expressions (`Filter: (coalesce(t.a,0) > 1)`); the builder picks
  the exact spelling consistent with today's printer.
- **Cost:** a predicate containing a function uses the existing default
  selectivity for expressions the estimator cannot analyse.

## Testing

- An slt file per family (`functions_control.slt`, `functions_string.slt`,
  `functions_numeric.slt`, `functions_date.slt`, `cast.slt`) with MySQL
  8's results written from the MySQL reference behaviour, including NULL
  arguments, empty strings, negative and out-of-range positions, and
  invalid dates.
- Parity: the same queries with `rustql_vectorized` on and off.
- Wire metadata for a few functions per family through the server.
- Statement-constant time: `SELECT NOW() = (SELECT NOW()) FROM big` is
  true on every row; `RAND()` gives differing values across rows.

## Left to the builder

- Module layout inside `functions/`, the entry shape, and whether the
  statement clock travels in the evaluation context or as a rewritten
  literal.
- VARCHAR length in metadata where MySQL computes one (e.g. `CONCAT` of
  known lengths) versus a generic length; must stay within existing wire
  rules.
- The exact EXPLAIN spelling of the new nodes, within the existing style.

## Errors summary

- 1305 `FUNCTION {name} does not exist` (unchanged).
- 1582 `Incorrect parameter count in the call to native function '{NAME}'`.
- 1235 `This version of RustQL doesn't yet support '{feature}'`, features
  including `CAST to {TYPE}`, `INTERVAL unit {UNIT}`, `CONVERT ... USING`.
- 1690 for integer or DOUBLE overflow, as today.
- 1064 for malformed special syntax.
