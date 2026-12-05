# RustQL — Design & Roadmap

## Context
`c:\laragon\www\RustQL` is an empty git repo (branch `main`, no commits). Goal: a relational DBMS in Rust modeled on MySQL. User's stated purpose: **learning / portfolio** — depth and clean, well-understood internals matter more than full MySQL compatibility. User chose **Approach A: InnoDB-style engine built from scratch**.

Environment note: Rust is installed at `%USERPROFILE%\.cargo\bin` but not on the shell PATH — prepend it (`$env:Path = "$env:USERPROFILE\.cargo\bin;$env:Path"`) before cargo commands.

## Goals / Non-goals / Anti-goals
- **Goals:** every core layer hand-written (pager, buffer pool, B+tree, WAL, parser, planner, executor, MVCC); MySQL-flavored SQL; each milestone runnable and tested on its own; eventually reachable from the real `mysql` client via the wire protocol; benchmarks to back "faster" claims.
- **Non-goals (for now):** replication, stored procedures/triggers, full privilege system, every MySQL data type and function, distributed operation.
- **Anti-goals:** outsourcing the interesting internals to crates (no sqlparser-rs, sled, RocksDB, DataFusion); a big-bang design that doesn't run until everything is done.

## Approaches considered
- **A. InnoDB-style from scratch** — chosen. Max learning, closest to MySQL.
- B. LSM-tree storage — write-fast, but diverges from InnoDB.
- C. Assemble crates — fast breadth, defeats the learning purpose.

## Architecture (my calls, correctable)
Cargo workspace:
- `crates/storage` — disk manager (single data file per database, 16 KiB pages like InnoDB, header page + free-page list), buffer pool (fixed frames, LRU-K or clock eviction, pin counts, dirty flags), slotted page layout, B+tree (clustered on primary key; hidden 6-byte row id when no PK, as InnoDB does), secondary indexes storing PK values.
- `crates/sql` — hand-written lexer + recursive-descent/Pratt parser → AST. MySQL dialect: backtick identifiers, `AUTO_INCREMENT`, `LIMIT x, y`, `SHOW TABLES`, `DESCRIBE`.
- `crates/engine` — catalog (system tables stored in the B+tree itself), types & row encoding, binder/planner (logical → physical plan, rule-based first, cost-based later), Volcano-style iterator executor, transactions/WAL/MVCC.
- `crates/server` — MySQL client/server protocol v10 (handshake, `mysql_native_password`, COM_QUERY text result sets) on tokio.
- `crates/cli` — `rustql` binary: interactive REPL + `--serve` mode.

Initial types: `TINYINT/INT/BIGINT`, `DOUBLE`, `BOOLEAN`, `VARCHAR(n)`, `TEXT`, `DATE`, `DATETIME`, `NULL`. `DECIMAL`, `BLOB`, `ENUM` later.

Deps kept minimal: `thiserror`, `tokio` (server only); dev: `proptest`, `criterion`, `tempfile`.

## Milestones (each ends runnable + tested)
1. **Storage foundation** — disk manager, page format, buffer pool, B+tree insert/search/delete/range-scan with splits & merges. Property tests vs `BTreeMap`.
2. **Basic SQL** — lexer, parser, catalog, `CREATE/DROP TABLE`, `INSERT`, `SELECT ... WHERE`, `UPDATE`, `DELETE`, REPL.
3. **Query power** — secondary indexes (`CREATE INDEX`), index scans, joins (nested loop → hash join), `GROUP BY`/aggregates, `ORDER BY`, `LIMIT`, `EXPLAIN`.
4. **Durability** — WAL (ARIES-lite redo/undo), checkpoints, crash recovery, `BEGIN/COMMIT/ROLLBACK`. Crash-injection tests.
5. **Concurrency** — MVCC with undo-log version chains and read views (REPEATABLE READ default, READ COMMITTED supported), row locks for writers, deadlock detection.
6. **MySQL wire protocol** — connect with `mysql -h 127.0.0.1 -P 3307 -u root`.
7. **Advanced / "beyond MySQL"** — cost-based optimizer with statistics, vectorized execution, benchmarks vs SQLite/MySQL. Candidates later: window functions, CTEs, JSON.

## Testing strategy
- Unit + `proptest` per layer.
- sqllogictest-style `.slt` files under `tests/slt/` run by a small in-repo harness (end-to-end SQL behavior).
- Crash tests (kill mid-write, reopen, verify) from milestone 4.
- `criterion` benchmarks from milestone 1.

## Immediate next steps (on approval)
1. Commit this design to `docs/superpowers/specs/2026-12-05-rustql-design.md`.
2. Invoke `superpowers:writing-plans` for a detailed, test-first implementation plan of **Milestone 1** (workspace scaffold + storage layer).

## Verification
- `cargo build --workspace`, `cargo test --workspace`, `cargo clippy --workspace -- -D warnings` pass.
- Milestone 1: B+tree property tests (random insert/delete/scan vs `BTreeMap`, data survives buffer-pool eviction and file reopen).
- Later milestones: `.slt` suites, REPL demo, and finally real `mysql` CLI connecting.

## Left to the builder
Exact eviction policy, page-header byte layout, row-encoding details, and error-type taxonomy, decided during Milestone 1 planning.
