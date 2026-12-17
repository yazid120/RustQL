# Milestone 5a: Sessions and MVCC Reads Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** several sessions share one database. Plain `SELECT`s are consistent reads through
undo-page version chains and read views (REPEATABLE READ / READ COMMITTED), and purge
cleans up behind them. Writers are serialized by one write lock.

**Architecture:**
- Undo moves out of the WAL into redo-logged undo pages: a transaction-system page with
  slots and a history list, plus per-transaction undo logs. The WAL becomes redo-only.
- The ambient transaction becomes an explicit `Txn` handle.
- Clustered-index trees store versioned records (`trx_id | roll_ptr | flags | row`).
- The storage crate resolves the visible version under a per-tree latch, and runs purge
  through an engine-supplied hook.
- The engine splits `Database` (shared) from `Session` (per connection). It adds a schema
  lock and a write lock with timeouts, and the `SET TRANSACTION ISOLATION LEVEL` statement.

**Tech Stack:** Rust 2024 workspace, no external crates.

**Spec:** `docs/superpowers/specs/2026-12-17-milestone-5a-mvcc-design.md`. Read it whole,
including the paragraphs marked "My call": they settle gaps the first draft had.

## Global Constraints

- Zero external crates, dev-dependencies included. No build scripts or proc macros.
- Every commit passes:
  - `cargo check --workspace --all-targets`;
  - `cargo clippy --workspace --all-targets -- -D warnings`;
  - `cargo fmt --check`.
- cargo is at `$HOME/.cargo/bin` (not on PATH): `export PATH="$HOME/.cargo/bin:$PATH"`.
- Windows Smart App Control blocks cargo-built test executables (os error 4551). Try
  `cargo test -p <crate> --target-dir <fresh dir>` once or twice. If it is still blocked,
  report which binaries ran and which did not, and stop there. Never claim an unrun test
  passed. The user runs the full suite under WSL.
- Don't touch the untracked `demo.db`, `demo.db.wal` and `test.sql` in the repo root.
- Data format version 3. Versions 1 and 2 are refused with `Error::OldFormat(n)`, whose
  text is `database file format {n} is from an older RustQL; recreate it`.
- New header field: `trx_sys` (u64, the transaction-system page id) at 44..52. `HDR_LEN`
  becomes 52.
- Versioned record header: `trx_id` u64 LE | `roll_ptr` u64 LE | `flags` u8 (bit 0 =
  delete-marked). That's 17 bytes (`VERSION_HDR`). The B+tree's `MAX_ENTRY` becomes
  `4000 + VERSION_HDR`. The engine's user-visible row limit stays 4000 bytes (ERROR 1118
  text unchanged).
- `RollPtr` is a u64: `page_id << 16 | offset`. 0 means "no older version".
- At least 256 transaction-table slots. Running out is `Error::TooManyTransactions`, which
  the engine maps to `ERROR 1637: Too many active concurrent transactions`.
- No undo record spans pages. The largest record is a key of at most 1024 bytes plus an old
  record of at most `MAX_ENTRY` bytes plus a fixed header, so it fits one page. A record
  that doesn't fit in the current undo page starts a new page.
- Lock order: schema lock → write lock → catalog mutex → tree latch → checkpoint gate →
  frame lock → pool mutex → WAL mutex (as `buffer.rs` documents; the pool never blocks on a
  frame lock while holding its mutex). The txn-system mutex is a leaf.
- Error texts, copied from MySQL with "MySQL" replaced by "RustQL":
  - 1205: `Lock wait timeout exceeded; try restarting transaction`;
  - 1235: `This version of RustQL doesn't yet support '<LEVEL>'`, where `<LEVEL>` is
    `READ UNCOMMITTED` or `SERIALIZABLE`;
  - 1568: `Transaction characteristics can't be changed while a transaction is in
    progress`.
- The default lock-wait timeout is 50 s. Set it with
  `Database::set_lock_wait_timeout(&self, Duration)`.
- Commit messages end with `Co-Authored-By: Claude Opus 5.5 <noreply@anthropic.com>`. Use
  the implementer's actual model name in that trailer if it differs.

## Review Focus

The input classes the spec implies, where a bug would bite a user hardest, most likely
first. Each one has a pinning test in the task named.

1. A long range scan running while the writer splits pages, or rolls back changes to the
   same table. Each row should come back exactly once, as of the snapshot. (Task 3,
   `scan_during_writer_splits_and_rollback`)
2. A row updated dozens of times by separate transactions while an old view is open, so
   its chain crosses several undo pages. The old view should still read its version.
   (Task 3, `long_chain_across_undo_pages`)
3. A statement fails inside a transaction that already has a read view. Its partial
   changes should vanish from the session's own reads, and earlier statements' changes
   should stay. (Task 6, `failed_statement_inside_snapshot_txn`)
4. A session dropped mid-transaction (also on a panicking thread). Its changes should be
   rolled back and its locks released, and other sessions should proceed without waiting
   out a timeout. (Task 5, `dropped_session_releases_everything`)
5. A crash with delete-marked rows and undo history on disk. Reopening should recover,
   purge everything, and leave the trees passing `check_invariants` with only live rows.
   (Task 7, `crash_with_history_then_reopen_purges`)

---

## File structure

Storage (`crates/storage/src`):
- `undo.rs` (new): undo records, `RollPtr`, undo-log pages (append, read, pop, free), and
  the transaction-system page (slots and history list).
- `txn.rs` (rewritten): the `Txn` handle, savepoints, the drop queue, commit and rollback,
  and the in-memory txn system (active ids, registered read views).
- `mvcc.rs` (new): `ReadView`, `Snapshot`, `ReadMode`, the version-header codec, and the
  visible-version walk.
- `purge.rs` (new): the `IndexKeys` hook and the purge loop.
- `btree/mod.rs`: explicit-transaction writes, versioned operations, the tree latch, and
  visibility-filtered iteration.
- `wal.rs`, `recovery.rs`, `buffer.rs`, `mtr.rs`, `disk.rs`: redo-only log, the new
  recovery tail, the checkpoint gate, and format v3.

Engine (`crates/engine/src`):
- `session.rs` (new): `Session`, `SessionState`, and the `Exec` context the statement
  methods move onto.
- `locks.rs` (new): `SchemaLock` and `WriteLock`.
- `database.rs`: the shared state; the statement loop moves to `Exec`.
- `dml.rs`, `ddl.rs`, `index.rs`, `query/exec.rs`, `catalog.rs`: versioned writes, reads
  through a `ReadMode`, the secondary-index recheck, and explicit `Txn`.
- `mvcc_tests.rs` (new): multi-session tests.
- `tests/slt.rs`, `tests/slt/mvcc.slt` (new).

SQL: `crates/sql/src/{ast,parser}.rs`: `SET [SESSION] TRANSACTION ISOLATION LEVEL`.

---

### Task 1: Format v3, transaction-system page, undo logs

**Files:**
- Create: `crates/storage/src/undo.rs`
- Modify: `crates/storage/src/disk.rs` (v3, `HDR_TRX_SYS`), `crates/storage/src/error.rs`
  (`TooManyTransactions`, `OldFormat` for 2), `crates/storage/src/buffer.rs` (create the
  trx-sys page at bootstrap; `trx_sys()` accessor), `crates/storage/src/lib.rs`

**Interfaces:**
- Produces (all `pub(crate)` unless noted; in `undo.rs`):
  - `pub struct RollPtr(pub u64)`, with `RollPtr::NONE`, `fn page(self) -> PageId`, and
    `fn offset(self) -> u16`.
  - `pub enum UndoOp`, moved from `wal.rs`:
    - `Put { key, old: Option<Vec<u8>> }`, `Del { key, old: Vec<u8> }`, `CreateTree`;
    - `Version { key: Vec<u8>, old: Option<Vec<u8>> }`. `old` is the whole previous
      versioned record, header included; `None` means the key had no record.
    - `LeftEntry { table: PageId, row_key: Vec<u8>, entry: Vec<u8> }`. The record's `tree`
      is the secondary index; rollback ignores it, purge consumes it.
  - `struct UndoRec { txn: u64, tree: PageId, prev: RollPtr, op: UndoOp }`. `prev` is the
    previous record in the same log.
  - `#[derive(Clone, Copy)] struct UndoLog { first: PageId, last: RollPtr, count: u64 }`.
  - `fn append(mtr: &Mtr, log: &mut Option<UndoLog>, rec: &UndoRec) -> Result<RollPtr>`.
    It creates the log's first page when `log` is `None`, and sets `rec.prev` from
    `log.last` (the caller's `prev` is ignored).
  - `fn read(pool: &BufferPool, ptr: RollPtr) -> Result<UndoRec>`.
  - `fn pop(mtr: &Mtr, log: &mut UndoLog) -> Result<UndoRec>` removes the last record.
    When the last page empties, it frees that page (never the first page).
  - `fn free_log(pool: &BufferPool, log: UndoLog) -> Result<()>` frees every page, in
    batches of at most 16 frees per mtr, the first page last.
  - Trx-sys page:
    - `fn create_trx_sys(mtr: &Mtr) -> Result<PageId>`;
    - `fn claim_slot(mtr, sys: PageId, txn: u64, log: UndoLog) -> Result<usize>`;
    - `fn update_slot(mtr, sys, slot, log)`;
    - `fn free_slot(mtr, sys, slot)`;
    - `fn active_slots(pool, sys) -> Result<Vec<(usize, u64, UndoLog)>>`;
    - `fn history_push(mtr, sys, txn: u64, log: UndoLog)`;
    - `fn history_head(pool, sys) -> Result<Option<(u64, UndoLog)>>`;
    - `fn history_pop(mtr, sys) -> Result<()>`.
    - Page layouts are the builder's call. The history link lives in the log's first page.
  - `BufferPool::trx_sys(&self) -> PageId`.

- [ ] **Step 1: Write the failing tests** (in `undo.rs`'s test module, over the existing
  `test_util` pool helpers):
  - `append_read_roundtrip_all_ops`: append one record of each `UndoOp` variant. For each
    returned ptr, `read(ptr) == rec` with `prev` chained (the first is `RollPtr::NONE`).
  - `log_spans_pages_and_pops_back`: append 40 `Version` records with 1000-byte `old`, so
    the log spans more than one page. `pop` all 40, checking they come back in reverse.
    After that, `log.count == 0` and the pool's free list has every page but the first.
  - `largest_record_fits`: a `Version` with a 1024-byte key and `old` of `MAX_ENTRY` bytes
    appends without error.
  - `slots_claim_free_and_exhaust`: claim 256 slots, and all succeed. Keep claiming until
    `Err(Error::TooManyTransactions)`. Free one, and the next claim succeeds.
    `active_slots` lists exactly the claimed ones.
  - `history_fifo`: push logs for txns 5, 7, 9. `history_head` gives 5, then after
    `history_pop` 7, then 9, then `None`.
  - `old_formats_refused`: a header with version 1 gives `Error::OldFormat(1)`, version 2
    gives `Error::OldFormat(2)`, and the error text is exactly as in Global Constraints.
- [ ] **Step 2: Run** `cargo test -p rustql-storage undo` (see Global Constraints). Expected:
  compile failure, `undo` not found.
- [ ] **Step 3: Implement `undo.rs`**, the v3 header (`HDR_TRX_SYS` at 44, `HDR_LEN` 52,
  `FORMAT_VERSION` 3), and creating the trx-sys page when a new file is bootstrapped.
  Items not used outside tests yet may carry `#[cfg_attr(not(test), allow(dead_code))]`
  until Task 2.
- [ ] **Step 4: Run** the storage tests. Expected: the new tests pass, and every existing
  test still passes.
- [ ] **Step 5: Commit** `feat(storage): format v3, transaction-system page and undo logs`.

### Task 2: Explicit `Txn`, undo through pages, redo-only WAL

This task replaces M4's ambient transaction and log-based undo in one step, so the
workspace keeps building. The engine switches to the explicit handle with no change in
behaviour.

**Files:**
- Modify: `crates/storage/src/txn.rs` (rewrite), `wal.rs` (remove `Begin`, `Undo`, `Clr`,
  `Abort`; `Commit { txn }` loses `prev`), `recovery.rs`, `buffer.rs` (checkpoint gate,
  `checkpoint` no longer refuses during a transaction), `mtr.rs` (an mtr holds the gate
  shared), `btree/mod.rs`, `lib.rs`, `tests/crash.rs`, `src/test_util.rs`
- Modify (engine): `database.rs`, `catalog.rs`, `ddl.rs`, `dml.rs`, `index.rs`,
  `crash_tests.rs`, `test_util.rs`

**Interfaces:**
- Consumes: Task 1's `undo` API.
- Produces (storage, `pub`):
  - `BufferPool::begin(self: &Arc<Self>) -> Txn`, which does no I/O.
  - `Txn`:
    - `id(&self) -> Option<u64>`: `None` until the first write. At the first write, one
      mtr assigns the id from `next_txn_id`, claims a slot and starts the undo log.
    - `savepoint(&self) -> Savepoint`;
    - `drop_tree_at_commit(&self, meta: PageId)`;
    - `commit(self) -> Result<()>`;
    - `rollback(self) -> Result<()>`;
    - `rollback_to(&self, sp: Savepoint) -> Result<()>`;
    - `has_writes(&self) -> bool`.
    - `Txn` is `Send`; its state sits behind a leaf mutex. `Drop` of an unfinished `Txn`
      rolls back as best it can and ignores errors.
  - `Savepoint(pub(crate) u64)`: the undo record count when it was taken. Drop-queue
    entries are tagged with it.
  - `BTree::create(pool, txn: Option<&Txn>)`, `BTree::insert(&mut self, txn: Option<&Txn>,
    key, value)`, `BTree::delete(&mut self, txn: Option<&Txn>, key)`. With `Some`, the
    mtr also appends the undo record (`Put` / `Del` / `CreateTree`). With `None`, it is
    redo-only.
  - Commit: one mtr that frees the slot and pushes the log on the history list, carrying
    `Record::Commit { txn }`. Flush it per `FlushPolicy`, then destroy the drop queue, then
    `maybe_checkpoint`. A transaction that never wrote commits with no I/O.
  - Rollback: pop records one mtr at a time, each applying its inverse (logging no undo):
    - `Put { old: None }` deletes;
    - `Put { old: Some(v) }` and `Del` put the value back;
    - `Version { old: None }` deletes the key; `Version { old: Some(r) }` puts `r` back;
    - `CreateTree` queues the tree for destruction after the rollback;
    - `LeftEntry` does nothing.
    - A full rollback then frees the log and slot in one mtr, and flushes the log.
- Produces (engine): `Database` gains `txn: Option<Txn>`. Every former ambient call passes
  `self.txn.as_ref()`. `Catalog::put/put_raw/remove` take `txn: Option<&Txn>`.

- [ ] **Step 1: Rewrite the storage transaction tests** in `txn.rs` and `recovery.rs`,
  replacing the WAL-walk tests (`undo_chain`, CLR) with:
  - `read_only_txn_does_no_io`: `begin` then `commit` leaves `wal.end_lsn()` unchanged, and
    `id()` stays `None`.
  - `first_write_assigns_id_and_slot`: after one `insert(Some(&t))`, `t.id() == Some(n)`
    and `active_slots` holds it.
  - `rollback_restores_every_op`: puts (fresh and over an existing key), deletes and a
    `CreateTree`. After `rollback`, the trees equal their pre-transaction contents, the new
    tree's pages are freed, and no slot is in use.
  - `rollback_to_savepoint_keeps_earlier_work` and `drop_queue_respects_savepoints` (M4's
    drop-queue cases, retagged by record count).
  - `rollback_resumes_after_failure`: inject an I/O error midway through `rollback`
    (`SimFile`), then retry it on a fresh `Txn` via recovery. The final state is as before
    the transaction.
  - `checkpoint_during_open_txn_then_crash`: begin, write, `checkpoint()` (now allowed),
    crash, reopen. The write is gone and the history list is empty.
  - `commit_moves_log_to_history`: after commit, `history_head` names the txn.
- [ ] **Step 2: Retarget `tests/crash.rs`** (the storage crash-injection property test) to
  the explicit `Txn` API. It must still check "committed survives, uncommitted vanishes"
  for every crash point.
- [ ] **Step 3: Run the storage tests.** Expected: compile failures, since the new API is
  missing.
- [ ] **Step 4: Implement** the storage changes listed in Interfaces. Recovery becomes:
  open, redo (as in M4, with transaction records ignored except `Commit`), then roll back
  each `active_slots` entry from its log. Nothing else.
  The checkpoint gate is an `RwLock<()>` in the pool: `Mtr` holds a read guard for its
  life, and `checkpoint` takes the write guard.
- [ ] **Step 5: Switch the engine** to the explicit `Txn`, with behaviour unchanged.
  `run_in_txn` keeps its rules, using `self.txn` in place of `pool.in_txn()` and friends.
- [ ] **Step 6: Run** `cargo test -p rustql-storage` and `cargo test -p rustql-engine`
  (unit, slt, crash tests). Expected: all pass, including every existing slt file
  unchanged.
- [ ] **Step 7: Commit** `refactor: explicit Txn handle; undo in pages; redo-only WAL`.

### Task 3: Versioned records, read views, tree latches

**Files:**
- Create: `crates/storage/src/mvcc.rs`
- Modify: `crates/storage/src/btree/mod.rs`, `btree/node.rs` (`MAX_ENTRY`), `txn.rs`
  (active ids, view registry, `snapshot`, `leave_entry`), `buffer.rs` (latch registry),
  `lib.rs`

**Interfaces:**
- Produces (`pub`):
  - `ReadView { low: u64, high: u64, active: Vec<u64> }`, made by
    `BufferPool::read_view(&self) -> Arc<ReadView>`. The pool keeps a `Weak` to it for
    purge. `fn sees(&self, trx: u64, own: u64) -> bool` is `trx == own && own != 0 ||
    trx < low || (trx < high && active.binary_search(&trx).is_err())`.
  - `Snapshot { view: Arc<ReadView>, own: Arc<AtomicU64> }`, from
    `Txn::snapshot(&self, view: Arc<ReadView>) -> Snapshot`. `own` is the txn's id cell
    (0 until the first write), so writes after the view was made are still the txn's own.
  - `#[derive(Clone)] enum ReadMode { Latest, Snapshot(Snapshot) }`. `Latest` is the
    newest record, skipped if delete-marked.
  - `BufferPool::tree_latch(&self, meta: PageId) -> Arc<RwLock<()>>`. `BTree::open/create`
    fetch it once. Every read operation, and every `RangeIter` batch fill, holds it shared;
    every write holds it exclusive for the whole operation, including the rollback of a
    record against that tree.
  - Versioned operations on `BTree`:
    - `put_version(&mut self, txn: &Txn, key: &[u8], row: &[u8]) -> Result<()>`: writes a
      new live version. Its undo is `Version { old }`.
    - `delete_mark(&mut self, txn: &Txn, key: &[u8]) -> Result<bool>`: false if there is
      no live latest version.
    - `get_row(&self, key: &[u8], mode: &ReadMode) -> Result<Option<Vec<u8>>>`: the row
      bytes of the visible, live version.
    - `rows(&self, start: Bound<&[u8]>, end: Bound<&[u8]>, mode: ReadMode) ->
      Result<RowIter>`: an iterator of `Result<(Vec<u8>, Vec<u8>)>` (key, row bytes). It
      resolves visibility under the shared latch, while filling each batch.
  - `Txn::leave_entry(&self, index: PageId, table: PageId, row_key: &[u8], entry: &[u8])
    -> Result<()>` appends a `LeftEntry` undo record in its own mtr. It counts as a write.
  - `pub(crate) fn versions_from(pool, latest: &[u8]) -> impl Iterator<Item =
    Result<(u64 trx, bool deleted, Vec<u8> row)>>` in `mvcc.rs`: walks a chain from the
    latest record backwards. Task 4 uses it.

- [ ] **Step 1: Write the failing tests** (`mvcc.rs` and `btree` test modules):
  - `visibility_table`: a table of `(low, high, active, own, trx, expected)` rows covering
    every branch of `sees`. Include own id 0 never matching trx 0, and an active id that is
    `>= high`.
  - `snapshot_sees_old_version`: T1 commits row `k=a`. Take view V. T2 updates it to `b`
    and commits. `get_row(k, V) == a`, and `get_row(k, Latest) == b`.
  - `uncommitted_invisible_own_visible`: T2 is active and puts `k=c`. Another view sees
    `b`; T2's own snapshot (made *before* its write) sees `c`.
  - `delete_mark_hides_row_from_new_views_only`.
  - `insert_over_delete_marked_chains_back`: after delete (committed) and re-insert, an old
    view still sees the original row; a view between the two sees nothing.
  - `rollback_of_version_restores_record`: the latest record is byte-identical to the
    pre-txn one.
  - `long_chain_across_undo_pages` (Review Focus 2): 60 committed txns each rewrite `k`
    with a 900-byte row, with a view opened after the 3rd. The view reads the 3rd's row.
  - `scan_during_writer_splits_and_rollback` (Review Focus 1): 2000 rows. A reader thread
    scans `rows(.., Snapshot)` while a writer thread inserts 2000 more keys between the
    existing ones (forcing splits) and then rolls back. The reader sees exactly the
    original 2000, in order, once each. Repeat 20 times.
  - `max_row_still_fits`: a 4000-byte key+row through `put_version` is accepted.
- [ ] **Step 2: Run them.** Expected: compile failure.
- [ ] **Step 3: Implement.** Make `RangeIter` re-seek as now. When a batch is filled
  through `rows`, each record's version is resolved before the latch is dropped. The txn
  system's active-id set gains a txn at id assignment and loses it at commit or rollback.
- [ ] **Step 4: Run** the storage tests. Expected: all pass.
- [ ] **Step 5: Commit** `feat(storage): versioned records, read views and tree latches`.

### Task 4: Purge

**Files:**
- Create: `crates/storage/src/purge.rs`
- Modify: `crates/storage/src/lib.rs`, `txn.rs` (horizon)

**Interfaces:**
- Consumes: `versions_from`, `history_head/pop`, `free_log`, the read-view registry.
- Produces (`pub`):
  - `trait IndexKeys { fn entry_key(&mut self, index: PageId, row: &[u8], row_key: &[u8])
    -> Result<Vec<u8>>; }`: the secondary entry a row version would have.
  - `BufferPool::purge(self: &Arc<Self>, max_logs: usize, keys: &mut dyn IndexKeys) ->
    Result<usize>`: the number of logs purged. The caller must guarantee that no writer
    runs concurrently (in the engine, by holding the write lock).
  - `BufferPool::purge_all(self: &Arc<Self>, keys: &mut dyn IndexKeys) -> Result<()>`.
  - `BufferPool::history_len(&self) -> Result<usize>` (for tests).
- Rules, from the spec's Purge section:
  - The head log of txn T is purgeable iff every live registered view `sees(T, 0)`.
  - For each record, in append order:
    - `Version` whose current latest record of `key` in `tree` is delete-marked with
      `trx_id == T`: delete the key physically, redo-only, under the tree's exclusive
      latch.
    - `LeftEntry { table, row_key, entry }`: walk `versions_from` the latest record of
      `row_key` in `table`, up to and including the newest version with `trx == T`. If no
      version on that walk has `keys.entry_key(tree, row, row_key) == entry` (delete-marked
      versions count), delete `entry` from `tree`. A missing row means delete.
    - Anything else: nothing.
  - Then free the log and pop it from the history list. A crash at any point must leave
    no history entry naming a freed page. A purge that is run again must be correct.
    Leaking pages on a crash is acceptable.

- [ ] **Step 1: Write the failing tests** (`purge.rs`, using a test `IndexKeys` that maps
  a row to its first byte plus the row key):
  - `purge_waits_for_views`: T deletes a row and commits while view V (older than T) is
    open. `purge` purges 0, and V still reads the row. Drop V: purge purges 1, the key is
    physically gone, and `history_len() == 0`.
  - `left_entry_removed_only_when_unneeded`: row `k` updated `a → b → a` by three txns,
    with matching index entries managed by the test. After `purge_all`, entry `a` is kept
    (the current version has it) and entry `b` is removed.
  - `left_entry_kept_for_newer_unpurged_version`: as in the spec's T1/T2 example, the
    entry needed by a newer version survives purging the older log.
  - `reinserted_key_not_removed`: delete then re-insert the same key in a later txn. Purging
    the delete leaves the live row.
  - `purge_crash_resumes`: crash-inject at every mtr of a `purge_all` over 50 logs. Reopen,
    `purge_all` again, and the result equals an uncrashed run; `check_invariants` passes.
- [ ] **Step 2: Run them.** Expected: compile failure.
- [ ] **Step 3: Implement `purge.rs`.**
- [ ] **Step 4: Run** the storage tests. Expected: all pass.
- [ ] **Step 5: Commit** `feat(storage): purge of history, delete-marked rows and stale entries`.

### Task 5: Sessions and locks

**Files:**
- Create: `crates/engine/src/session.rs`, `crates/engine/src/locks.rs`
- Modify: `crates/engine/src/database.rs`, `lib.rs`, and every `impl Database` statement
  method (`dml.rs`, `ddl.rs`, `index.rs`, `query/*`): they move to `impl Exec<'_>`.
- Test: `crates/engine/src/mvcc_tests.rs`

**Interfaces:**
- Produces:
  - `pub struct Database { shared: Shared, default: SessionState }`, `Sync`, not `Clone`.
    `Shared` holds the pool, `Mutex<Catalog>`, name, `broken: AtomicBool`, `SchemaLock`,
    `WriteLock`, the lock timeout, and the session-id counter.
  - `pub struct Session<'db> { shared: &'db Shared, state: SessionState }` (`Send`), from
    `Database::session(&self) -> Session<'_>`. It has `execute(&mut self, sql) ->
    Result<Vec<QueryResult>>` and `in_transaction(&self) -> bool`. `Drop` rolls back its
    txn and releases its locks.
  - `pub(crate) struct Exec<'a> { shared: &'a Shared, st: &'a mut SessionState }`. The
    statement loop and all statement methods live here. `Database::execute(&mut self)` and
    `Session::execute` both build one. The 64 MB worker thread stays.
  - `SessionState`: id, autocommit, isolation (session and next), `txn: Option<Txn>`,
    `view`, `holds_schema: bool`, `holds_write: bool`.
  - `locks.rs`:
    - `SchemaLock` has `lock_shared(owner: u64, timeout) -> Result<()>`,
      `lock_exclusive(owner, timeout)`, `unlock_shared(owner)` and
      `unlock_exclusive(owner)`. It's built on `Mutex` + `Condvar`. An exclusive waiter
      blocks new shared requests from *other* sessions, so DDL isn't starved.
    - `WriteLock` has `lock(owner, timeout)`, `try_lock(owner) -> bool` and
      `unlock(owner)`.
    - A timeout gives `ERROR 1205`.
  - Rules (spec, Locks):
    - Each Read/Write statement takes schema-shared if the txn doesn't hold it, and keeps
      it to txn end.
    - Each Write statement takes the write lock if not held, and keeps it to txn end.
    - DDL commits the open txn, takes schema-exclusive then the write lock, runs, commits,
      and releases both. (Task 6 adds a `purge_all` step after the locks are taken.)
    - A 1205 rolls back only the statement; the txn stays open.
    - Every Read statement now runs in a `Txn` (read-only: no I/O), so it can hold the
      schema lock. With autocommit on and no open txn, that txn ends with the statement.
  - Reads in this task still see the latest records (MVCC comes in Task 6). So the tests
    here cover locking and session plumbing, not isolation.
  - `Database::set_lock_wait_timeout(&self, Duration)`.
  - `Database::close(self)` rolls back the default session's txn, then closes the pool as
    in M4.

- [ ] **Step 1: Write the failing tests** in `mvcc_tests.rs`:
  - `sessions_have_own_state`: A `SET autocommit = 0` and writes; B's `in_transaction()` is
    false and B's autocommit write commits on its own.
  - `second_writer_waits_then_proceeds` (threads, `std::thread::scope`): A holds the write
    lock in an open txn. B's INSERT blocks until A commits, then succeeds within the
    timeout.
  - `second_writer_times_out_1205`: timeout 200 ms. B's INSERT fails with 1205; B's txn is
    still open; B's earlier statements are intact.
  - `reader_never_blocks`: while A holds the write lock in an open txn, B's SELECT returns
    immediately (with a 5 s timeout set, it completes in under 1 s).
  - `ddl_waits_for_open_transactions`: A `BEGIN; SELECT`. B's `CREATE INDEX` blocks until A
    commits. With a short timeout it fails with 1205 instead.
  - `dropped_session_releases_everything` (Review Focus 4): in a scoped thread, B `BEGIN;
    INSERT` then panics. The main thread's session A inserts within a 200 ms timeout, and
    B's row is absent.
  - `broken_database_breaks_every_session`: force a failed commit (the existing M4
    fault-injection helper). Then both sessions' next `execute` give 1105.
- [ ] **Step 2: Run** the engine tests. Expected: compile failure (no `Session`).
- [ ] **Step 3: Implement** `locks.rs`, `session.rs` and the method move. Keep
  `Database::execute`, `in_transaction` and `close` signatures as they are.
- [ ] **Step 4: Run** the engine suite. Expected: all pass.
- [ ] **Step 5: Commit** `feat(engine): sessions, schema and write locks`.

### Task 6: Engine on MVCC

The engine switches its data path to versioned rows and read views.

**Files:**
- Modify: `crates/engine/src/session.rs`, `database.rs`, `dml.rs`, `ddl.rs`, `index.rs`,
  `query/exec.rs`, `catalog.rs`, `error.rs`, `crash_tests.rs`
- Test: `crates/engine/src/mvcc_tests.rs`

**Interfaces:**
- Consumes: Tasks 2 to 4 (`Txn`, `ReadMode`, `rows`, `get_row`, `put_version`,
  `delete_mark`, `leave_entry`, `purge`, `IndexKeys`), and Task 5 (`Session`, `Exec`,
  `SessionState`, `WriteLock::try_lock`).
- Produces:
  - `pub enum IsolationLevel { RepeatableRead, ReadCommitted }`, defined in
    `rustql_sql::ast` (Task 7 adds the parser and the other two levels). `SessionState`
    holds the session level and the one-shot next level, both `RepeatableRead` for now.
    Tests set them through `pub(crate) fn Session::set_isolation_for_test`.
  - `Exec::read_mode(&mut self) -> ReadMode`, for consistent reads. Under REPEATABLE
    READ it makes the view at the txn's first consistent read and keeps it until the txn
    ends; under READ COMMITTED it makes a new view per statement.
  - The current-read path (UPDATE/DELETE row selection, INSERT duplicate and UNIQUE
    checks) uses `ReadMode::Latest`.
  - Table writes: INSERT is `put_version`. UPDATE is `put_version`, or for a PK change
    `delete_mark(old)` + `put_version(new)`. DELETE is `delete_mark`. For every secondary
    entry the new version no longer has, call `txn.leave_entry`, never `delete`. Every new
    entry is inserted with undo (`insert(Some(txn))`).
  - Secondary reads (`IndexReader`, index lookups, INLJ): for each entry, `get_row(ck,
    mode)`, and keep the row only if `entry_key(idx, row, ck) == entry`.
  - `struct CatalogKeys<'a>` implements `IndexKeys`. It maps an index tree meta to its
    `IndexDef` via one catalog scan, built at the start of each purge.
  - Purge triggers:
    - After each successful commit (read-only ones too), `purge(PURGE_BATCH = 8)`, but
      only if `WriteLock::try_lock` succeeds (the session has already released its own).
    - At open, `purge_all` (after recovery).
    - In DDL, `purge_all` once the schema and write locks are held.
  - `pub fn Database::purge(&self) -> Result<()>` takes the write lock (with timeout) and
    runs `purge_all`.
  - `autocommit = 0` makes any statement, `SELECT` included, open a transaction that lasts
    until `COMMIT`/`ROLLBACK`.
  - `Error::TooManyTransactions` maps to `ERROR 1637: Too many active concurrent
    transactions`.

- [ ] **Step 1: Write the failing tests** in `mvcc_tests.rs` (sessions A and B,
  interleaved on one thread unless noted):
  - `autocommit_off_select_opens_transaction`: this rewrites M4's
    `autocommit_off_opens_a_transaction`. After `SET autocommit = 0; SELECT 1 FROM t`,
    `in_transaction()` is true.
  - `two_sessions_snapshot_isolation`: A runs `BEGIN; SELECT`; B inserts and commits; A's
    SELECT is unchanged; A commits and sees B's row.
  - `no_dirty_reads`: B `BEGIN; INSERT`; A doesn't see it; B rolls back; nobody ever sees
    it.
  - `deleted_row_visible_to_older_view`: A `BEGIN; SELECT`; B deletes a row and commits;
    `db.purge()` runs; A still sees the row.
  - `rr_vs_rc`: with A at READ COMMITTED (`set_isolation_for_test`), A's second SELECT
    inside one txn sees B's commit. At REPEATABLE READ it doesn't.
  - `update_under_rr_touches_rows_snapshot_missed`: A `BEGIN; SELECT`; B inserts 3 rows and
    commits; A's `UPDATE t SET v = 0` reports affected rows that include B's 3.
  - `session_readers_parallel_with_writer` (threads): 4 reader sessions loop over `SELECT
    SUM(v)` while one writer moves value between rows in transactions that keep the sum
    constant. Every read sees the invariant sum.
  - `index_scan_no_stale_no_duplicates`: `CREATE INDEX ix (v)`, then update `v` of every row
    several times. `SELECT ... WHERE v BETWEEN ..` via the index returns each row once with
    current values, both before and after `purge()`. EXPLAIN shows the index used.
  - `unique_checks_latest_version`: deleting a row then inserting the same UNIQUE value in
    the same txn succeeds. Inserting a duplicate of a live row gives 1062.
  - `failed_statement_inside_snapshot_txn` (Review Focus 3): `BEGIN`, INSERT a, SELECT
    (makes the view), then a multi-row INSERT that fails with 1062 halfway. The session's
    SELECT shows a and none of the failed statement's rows. COMMIT, and a fresh read
    agrees.
  - `ddl_purges_history`: after deletes, `CREATE INDEX` leaves `history_len() == 0`, and
    the index has no entries for deleted rows.
  - `row_limit_unchanged`: the existing 1118 test still passes at exactly 4000 / 4001
    bytes.
- [ ] **Step 2: Run** `cargo test -p rustql-engine`. Expected: the new tests fail.
- [ ] **Step 3: Implement** as listed in Interfaces.
- [ ] **Step 4: Run** the whole engine suite (unit, slt, crash tests). Expected: all pass,
  and the slt files are unchanged.
- [ ] **Step 5: Commit** `feat(engine): versioned rows, consistent reads and purge`.

### Task 7: Isolation SQL, slt connections, crash tests, docs

**Files:**
- Modify: `crates/sql/src/ast.rs`, `parser.rs`, `crates/engine/src/session.rs` (control
  statements), `crates/engine/tests/slt.rs`, `crates/engine/src/crash_tests.rs`,
  `README.md`
- Create: `crates/engine/tests/slt/mvcc.slt`

**Interfaces:**
- Produces:
  - `Statement::SetIsolation { scope: IsolationScope, level: IsolationLevel }`, with
    `IsolationScope::{Session, Next}`. `IsolationLevel` gains `ReadUncommitted` and
    `Serializable`.
  - Grammar: `SET [SESSION] TRANSACTION ISOLATION LEVEL {READ UNCOMMITTED | READ COMMITTED
    | REPEATABLE READ | SERIALIZABLE}`. Without `SESSION` the scope is `Next`.
    Malformed input is a parse error.
  - Engine: it's a `Kind::Control` statement.
    - READ UNCOMMITTED and SERIALIZABLE give 1235.
    - `Next` inside an open txn gives 1568.
    - `Session` sets the session level (it doesn't affect a txn already open).
    - `Next` applies to the next txn only.
  - slt: a `connection <name>` line switches the following records to that named session,
    created on first use. Records before any `connection` line run on `default`.

- [ ] **Step 1: Write the failing tests:**
  - Parser: each level in both scopes parses. `SET TRANSACTION ISOLATION LEVEL READ` is a
    parse error. `SET SESSION TRANSACTION ISOLATION LEVEL REPEATABLE READ` round-trips.
  - Engine: `read_committed_sees_each_commit` (A under RC sees B's commit within one open
    txn); `next_txn_level_applies_once`; `serializable_refused_1235`;
    `next_level_inside_txn_1568`.
  - `mvcc.slt`, using `connection a` / `connection b`: snapshot isolation under RR,
    per-statement snapshots under RC, no dirty reads, rollback invisibility, and an index
    scan after updates of the indexed column. Every existing slt file passes unchanged.
  - `crash_with_history_then_reopen_purges` (Review Focus 5), in `crash_tests.rs`. Two
    sessions: one commits deletes and updates on an indexed table and leaves an open txn,
    while another holds an RR view. Crash at random points (the existing harness). Reopen:
    the open txn's changes are gone, committed ones are present, `history_len() == 0`,
    every tree passes `check_invariants`, and index scans equal table scans.
  - `two_session_crash_injection`: the existing SQL crash-injection loop, with two
    sessions alternating statements.
- [ ] **Step 2: Run** the sql and engine suites. Expected: the new tests fail.
- [ ] **Step 3: Implement** the parser, the engine control statement and the slt
  `connection` directive.
- [ ] **Step 4: Update `README.md`:**
  - tick Milestones 2 to 4 (the roadmap still shows them unticked);
  - mark Milestone 5 as "5a done: sessions, MVCC reads; 5b: row locks, deadlock
    detection";
  - add a "Concurrency" section: sessions, isolation levels, the write lock, purge, and
    format v3 (old files must be recreated).
- [ ] **Step 5: Run** every suite: `cargo test --workspace`, plus check, clippy and fmt.
  Expected: all pass.
- [ ] **Step 6: Commit** `feat: SET TRANSACTION ISOLATION LEVEL, slt connections, MVCC crash tests, docs`.
