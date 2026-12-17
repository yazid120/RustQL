# Milestone 5a: Sessions and MVCC reads

Date: 2026-12-17. Branch: `milestone-5a-mvcc`, off `main` at 9ee8a53 (M4 merged).
Parent design: `2026-12-05-rustql-design.md`, milestone 5. Previous milestone:
`2026-12-09-milestone-4-durability-design.md`.

## Intent

RustQL is a learning and portfolio project: a MySQL-like DBMS in Rust in which every core
layer is hand-written, the InnoDB way. Milestone 5 (concurrency) was split in two at the
user's request:

- **5a (this document):** more than one session over one database; multi-version reads
  through undo-log version chains and read views; REPEATABLE READ and READ COMMITTED;
  purge. Writers are serialized by a single write lock.
- **5b (later):** row locks, locking reads, deadlock detection, B+tree latch crabbing,
  concurrent writers.

Why InnoDB-style: the point of the project is to learn how InnoDB actually does it. So the
old versions live where InnoDB keeps them, in undo pages inside the data file, reached
through a roll pointer stored in every row.

## Goals

1. A `Database` can be shared by several threads. Each connection is a `Session` with its own
   transaction state, autocommit flag and isolation level.
2. Plain `SELECT` is a *consistent read*: it sees the snapshot given by the transaction's
   read view and never blocks, and it is never blocked by a writer.
3. REPEATABLE READ (default) and READ COMMITTED, chosen with `SET [SESSION] TRANSACTION
   ISOLATION LEVEL ...` or `SET TRANSACTION ISOLATION LEVEL ...` (next transaction only).
4. Undo moves out of the WAL into redo-logged undo pages. Rollback, statement rollback,
   crash recovery and MVCC reads all use those pages.
5. Purge removes delete-marked rows, stale secondary-index entries and undo logs that no
   read view can need any more.
6. Everything from M1 to M4 keeps working: SQL behaviour, crash safety and the existing tests,
   rewritten where they assert on M4's internals.

## Non-goals (5a)

- Concurrent writers, row locks, `SELECT ... FOR UPDATE / LOCK IN SHARE MODE`, gap and
  next-key locks, deadlock detection: all 5b.
- B+tree latch crabbing: 5b. 5a uses one latch per tree.
- READ UNCOMMITTED and SERIALIZABLE: they parse, but are refused with ERROR 1235.
- `START TRANSACTION WITH CONSISTENT SNAPSHOT`, `START TRANSACTION READ ONLY`.
- A background purge thread. Purge runs inline, in steps you can see in tests.
- Fuzzy checkpoints. Because undo no longer lives in the log, a sharp checkpoint no longer
  needs "no active transaction" (see Checkpoints), so 5a doesn't need fuzzy ones.
- Wire protocol (M6). The CLI stays a single session.

## Anti-goals

- A reader that sees an uncommitted change, a change committed after its snapshot, or a
  row twice (through stale secondary-index entries).
- Purge removing a version, an index entry or an undo record that some open read view still
  needs.
- A reader holding a latch while it waits for something, or a reader waiting on a writer
  for longer than one B+tree operation.
- Crash-safety regressions: every M4 crash guarantee still holds with undo in pages.

## Constraints

- The storage crate keeps zero external dependencies, as does the rest of the workspace.
- Data format v3: v1 and v2 files are refused with the existing "unsupported format" error.
  `demo.db` must be recreated again.
- The build machine blocks `cargo`-built executables (Smart App Control). Verification on
  Windows is `cargo check` / `cargo clippy --all-targets`. The user runs `cargo test` under
  WSL. Write tests as usual; don't rely on running them here.
- Readers never block in 5a, so most isolation tests can interleave two sessions on one
  thread. Only tests of the write lock and the schema lock need threads, and those use
  short lock-wait timeouts.

## Approaches considered

Where old row versions live:

1. **Undo pages + roll pointers (chosen).** Each row carries `trx_id` and `roll_ptr`. The
   roll pointer leads into the transaction's undo log, kept in data-file pages and written
   through mtrs (so it's redo-logged). Rollback, recovery and version chains share that one
   source. It's how InnoDB works, which is why we chose it, and it lets the WAL become
   redo-only. The cost: M4's log-based undo, CLRs and their tests get replaced.
2. **Keep undo in the WAL; roll pointer = LSN.** Smaller change, but the log can't be
   truncated past any version an open read view might need. Checkpoints become hostage to
   long readers, and reading old versions means random reads in the log file. Rejected.
3. **Versions inside the tree (Postgres-like, a key per version).** No undo pages, but
   needs vacuum over every table, bloats the clustered index, and isn't InnoDB. Rejected.

How sessions share the storage, given no latch crabbing yet:

1. **One RwLock latch per tree, taken per B+tree operation (chosen).** Range iterators
   already re-seek, so they can drop the latch between batches. Crabbing is a drop-in
   change in 5b.
2. Latch crabbing now: belongs with concurrent writers, in 5b.

## Design

### Shape of the API

- `Database` owns the shared state: the buffer pool, the catalog, the transaction system and
  the locks. It is `Sync` and is **not** `Clone`.
- `Database::session(&self) -> Session<'_>`. A session *borrows* the database, so the borrow
  checker guarantees no session outlives `close` (which takes `self`), and no shutdown
  rules are needed for idle sessions. Multi-session tests use `std::thread::scope`. A
  `Session` is `Send` and owns: the autocommit flag, the session isolation level, the
  one-shot "next transaction" isolation level, and the open transaction (if any).
  (My call.)
- `Session::execute(&mut self, sql) -> Result<Vec<QueryResult>>` has today's statement loop
  (parse everything first, 64 MB worker stack, statement-level rollback).
- `Database::execute(&mut self, sql)` stays and runs on a default session the `Database`
  owns, so the existing tests and the CLI don't change. `Database::in_transaction` reports
  the default session. Dropping a session rolls back its open transaction; `close` rolls
  back the default session's, as in M4.
- **`autocommit = 0` now matches MySQL:** any statement, a plain `SELECT` included, opens a
  transaction that lasts until `COMMIT` or `ROLLBACK`, so under REPEATABLE READ every
  `SELECT` in it shares one snapshot (and the session holds the schema lock until it
  ends). This changes M4's behaviour, where a SELECT never began a transaction. The M4 test
  `autocommit_off_opens_a_transaction` is rewritten to the MySQL behaviour. With autocommit
  on, a `SELECT` outside `BEGIN` stays a one-statement transaction. (My call: MySQL parity
  is the project's goal.)
- The *broken* flag (failed commit or rollback) is per database: one failure breaks every
  session until reopen, as in M4.

### Transaction system (storage crate)

`TxnManager`'s single ambient transaction is replaced by an explicit handle.

- `pool.begin() -> Txn`. A `Txn` (an `Arc`'d state) owns: its id, its undo log (first and
  last page, and the position of its last record), its slot in the transaction table, and
  its list of trees to drop at commit.
- **Read-only transactions stay in memory**, as in InnoDB. `begin` writes nothing. At the
  transaction's *first write*, it gets its id (from the header's `next_txn_id`, in an mtr,
  as now), a transaction-table slot and an undo log. A transaction that never wrote
  commits or rolls back by dropping its read view: no mtr, no log flush. So an autocommit
  `SELECT` never writes to disk, and only writers count toward the 1637 limit. Visibility
  compares against the transaction's *current* id (none until its first write), so a view
  made before the first write still sees the transaction's own later changes.
  (My call.)
- B+tree write operations take the transaction explicitly, as `Option<&Txn>`. `None` means
  redo-only, as today (bootstrap, storage tests). This replaces "ask the pool for the
  ambient transaction".
- The pool keeps the set of active (writing) transaction ids, for read views, and the open
  read views, for purge, both under one mutex. That mutex is a leaf lock.

### Undo pages

- **Transaction table.** A new page, named from the header. It has a fixed number of slots;
  size the slot so the table holds at least 256. Each slot is either free, or holds an active
  transaction (id, first and last undo page). If every slot is taken, `begin` fails with
  ERROR 1637 (`Too many active concurrent transactions`).
- **History list.** A list of committed undo logs, ordered by commit, its head and tail
  named from the header (or the table page). Commit moves the transaction's undo log from
  its slot to the tail of the history list and frees the slot. Each log records its
  transaction's commit order number (`trx_no`, the next value of a persisted counter).
  *(Dropped in the implementation: writers are serialized by the write lock, so the history
  list's order is already commit order and purge needs no `trx_no`.)*
- **Undo log.** A chain of pages owned by one transaction. Records are appended; each
  record knows where the previous one in the same log starts, so the log can be walked
  backwards. A record holds:
  - the transaction id;
  - the tree's meta page id;
  - the operation, as in M4: `Put { key, old: Option<value> }`, `Del { key, old }`,
    `CreateTree`, plus the secondary-index bookkeeping purge needs (below);
  - for a versioned tree, `old` is the whole previous record, header included, so the
    old record's own `roll_ptr` continues the version chain.
- **Roll pointer.** 8 bytes: undo page id and offset of the record. 0 means "no older
  version": the row was created by this version's transaction.
- **Atomicity.** A B+tree change and its undo record are written in the same mtr, as M4
  did with the `Undo` log record, so they're atomic in the redo log.
- **Large records.** An undo record may be larger than one page (an old value up to the
  maximum row size). How it spans pages is the builder's call; it must stay readable through
  a roll pointer to its start.

### The WAL becomes redo-only

- The `Begin`, `Undo`, `Clr` and `Abort` log records and the log-walking rollback
  (`undo_chain`, CLRs) are removed. Transaction state lives in pages, which the redo log
  already protects.
- `Commit` stays as the record of the commit mtr: that mtr frees the slot and appends to the
  history list. Flushing the log through it is the durability point, with the same
  `FlushPolicy` as M4.
- **Rollback** walks the transaction's undo log backwards. Each step is one mtr that applies
  the inverse operation to its tree (logging no undo) *and* removes that record from the
  undo log (moves the log's end back, freeing an emptied page). A rollback interrupted at
  any point can therefore just be run again; that replaces CLRs. A full rollback ends by
  freeing the undo log and the slot.
- **Savepoints** (statement-level rollback) are positions in the transaction's undo log.
  `rollback_to(sp)` walks back to that position. The drop queue keeps M4's tagging rules,
  with undo positions in place of LSNs.
- **Recovery:** redo as in M4, then each slot still holding an active transaction is rolled
  back from its undo log. Then, since no read view survives a restart, the whole history
  list is purged before open returns.
- Commit or rollback failures still mark the database broken.

### Row format (versioned trees)

- Clustered-index trees (tables, keyed by primary key or hidden row id) are *versioned*.
  Their stored value is `[trx_id: 6 or 8 bytes][roll_ptr: 8][flags: 1][row bytes]`. The
  flags hold the delete mark. The builder picks the trx_id width.
- Secondary-index trees and catalog trees are *not* versioned. Their changes still get undo
  records, so rollback and recovery work, but there's no version header.
- `INSERT` of a key with no record: a new record, `roll_ptr` 0 (undo: `Put { old: None }`).
  `INSERT` over a delete-marked record (same key, deleted earlier): overwrite it with a new
  version whose `roll_ptr` points at an undo record holding the delete-marked one.
- `UPDATE`: replace the record with a new version (new `trx_id`, `roll_ptr` to the undo
  record holding the old version).
- `DELETE`: a new version with the delete mark set. The record stays in the tree until
  purge.
- A primary-key change (`UPDATE` of a PK column) is delete-mark of the old key plus insert
  of the new key, as in InnoDB.
- The user-visible row-size limit (4000 bytes today, see `errors.slt`) doesn't change. The
  B+tree's `MAX_ENTRY` grows by the version header's size to make room.
- An `INSERT` that overwrites a delete-marked record leaves that record's old secondary
  entries in place; they're stale entries like any other, noted in the undo record for
  purge.
- Versioned tree API (the builder names it): put a new version, delete-mark, read the
  latest record, and read the version visible to a read view.

### Secondary indexes

- An entry stays `index values ++ clustered key`, with an empty value. Entries carry no
  version and no delete mark.
- An `UPDATE` that changes an index's columns inserts the new entry and leaves the old one;
  `DELETE` leaves the row's entries. The undo record notes which old entries were left
  behind, so purge can find them.
- Every read through a secondary index (index scan, index lookup, index nested-loop join)
  fetches the clustered record, finds the version visible to the read view, and keeps the
  row only if it exists, isn't delete-marked, and its index values equal the entry's. So
  stale entries are never returned, and a row matches at most one entry (entries are unique
  per (values, clustered key)).
- `UNIQUE` checks look at the *latest* clustered version of each matching entry. Writers are
  serialized, so that version is either committed or the writer's own. Any matching entry
  whose latest version is live and has those values is a duplicate (ERROR 1062, as today).
- Rollback undoes index changes from their undo records, as today.

### Read views and visibility

- A read view holds: `creator` (the transaction's own id), `low` (the smallest id active
  when the view was made), `high` (the next id to be assigned at that moment), and the
  sorted ids active at that moment (minus `creator`).
- A version with `trx_id` t is visible iff `t == creator`, or `t < low`, or
  (`t < high` and t not among the active ids).
- To read a row: start from the latest record. While its `trx_id` isn't visible, follow
  `roll_ptr` to the undo record and take its `old` record. A `roll_ptr` of 0 (or an
  `old: None`) means the row doesn't exist for this view. A visible version that is
  delete-marked also means the row doesn't exist.
- **REPEATABLE READ:** the transaction's view is made at its first consistent read and kept
  until it ends, as in MySQL. **READ COMMITTED:** a new view for each statement.
- **Autocommit reads** run in a short transaction with a view for that statement.
- **Writes in 5a** (`UPDATE` / `DELETE` row selection, `INSERT` duplicate checks) read the
  *latest* version, not the snapshot, as InnoDB's current reads do. Since only one writer
  exists, the latest version is committed or the writer's own. So under REPEATABLE READ an
  `UPDATE` may change rows its own earlier `SELECT` didn't see, as in MySQL. A test should
  pin this down.

### Locks

Two locks in 5a, both with a lock-wait timeout:

- **Write lock.** A transaction takes it (exclusive) before its first write: an
  INSERT/UPDATE/DELETE statement, including one that turns out to change no rows. It keeps
  it until commit or rollback. A second writer waits.
- **Schema lock.** Each transaction takes it shared before its first statement that touches
  a table, and keeps it until it ends. DDL commits the session's open transaction (as in
  M4), then takes it exclusive, which waits for every other open transaction to end. Lock
  order: schema lock, then write lock.
- A wait longer than the timeout fails the *statement* with ERROR 1205 (`Lock wait timeout
  exceeded; try restarting transaction`). As in MySQL's default, the statement is rolled
  back but the transaction stays open.
- The timeout defaults to 50 s (`innodb_lock_wait_timeout`'s default). It's a database
  option, which tests set short. `SET innodb_lock_wait_timeout = n` is optional; builder's
  call.
- There's no deadlock detection in 5a. With the ordering above and DDL committing first,
  a cycle can't form between these two locks. Waits are bounded by the timeout anyway.

### Tree latches

- Each open tree (by meta page id) has one `RwLock` latch, kept in a registry in the pool.
  Every B+tree read operation takes it shared, every write exclusive, for the length of
  that one operation (including splits and merges).
- Range iterators drop the latch between batches and re-seek, which M1 already supports.
  A reader never holds a tree latch across a call back into the engine.
- **Version-chain walks happen under the tree's shared latch.** A rollback step changes
  the tree and removes its undo record in one mtr under the tree's exclusive latch, so
  without this a reader holding a copied record could follow its roll pointer into an
  undo record that rollback has just freed, or that a later append has reused, and get a
  wrong answer with no error. So the storage crate resolves the visible version while it
  still holds the shared latch: `get` and each range-iterator batch take a read view and
  return visible rows only. The engine never sees roll pointers. The latch is held
  across undo-page reads, which may go to disk; that's I/O, not waiting on a lock, so it's
  allowed. An undo record for tree A is only removed under A's exclusive latch, and its
  space can't be reused before then, so this is sufficient. (My call; it settles a gap the
  first draft had.)
- Lock order: schema lock → write lock → tree latch → pool mutex → frame lock → WAL mutex.
  The txn-system mutex is a leaf. Disk I/O under the pool mutex remains (5b).

### Purge

- The history list is ordered by commit. Its head log, from transaction T, can be purged
  once every open read view sees T (that is, no view needs anything older than T's
  changes). Purge works from the head and stops at the first log it can't purge yet.
- For each record of a purgeable log, in order:
  - Versioned tree, delete-marked row: if the latest record is still the delete-marked
    version T wrote, remove it physically, together with the secondary entries for its
    values.
  - Secondary entries T left behind with values *v*: remove the entry if no version of that
    row from T's onward (the latest record and its chain back to T's version) has values
    *v*. Then nothing that can still be read needs it.
  - Everything else: nothing to do.
- Then free the log's pages and unlink it from the history list. Each step is an mtr; a
  crash mid-purge leaves a state purge can resume (for example, unlink last, and make each
  step idempotent).
- **Purge holds the write lock.** Its checks ("the latest record is still the version T
  wrote") are check-then-act, so no writer may run alongside it. It only ever *tries* the
  lock: if another writer holds it, purge skips this round. That writer's commit will
  purge later. So purge never waits and never fails a statement with 1205.
- **When:** after each commit (read-only commits too, since ending a read view is often
  what makes a log purgeable), the committing session runs a bounded purge step (the size
  is the builder's call), if it can take the write lock. `Database::purge()` runs it to the end (for tests). Open runs it
  to the end after recovery. DDL runs it to the end while holding the schema lock
  exclusively, before it changes anything. Since no other transaction is open, every log is
  purgeable then. This also guarantees purge never meets an undo record of a tree that
  `DROP` has destroyed and whose pages were reused.
- `CREATE INDEX` builds from the latest versions after that full purge, so it never sees
  delete-marked rows.

### Checkpoints

M4 refused a checkpoint while a transaction was active, because the log held its undo. Now
undo is in pages, so a sharp checkpoint only needs no mtr in progress. A pool-wide gate
(mtrs share it, checkpoint takes it exclusively) gives that. The checkpoint trigger stays
as in M4.

### AUTO_INCREMENT

Writers are serialized, so M4's "rollback restores the counter" still works. Keep it; 5b
will revisit (MySQL doesn't roll back the counter).

### SQL surface

- `SET [SESSION] TRANSACTION ISOLATION LEVEL {REPEATABLE READ | READ COMMITTED}`: session
  default. `SET TRANSACTION ISOLATION LEVEL ...`: next transaction only. MySQL refuses
  that one inside an open transaction with ERROR 1568; do the same.
- `READ UNCOMMITTED` and `SERIALIZABLE` parse, and fail with ERROR 1235 (`This version of
  RustQL doesn't yet support '<level>'`).
- A malformed `SET` stays a parse error, as in M4.

### Tests

- **Storage:** undo-log append and backward walk across pages; rollback and partial rollback
  idempotent under crash injection (the M4 crash harness, retargeted); version chains;
  visibility rules (table-driven); purge correctness, including "a view opened before a
  commit keeps seeing the old version after purge runs"; transaction-table full → 1637;
  readers concurrent with a writer on one tree (threads).
- **Engine:** two sessions interleaved on one thread for: snapshot isolation under RR,
  per-statement snapshots under RC, own changes visible, no dirty reads, a deleted row
  still visible to an older view, index scans returning neither stale nor duplicate rows
  after indexed-column updates, UNIQUE checks against latest versions, an UPDATE under RR
  touching rows its snapshot didn't see. Threads for write-lock and schema-lock waits and
  1205 timeouts. Crash injection over SQL with two sessions.
- **slt:** the runner gains `connection <name>` lines; every later record runs on that
  named session, created on first use. A new `mvcc.slt`. All existing slt files pass
  unchanged.

## Decided by the user

- Split M5 into 5a and 5b; build 5a first.
- 5a scope: sessions, undo pages, MVCC reads with read views (RR and RC), purge; writers
  serialized by one write lock.
- InnoDB-style undo pages, hidden `trx_id` / `roll_ptr` on every row, data format v3.

## Left to the builder

- Page layouts of the transaction table, undo pages and history list; header fields.
- `trx_id` width; how undo records span pages; purge batch size.
- Internal names and module split (e.g. a `undo.rs` and an `mvcc.rs` in storage).
- Whether `SET innodb_lock_wait_timeout` is supported.
- How the engine's executor operators are reworked to take the read view.
