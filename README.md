# RustQL

RustQL is a learning-focused, InnoDB-style relational database management system written from scratch in Rust. Every core layer (disk manager, buffer pool, B+tree, and later the SQL front end, WAL, MVCC and wire protocol) is hand-written; the storage crate has zero external dependencies.

## Roadmap

Full design: [`docs/superpowers/specs/2026-12-05-rustql-design.md`](docs/superpowers/specs/2026-12-05-rustql-design.md).

- [x] **Milestone 1: Storage foundation.** Disk manager, page format, buffer pool, B+tree insert/search/delete/range-scan with splits and merges.
- [ ] Milestone 2: Basic SQL (lexer, parser, catalog, `CREATE/DROP TABLE`, `INSERT`, `SELECT ... WHERE`, `UPDATE`, `DELETE`, REPL).
- [ ] Milestone 3: Query power (secondary indexes, joins, `GROUP BY`, `ORDER BY`, `LIMIT`, `EXPLAIN`).
- [ ] Milestone 4: Durability (WAL, checkpoints, crash recovery, transactions).
- [ ] Milestone 5: Concurrency (MVCC, read views, row locks, deadlock detection).
- [ ] Milestone 6: MySQL wire protocol.
- [ ] Milestone 7: Advanced (cost-based optimizer, vectorized execution, benchmarks).

## Storage architecture

```
  BTree        ordered key/value API: get / insert / delete / range / iter
    |
  BufferPool   fixed number of in-memory frames, pin/unpin, clock eviction
    |
  DiskManager  reads and writes whole pages of one database file
```

- **DiskManager**: one file made of 16 KiB pages (`PAGE_SIZE`), page 0 is a header; allocates and reads/writes pages by `PageId`.
- **BufferPool**: caches pages in a fixed set of frames (at least `MIN_CAPACITY` = 4) with read/write guards, evicts unpinned frames with the clock algorithm, writes dirty pages back. `close()` flushes and reports errors; dropping the pool flushes on a best-effort basis.
- **BTree**: nodes use a slotted-page layout; leaves are linked; inserts split full nodes and deletes merge underfull nodes. `BTree::open` checks the meta page's tag. Range scans re-seek from the root whenever they move to the next leaf, so the tree may be modified during a scan. Limits: key up to 1024 bytes, key plus value up to 4000 bytes.

## Build, test, bench

Make sure cargo is on your `PATH`:

```sh
export PATH="$HOME/.cargo/bin:$PATH"
```

```sh
cargo check --workspace --all-targets
cargo test --workspace
cargo clippy --workspace --all-targets -- -D warnings
cargo fmt --all -- --check

# timing benchmark (insert sequential/random, get random; 100k ops each)
cargo run --release -p rustql-storage --example bench
```

The integration tests in `crates/storage/tests/btree_props.rs` are seeded randomized tests comparing the B+tree against `std::collections::BTreeMap` (no external crates) with a structural invariant check, plus reopen-persistence and free-list tests.

**Test status: implemented; test suite pending first run on Linux/WSL.** Milestone 1 was developed on Windows with Smart App Control enabled, so the tests have been compiled, linted and desk-checked but not yet executed.

Note for Windows: with Smart App Control enabled, Windows blocks cargo-built executables, so tests and the bench example compile but will not run. Use Linux or WSL (install `build-essential`) to run them.
