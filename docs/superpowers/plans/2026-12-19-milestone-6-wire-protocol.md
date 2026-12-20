# Milestone 6: MySQL Wire Protocol Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** `rustql --serve DB_FILE` speaks the MySQL client/server protocol, so the mysql 8.0.30
CLI and PHP mysqli / PDO (emulated prepares) can connect, query and use transactions.

**Architecture:**
- The parser and engine learn the SQL clients send on their own (`@@variables`,
  `SET NAMES`, `SET <var> = ...`, `USE`, `SHOW DATABASES`, `DATABASE()`, `VERSION()`,
  `CONNECTION_ID()`, `LAST_INSERT_ID()`), so the REPL gets them too.
- A new `Session::execute_batch` parses and runs one statement at a time (MySQL's batch
  semantics) and returns each statement's result with column types and last insert id.
  `execute` keeps today's contract.
- A new std-only crate `crates/server` does packets, the handshake, `mysql_native_password`
  (hand-written SHA-1) and commands, one thread per connection inside `thread::scope`.

**Tech Stack:** Rust 2024 workspace, std only.

**Spec:** `docs/superpowers/specs/2026-12-19-milestone-6-wire-protocol-design.md`. Read it
whole, including the paragraphs marked "my call".

**Deliberate refinement of the spec:** the spec puts column types in
`QueryResult::Rows` and `last_insert_id` in `QueryResult::Affected`. 53 existing
construction/match sites (mostly tests) would churn. Instead they travel in a new
`StatementResult` returned only by `execute_batch`; `QueryResult` is unchanged. Same
information, same consumers.

## Global Constraints

- Zero external crates, dev-dependencies included. No build scripts or proc macros.
- Every commit passes `cargo check --workspace --all-targets`,
  `cargo clippy --workspace --all-targets -- -D warnings` and `cargo fmt --check`.
- Tests run in WSL (Windows Smart App Control blocks cargo-built exes):
  `wsl.exe -e bash -lc 'export PATH=$HOME/.cargo/bin:$PATH; cd /mnt/c/laragon/www/RustQL && cargo test --target-dir /tmp/rustql-target <ARGS>'`.
  Below, "Run: `cargo test X`" means that command with `<ARGS>` = `X`. Never claim an unrun
  test passed.
- Don't touch the untracked `demo.db`, `demo.db.wal` and `test.sql` in the repo root.
- Existing tests keep passing unchanged (`execute`'s contract does not change).
- Server version string `8.0.30-RustQL`; `@@version_comment` is `RustQL`.
- Charset utf8mb4_general_ci, id 45. Auth plugin `mysql_native_password`. One user, `root`.
- Default port 3307, bind 127.0.0.1, `wait_timeout` 28800 s.
- Database name = file stem (`Shared::name`, already exists; `rustql` for `open_on`).

## Review Focus

1. **Query bytes that are not UTF-8** (a PHP client on latin1): the server answers ERR
   1300 `Invalid utf8mb4 character string: '...'` and the connection stays usable. Test in
   Task 6.
2. **Empty query** (`""`, `";"`, only a comment): ERR 1065 `Query was empty`, as MySQL; the
   connection stays usable. Test in Task 3 (engine) and Task 6 (wire).
3. **Two statements from a client without CLIENT_MULTI_STATEMENTS**: ERR 1064 for the
   whole query, nothing runs (MySQL parity, and protects PHP apps from injection-stacked
   queries). Test in Task 6.
4. **A panic inside a statement** must not kill the server or other connections: the
   connection thread catches it (`catch_unwind`), sends ERR 1105 `Unknown error`, and
   closes that connection. Pin with a unit test of the connection's guard function in
   Task 6 using an injected panicking closure.
5. **Mixed case and scopes in system variables** (`SELECT @@Version_Comment`,
   `@@SESSION.autocommit`, `@@global.max_allowed_packet`): resolve case-insensitively,
   header is the text as written. Test in Task 2.

---

### Task 1: Parser — system variables, SET forms, USE, SHOW DATABASES, one-statement parsing

**Files:**
- Modify: `crates/sql/src/lexer.rs`, `crates/sql/src/parser.rs`, `crates/sql/src/ast.rs`,
  `crates/sql/src/display.rs` (if it prints statements/exprs), `crates/sql/src/lib.rs`
- Test: inline `#[cfg(test)]` modules in those files (follow existing style)

**Interfaces:**
- Produces (in `rustql_sql`):
  - `Tok::SysVar(String)`: lexes `@@name` and `@@scope.name`, text after `@@` kept as
    written (e.g. `"SESSION.autocommit"`). Backticked names after `@@` not required.
  - `pub enum VarScope { Session, Global }` (`LOCAL` and no scope → `Session`).
  - `Expr::SysVar { scope: VarScope, name: String }` (`name` lowercased).
  - `Statement::SetVariables(Vec<SetAssignment>)` with
    `pub struct SetAssignment { pub scope: VarScope, pub name: String /*lowercased*/, pub value: Expr }`.
    Parses `SET [SESSION|GLOBAL|LOCAL] name = expr [, ...]`, `SET @@[scope.]name = expr`,
    `:=` too. `ON`/`OFF` bare words are accepted as value and become `Literal::Str("ON")`.
  - The existing `SET autocommit = ...` and `SET [SESSION] TRANSACTION ISOLATION LEVEL`
    keep producing `SetAutocommit` / `SetIsolation` when they are the only assignment
    (all existing parser tests unchanged). `autocommit` inside a multi-assignment SET is a
    `SetAssignment` like any other; Task 2 gives it its meaning.
  - `Statement::SetNames { charset: String, collation: Option<String> }` for
    `SET NAMES cs [COLLATE c]` and `SET CHARACTER SET cs` / `SET CHARSET cs`
    (charset lowercased; quoted or bare; `SET NAMES DEFAULT` → `"default"`).
  - `Statement::Use(String)`, `Statement::ShowDatabases` (also `SHOW SCHEMAS`).
  - `pub fn parse_first(sql: &str, start: usize) -> Result<Option<(Statement, usize)>, ParseError>`:
    skips empty statements (`;`) from byte offset `start`, parses one statement, consumes
    its terminating `;` if present, and returns it with the byte offset just after it.
    `Ok(None)` when only whitespace/comments/`;` remain. It lexes only up to the end of
    that statement (add `fn tokenize_statement(sql: &str, start: usize) -> Result<(Vec<Token>, usize), ParseError>`
    in the lexer that stops after the first top-level `;` token), so a lexing error in a
    later statement does not affect earlier ones. Error positions stay relative to the
    whole `sql`.
  - `parse` keeps its exact behaviour (implement it on top of the same code or leave it).

- [ ] **Step 1: Write failing tests**

```rust
#[test] fn lexes_sysvar() {
    // "@@version_comment" -> [SysVar("version_comment")], "@@SESSION.autocommit" -> [SysVar("SESSION.autocommit")]
}
#[test] fn parses_sysvar_expr() {
    // "SELECT @@Version_Comment LIMIT 1": item expr == Expr::SysVar{scope: Session, name: "version_comment"},
    //   item text == "@@Version_Comment"
    // "SELECT @@global.max_allowed_packet": scope Global, name "max_allowed_packet"
}
#[test] fn parses_set_variables() {
    // "SET SESSION sql_mode = 'TRADITIONAL', time_zone = '+00:00'" -> SetVariables of 2, both Session
    // "SET @@session.wait_timeout = 10" -> SetVariables[{Session, "wait_timeout", Literal Int 10}]
    // "SET autocommit = 0" -> SetAutocommit(false)   (unchanged)
    // "SET sql_mode = ON" -> value Literal::Str("ON")
}
#[test] fn parses_set_names() {
    // "SET NAMES utf8mb4" -> SetNames{charset:"utf8mb4", collation: None}
    // "set names 'utf8mb4' collate 'utf8mb4_unicode_ci'" -> collation Some("utf8mb4_unicode_ci")
    // "SET CHARACTER SET latin1" -> SetNames{charset:"latin1", None}
}
#[test] fn parses_use_and_show_databases() {
    // "USE shop" -> Use("shop"); "USE `shop`" -> Use("shop"); "SHOW DATABASES" and "show schemas" -> ShowDatabases
}
#[test] fn parse_first_steps_through_batch() {
    let sql = "SELECT 1; ; SELECT 2;";
    // parse_first(sql, 0) == Ok(Some((Select(1..), 9)))  -- offset just after the first ';'
    // parse_first(sql, 9) -> Some((Select 2, 21)); parse_first(sql, 21) == Ok(None)
}
#[test] fn parse_first_error_in_later_statement_does_not_affect_earlier() {
    let sql = "SELECT 1; SELCT 2; SELECT 'unterminated";
    // first call Ok(Some(..)); second call Err with message starting like parse()'s 1064 text
    // and "near 'SELCT 2"; a call starting after it at the third statement Err (unterminated string)
}
#[test] fn parse_first_empty_input_is_none() {
    // "", "  ", ";", "-- c\n", "/* c */ ;" -> Ok(None)
}
```

- [ ] **Step 2: Run, confirm they fail to compile/fail.** Run: `cargo test -p rustql-sql`
- [ ] **Step 3: Implement the lexer token, AST variants, parser rules and `parse_first`.**
  `SET`'s parser tries, in order: `NAMES`, `CHARACTER SET`/`CHARSET`,
  `[SESSION] TRANSACTION`, then assignments. Add `Statement`'s new variants everywhere the
  sql crate matches exhaustively (display).
- [ ] **Step 4: Run, all sql tests pass.** Run: `cargo test -p rustql-sql`. Also
  `cargo check --workspace --all-targets` will now fail in the engine's exhaustive
  `kind()` match: add the new variants there as `Kind::Control` (`SetVariables`,
  `SetNames`, `Use`) and `Kind::Read` (`ShowDatabases`) and have their execution return
  ERROR 1235 for now, so the workspace builds.
- [ ] **Step 5: Commit** `feat(sql): system variables, SET forms, USE, SHOW DATABASES, parse_first`

---

### Task 2: Engine — session-context SQL

**Files:**
- Create: `crates/engine/src/sysvars.rs` (variable table + session-context rewrite)
- Modify: `crates/engine/src/session.rs` (SessionState fields, statement dispatch),
  `crates/engine/src/query/mod.rs` (rewrite before planning), `crates/engine/src/dml.rs`
  (record generated AUTO_INCREMENT), `crates/engine/src/ddl.rs` or wherever SHOW lives,
  `crates/engine/src/lib.rs`
- Create: `crates/engine/tests/slt/server_sql.slt`

**Interfaces:**
- Consumes: Task 1's AST.
- Produces:
  - `SessionState` gains `current_db: Option<String>`, `last_insert_id: u64` (session,
    MySQL semantics: set by a statement that generated ≥1 AUTO_INCREMENT value to the
    *first* value it generated; untouched otherwise), `stmt_insert_id: u64` (this
    statement's first generated value, 0 if none; reset at each statement start; Task 3
    reads it), `wait_timeout: u64` (default 28800).
  - `pub(crate) fn rewrite_session_exprs(sel: &Select, ctx: &SessionCtx) -> Result<Select>`
    in `sysvars.rs`: returns a copy where every `Expr::SysVar` and every
    `Expr::Function` named (case-insensitively, no args) `VERSION`, `DATABASE`, `SCHEMA`,
    `CONNECTION_ID`, `LAST_INSERT_ID`, `USER`, `CURRENT_USER` is replaced by an
    `Expr::Literal`. `SelectItem` `text` is untouched, so headers stay as written.
    `SessionCtx` is a small struct the session builds (autocommit, isolation, db name,
    current_db, connection id, last_insert_id, wait_timeout). Runs in `Exec::select`
    (and EXPLAIN) before `plan_select`. Any other function stays and still gives 1305.
  - Variable table (read), name → value:
    `version` `'8.0.30-RustQL'`; `version_comment` `'RustQL'`; `autocommit` `1|0` (Int);
    `transaction_isolation`, `tx_isolation` `'REPEATABLE-READ'|'READ-COMMITTED'`;
    `sql_mode` `''`; `max_allowed_packet` `67108864`; `character_set_client`,
    `character_set_connection`, `character_set_results`, `character_set_server`
    `'utf8mb4'`; `collation_connection`, `collation_server` `'utf8mb4_general_ci'`;
    `lower_case_table_names` `0`; `time_zone` `'SYSTEM'`; `system_time_zone` `'UTC'`;
    `wait_timeout` session value; `interactive_timeout` `28800`; `net_write_timeout` `60`;
    `auto_increment_increment` `1`; `license` `'MIT'` ; `port` not required.
    Unknown: ERROR 1193 `Unknown system variable '<name as written, without @@ and scope>'`.
  - Functions: `VERSION()` `'8.0.30-RustQL'`; `DATABASE()`/`SCHEMA()` current_db or NULL;
    `CONNECTION_ID()` session id (Int); `LAST_INSERT_ID()` session last_insert_id (Int);
    `USER()`/`CURRENT_USER()` `'root@localhost'`.
  - Statements:
    - `SetNames`: charset in {utf8, utf8mb3, utf8mb4, latin1, default} → no-op; else
      ERROR 1115 `Unknown character set: '<cs>'`.
    - `SetVariables`: each assignment validated before any is applied. `autocommit` →
      same effect as `SetAutocommit` (value 0/1/ON/OFF/TRUE/FALSE, else ERROR 1231
      `Variable 'autocommit' can't be set to the value of '<v>'`).
      `transaction_isolation`/`tx_isolation` → `SetIsolation` scope Session from
      `'REPEATABLE-READ'|'READ-COMMITTED'` (`'READ-UNCOMMITTED'`/`'SERIALIZABLE'` → 1235 as
      today; else 1231). `wait_timeout` → stored (Int ≥1, else 1231). Every other name
      in the read table → accepted and ignored. `Global` scope on any name → ERROR 1227
      `Access denied; you need (at least one of) the SUPER privilege(s) for this operation`.
      Unknown name → 1193. Values are evaluated as constant expressions (no columns).
    - `Use(name)`: equals db name (case-insensitive) → `current_db = Some(name)`; else
      ERROR 1049 `Unknown database '<name>'`. Returns `Affected { rows: 0 }`.
    - `ShowDatabases`: one column `Database`, one row: the db name.
  - `pub fn Session::select_db(&mut self, name: &str) -> Result<()>` (same rule as `USE`,
    for `COM_INIT_DB` and CONNECT_WITH_DB), `pub fn Session::autocommit(&self) -> bool`,
    `pub fn Session::id(&self) -> u64` (connection id; use the existing session id),
    `pub fn Session::wait_timeout(&self) -> u64`, `pub fn Database::name(&self) -> &str`
    (if not already public).
  - `Error::sqlstate(&self) -> &'static str` in `error.rs`: 1045 `28000`, 1046 `3D000`,
    1047 `08S01`, 1049 `42000`, 1050 `42S01`, 1051 `42S02`, 1052 `23000`, 1054 `42S22`,
    1062 `23000`, 1064 `42000`, 1065 `42000`, 1146 `42S02`, 1193 `HY000`, 1205 `HY000`,
    1213 `40001`, 1231 `42000`, 1227 `42000`, 1235 `42000`, 1305 `42000`, 1366 `HY000`,
    1406 `22001`, 1264 `22003`, 1048 `23000`, 1364 `HY000`, 1452 `23000`; `Parse` →
    `42000`; everything else `HY000`. Also `Error::code(&self) -> u16` (Parse 1064,
    Storage 1030, Sql its code) if not present.

- [ ] **Step 1: Write `server_sql.slt`** (in the existing slt syntax) covering:
  `SELECT @@version_comment LIMIT 1` → `RustQL`; `SELECT @@Version_Comment` header-free
  value check; `SELECT @@session.autocommit` → 1, after `SET autocommit = 0` → 0;
  `SET SESSION transaction_isolation = 'READ-COMMITTED'` then `SELECT @@transaction_isolation`
  → `READ-COMMITTED`; `SELECT @@nope` → error 1193; `SET GLOBAL sql_mode = ''` → 1227;
  `SET NAMES utf8mb4`, `SET NAMES 'utf8mb4' COLLATE 'utf8mb4_unicode_ci'`,
  `SET CHARACTER SET latin1` ok; `SET NAMES koi8r` → 1115;
  `SET sql_mode = 'TRADITIONAL', wait_timeout = 5` ok then `SELECT @@wait_timeout` → 5;
  `SET autocommit = 'maybe'` → 1231; `SELECT DATABASE()` → NULL; `SHOW DATABASES` → the
  slt database's name (check how the slt runner names its file and assert that);
  `USE nosuch` → 1049; `USE <name>` then `SELECT DATABASE()` → name;
  `CREATE TABLE t (id INT AUTO_INCREMENT PRIMARY KEY, v INT)`;
  `SELECT LAST_INSERT_ID()` → 0; `INSERT INTO t (v) VALUES (1),(2)` →
  `SELECT LAST_INSERT_ID()` → 1; `INSERT INTO t (id, v) VALUES (10, 3)` →
  `LAST_INSERT_ID()` still 1; `INSERT INTO t (v) VALUES (4)` → 11; `SELECT VERSION()` →
  `8.0.30-RustQL`; `SELECT CONNECTION_ID() > 0` → 1; `SELECT USER()` → `root@localhost`;
  `SELECT UPPER('x')` → still 1305.
- [ ] **Step 2: Unit tests** in `sysvars.rs`: header of `SELECT @@Version_Comment` is
  `@@Version_Comment` (via `Database::execute`, check `columns`); a failed multi-assignment
  `SET wait_timeout = 5, nope = 1` leaves `@@wait_timeout` at 28800; `Error::sqlstate` for
  1146 is `42S02` and for an unknown code `HY000`.
- [ ] **Step 3: Run, confirm failures.** Run: `cargo test -p rustql-engine --test slt` and
  `cargo test -p rustql-engine sysvars`
- [ ] **Step 4: Implement** as specified above.
- [ ] **Step 5: Run the whole engine suite.** Run: `cargo test -p rustql-engine` — all pass.
- [ ] **Step 6: Commit** `feat(engine): system variables, SET NAMES, USE, SHOW DATABASES, session functions`

---

### Task 3: Engine — `execute_batch`, column types, last insert id

**Files:**
- Create: `crates/engine/src/coltype.rs`
- Modify: `crates/engine/src/session.rs`, `crates/engine/src/query/plan.rs`
  (`Planned` gains types), `crates/engine/src/query/mod.rs`, `crates/engine/src/lib.rs`

**Interfaces:**
- Consumes: Task 1 `parse_first`; Task 2 `stmt_insert_id`.
- Produces (re-exported from `rustql_engine`):
  - `pub use rustql_sql::DataType;`
  - ```rust
    #[derive(Debug, Clone, PartialEq)]
    pub struct ColumnType {
        /// None: every value is NULL / unknown (MySQL's NULL type).
        pub ty: Option<DataType>,
        pub not_null: bool,
        pub primary_key: bool,
        pub auto_increment: bool,
    }
    pub struct StatementResult {
        pub result: QueryResult,
        /// One per column of a `Rows` result; empty for `Affected`.
        pub types: Vec<ColumnType>,
        /// First AUTO_INCREMENT value this statement generated, 0 if none.
        pub last_insert_id: u64,
    }
    pub struct BatchOutcome {
        /// Results of the statements that ran, in order.
        pub results: Vec<StatementResult>,
        /// The error that stopped the batch, if any; statements after it did not run.
        pub error: Option<Error>,
    }
    ```
  - `pub fn Session::execute_batch(&mut self, sql: &str) -> BatchOutcome`: on the same
    64 MB worker thread and with the same panic/broken handling as `execute`, loops
    `parse_first` → `run_in_txn` → push, stopping at the first parse or run error. Empty
    batch (first `parse_first` is `None`): `error = Some(Error::sql(1065, "Query was empty"))`.
    Broken database: error 1105 as `execute`. For clients without MULTI_STATEMENTS the
    server calls `pub fn rustql_engine::is_single_statement(sql: &str) -> bool` (true when
    `parse_first` from the returned offset is `Ok(None)`; a parse error counts as single,
    so the engine reports it).
  - Column types, computed in `plan_select` as `Planned::types: Vec<ColumnType>` for the
    visible outputs: an output that is a plain column reference (after qualification)
    takes that table column's declared `DataType`, `not_null`, `primary_key`,
    `auto_increment`. Otherwise `ty` from the expression when cheap and certain:
    comparisons / `AND` / `OR` / `NOT` / `IS [NOT] NULL` / `LIKE` / `IN` / `BETWEEN` /
    `COUNT` → `BigInt`; `AVG` → `Double`; `SUM`/`MIN`/`MAX` of a column → that column's
    type (SUM of an integer → `BigInt`); string literal → `Varchar(len)`; integer literal
    → `BigInt`; NULL literal → `None`. Anything else `None` here, then `Exec::select`
    fills each still-`None` column from the first non-NULL value in its rows
    (Int → BigInt, Double → Double, Text → Text, Date → Date, DateTime → DateTime), else
    leaves `None`. SHOW TABLES / SHOW DATABASES / DESCRIBE / SHOW INDEX / EXPLAIN outputs
    use the value rule (text columns → `Varchar(64)` is fine too; builder's call).
    Plumb types back to `execute_batch` through a per-statement field on `SessionState`
    (`stmt_types: Vec<ColumnType>`, reset at statement start), not through `QueryResult`.

- [ ] **Step 1: Write failing tests** (in `session.rs` tests or a new `batch_tests` module):

```rust
#[test] fn batch_runs_until_first_error() {
    // CREATE TABLE t(id INT PRIMARY KEY); then
    // execute_batch("INSERT INTO t VALUES (1); SELCT 2; INSERT INTO t VALUES (3)")
    // -> results.len()==1 (Affected{rows:1}), error code 1064; SELECT id FROM t -> [1]
}
#[test] fn batch_runtime_error_stops_and_keeps_earlier() {
    // "INSERT INTO t VALUES (1); INSERT INTO t VALUES (1); INSERT INTO t VALUES (2)"
    // -> 1 result, error 1062; table has only 1
}
#[test] fn batch_empty_is_1065() { /* "", " ; ", "-- x" -> results empty, error code 1065 */ }
#[test] fn batch_reports_last_insert_id() {
    // t2(id INT AUTO_INCREMENT PRIMARY KEY, v INT): "INSERT INTO t2 (v) VALUES (7),(8)" -> last_insert_id 1
    // "UPDATE t2 SET v = 0" -> last_insert_id 0
}
#[test] fn batch_reports_column_types() {
    // t3(id INT AUTO_INCREMENT PRIMARY KEY, name VARCHAR(20) NOT NULL, d DATE, x DOUBLE)
    // "SELECT id, name, d, x, id = 1, COUNT(*), NULL, 1 + 1.5 FROM t3 GROUP BY id, name, d, x"
    //   after inserting one row -> types:
    // [Int pk ai not_null, Varchar(20) not_null, Date, Double, BigInt, BigInt, None, Double]
    // and on an empty t3 the last column is None (no value to infer from)
}
#[test] fn is_single_statement_cases() {
    // "SELECT 1" true; "SELECT 1;" true; "SELECT 1; SELECT 2" false; "SELCT 1; SELECT 2" true
}
#[test] fn execute_contract_unchanged() {
    // db.execute("SELECT 1; SELCT 2") -> Err 1064 and the earlier SELECT produced nothing
    // (e.g. use INSERT then syntax error: table stays empty)
}
```

- [ ] **Step 2: Run, confirm failures.** Run: `cargo test -p rustql-engine batch`
- [ ] **Step 3: Implement** `coltype.rs` (the struct + inference helpers), `Planned::types`,
  `stmt_types`/`stmt_insert_id` plumbing, `execute_batch`, `is_single_statement`.
  Refactor `Exec::execute`'s worker-thread wrapper so both entry points share it.
- [ ] **Step 4: Run whole workspace.** Run: `cargo test --workspace` — all pass.
- [ ] **Step 5: Commit** `feat(engine): execute_batch with per-statement results, column types, insert ids`

---

### Task 4: Server crate — packets, SHA-1, native password, message codecs

**Files:**
- Modify: `Cargo.toml` (workspace member `crates/server`)
- Create: `crates/server/Cargo.toml` (package `rustql-server`, lib `rustql_server`,
  depends on `rustql-engine`), `crates/server/src/lib.rs`, `src/packet.rs`, `src/sha1.rs`,
  `src/auth.rs`, `src/proto.rs`

**Interfaces:**
- Produces (crate-internal unless noted):
  - `packet.rs`: `pub struct PacketIo<S> { stream: S, seq: u8 }` over `S: Read + Write`;
    `fn read_packet(&mut self) -> io::Result<Vec<u8>>` (joins 0xFFFFFF-length chunks;
    checks seq == expected else `io::ErrorKind::InvalidData`), `fn write_packet(&mut self, payload: &[u8]) -> io::Result<()>`
    (splits at 0xFFFFFF, emits a trailing empty packet when the length is an exact
    multiple), `fn reset_seq(&mut self)` (new command), `fn flush`.
  - `sha1.rs`: `pub fn sha1(data: &[u8]) -> [u8; 20]`.
  - `auth.rs`: `pub fn scramble() -> [u8; 20]` (bytes in 1..=127 except `\0`... use
    printable ASCII 0x21..=0x7E as MySQL does; source: `RandomState` hasher over time,
    pid, a static counter); `pub fn native_password_matches(password: &str, scramble: &[u8; 20], response: &[u8]) -> bool`
    (empty password ⇔ empty response; else response == `SHA1(pw) XOR SHA1(scramble ++ SHA1(SHA1(pw)))`);
    `pub fn native_password_response(password: &str, scramble: &[u8; 20]) -> Vec<u8>`
    (client side, used by the test client).
  - `proto.rs`: capability and status constants (values from the MySQL protocol:
    `CLIENT_LONG_PASSWORD 1, FOUND_ROWS 2, LONG_FLAG 4, CONNECT_WITH_DB 8, PROTOCOL_41 0x200,
    TRANSACTIONS 0x2000, SECURE_CONNECTION 0x8000, MULTI_STATEMENTS 0x10000,
    MULTI_RESULTS 0x20000, PLUGIN_AUTH 0x80000, CONNECT_ATTRS 0x100000,
    PLUGIN_AUTH_LENENC_CLIENT_DATA 0x200000, DEPRECATE_EOF 0x1000000`, `CLIENT_SSL 0x800`;
    `SERVER_STATUS_IN_TRANS 1, AUTOCOMMIT 2, MORE_RESULTS_EXISTS 8`), lenenc int/string
    read/write helpers, and:
    - `fn handshake_v10(conn_id: u32, scramble: &[u8; 20], caps: u32) -> Vec<u8>`
      (protocol 10, version `8.0.30-RustQL\0`, charset 45, status AUTOCOMMIT,
      auth-data len 21, plugin `mysql_native_password\0`);
    - `struct HandshakeResponse { caps: u32, max_packet: u32, charset: u8, user: String, auth: Vec<u8>, database: Option<String>, plugin: Option<String> }`
      and `fn parse_handshake_response(p: &[u8]) -> Result<HandshakeResponse, ProtoError>`
      (handles lenenc vs 1-byte-length auth, optional db/plugin, skips connect attrs);
      a response without `PROTOCOL_41`, or with `CLIENT_SSL`, is a `ProtoError`;
    - `fn auth_switch_request(scramble: &[u8; 20]) -> Vec<u8>` (0xFE, plugin name, scramble, 0);
    - `fn ok_packet(affected: u64, last_insert_id: u64, status: u16, eof_header: bool) -> Vec<u8>`;
    - `fn err_packet(code: u16, sqlstate: &str, msg: &str) -> Vec<u8>`;
    - `fn eof_packet(status: u16) -> Vec<u8>`;
    - `fn column_def(name: &str, ty: &ColumnType) -> Vec<u8>` (catalog `def`, schema/table/
      org fields empty, mapping below);
    - `fn text_row(values: &[Value]) -> Vec<u8>` (NULL 0xFB; formats per spec "Text values").
  - Column type mapping in `column_def`: TinyInt/Boolean → 0x01 len 4; Int → 0x03 len 11;
    BigInt → 0x08 len 20; Double → 0x05 len 22 decimals 31; Varchar(n) → 0xFD len n*4;
    Text → 0xFC len 262140 (flag BLOB 16); Date → 0x0A len 10; DateTime → 0x0C len 19;
    None → 0x06 len 0. Charset 63 + flag BINARY 128 for numbers/dates/NULL, 45 for
    strings; flags NOT_NULL 1, PRI_KEY 2, AUTO_INCREMENT 512, NUM 32768 (numbers);
    decimals 0 except Double.

- [ ] **Step 1: Write failing tests**

```rust
// sha1.rs
#[test] fn sha1_vectors() {
    // "" -> da39a3ee5e6b4b0d3255bfef95601890afd80709
    // "abc" -> a9993e364706816aba3e25717850c26c9cd0d89d
    // 1_000_000 x b'a' -> 34aa973cd4c4daa4f61eeb2bdbad27316534016f
    // 64-byte and 55/56-byte boundary inputs compared against values computed with sha1sum
}
// auth.rs
#[test] fn native_password_round_trip() {
    // response = native_password_response("secret", &s); matches("secret", &s, &response) true;
    // matches("other", ..) false; matches("", &s, &[]) true; matches("", &s, &response) false;
    // matches("secret", &s, &[]) false
}
#[test] fn native_password_known_vector() {
    // scramble = *b"0123456789abcdefghij", password "root":
    // expected bytes computed by the formula with sha1sum in the shell; paste as hex.
}
#[test] fn scramble_is_printable_and_varies() { /* all in 0x21..=0x7E; two calls differ */ }
// packet.rs
#[test] fn packet_round_trip_small_and_huge() {
    // write then read back: 0 bytes, 10 bytes, 0xFFFFFF bytes (2 frames, second empty),
    // 0xFFFFFF + 5 bytes; sequence ids increase per frame
}
#[test] fn packet_bad_sequence_is_invalid_data() {}
// proto.rs
#[test] fn handshake_v10_layout() { /* byte 0 == 10; version string; caps split low/high; plugin name at end */ }
#[test] fn parses_mysql_8_handshake_response() {
    // bytes of a real mysql 8.0 client response (build in the test: caps with PLUGIN_AUTH_LENENC,
    // user "root", 20-byte auth, db "shop", plugin "caching_sha2_password", connect attrs) -> fields
}
#[test] fn rejects_response_without_protocol_41() {}
#[test] fn ok_err_eof_encoding() {
    // ok_packet(3, 7, 2, false) == [0x00, 3, 7, 2, 0, 0, 0]; eof_header=true starts with 0xFE
    // err_packet(1146,"42S02","x") == [0xFF, 0x7A, 0x04, b'#', b'4',b'2',b'S',b'0',b'2', b'x']
}
#[test] fn text_row_encodes_null_and_values() { /* [Null, Int(-5), Text("hé")] -> [0xFB, 2,'-','5', 3, 0x68,0xC3,0xA9] */ }
#[test] fn column_def_for_int_pk() { /* type byte 0x03, flags include 1|2|512|32768, charset 63 */ }
```

- [ ] **Step 2: Run, confirm failures.** Run: `cargo test -p rustql-server`
- [ ] **Step 3: Implement** the four modules (SHA-1 per FIPS 180-4).
- [ ] **Step 4: Run.** Run: `cargo test -p rustql-server` — all pass.
- [ ] **Step 5: Commit** `feat(server): packet framing, SHA-1, native password, protocol codecs`

---

### Task 5: Server — listener, handshake, auth, simple commands, test client

**Files:**
- Create: `crates/server/src/conn.rs`, `crates/server/tests/support/mod.rs` (test client),
  `crates/server/tests/handshake.rs`
- Modify: `crates/server/src/lib.rs`

**Interfaces:**
- Consumes: Task 4 modules; Task 2 `Session::select_db/id/autocommit/wait_timeout`,
  `Error::code/sqlstate`.
- Produces (public):
  ```rust
  pub struct Config {
      pub password: Option<String>,
      pub wait_timeout: std::time::Duration, // default 28800 s
  }
  /// Serves connections from `listener` forever (or until accept fails fatally).
  pub fn serve(db: &rustql_engine::Database, listener: std::net::TcpListener, cfg: &Config) -> std::io::Result<()>;
  /// Opens `db_path`, binds `bind:port`, prints `listening on <addr>` to stderr, serves.
  pub fn run(db_path: &std::path::Path, bind: &str, port: u16, cfg: &Config) -> std::io::Result<()>;
  ```
  `serve` uses `thread::scope`; each accepted stream gets a scoped thread
  (`Builder::name("conn-<n>")`) running `conn::handle(db, stream, cfg)`. Accept errors
  are logged and the loop continues.
- `conn::handle`: sets `TCP_NODELAY`; creates a `Session`; sends handshake (conn id =
  `session.id() as u32`); reads response; if `plugin` is present and not
  `mysql_native_password`, sends an auth switch with a **fresh** scramble and reads the
  raw answer as the auth data; checks user == `root` and password (ERR 1045
  `Access denied for user '<user>'@'<peer ip>' (using password: YES|NO)`, YES iff auth
  data non-empty, then close); applies `database` via `select_db` (error → ERR packet
  and close); sends OK. Negotiated caps = client caps & server caps. Then the command
  loop: `stream.set_read_timeout(Some(cfg.wait_timeout))` — after each command, re-set
  from `session.wait_timeout()` so `SET wait_timeout` takes effect; a timeout closes the
  connection silently. `COM_QUIT 0x01` close; `COM_PING 0x0E` OK; `COM_INIT_DB 0x02`
  `select_db` → OK or ERR 1049; `COM_RESET_CONNECTION 0x1F` replace the session
  (drop old → rolls back) → OK; `COM_FIELD_LIST 0x04` → ERR 1047 unless Task 7's smoke
  test shows the 8.0.30 CLI needs it; unknown → ERR 1047 `Unknown command`. `COM_QUERY`
  is Task 6 (here: ERR 1047 placeholder is fine). Status flags in every OK come from
  `session.autocommit()` / `in_transaction()`.
- Test client (`tests/support/mod.rs`, shared via `mod support;`):
  `pub struct Client { io: PacketIo-like framing over TcpStream, caps: u32 }`;
  `Client::connect(addr, user, password, db: Option<&str>, opts: ClientOpts) -> Result<Client, ServerErr>`
  (`ClientOpts { multi_statements: bool, deprecate_eof: bool, plugin: &'static str }`,
  `plugin` = `"mysql_native_password"` or `"caching_sha2_password"` to force an auth
  switch); `query(&mut self, sql: &[u8]) -> Vec<Reply>` reading all results until no
  MORE_RESULTS_EXISTS, where
  `enum Reply { Ok { affected: u64, last_insert_id: u64, status: u16 }, Rows { columns: Vec<(String, u8 /*type*/, u16 /*flags*/)>, rows: Vec<Vec<Option<String>>>, status: u16 }, Err { code: u16, state: String, msg: String } }`;
  `ping`, `init_db`, `reset`, `quit`, `raw_command(&[u8]) -> Reply`.
  `ServerErr { code, state, msg }`. Helper `fn start_server(cfg: Config) -> (SocketAddr, TempDir-like guard)`
  that opens a temp database (reuse the engine's test temp-dir approach: a unique dir
  under `std::env::temp_dir()`), binds `127.0.0.1:0`, spawns `serve` on a detached thread
  that owns the `Database` (leaked thread is fine in tests).

- [ ] **Step 1: Write failing tests** in `tests/handshake.rs`:
  `login_without_password`; `login_with_password` (server `Some("pw")`, client `"pw"` ok);
  `wrong_password_is_1045` (msg contains `(using password: YES)`, state `28000`);
  `missing_password_is_1045_using_no`; `unknown_user_is_1045`;
  `auth_switch_from_caching_sha2` (plugin forced, with and without password → ok);
  `connect_with_db_good_and_bad` (`db = Some(<name>)` ok; `Some("nosuch")` → 1049);
  `ping_and_init_db` (ping ok; `init_db("nosuch")` → Err 1049 and connection still
  pings); `unknown_command_is_1047`; `reset_connection_rolls_back`
  (needs Task 6's query → mark `#[ignore]` here and un-ignore in Task 6);
  `wait_timeout_closes_idle_connection` (server cfg 1 s; sleep 1.5 s; next ping fails
  with EOF / connection reset).
- [ ] **Step 2: Run, confirm failures.** Run: `cargo test -p rustql-server --test handshake`
- [ ] **Step 3: Implement** `serve`, `run`, `conn::handle` (without COM_QUERY), test client.
- [ ] **Step 4: Run.** Run: `cargo test -p rustql-server` — all pass (one ignored).
- [ ] **Step 5: Commit** `feat(server): listener, handshake, native-password auth, ping/init_db/reset`

---

### Task 6: Server — COM_QUERY, result sets, multi-statements, concurrency

**Files:**
- Modify: `crates/server/src/conn.rs`
- Create: `crates/server/tests/queries.rs`, `crates/server/tests/sessions.rs`

**Interfaces:**
- Consumes: Task 3 `Session::execute_batch`, `StatementResult`, `BatchOutcome`,
  `rustql_engine::is_single_statement`; Task 4 codecs; Task 5 test client.
- Behaviour of `COM_QUERY 0x03`:
  - Payload must be UTF-8, else ERR 1300 `Invalid utf8mb4 character string: '<first bytes as hex escapes>'`.
  - Without negotiated `CLIENT_MULTI_STATEMENTS`: if `!is_single_statement(sql)`, ERR 1064
    `You have an error in your SQL syntax; ... near '<rest after the first statement>'`
    (wording close to the engine's 1064 is enough), nothing runs.
  - Otherwise `execute_batch`. For result *i* of *n*, `more = i < n-1 || error.is_some()`;
    status = AUTOCOMMIT/IN_TRANS from the session **after** the batch ran, plus
    MORE_RESULTS_EXISTS when `more`. `Affected` → OK(affected, last_insert_id, status).
    `Rows` → column count (lenenc), column defs, (EOF unless DEPRECATE_EOF), rows, end
    marker (OK with 0xFE header under DEPRECATE_EOF, else EOF) carrying status. Then the
    error, if any, as ERR (code, sqlstate, message: `Error`'s Display minus the
    `ERROR nnnn: ` prefix).
  - A panic from the engine: the connection wraps each command in
    `fn guarded<T>(f: impl FnOnce() -> T) -> Result<T, ()>` (`catch_unwind` +
    `AssertUnwindSafe`); on `Err` it tries to send ERR 1105 `Unknown error` and closes.
    The first time an error with the engine's broken-database message (1105) is seen,
    log once to stderr `database broken; restart the server to recover` (a static
    `AtomicBool`).

- [ ] **Step 1: Write failing tests**
  `tests/queries.rs`:
  `select_with_nulls_and_types` (CREATE t(id INT PRIMARY KEY, name VARCHAR(10), d DATE);
  insert (1,'a','2024-01-02'), (2,NULL,NULL); `SELECT * FROM t ORDER BY id` → columns
  `id`/`name`/`d` with types 0x03/0xFD/0x0A, rows `[["1","a","2024-01-02"],["2",None,None]]`),
  both with and without DEPRECATE_EOF;
  `version_comment_query` (`select @@version_comment limit 1` → `[["RustQL"]]`, column
  name `@@version_comment`);
  `affected_and_insert_id` (AUTO_INCREMENT table; `INSERT ... VALUES (5),(6)` → Ok
  affected 2, last_insert_id 1);
  `multi_statement_results_and_flags` (multi on: `SELECT 1; INSERT ...; SELECT 2` → 3
  replies, first two with MORE_RESULTS_EXISTS, last without);
  `multi_statement_error_stops` (`INSERT ...(1); SELCT; INSERT ...(2)` → Ok, Err 1064
  `42000`; table has only row 1);
  `multi_statement_refused_without_flag` (multi off: `SELECT 1; SELECT 2` → single Err
  1064; `SELECT 1;` → ok);
  `empty_query_is_1065`; `invalid_utf8_is_1300_and_connection_survives`;
  `error_has_sqlstate` (`SELECT * FROM nosuch` → 1146 `42S02`);
  `big_result_crosses_packet_boundary` (a TEXT value of 17 MB → read back intact);
  `transaction_status_flags` (`SET autocommit=0` → OK without AUTOCOMMIT;
  `INSERT` → IN_TRANS set; `COMMIT` → IN_TRANS clear);
  `guarded_turns_panic_into_err` (unit test in `conn.rs`).
  `tests/sessions.rs`:
  `two_connections_isolated` (A `BEGIN; INSERT`; B `SELECT` sees nothing; A `COMMIT`;
  B (autocommit) sees the row; B in RR txn opened before A's second commit does not see
  it until B commits);
  `dropped_connection_rolls_back` (A `BEGIN; INSERT`, drop socket without COM_QUIT;
  B eventually (poll ≤2 s) can INSERT without 1205 and A's row is absent);
  `writer_times_out_1205` (start the server on a database where
  `Database::set_lock_wait_timeout(Duration::from_millis(300))` was called — give
  `start_server` an optional hook for it; A holds a write txn; B's INSERT → Err 1205);
  un-ignore Task 5's `reset_connection_rolls_back`.
- [ ] **Step 2: Run, confirm failures.** Run: `cargo test -p rustql-server`
- [ ] **Step 3: Implement** COM_QUERY handling and `guarded`.
- [ ] **Step 4: Run whole workspace.** Run: `cargo test --workspace` — all pass.
- [ ] **Step 5: Commit** `feat(server): COM_QUERY, text result sets, multi-statements`

---

### Task 7: CLI `--serve`, docs, smoke test

**Files:**
- Modify: `crates/cli/Cargo.toml` (dep `rustql-server`), `crates/cli/src/main.rs`,
  `README.md`

**Interfaces:**
- Consumes: Task 5 `rustql_server::{run, Config}`.
- CLI: `usage: rustql [DB_FILE] [-e SQL] | rustql --serve [DB_FILE] [--port N] [--bind ADDR] [--password PW] [--wait-timeout SECS]`.
  `--port/--bind/--password/--wait-timeout` without `--serve`, or `-e` with `--serve`, is
  a usage error (exit code 2 as existing usage errors do). Invalid numbers → usage error.

- [ ] **Step 1: Write failing tests** for `parse_args` (existing test module style):
  `--serve db --port 4000 --password x --wait-timeout 9` → serve args; defaults
  (3307, `127.0.0.1`, None, 28800); `--port 70000` → Err; `--port 1` without `--serve` →
  Err; `--serve -e 'x'` → Err; old forms unchanged.
- [ ] **Step 2: Run, confirm failures.** Run: `cargo test -p rustql-cli`
- [ ] **Step 3: Implement**; `main` calls `rustql_server::run` and maps an `io::Error` to
  a stderr line and exit code 1.
- [ ] **Step 4: Run.** Run: `cargo test --workspace` — all pass.
- [ ] **Step 5: README** section "Connecting with a MySQL client": start the server in WSL
  (`cargo run --release -p rustql-cli -- --serve demo.db`), connect from Windows with
  `C:\laragon\bin\mysql\mysql-8.0.30-winx64\bin\mysql.exe -h 127.0.0.1 -P 3307 -u root`,
  a PHP mysqli and PDO snippet, the supported/unsupported list from the spec (no
  prepared statements: use PDO's default emulated prepares; no TLS: `--ssl-mode=DISABLED`
  if the client insists), and that Ctrl-C is a crash recovered at next start.
- [ ] **Step 6: Commit** `feat(cli): rustql --serve; docs: connecting with MySQL clients`
- [ ] **Step 7: Manual smoke test (the user runs it; the implementer writes the checklist
  into the hand-back).** Interactive mysql.exe session: login, `status`, `USE <db>` with
  table completion on, `SHOW TABLES`, CREATE/INSERT/SELECT, an error, `BEGIN/ROLLBACK`;
  `mysql.exe -e "SELECT 1; SELECT 2"`; piped script; PHP mysqli + PDO script. Anything
  the CLI sends that fails (e.g. completion queries, `COM_FIELD_LIST`) is fixed inside
  this task if it fits the spec's goals, with a test added to `tests/queries.rs`.
