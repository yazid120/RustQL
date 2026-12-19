# Milestone 6: MySQL wire protocol

Date: 2026-12-19. Branch: `milestone-6-wire`, off `origin/milestone-1-storage` at e595eb5
(M5a merged, PR #7). Parent design: `2026-12-05-rustql-design.md`, milestone 6. Previous
milestone: `2026-12-17-milestone-5a-mvcc-design.md`.

## Intent

RustQL is a learning and portfolio project: a MySQL-like DBMS in Rust with every core layer
hand-written. Milestone 6 makes it reachable from real MySQL clients: start
`rustql --serve` and connect with `mysql -h 127.0.0.1 -P 3307 -u root`, or from PHP with
mysqli / PDO. That is the "it really talks MySQL" moment of the project.

Clients chosen by the user: the `mysql` command-line client (Laragon ships 8.0.30) and PHP
mysqli / PDO with emulated prepares (PDO's default for MySQL). GUI tools (HeidiSQL,
phpMyAdmin) are out of scope.

## Goals

1. `rustql --serve DB_FILE [--port 3307] [--bind 127.0.0.1] [--password PW] [--wait-timeout S]` opens the
   database once and serves many connections at the same time, one engine `Session` each.
2. The `mysql` 8.0.30 CLI connects with or without a password, runs statements
   interactively and in batch (`-e`, piped scripts), and shows results, affected-row counts,
   warnings count 0 and errors (`ERROR 1146 (42S02): ...`) the way it does against MySQL.
   This includes what it sends on its own: `select @@version_comment limit 1`, `USE` /
   `COM_INIT_DB`, and the table-name completion queries it runs after selecting a database
   (without `-A`).
3. PHP mysqli and PDO (emulated prepares) connect, run queries, read result sets, get
   `affected_rows` and `insert_id` / `lastInsertId()`, use transactions
   (`beginTransaction` / `commit` / `rollBack`, `autocommit`), and get MySQL error codes and
   SQLSTATEs in exceptions.
4. Multi-statement queries (`CLIENT_MULTI_STATEMENTS`) return one result per statement,
   with the "more results" flag set as MySQL does; an error stops the batch there.
5. Automated tests in the repo drive the server through a small hand-written protocol
   client; a manual smoke test with Laragon's `mysql.exe` and PHP is documented.

## Non-goals

- Server-side prepared statements (`COM_STMT_*`), so PDO with
  `ATTR_EMULATE_PREPARES => false` gets an error. Binary result rows.
- TLS, compression, `caching_sha2_password` as the server's own method, multiple users,
  privileges, `CREATE USER`.
- GUI tools' `information_schema` / `SHOW VARIABLES` / `SHOW STATUS` queries.
- `KILL` / `COM_PROCESS_KILL` (Ctrl-C in the mysql CLI therefore cannot cancel a query;
  it reports the error and the query runs on).
- Several databases per server, `CREATE DATABASE`.
- Concurrent writers: still M5b. Writers queue on the single write lock and time out with
  ERROR 1205, as today.
- Graceful shutdown on Ctrl-C: killing the server is a crash, and the next open recovers
  from the log (std has no portable signal handling and we keep zero deps).

## Anti-goals

- Pulling in a protocol crate, tokio, or a SHA-1 crate. Everything is std, hand-written,
  like every other layer.
- Protocol code that knows SQL: the server crate turns packets into calls on `Session` and
  results into packets. SQL features the clients need (`@@variables`, `SET NAMES`, `USE`,
  `SHOW DATABASES`, `LAST_INSERT_ID()`, `DATABASE()`) go in the parser and engine, so the
  REPL gets them too.

## Constraints

- Smart App Control blocks cargo-built executables on Windows: tests and the server run in
  WSL. Windows clients reach the WSL server on `127.0.0.1` (WSL2 localhost forwarding).
- Workspace deps stay zero (std only).
- Every existing test keeps passing.

## Approaches

- **A. Thread per connection over blocking std sockets — chosen.** The engine is blocking
  and lock-based (sessions wait on condvars with timeouts), statements already run on a
  64 MB-stack thread, and expected connection counts are tiny. Simplest code to read.
- B. tokio async server (the parent design's original call). Every engine call would need
  `spawn_blocking`, so async buys nothing here and adds the project's only dependency.
- C. Single-threaded `poll`-style event loop. Not in std on all platforms without `unsafe`
  FFI, and one slow statement would stall every client.

## Design

### Crates

New `crates/server` (lib `rustql_server`), depending on `rustql-engine` only. The `rustql`
CLI gains `--serve`, `--port`, `--bind`, `--password`, `--wait-timeout` and calls `rustql_server::serve`.
Without `--serve` the CLI behaves exactly as now.

### Threading

`serve` opens the `Database` and runs the accept loop inside `std::thread::scope`, so each
connection thread borrows the database and owns a `Session<'_>`. A connection's thread ends
on `COM_QUIT`, EOF or an I/O error; dropping its session rolls back any open transaction.
Server prints one line on start (`listening on 127.0.0.1:3307`) and one per connection
error to stderr.

**Idle connections** (my call, MySQL parity): the socket read timeout between commands is
`wait_timeout`, 28800 s by default as in MySQL, set with `--wait-timeout SECS`. When it
runs out the connection is closed and its session dropped, rolling back any open
transaction and releasing the write lock. `@@wait_timeout` reports the configured value.
Tested with a short timeout.

**Broken database** (my call): after a failed commit or rollback the engine fails every
statement with ERROR 1105 until reopened. The server keeps that contract: it goes on
serving, every statement gets 1105, and it prints one stderr line
(`database broken; restart the server to recover`) the first time. Reopening in place
would mean draining every connection (each session borrows the `Database`), which is not
worth it for a learning server; restarting runs recovery.

### Protocol (MySQL client/server protocol, 4.1+)

- **Packets:** 3-byte length + sequence id; payloads of 0xFFFFFF bytes or more are split
  and joined. Sequence ids checked; a mismatch drops the connection.
- **Handshake v10:** server version `8.0.30-RustQL`, connection id = engine session id,
  20-byte random scramble (from std: hash of time, pid and a counter, no crate), charset
  utf8mb4_general_ci (45), status AUTOCOMMIT, auth plugin `mysql_native_password`.
- **Capabilities offered:** LONG_PASSWORD, FOUND_ROWS, LONG_FLAG, CONNECT_WITH_DB,
  PROTOCOL_41, TRANSACTIONS, SECURE_CONNECTION, MULTI_STATEMENTS, MULTI_RESULTS,
  PLUGIN_AUTH, PLUGIN_AUTH_LENENC_CLIENT_DATA, CONNECT_ATTRS (read and ignored),
  DEPRECATE_EOF. Anything else the client asks for is masked off. A client without
  PROTOCOL_41 is refused.
- **Auth:** one user, `root`. With no `--password`, an empty auth response is accepted and
  anything else is ERROR 1045. With `--password`, the response must equal
  `SHA1(pw) XOR SHA1(scramble + SHA1(SHA1(pw)))`. SHA-1 is hand-written in the server
  crate and tested against known vectors. If the client answered for another plugin
  (mysql 8 defaults to `caching_sha2_password`), send an AuthSwitchRequest for
  `mysql_native_password` with a fresh scramble and check that answer. Any other user name:
  ERROR 1045 `Access denied for user 'x'@'host' (using password: YES|NO)`.
  `CLIENT_SSL` requests are refused (not offered).
- **Commands:** `COM_QUERY`, `COM_QUIT`, `COM_PING` (OK), `COM_INIT_DB` (OK if the name
  equals the database name, else ERROR 1049), `COM_FIELD_LIST` (column definitions of the
  table, as old clients' completion expects, or an error the client tolerates: builder's
  call after checking what 8.0.30 sends), `COM_RESET_CONNECTION` (new session, OK).
  Anything else: ERROR 1047 `Unknown command`.
- **Results:** OK packet carries affected rows, last insert id, status flags (AUTOCOMMIT,
  IN_TRANS, MORE_RESULTS_EXISTS) and warnings 0. Result sets: column count, column
  definitions, text rows (NULL as 0xFB), then the end marker (OK with 0xFE header under
  DEPRECATE_EOF, EOF otherwise). ERR packet: code, `#` + SQLSTATE, message.
- **SQLSTATE:** a table from MySQL error code to SQLSTATE for the codes the engine emits
  (1045 28000, 1046 3D000, 1049 42000, 1054 42S22, 1062 23000, 1064 42000, 1146 42S02,
  1205 HY000, 1213 40001, ...); default HY000. Lives in the engine (`Error::sqlstate`) so
  the REPL could use it too.
- **Text values:** Int as decimal; Double as the REPL prints it today (known gap: not
  MySQL's formatting); Text as UTF-8 bytes; Date `YYYY-MM-DD`; DateTime
  `YYYY-MM-DD HH:MM:SS`.

### Engine changes

1. **Column types in results.** `QueryResult::Rows` gains `types: Vec<ColumnType>` (one per
   column). A plain column reference reports the table column's declared type (and
   `VARCHAR(n)` length, nullability). Other expressions report a type inferred by the
   binder where it knows it (comparisons and COUNT are BIGINT, string functions VARCHAR,
   ...), else from the first non-NULL value, else NULL type. The server maps them to
   MySQL column types: TINY / LONG / LONGLONG / DOUBLE / VAR_STRING / BLOB (TEXT) / DATE /
   DATETIME / NULL, with charset 63 (binary) for numbers and dates, 45 for strings, and
   NOT_NULL / PRI_KEY / AUTO_INCREMENT / UNSIGNED flags where known. Exact inference rules
   are the builder's; the test is that mysql CLI aligns numbers right and PHP's PDO
   `getColumnMeta` reports sensible `native_type`s.
2. **Last insert id.** `QueryResult::Affected` gains `last_insert_id: u64`: the first
   AUTO_INCREMENT value generated by that statement, 0 if none. The session remembers the
   last non-zero one for `LAST_INSERT_ID()` (MySQL semantics: unchanged by statements that
   generate none).
3. **Session state accessors:** `Session::autocommit()`, `Session::id()` (already has
   one internally), plus `in_transaction()` which exists.
4. **SQL the clients send** (parser + engine, so the REPL gets them too):
   - `@@name`, `@@session.name`, `@@global.name`, `@@local.name` as expressions, read from
     a fixed table: `version`, `version_comment` (`RustQL`), `autocommit`,
     `transaction_isolation` and `tx_isolation`, `sql_mode` (empty string),
     `max_allowed_packet` (64 MiB), `character_set_client/connection/results/server`
     (utf8mb4), `collation_connection` (utf8mb4_general_ci), `lower_case_table_names` (0),
     `time_zone` (`SYSTEM`), `system_time_zone`, `wait_timeout`, `interactive_timeout`,
     `net_write_timeout`, `session.auto_increment_increment` (1). The result column is named
     as MySQL names it (`@@version_comment`). Unknown: ERROR 1193
     `Unknown system variable 'x'`.
   - `SET NAMES <cs> [COLLATE <c>]` and `SET CHARACTER SET <cs>`: accepted as no-ops for
     utf8 / utf8mb4 (and latin1, which PHP defaults may send; data is still UTF-8). Other
     charsets: ERROR 1115. `SET [SESSION] <var> = <value>` for `sql_mode`, `time_zone`,
     `names` and the other read-only-in-spirit variables above: accepted and ignored,
     except `autocommit` and transaction isolation which keep their real meaning. Unknown
     variable: ERROR 1193.
   - `USE <db>`, `SHOW DATABASES` (one row, the database name = file stem), `DATABASE()`
     (that name once selected, else NULL), `VERSION()`, `CONNECTION_ID()`,
     `LAST_INSERT_ID()`.
   - Whatever the mysql 8.0.30 CLI sends for table-name completion and `status` (`\s`),
     found by capturing its traffic in the smoke test, if not covered above.
5. **Statement-at-a-time batches for the server.** Today `execute` parses the whole batch
   before running anything (a syntax error anywhere runs nothing) and returns
   `Result<Vec<QueryResult>>`, losing earlier results when a later statement fails. The
   server needs MySQL's behaviour: parse and run one statement at a time, so
   `SELECT 1; SELCT 2` returns result 1, then ERROR 1064. Add a separate `Session` API for
   this (e.g. one that yields each statement's result in turn, stopping at the first
   error); `execute` and so the REPL, slt runner and existing tests keep today's
   contract. Splitting needs the parser to report where a statement ends (the CLI's
   splitter stays in the CLI). (My call.)
6. **Current database per session.** A connection starts with no database unless the
   handshake named one (CONNECT_WITH_DB) or it runs `USE`. Table statements work whether
   or not a database is selected (no ERROR 1046): MySQL would refuse them, but the REPL
   never selects a database and every existing test would break. Only `DATABASE()`
   reflects the selection. (My call.)

### Tests

- Unit tests: packet framing (split/join at 0xFFFFFF), SHA-1 vectors, native-password
  scramble, handshake and response parsing, OK/ERR/EOF/column-definition encoding.
- Integration tests in `crates/server/tests/`: start `serve` on port 0 in a thread on a
  temp database, connect with the in-repo test client, and cover: login with and without
  password, wrong password and user (1045), auth switch, queries with result sets and
  NULLs, affected rows and last insert id, multi-statement batches with an error in the
  middle, `COM_INIT_DB`/`USE` good and bad, ping, two connections with isolated
  transactions (one sees the other's commit only after it, RR snapshot), a dropped
  connection's open transaction rolled back, a writer timing out with 1205 while another
  connection holds the write lock.
- slt files for the new SQL (`@@variables`, `SET NAMES`, `SHOW DATABASES`,
  `LAST_INSERT_ID()`, `DATABASE()`).
- Manual smoke test, written up in the README: server in WSL, Laragon's `mysql.exe`
  interactive session, a short PHP script with mysqli and PDO.

## Left to the builder

Column-type inference details, `COM_FIELD_LIST` handling, module layout in the server
crate, scramble randomness source, how the test client is shared between tests, exact
stderr wording, and anything the CLI smoke test reveals that fits within the goals above.
