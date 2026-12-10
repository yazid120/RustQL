# Milestone 4 — Durability Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** a write-ahead log with mini-transactions, logical undo and ARIES-style recovery, plus
`BEGIN` / `COMMIT` / `ROLLBACK`, so that committed work survives any crash and uncommitted work
never does.

**Architecture:** All new machinery lives in `crates/storage`:
- file I/O goes through a trait, with a crashable in-memory implementation;
- a WAL file of CRC-framed records;
- a mini-transaction (mtr) is the only way to change a page, and it logs page diffs or full
  images atomically per group;
- a transaction manager adds per-B+tree-operation undo records, rollback with CLRs, and
  savepoints;
- recovery runs analysis, then redo, then undo, then a checkpoint.

The engine only drives transaction boundaries.

**Tech Stack:** Rust 2024 workspace, no external crates.

**Spec:** `docs/superpowers/specs/2026-12-09-milestone-4-durability-design.md`. Read its
"Settled after the builder check" section: it overrides earlier text.

## Global Constraints

- Zero external crates, dev-dependencies included. No build scripts or proc macros.
- Every commit passes:
  - `cargo check --workspace --all-targets`;
  - `cargo clippy --workspace --all-targets -- -D warnings`;
  - `cargo fmt --check`.
- Run tests with `cargo test -p <crate> --target-dir <fresh dir>`. Windows Smart App Control
  randomly blocks test executables (os error 4551). Retry with a fresh `--target-dir` a few
  times, then report which binaries ran and which stayed blocked. Never claim an unrun test
  passed.
- cargo is at `$HOME/.cargo/bin` (not on PATH): `export PATH="$HOME/.cargo/bin:$PATH"`.
- Don't touch the untracked `demo.db` and `test.sql` in the repo root.
- Data file format version 2; v1 is refused with the exact text `database file format 1 is
  from an older RustQL; recreate it`.
- Page trailer: page LSN as u64 LE at `PAGE_SIZE-8..PAGE_SIZE` on every page. B+tree nodes
  use `PAGE_SIZE - 8` bytes.
- Header page fields (LE):
  - magic `RUSTQL\0\x01` at 0..8;
  - version u32 at 8..12;
  - `page_count` u64 at 12..20;
  - `free_list_head` u64 at 20..28;
  - `root_pointer` u64 at 28..36;
  - `next_txn_id` u64 at 36..44.
- Log file `<data path>.wal`. Header (32 bytes): magic `RQLWAL\0\x01` at 0..8, `base_lsn`
  u64 at 8..16, the rest zero.
- Record frame: `len u32 | crc32 u32 | lsn u64 | kind u8 | body`. `len` counts the whole
  frame; the CRC covers everything after the crc field.
- An LSN is `base_lsn + (offset in file - 32)`.
- Lock order: pool mutex → WAL mutex; frame lock → pool mutex. The WAL never takes a pool or
  frame lock.
- Single writer (the ambient current transaction). Concurrent readers of the pool stay safe.
- Commit messages end with `Co-Authored-By: Claude Opus 5.5 <noreply@anthropic.com>`. Put
  the implementer's actual model name in that trailer if it differs.

## Review Focus

1. **A crash during recovery's undo pass, then a reopen.** Recovery must converge to the same
   committed state (CLRs plus idempotent undo). Covered in Task 6.
2. **Rolling back a transaction whose inserts split pages and whose deletes merged them.**
   Logical undo must run on the restructured tree, and the tree must pass `check_invariants`
   afterwards. Covered in Task 4.
3. **Steal: a transaction larger than a tiny pool (32 frames)**, whose uncommitted dirty pages
   are evicted before rollback or a crash. The WAL rule must hold, and undo must still be
   exact. Covered in Tasks 4 and 6.
4. **A failing statement inside `BEGIN`.** It must keep the transaction's earlier statements,
   and a later `COMMIT` must persist them. Covered in Task 7.
5. **`DROP TABLE` or a failed `CREATE INDEX`, then a crash.** On reopen the table or index is
   gone or never existed, nothing is corrupt, and only leaked pages are allowed. Covered in
   Tasks 7 and 8.

---

### Task 1: File I/O trait, SimFile, CRC-32

**Files:**
- Create: `crates/storage/src/io.rs`, `crates/storage/src/crc.rs`
- Modify: `crates/storage/src/lib.rs` (modules, re-exports)

**Interfaces:**
- Produces:
  - `pub trait FileIo: Send` with:
    - `fn read_at(&mut self, off: u64, buf: &mut [u8]) -> Result<usize>` (short read past
      EOF; returns the bytes read);
    - `fn write_at(&mut self, off: u64, buf: &[u8]) -> Result<()>`;
    - `fn sync(&mut self) -> Result<()>`;
    - `fn len(&mut self) -> Result<u64>`;
    - `fn set_len(&mut self, len: u64) -> Result<()>`.
  - `pub struct OsFile` (`OsFile::open(path) -> Result<OsFile>`, create if missing).
  - `pub struct SimDisk`, cheaply `Clone` (`Arc<Mutex<…>>`). It holds named files and has:
    - `SimDisk::new(seed: u64)`;
    - `fn file(&self, name: &str) -> SimFile`;
    - `fn crash(&self)`;
    - `fn set_fail_after(&self, ops: Option<u64>)`.
  - `pub struct SimFile: FileIo`.
  - `pub fn crc32(bytes: &[u8]) -> u32` (IEEE, table-driven).

SimFile semantics:
- Writes and `set_len` are pending until `sync`.
- `crash()` keeps the synced state plus a seeded random subset of pending writes, applied per
  512-byte sector, so a page can tear. A pending `set_len` is kept or dropped as a whole.
- `crash()` then clears the pending state.
- After `set_fail_after(Some(n))`, the (n+1)-th later `write_at`, `sync` or `set_len` (counted
  across all files of the disk) returns `Error::Io`.

- [ ] **Step 1: Write failing tests** in `io.rs` / `crc.rs`:
  - `crc32_known_vectors`: `crc32(b"") == 0`, `crc32(b"123456789") == 0xCBF43926`.
  - `simfile_reads_back_writes` and `simfile_short_read_past_eof`.
  - `synced_writes_survive_crash`: write, sync, crash, read back equal.
  - `unsynced_writes_may_tear`: write 16 KiB, no sync, crash over 50 seeds. Every 512-byte
    sector equals either the new bytes or the old ones, and at least one seed keeps a mix.
  - `pending_set_len_all_or_nothing`.
  - `fail_after_injects_io_error`.
  - `osfile_roundtrip` (temp dir).
- [ ] **Step 2: Run them, expect failure** (does not compile).
- [ ] **Step 3: Implement.** SimDisk uses a hand-written LCG/xorshift seeded by `seed`.
- [ ] **Step 4:** `cargo test -p rustql-storage io:: crc::`; all pass.
- [ ] **Step 5: Commit** `feat(storage): file I/O trait, crashable SimDisk, crc32`.

### Task 2: WAL file

**Files:**
- Create: `crates/storage/src/wal.rs`

**Interfaces:**
- Consumes: `FileIo`, `crc32` (Task 1).
- Produces:
  - `pub type Lsn = u64;`
  - `pub enum Record`:
    - `PageDiff { page: PageId, ranges: Vec<(u16, Vec<u8>)> }`;
    - `PageImage { page: PageId, bytes: Box<[u8; PAGE_SIZE - 8]> }`;
    - `MtrEnd`;
    - `Begin { txn: u64 }`;
    - `Undo { txn: u64, prev: Lsn, tree: PageId, op: UndoOp }`;
    - `Clr { txn: u64, prev: Lsn, undo_next: Lsn }`;
    - `Commit { txn: u64, prev: Lsn }`;
    - `Abort { txn: u64, prev: Lsn }`.
  - `pub enum UndoOp`:
    - `Put { key: Vec<u8>, old: Option<Vec<u8>> }`;
    - `Del { key: Vec<u8>, old: Vec<u8> }`;
    - `CreateTree`.
  - `pub struct Wal` (internally a `Mutex`; `Send + Sync`), with:
    - `Wal::open(file: Box<dyn FileIo>) -> Result<Wal>`, which creates the header if the
      file is empty;
    - `fn append(&self, recs: &[Record]) -> Result<Vec<Lsn>>`: appends to the in-memory
      buffer and returns each record's LSN;
    - `fn end_lsn(&self) -> Lsn`;
    - `fn flush_to(&self, lsn: Lsn) -> Result<()>`: writes the buffer through `lsn`, then
      `sync`s; a no-op if already durable;
    - `fn scan(&self) -> Result<Vec<(Lsn, Record)>>`: reads the file from its header and
      stops at the first short or CRC-bad record, or one whose LSN field is not the
      expected next LSN;
    - `fn truncate_to(&self, lsn: Lsn) -> Result<()>`: durably cuts the file at `lsn`
      (`set_len`, then `sync`);
    - `fn reset(&self) -> Result<()>`: rewrites the header with `base_lsn = end_lsn`, then
      `set_len(32)` and `sync`.
  - `pub fn log_path(data: &Path) -> PathBuf` (appends `.wal`).

- [ ] **Step 1: Write failing tests:**
  - `records_round_trip`: every variant, encoded, then scanned, gives the same records and
    LSNs.
  - `lsns_are_byte_offsets`: the second record's LSN equals the first's plus its frame length.
  - `torn_tail_stops_scan`: for each cut position inside the last record, `scan` returns only
    the earlier ones.
  - `crc_mismatch_stops_scan`.
  - `reset_keeps_lsns_monotonic`: after `reset`, `end_lsn` is unchanged, the next append's
    LSN is ≥ the old end, and `scan` is empty before that append.
  - `stale_bytes_after_truncate_not_replayed`: on a SimDisk, append A and B, flush,
    `truncate_to(lsn_B)`, append C (shorter than B), flush, crash. `scan` must yield A, C and
    never B's bytes.
  - `flush_to_is_durable_across_crash`.
- [ ] **Step 2:** run, expect a compile failure.
- [ ] **Step 3:** implement. The encoding is fixed-width little-endian, with length-prefixed
  byte strings (u32 len).
- [ ] **Step 4:** run `wal::` tests; they pass.
- [ ] **Step 5: Commit** `feat(storage): write-ahead log file`.

### Task 3: Page format v2, header page in the pool, mini-transactions, B+tree on mtr

The largest task. Use the most capable model.

**Files:**
- Modify:
  - `crates/storage/src/page.rs`: `pub const PAGE_LSN_OFFSET: usize = PAGE_SIZE - 8;`,
    `pub const PAGE_USABLE: usize = PAGE_SIZE - 8;`, `pub fn page_lsn(&PageBuf) -> Lsn`,
    `pub fn set_page_lsn(&mut PageBuf, Lsn)`.
  - `crates/storage/src/disk.rs`: raw page I/O over `Box<dyn FileIo>`; reads past EOF give
    zeros; checks magic and version only (`check_format`); the v1 error text.
  - `crates/storage/src/buffer.rs`: header page cached like any other; allocator and free
    list; WAL rule; mtr hooks.
  - `crates/storage/src/btree/mod.rs`, `btree/node.rs`: usable size `PAGE_USABLE`; every
    write path through an `Mtr`.
  - `crates/storage/tests/*.rs` and `crates/engine/src/database.rs`: constructor changes only.
- Create: `crates/storage/src/mtr.rs`

**Interfaces:**
- Consumes: `Wal`, `Record`, `Lsn` (Task 2); `FileIo` (Task 1).
- Produces:
  - `BufferPool::new(disk: DiskManager, wal: Arc<Wal>, capacity: usize) -> BufferPool`.
  - `MIN_CAPACITY = 32`.
  - The public `fetch_write`, `new_page` and `delete_page` are **removed** from
    `BufferPool`. `fetch_read`, `page_count`, `root_pointer` and `flush_all` remain.
  - `pub struct Mtr<'a>`, created by `BufferPool::mtr(&self) -> Mtr<'_>`, with:
    - `fn fetch_write(&self, id: PageId) -> Result<MtrGuard<'_>>`;
    - `fn new_page(&self) -> Result<MtrGuard<'_>>` (pops the free list or grows
      `page_count`; logged header change);
    - `fn free_page(&self, id: PageId) -> Result<()>` (logged link write plus header change);
    - `fn set_root_pointer(&self, v: u64) -> Result<()>`;
    - `fn set_txn_record(&self, rec: Record)`: the at most one transaction record (`Undo`,
      `Clr`, `Begin`, `Commit` or `Abort`), appended first in the group; used in Task 4;
    - `fn commit(self) -> Result<Lsn>` (returns the end LSN).
  - `MtrGuard` derefs to `PageBuf`, `DerefMut` too.
  - `BufferPool::set_root_pointer` runs its own one-step mtr, and keeps its signature.
  - `BufferPool::imaged: HashSet<PageId>`, cleared by `checkpoint` (Task 5).
  - Crate-internal redo entry used by Task 5:
    `BufferPool::redo_apply(&self, rec: &Record, lsn: Lsn) -> Result<()>`, which writes into
    the frame without logging.

Mtr behaviour (spec sections "Mini-transactions" and "Settled" 1 and 4):
- `fetch_write` keeps a before-snapshot per page: the first one in this mtr.
- On `MtrGuard` drop, diff the guard's start bytes against the page's current bytes over
  `0..PAGE_USABLE`. Merge changed runs separated by 16 bytes or less, and queue a `PageDiff`.
  If the page is not in `imaged`, queue a `PageImage` instead and insert the page.
- Keep a pin per changed page.
- `commit`, in this order:
  1. `wal.append(txn_record? ++ page records ++ [MtrEnd])`. **Every** log record goes out
     in a group ending in `MtrEnd`. A `Commit`, for instance, is a group with no page
     records;
  2. stamp the end LSN into each changed page's trailer (frame write lock);
  3. unpin.
- `Drop` without `commit`: restore every page's first snapshot, remove pages added to
  `imaged` by this mtr, then unpin.
- Eviction and `flush_all` call `wal.flush_to(page_lsn(frame))` before writing a dirty page.
  They write the header page like any other.
- `flush_all` ends with the data file's `sync`.

B+tree:
- `create`, `insert` and `delete` each run inside exactly one `self.pool.mtr()` and commit at
  the end. On error, the `?` drops the mtr, which rolls back.
- `destroy` frees pages in mtrs of at most 16 frees each, meta page last.
- The private helpers take `&Mtr`.
- `insert` and `delete` already return the old value, which Task 4 needs.

- [ ] **Step 1: Write failing tests** (`mtr.rs` / `buffer.rs` unit tests, on SimDisk):
  - `mtr_commit_logs_image_then_diff`: the first change of a page gives one `PageImage`; a
    second mtr on it gives one `PageDiff` with exactly the changed range. Each group ends
    with `MtrEnd`, and the page trailer equals the returned LSN.
  - `dropped_mtr_restores_pages`: change two pages and allocate one, then drop. Page bytes,
    `page_count` and the free list are unchanged, and nothing is appended to the WAL.
  - `pages_pinned_until_commit`: with a 32-frame pool, an mtr touches 20 pages, and 40 other
    pages are then read. The 20 are not evicted before commit.
  - `eviction_flushes_log_first`: a page evicted after its mtr commits has its LSN
    ≤ `wal`'s durable LSN at the moment of the write. Check through a SimDisk crash: the
    data page on disk never has an LSN above the log's durable end.
  - `free_then_alloc_reuses_page`.
  - `v1_file_refused`: a file with version 1 gives the exact error text.
  - `read_past_eof_is_zero_page`.
  - B+tree: `insert_failure_midsplit_leaves_tree_intact`. Use a SimDisk with
    `set_fail_after`, so a write during eviction fails during a split. Then the insert is
    `Err`, `check_invariants` is `Ok`, and every earlier key is still readable.
- [ ] **Step 2:** run, expect failure.
- [ ] **Step 3:** implement as above. Update all existing storage tests and
  `tests/btree_props.rs` to the new constructors, using `Wal::open(OsFile)` or SimDisk; keep
  their assertions. Change `Database::open` only enough to compile: build the WAL at
  `log_path(path)`, and keep its current `flush_all` calls for now.
- [ ] **Step 4:** run `cargo test -p rustql-storage` and `-p rustql-engine --lib`. All
  existing and new tests pass.
- [ ] **Step 5: Commit** `feat(storage): page LSNs, header page in pool, mini-transactions`.

### Task 4: Transactions, undo, rollback, savepoints, tree drop queue

**Files:**
- Create: `crates/storage/src/txn.rs`
- Modify: `buffer.rs` (holds the `TxnManager`), `btree/mod.rs` (emits undo records)

**Interfaces:**
- Consumes: `Mtr::set_txn_record`, `Record::{Begin, Undo, Clr, Commit, Abort}`.
- Produces, on `BufferPool`:
  - `begin(&self) -> Result<()>` (error if one is active);
  - `commit(&self) -> Result<()>`;
  - `rollback(&self) -> Result<()>`;
  - `in_txn(&self) -> bool`;
  - `savepoint(&self) -> Savepoint` (`pub struct Savepoint(Lsn)`; the transaction's last LSN);
  - `rollback_to(&self, sp: Savepoint) -> Result<()>`;
  - `drop_tree_at_commit(&self, meta: PageId)`.
- `pub enum FlushPolicy { Sync, NoSync }`, set via `BufferPool::set_flush_policy`.

Behaviour (spec "Transactions", "Dropping trees", "Settled" 2):
- Transaction ids come from the header's `next_txn_id`. `begin` bumps it in a logged mtr
  together with appending `Begin`.
- `BTree::insert` and `delete`, when `pool.in_txn()` and undo logging is not suppressed:
  - call `mtr.set_txn_record(Undo { txn, prev: last_lsn, tree: meta, op })`, where `op` is
    `Put { key, old }` for an insert or `Del { key, old }` for a delete that removed a key;
  - a delete of a missing key logs nothing.
- `BTree::create` in a transaction logs `CreateTree`.
- The transaction's `last_lsn` becomes the undo record's LSN.
- `commit`: append `Commit` and `flush_to` it (or only write if `NoSync`), then destroy the
  queued trees, then clear the transaction.
- `rollback_to(sp)`, walking from `last_lsn` while `lsn > sp.0`:
  - an `Undo` record: apply its inverse with undo logging suppressed. `Put{old:None}` deletes,
    `Put{old:Some(v)}` puts `v` back, `Del` re-inserts, and `CreateTree` queues the tree to be
    dropped. The inverse operation's mtr carries `Clr { undo_next: rec.prev }` as its
    transaction record, so the undo step and its CLR are atomic. A `CreateTree` undo uses a
    page-less group for its `Clr`.
  - a `Clr`: jump to its `undo_next`.
  - Read records back via a `Wal::read_at(lsn)` helper, from the buffer or the file.
- `rollback`:
  1. `rollback_to(Savepoint(0))`;
  2. append `Abort` and flush;
  3. destroy the queued trees.

  A partial `rollback_to` flushes its last CLR, then destroys the trees it queued.

- [ ] **Step 1: Write failing tests** (`txn.rs`, SimDisk, 32-frame pool):
  - `commit_keeps_changes`, `rollback_undoes_insert_update_delete`.
  - `rollback_after_splits_and_merges`: insert 3,000 keys with 200-byte values in one
    transaction, delete every other one, roll back. The tree equals its pre-transaction
    content and `check_invariants` is `Ok`. This also exercises steal, since the pool is
    tiny.
  - `rollback_to_savepoint_keeps_earlier_work`.
  - `created_tree_rolled_back_is_freed`: with `create` plus inserts, then rollback, the pages
    return to the free list (`page_count` unchanged after a re-create of the same size).
  - `drop_queue_runs_only_after_commit`: the queued tree is still readable before `commit`
    and freed after it.
  - `undo_records_chain_through_prev`: `scan` shows `Begin`, then the Undo records with each
    `prev` equal to the previous record's LSN, then `Commit`.
- [ ] **Step 2:** run, expect failure.
- [ ] **Step 3:** implement.
- [ ] **Step 4:** run the storage tests; all pass.
- [ ] **Step 5: Commit** `feat(storage): transactions with logical undo and savepoints`.

### Task 5: Recovery, checkpoints, open sequence

**Files:**
- Create: `crates/storage/src/recovery.rs`
- Modify: `buffer.rs`, `disk.rs`, `lib.rs`

**Interfaces:**
- Consumes: everything above.
- Produces:
  - `pub struct StorageOptions { pub frames: usize, pub flush: FlushPolicy, pub checkpoint_bytes: u64 }`,
    with `Default`: 1024, `Sync`, 8 MiB.
  - `BufferPool::open(path: &Path, opts: StorageOptions) -> Result<Arc<BufferPool>>`.
  - `BufferPool::open_with(data: Box<dyn FileIo>, log: Box<dyn FileIo>, opts) -> Result<Arc<BufferPool>>`.
  - `BufferPool::checkpoint(&self) -> Result<()>`: errors if a transaction is active.
  - `BufferPool::close(self: Arc<Self>) -> Result<()>`: rolls back an open transaction, then
    checkpoints.

Open sequence: spec "Settled" item 5.
1. Check the data file's format.
2. Open the WAL, creating it if missing.
3. Analysis: `scan`, then keep records up to the last `MtrEnd`. Every record is inside a
   group, so a record belongs to history only if its group is closed. `truncate_to` that
   end. Losers are transactions with a `Begin` but no `Commit` or `Abort`.
4. Redo: for each group, apply `PageImage`, or `PageDiff` when the page's LSN is below the
   record's LSN, then set the page LSN to the group's end LSN. Bump `next_txn_id` past the
   highest id seen.
5. Undo the losers, using Task 4's walk.
6. Validate `page_count` and `free_list_head`. Bootstrap the header in a logged mtr if it is
   all zeros.
7. `checkpoint()`.

Checkpoint:
1. no active transaction;
2. `wal.flush_to(end)`;
3. `flush_all` (writes and syncs the data file);
4. `wal.reset()`;
5. clear `imaged`.

`commit` triggers it when the log file exceeds `checkpoint_bytes`.

- [ ] **Step 1: Write failing tests** (`recovery.rs`, SimDisk):
  - `committed_survives_crash`: commit, crash (no flush of data pages), reopen; the data is
    present.
  - `uncommitted_undone_after_crash`: steal forces some dirty pages to disk, then crash and
    reopen; the data is absent.
  - `incomplete_mtr_group_ignored`: crash with `set_fail_after` placed inside a group's
    append; the tree passes `check_invariants` and the keys match the last complete group.
  - `torn_data_page_repaired_from_image`.
  - `crash_during_undo_then_reopen`: crash between CLRs (fail-after), then reopen twice. The
    result equals the committed state.
  - `checkpoint_truncates_log`: after a checkpoint the log is 32 bytes; reopen, and the data
    is there.
  - `missing_wal_treated_as_clean` and `empty_data_file_bootstraps`.
  - `crash_during_bootstrap_recovers`.
- [ ] **Step 2:** run, expect failure.
- [ ] **Step 3:** implement.
- [ ] **Step 4:** run the storage tests; all pass.
- [ ] **Step 5: Commit** `feat(storage): ARIES-style recovery and sharp checkpoints`.

### Task 6: Storage crash-injection property test

**Files:**
- Create: `crates/storage/tests/crash.rs`

**Interfaces:**
- Consumes: `SimDisk`, `BufferPool::open_with`, transactions, `BTree`.

Test `random_crashes_match_committed_model`, over 200 seeds (each seed is printed when it
fails):
- Open on a SimDisk with a 32-frame pool, `FlushPolicy::Sync` and `checkpoint_bytes` of
  64 KiB, so checkpoints happen too.
- Run up to 60 transactions, each a random mix of 1 to 40 insert, overwrite and delete
  operations (keys 0..500, values 1 to 300 bytes), ending in commit (80%) or rollback.
- A `BTreeMap` model is updated only when `commit()` returns `Ok`.
- After a seeded random number of file operations (`set_fail_after`), I/O starts failing.
  Stop at the first `Err`, `crash()`, clear the failure point, and reopen.
- Assertion: the tree equals either the model, or the model plus the in-flight transaction
  when the failure struck inside `commit()`. `check_invariants` must be `Ok`.
- In 30% of seeds, crash again during recovery (`set_fail_after` with a small number), then
  reopen cleanly, with the same assertion.

- [ ] **Step 1:** write the test.
- [ ] **Step 2:** run it. Any failure is a real bug: fix it in the storage code and add a
  focused unit test that reproduces the seed.
- [ ] **Step 3: Commit** `test(storage): crash-injection property test`.

### Task 7: SQL transactions in the engine

**Files:**
- Modify:
  - `crates/sql/src/ast.rs`, `parser.rs`, `display.rs`: statements `Begin`, `Commit`,
    `Rollback`, `SetAutocommit(bool)`.
  - `crates/engine/src/database.rs`, `ddl.rs`.
  - `crates/engine/tests/slt.rs` (open with `NoSync`).
- Create: `crates/engine/tests/slt/transactions.slt`

**Interfaces:**
- Consumes: `BufferPool::{open, open_with, begin, commit, rollback, savepoint, rollback_to,
  in_txn, drop_tree_at_commit, close}`, `StorageOptions`.
- Produces:
  - `Database::open_with(path: &Path, opts: StorageOptions) -> Result<Database>`.
  - `Database::open_on(data: Box<dyn FileIo>, log: Box<dyn FileIo>, opts) -> Result<Database>`,
    for crash tests.
  - `Database::open(path)` = `open_with(path, StorageOptions::default())`.
  - `pub fn in_transaction(&self) -> bool`.
  - Re-exports `StorageOptions`, `FlushPolicy` and `SimDisk` from `rustql_engine`.

Parser:
- `BEGIN [WORK]`, `START TRANSACTION`, `COMMIT [WORK]`, `ROLLBACK [WORK]`;
- `SET autocommit = 0|1|ON|OFF` (case-insensitive);
- any other `SET` name gives ERROR 1193 `Unknown system variable '<name>'`;
- these words are not reserved.

Statement loop (spec "Engine and SQL"):
- Autocommit on, with no transaction: `begin`, run, then `commit` on `Ok` or `rollback` on
  `Err`.
- In a transaction: `savepoint` before each statement and `rollback_to` on `Err`.
- DDL: commit any open transaction, then run in its own transaction.
- `DROP TABLE` and `DROP INDEX` call `drop_tree_at_commit` instead of `destroy`.
- Remove every `flush_all` from `database.rs` and `ddl.rs`, and remove the failure-path
  `destroy` calls in `ddl.rs`.
- `close` rolls back an open transaction, then calls the pool's `close`.
- The `Database` drop path, used when `close` is not called, rolls back the open transaction
  and does nothing else.
- Transaction statements return `Affected { rows: 0 }`.

`transactions.slt` records:
- `BEGIN`, then insert, update and delete (on a table with a UNIQUE and a secondary index),
  then `ROLLBACK`: the table equals its earlier content, and an index-using `SELECT` agrees.
- The same with `COMMIT`: the changes stay.
- `START TRANSACTION`, then a successful insert, then a duplicate-key insert (error 1062),
  then `COMMIT`: only the first insert stays.
- `SET autocommit = 0`, insert, `ROLLBACK`: gone. Then `SET autocommit = 1`.
- `SET autocommit = 0`, insert, `SET autocommit = 1`, `ROLLBACK`: kept, because the `SET`
  committed.
- `BEGIN`, insert, `CREATE TABLE x`, `ROLLBACK`: the insert stays (implicit commit) and `x`
  exists.
- `BEGIN`, `DROP TABLE t`, `ROLLBACK`: `t` stays dropped.
- `COMMIT` and `ROLLBACK` with no transaction: `ok`.
- `BEGIN`, `BEGIN`: the first transaction's insert is committed.
- `SET names = 1`: ERROR 1193.
- Parser unit tests for each new statement, including `begin` used as an identifier
  elsewhere (`CREATE TABLE begin_t (begin INT)`).

Steps:
- [ ] **Step 1:** write the slt file and the parser tests.
- [ ] **Step 2:** run them; they fail.
- [ ] **Step 3:** implement.
- [ ] **Step 4:** `cargo test -p rustql-sql` and `-p rustql-engine`: all suites pass,
  including the existing `atomic.slt` and `index_tests`.
- [ ] **Step 5: Commit** `feat: BEGIN/COMMIT/ROLLBACK and autocommit over the WAL`.

### Task 8: Engine crash test, persistence tests, CLI, README

**Files:**
- Create: `crates/engine/src/crash_tests.rs` (`cfg(test)`, so `check_indexes` is reachable)
- Modify: `crates/engine/src/lib.rs`, `crates/cli/src/main.rs`, `README.md`

Tests:
- `sql_random_crashes_match_model`, over 100 seeds on SimDisk:
  - table `t (id INT PRIMARY KEY, u INT UNIQUE, v VARCHAR(20), KEY(v))`;
  - random autocommit statements and `BEGIN` … `COMMIT`/`ROLLBACK` blocks; a duplicate
    `u` is allowed to fail;
  - the model is updated on `Ok` of a commit, or of an autocommitted statement;
  - crash via `set_fail_after`, then reopen;
  - `SELECT id, u, v FROM t ORDER BY id` must equal the model, or the model plus the
    in-flight unit if the failure struck in its commit;
  - `check_indexes` must pass.
- `committed_txn_survives_reopen`, `rolled_back_txn_absent_after_reopen`,
  `close_with_open_txn_rolls_back`.
- `drop_table_then_crash_no_corruption`: `DROP TABLE` with a crash right after its commit.
  On reopen the table is absent, other tables are intact, and `check_indexes` passes.
- `failed_create_index_then_crash`: a `CREATE UNIQUE INDEX` that hits a duplicate, then a
  crash. On reopen the index does not exist and `check_indexes` passes.
- `v1_file_refused_by_database`: the exact error text.

CLI:
- On exit (`quit`, `exit` or EOF) call `Database::close`. This rolls back an open transaction.
- Print `Query OK, 0 rows affected` for transaction statements (the existing `Affected`
  path).

README: a "Transactions and crash safety" section, copied from a real CLI run (if SAC blocks
the CLI binary, say so in the report and write the example from the slt expectations
instead). It covers:
- `BEGIN`, insert, `ROLLBACK`, then `SELECT` showing nothing;
- `BEGIN`, insert, `COMMIT`;
- a note that the log is `<file>.wal`.

- [ ] **Step 1:** write the tests.
- [ ] **Step 2:** run them, then fix any real failure in the code it points to.
- [ ] **Step 3:** CLI and README changes.
- [ ] **Step 4:** `cargo test --workspace --no-fail-fast` (with SAC retries); report what ran.
- [ ] **Step 5: Commit** `test(engine): crash-injection over SQL; docs: transactions`.
