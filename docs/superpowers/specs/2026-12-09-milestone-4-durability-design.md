# RustQL Milestone 4 — Durability: Design

Parent roadmap: `docs/superpowers/specs/2026-12-05-rustql-design.md` (Milestone 4).
Builds on Milestones 1–3b (storage, SQL, queries, indexes).

## Intent

RustQL is a learning and portfolio project: a MySQL-like database whose every core layer is
hand-written, modelled on InnoDB. Until now a write statement goes straight to the data file
when it finishes. A crash can tear a page or leave a B+tree split half-done, and there are no
transactions. Milestone 4 adds InnoDB's answer: a write-ahead log (WAL) with ARIES-style
recovery, mini-transactions for atomic page changes, per-row undo records, and
`BEGIN` / `COMMIT` / `ROLLBACK`.

The user chose approach A ("InnoDB-style"): physical redo, logical per-row undo, steal /
no-force buffer pool. The deciding reason is that Milestone 5 (MVCC) builds its version
chains from these same undo records.

## Goals

- **Durable commits.** `COMMIT` (or an autocommitted statement) returns only after its log
  records are on stable storage.
- **Recovery.** After a crash at any point, reopening the database restores every committed
  transaction and nothing of any uncommitted one. This includes crashes during recovery
  itself, torn page writes and a torn log tail.
- **Transactions.** `BEGIN`, `START TRANSACTION`, `COMMIT [WORK]`, `ROLLBACK [WORK]`, and
  `SET autocommit = {0|1|ON|OFF}`. Autocommit is on by default.
- **Statement atomicity inside a transaction.** A statement that fails rolls back its own
  changes only, and the transaction stays open, as in MySQL.
- **DDL commits implicitly**, before and after, as in MySQL.
- **Checkpoints**, so the log does not grow without bound.
- **Crash-injection tests** on a simulated file system that can lose unsynced writes and tear
  pages.
- Closes the deferred Milestone 1 items: page LSNs, free-list writes bypassing the log, and
  multi-page split/merge not being crash-atomic.

## Non-goals (later)

- Concurrency: MVCC, read views, row locks, more than one connection (Milestone 5).
- Fuzzy checkpoints (needed once transactions overlap; Milestone 5).
- `SAVEPOINT` / `ROLLBACK TO` in SQL. The machinery exists internally, for statement
  rollback.
- Reclaiming pages leaked by a crash during `DROP` (see "Dropping trees").
- Group commit, and a log split across several files.
- Page checksums. Full-page images already make torn pages recoverable.

## Anti-goals

- Any external crate.
- Any crash point after which a reopened database shows a partial transaction, a broken tree,
  or loses a commit that was acknowledged.
- A page change that bypasses the log. The API must make this impossible, not just
  discouraged.

## Constraints

- Zero dependencies. Windows Smart App Control often blocks test executables, so the code must
  pass `cargo check --workspace --all-targets`, `cargo clippy --workspace --all-targets -- -D
  warnings` and `cargo fmt --check`, and its tests must be desk-checkable.
- Single writer: `Database` takes `&mut self` for every statement, so at most one transaction
  exists at a time. Design for that, and say where Milestone 5 will have to change it.
- On-disk format version 2. Version-1 files (Milestones 1–3b) are refused with a clear error
  (`database file format 1 is from an older RustQL; recreate it`). Adding the page LSN shrinks
  the B+tree's usable page, and old pages cannot be rewritten in place.

## Approaches

- **A. InnoDB-style (chosen).** Steal / no-force buffer pool. Redo is physical: page byte
  diffs plus full-page images. Undo is logical, one record per B+tree operation. Recovery runs
  ARIES's three passes: analysis, redo (repeat history), undo with compensation log records
  (CLRs).
- **B. No-steal, redo-only.** A page of an uncommitted transaction never reaches disk, and
  `ROLLBACK` discards those pages. This is about half the code, but a transaction can touch
  only as many pages as the buffer pool holds, and Milestone 5 would need an undo log built
  from scratch.
- **C. Shadow paging / copy-on-write.** Rejected: it diverges from InnoDB, which is the
  project's model.

## Architecture

The WAL, mini-transactions, the transaction manager and recovery all live in
`crates/storage`, which plays InnoDB's role. The engine only begins, commits and rolls back
transactions, and sets statement savepoints.

### Files

- Data file `<path>`, as today.
- Log file `<path>.wal`, next to it. `demo.db` gets `demo.db.wal`.

All file I/O goes through a small trait. It has two implementations:
- **`OsFile`**, over `std::fs::File`;
- **`SimFile`**, in memory, which can crash. It keeps durable and pending (unsynced) writes
  apart. `crash()` keeps the durable writes plus a random subset of the pending ones, applied
  per 512-byte sector so pages can tear.

`SimFile` is public (not `cfg(test)`), so the engine's crash tests can use it.

### Page format (v2)

- Every page, header page included, ends with an 8-byte trailer holding the **page LSN**
  (u64 LE, `PAGE_SIZE-8 .. PAGE_SIZE`). It is the LSN of the last log record applied to the
  page.
- B+tree nodes use `PAGE_SIZE - 8` bytes: cells grow down from there. `MAX_KEY` and
  `MAX_ENTRY` are unchanged.
- **The header page (page 0) becomes an ordinary page served by the buffer pool.** Its
  fields are as before: magic, format version 2, `page_count`, `free_list_head` and
  `root_pointer`. Every change to them (allocate, free, set root) is made through the pool
  and logged like any page change.
- `DiskManager` shrinks to raw page I/O plus `sync`. Reading a page past the end of the file
  returns zeros: such a page was allocated but not yet written, which is normal after a
  crash.
- The free list moves into the buffer pool, as logged changes to the header page and to the
  freed pages: a freed page's bytes `0..8` hold the next free page id. This closes "free-list
  writes bypass the log".

### Log format

- **LSN** = the byte offset of a record in an ever-growing logical log.
- The log file starts with a 32-byte header: magic `RQLWAL\0\x01`, then the `base_lsn` (u64)
  of the file's first byte after the header.
- Truncating the log at a checkpoint rewrites the header with a new `base_lsn` equal to the
  current end LSN. LSNs therefore never go backwards, and page LSNs stay comparable.
- Every record is framed: `len u32` (whole record), `crc32 u32` (over the rest), `kind u8`,
  then the body. Recovery stops at the first record that is short or fails its CRC: that is a
  torn tail.
- CRC-32 (IEEE) is hand-written and table-driven.

Record kinds:

| Kind | Body | Purpose |
|---|---|---|
| `PageDiff` | page id, list of (offset u16, len u16, bytes) | Redo: bytes changed on a page |
| `PageImage` | page id, full `PAGE_SIZE - 8` bytes | Redo: whole page (first change since checkpoint) |
| `MtrEnd` | — | Closes a mini-transaction group |
| `Begin` | txn id | Transaction start |
| `Undo` | txn id, prev_lsn, tree meta page, op | Logical undo of one B+tree operation |
| `Clr` | txn id, prev_lsn, undo_next_lsn | Compensation: one undo record was undone |
| `Commit` | txn id, prev_lsn | Commit point (log is fsynced through it) |
| `Abort` | txn id, prev_lsn | Rollback finished |

The undo `op` is one of:
- `Put { key, old: Option<value> }`: an insert or overwrite. Undo restores `old`, or deletes
  the key if `old` is `None`.
- `Del { key, old: value }`: a delete. Undo re-inserts `old`.
- `CreateTree`: undo destroys the tree.

Each undo action sets a key back to its earlier state, so it is idempotent.

### Mini-transactions (mtr)

A mini-transaction is InnoDB's unit of atomic page change.
- **Every page change happens inside an `Mtr`.** The buffer pool no longer offers
  `fetch_write` or `new_page` publicly: write access exists only as `mtr.fetch_write(id)`,
  `mtr.new_page()` and `mtr.free_page(id)`. So a change that bypasses the log does not
  compile.
- `mtr.fetch_write` snapshots the page (a 16 KiB copy). When the guard drops, the mtr diffs
  old against new, excluding the trailer. It records either a `PageDiff`, or a `PageImage` if
  this is the page's first change since the last checkpoint. The pool tracks which pages have
  been imaged.
- The mtr keeps a **pin** (no lock) on each page it changed until it commits, so eviction
  cannot write a page whose log records are not yet appended.
- `mtr.commit()`, in this order:
  1. takes the WAL's append mutex;
  2. appends the mtr's records (an optional `Undo` record first, then the page records), then
     `MtrEnd`;
  3. stamps the end LSN into each changed page's trailer, under a brief frame write lock;
  4. releases the pins.

  The appended bytes stay in the in-memory log buffer until something forces them out.
- Recovery ignores a group without its `MtrEnd`. So a B+tree split (several pages, an
  allocation and a header change) is all-or-nothing on recovery. This closes "multi-page
  split/merge not crash-atomic".
- Every public `BTree` operation runs as exactly one mtr: `create`, `insert`, `delete`, and
  each step of `destroy`. Read paths use plain read guards, as today.
- A worst-case insert pins about 3 pages per tree level, plus the meta, header and free-list
  pages. So `MIN_CAPACITY` rises from 4 to 32. The engine's pool (1024 frames) is unaffected.

**WAL rule.** Before the pool writes a dirty page to the data file (eviction, flush or
checkpoint), it calls `wal.flush_to(page_lsn)`. That writes the log buffer through that LSN
and fsyncs the log.

Lock order: pool mutex, then frame lock, then WAL mutex. The WAL never takes a pool lock.

### Transactions

- `TxnManager`, inside the storage handle, holds the single active transaction, if any:
  - its id (u64, increasing, persisted via the log and checkpoints);
  - its last LSN (the `prev_lsn` chain);
  - a list of trees to drop at commit.
- **Ambient transaction.** The B+tree asks the storage handle for the current transaction,
  so the engine's tree calls don't change. This depends on there being a single writer.
  Milestone 5 replaces it with an explicit transaction handle.
- When a transaction is active, each B+tree write puts an `Undo` record in its mtr. The
  record carries the operation's old value, which the tree reads during the same descent.
- When no transaction is active, B+tree writes log redo only. This is used by storage tests
  and by bootstrapping a new file.
- `begin()` logs `Begin`.
- `commit()`:
  1. logs `Commit` and flushes the log through it (the durability point);
  2. destroys the trees waiting to be dropped (each step its own mtr);
  3. maybe checkpoints (below).
- `rollback()` and `rollback_to(savepoint)` walk the chain backwards from the last LSN:
  - For each `Undo` record, apply its inverse as an ordinary B+tree operation with undo
    logging off, then log a `Clr` with `undo_next_lsn` = that record's `prev_lsn`.
  - Skip any `Clr` by jumping to its `undo_next_lsn`.
  - A full rollback ends with `Abort`. A savepoint is simply an LSN.

### Dropping trees

`DROP TABLE` and `DROP INDEX` remove the catalog entry (an undoable B+tree operation) and
queue the tree to be dropped. Its pages are freed only after `Commit` is durable: pages freed
earlier could be reused, and then a rollback could not restore them.

A crash between the commit and the end of freeing leaks those pages. They are unreachable,
not corrupt. This replaces today's "flush the catalog, then destroy" ordering in `ddl.rs`, and
it is a non-goal to reclaim them in Milestone 4.

### Checkpoints (sharp)

A checkpoint runs only when no transaction is active. That is always true between statements
in autocommit mode, so it is easy with a single writer. Steps:
1. Flush the log.
2. Write every dirty page.
3. fsync the data file.
4. Truncate the log to its header with `base_lsn` = the end LSN.
5. Clear the "imaged since checkpoint" set.

The next transaction id is kept in the header page, in a new field `next_txn_id` (u64,
bytes 36..44), changed by a logged mtr.

**Triggers:**
- after a commit, when no transaction is active and the log exceeds 8 MiB;
- on clean close;
- at the end of recovery.

So recovery always starts from the beginning of the log file, and a checkpoint record is not
needed.

### Recovery (on open)

1. **Analysis.**
   - Scan the log from its start. Stop at a torn tail or at the last record before an
     incomplete mtr group.
   - Rebuild the transaction table: transactions with `Begin` but no `Commit` or `Abort` are
     losers.
   - Track the highest transaction id.
2. **Redo (repeat history).**
   - For every complete mtr group, in order:
     - apply each `PageImage` (overwrite);
     - apply each `PageDiff` if the page's LSN is below the record's LSN.
   - Then set the page LSN to the group's end LSN.
   - Redo writes through the pool's recovery path, without logging. Full-page images make
     torn data pages recoverable.
3. **Undo.**
   - Roll back each loser exactly as `rollback()` does, logging CLRs and `Abort`.
   - A crash during this pass resumes correctly: CLRs record how far undo has got, and the
     undo actions are idempotent anyway.
4. **Checkpoint.**

Recovery does not resume drops that were waiting on a commit: frees that did not finish are
leaked (see "Dropping trees").

### Durability setting

`flush_log_at_commit`, mirroring `innodb_flush_log_at_trx_commit`:
- `Sync` (default): fsync the log at each commit.
- `NoSync`: write without fsync.

It is chosen through `Database::open_with(path, options)`. The `.slt` harness uses `NoSync`
so fsync-per-statement does not slow the suite. The crash tests use `Sync` on `SimFile`.

### Engine and SQL

- **Parser.** New statements:
  - `BEGIN [WORK]`, `START TRANSACTION`;
  - `COMMIT [WORK]`, `ROLLBACK [WORK]`;
  - `SET autocommit = 0|1|ON|OFF` (other `SET` targets give error 1193, "Unknown system
    variable").

  `BEGIN`, `COMMIT`, `ROLLBACK`, `START`, `TRANSACTION` and `WORK` are not reserved words:
  `BEGIN` is matched only as the first word of a statement.
- **`Database` statement loop:**
  - Autocommit on, no explicit transaction: each statement runs in its own transaction,
    committed on success and rolled back on error.
  - Inside a transaction, with `BEGIN` or autocommit off: each statement records a savepoint,
    and an error rolls back to it, leaving the transaction open.
  - `BEGIN` inside a transaction commits it first.
  - `COMMIT` or `ROLLBACK` with no transaction does nothing.
  - DDL (`CREATE` / `DROP` of tables or indexes) commits any open transaction, then runs in
    its own transaction.
  - `SELECT`, `SHOW` and `DESCRIBE` run in the current transaction, or none.
  - `SET autocommit = 1` commits an open transaction, as MySQL does.
- Milestone 2's two-phase build-then-write stays as the first line of defence. The statement
  savepoint covers anything that fails after writing starts (I/O errors, internal errors).
- The `flush_all` calls after each write statement and in `ddl.rs` are removed. Commit
  durability comes from the log.
- `Database::close`:
  1. rolls back an open transaction (as a MySQL disconnect does);
  2. checkpoints;
  3. syncs.
- `Database::open` runs recovery.
- `AUTO_INCREMENT` counters live in the catalog tree, so a rollback restores them. This
  differs from MySQL, which never gives back auto-increment values. It is accepted and
  documented.
- **CLI.**
  - Transaction statements print `Query OK, 0 rows affected`.
  - Quitting with an open transaction rolls it back.
  - The README gains a "Transactions and crash safety" section, from a real CLI run.

## Testing

- **WAL unit tests:**
  - record encode/decode round trips;
  - CRC;
  - a torn tail is detected at every byte cut;
  - `base_lsn` stays continuous across truncation.
- **Mtr tests:**
  - diffs capture exactly the changed ranges;
  - the first change after a checkpoint is a full image;
  - pages stay pinned until commit;
  - an uncommitted mtr group is ignored by recovery.
- **Storage crash test** (property-style, seeded LCG, no crates):
  - random B+tree transactions (insert, delete, overwrite; some committed, some rolled back)
    against a `BTreeMap` model, on `SimFile`;
  - crash after a random number of file operations;
  - reopen and recover;
  - the tree must equal the model of committed transactions. The transaction in flight at
    the crash must be either fully present or fully absent, and it must be present if its
    `COMMIT` returned;
  - `check_invariants` must pass;
  - repeated over many seeds, including crashes during recovery.
- **Engine crash test:** the same idea through SQL, comparing `SELECT` output with the model
  for tables that have secondary and UNIQUE indexes; `check_indexes` must pass after recovery.
- **`.slt` file `transactions.slt`:**
  - `BEGIN` … `ROLLBACK` undoes inserts, updates, deletes and index entries;
  - `COMMIT` keeps them;
  - a failed statement inside a transaction rolls back only itself;
  - DDL commits implicitly;
  - `SET autocommit = 0` behaviour;
  - `COMMIT` / `ROLLBACK` with no transaction;
  - `ROLLBACK` after `DROP TABLE` does not restore the table, because DDL commits
    implicitly.
- **Persistence tests:**
  - a committed transaction survives a reopen;
  - a rolled-back one does not;
  - closing with an open transaction rolls it back;
  - a v1 file is refused.
- The existing suites must stay green: storage property tests, all `.slt` files,
  `index_tests`.

## Settled after the builder check

These answers override anything above that they contradict.

1. **An mtr dropped without `commit()` undoes itself in memory.** For every page it changed,
   it writes back that page's first snapshot, including the header page and any free-list
   page. It then releases its pins. Nothing was logged and the pages were pinned, so the
   pool is exactly as it was before the mtr began. A B+tree operation that fails partway
   therefore leaves the tree intact, and the statement savepoint can safely run logical
   undo. Tests cover a forced failure (an injected I/O error, or a pool exhausted mid-split).
2. **Undoing `CreateTree` queues the tree instead of destroying it.** It goes into the same
   queue `DROP` uses. The queued trees are destroyed after the `Abort` record (full
   rollback) or the statement rollback's last `Clr` is flushed. So no undo action ever frees
   pages, and every undo action stays idempotent. A crash in between leaks the pages, as
   with `DROP`. The `destroy` calls on failure paths in `ddl.rs` (the cleanup when
   `CREATE TABLE` or `CREATE INDEX` fails) are removed: undo owns that cleanup now.
3. **The log end is explicit and stale bytes can never be replayed.**
   - Every record's frame carries its own LSN (`len u32, crc32 u32, lsn u64, kind u8,
     body`). The CRC covers the LSN. Recovery stops at the first record whose LSN is not
     the expected next one.
   - Before recovery appends anything (its CLRs), it truncates the log durably to the end
     of the last complete mtr group (`set_len`, then `sync`). This drops a torn tail and
     any group missing its `MtrEnd`.
   - A checkpoint truncates the same way.
   - The file trait therefore has `set_len`. `SimFile` treats a `set_len` as pending until
     `sync`: a crash may keep the old length.
4. **Lock order: pool mutex → WAL mutex, and frame lock → pool mutex (as today).**
   - The WAL never takes a pool or frame lock.
   - `mtr.commit()` holds the WAL mutex only while it appends and gets the LSNs. It
     releases the mutex, then stamps the page LSNs (frame write locks) and unpins (pool
     mutex).
   - Eviction may call `wal.flush_to` (fsync) while holding the pool mutex. That is slow
     but safe, and Milestone 5 revisits it.
   - The pool stays `Sync`, and its multithreaded tests must keep passing.
5. **Open order.**
   1. Open the data file raw, and check only the magic and version in its first bytes.
      Sector 0 survives a tear. An empty data file passes this check.
   2. Open the log, creating it with a fresh header if it is missing. A missing `.wal`
      next to an existing file is taken as a clean shutdown; deleting it by hand is user
      error, as with InnoDB's redo log.
   3. Run recovery: replay the log, which can rebuild the header page from its image, then
      undo.
   4. Only then validate `page_count` and `free_list_head` against the file.
   5. Bootstrap if the header page is still all zeros, that is, a brand-new database. The
      bootstrap is a logged mtr, so a crash during it is recovered or redone.

   A v1 file is refused at step 1.

## Left to the builder

- Exact struct names and module split inside `crates/storage` (e.g. `wal/`, `mtr.rs`,
  `txn.rs`, `recovery.rs`, `io.rs`).
- Diff granularity (merging nearby changed ranges, e.g. gaps of 16 bytes or less, into one).
- The log buffer size and when it flushes on its own.
- How `SimFile` picks the subset of pending writes it keeps (seeded).
- Error variants and messages, except the v1-refusal text above.
