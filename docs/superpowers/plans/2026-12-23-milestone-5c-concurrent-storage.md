# Milestone 5c — Concurrent Storage Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Make the storage engine itself concurrent, InnoDB-style. Several mtrs run at once, and each holds its page latches until commit. The B+tree uses latch coupling: optimistic operations take the tree latch S, and pessimistic ones restart under tree X. Undo logging gets its own mtr. Buffer-pool I/O moves outside the pool mutex, and the WAL gets group commit. A benchmark shows the speedup.

**Architecture:** The work runs bottom-up, and every task leaves the workspace green.
1. The benchmark and its baseline numbers come first.
2. Then the two independent bottlenecks: WAL group commit and buffer-pool I/O states.
3. Then a hand-written page latch with a debug latch-order checker, and mtrs that hold their latches until commit. The mtr mutex stays for now.
4. Then the hotspots move off shared pages: transaction ids, and undo logging with format v4.
5. Only then is the mtr mutex removed. After that the B+tree moves to latch coupling and optimistic operations, with the 5b row-lock protocols under page latches.
6. Last: a cheap engine cache, the full concurrency and crash suites, the after-benchmark and the docs.

**Tech Stack:** Rust (workspace edition), std only, zero crates. Tests run in WSL.

**Spec:** `docs/superpowers/specs/2026-12-23-milestone-5c-concurrent-storage-design.md`

## Global Constraints

- std only, no external crates anywhere, the benchmark included.
- Run tests in WSL, because Windows blocks cargo-built exes: `wsl.exe -e bash -lc 'export PATH=$HOME/.cargo/bin:$PATH; cd /mnt/c/laragon/www/RustQL && cargo test --target-dir /tmp/rustql-target <ARGS>'`
- Every task ends with these all clean:
  - `cargo test --workspace --no-fail-fast`
  - `cargo clippy --workspace --all-targets -- -D warnings`
  - `cargo fmt --check`
- Never touch the untracked `demo.db`, `demo.db.wal` or `test.sql`.
- **Data format becomes v4 in Task 7.** `FORMAT_VERSION = 4`. A v3 file is refused with `Error::OldFormat(3)`, whose message is the existing `"database file format 3 is from an older RustQL; recreate it"`. Versions 1 and 2 are still refused the same way.
- **Lock/latch order**, outermost first. Spec §2 is binding:
  1. schema lock → purge mutex → catalog mutex (engine);
  2. row-lock waits happen with nothing below held;
  3. tree latches, clustered before secondary;
  4. checkpoint gate (S);
  5. B+tree page latches: parent before child, left before right; a newly allocated split page counts as a right sibling;
  6. the transaction's own undo-log pages;
  7. transaction-system latch (trx_sys page, history list), then a history-list end log's first page (unchecked; only under trx_sys X);
  8. allocator latch (header page: free list, page count);
  9. pool mutex;
  10. WAL append mutex → WAL file mutex.

  The lock-system mutex may be taken under tree or page latches, and nests only the in-memory active-transaction mutex.
- **Row-lock waits** never happen with a latch held. The 5b `LATCHES_HELD` debug assert stays.
- **No disk I/O** (read, write, sync, WAL flush) while the pool mutex is held. Enforced by a debug assertion from Task 3 on.
- **Concurrency tests** use bounded joins (`join_in_time`, a 10 s guard) and assert outcomes. Timeouts are guards, never assertions. No wall-clock speed assertions anywhere in tests.
- **Every storage concurrency test** ends with `check_invariants()` on every tree it touched, plus page accounting where pages were allocated or freed.
- **Commits** end with `Co-Authored-By: Claude Opus 5.5 <noreply@anthropic.com>`.

## Review Focus

1. **A crash between the undo mtr and the index mtr** (Task 7): the undo record exists but its index change never happened. Recovery's rollback must skip it cleanly. Expected: the database reopens, the transaction is rolled back, and no error occurs. Test: `crash_between_undo_and_index_change_rolls_back` (Task 7).
2. **An optimistic delete must never leave a node that the pessimistic path would have merged** (Task 10). Expected: `check_invariants` holds after any mix of concurrent deletes. Test: `optimistic_delete_respects_merge_threshold` (Task 10).
3. **A failed disk read while other threads wait for the same page** (Task 3). Expected: the issuer gets the error, every waiter wakes and retries (getting an error while the failure persists), the page is unmapped, the frame is reusable, and a later fetch retries the read. Test: `failed_read_wakes_all_waiters` (Task 3).
4. **The group-commit leader's fsync fails** (Task 2). Expected: every waiting `flush_to` returns the error, the log is poisoned, and no waiter hangs. Test: `leader_fsync_failure_fails_all_waiters` (Task 2).
5. **A range scan running alongside splits and merges on the same tree** (Tasks 9/10). Expected: every key committed before the scan started appears exactly once, and none is missing. Test: `range_scan_during_concurrent_splits_sees_each_key_once` (Task 10).

---

### Task 1: Benchmark crate and baseline numbers

**Files:**
- Create: `crates/bench/Cargo.toml`, `crates/bench/src/main.rs`
- Modify: root `Cargo.toml` (`members` += `"crates/bench"`)
- Create: `docs/benchmarks/5c-baseline.md`, with the numbers from abddac0

**Interfaces:**
- Consumes the engine's public API: `Database::open_with(&Path, StorageOptions)`, `Database::session() -> Session<'_>`, `Session::execute(&str)`, and `StorageOptions { frames, flush: FlushPolicy, checkpoint_bytes }`.
- Produces the `rustql-bench` binary, run as `rustql-bench [--threads 1,2,4,8] [--secs 5] [--warmup 1] [--rows 100000] [--nosync] [--frames N] [--checkpoint-bytes N] [--dir PATH] [--workloads insert-one,update-one,insert-many,point-select]`.
- Output: a Markdown table with one row per workload and columns `1 | 2 | 4 | 8` threads, giving transactions per second. Above it, a header with the cores (`std::thread::available_parallelism`), the flush policy, frames, `git rev-parse --short HEAD` (read via `std::process::Command`, `unknown` if that fails), and, per cell, the count of lock waits and deadlock retries.

Workloads, each in a fresh database directory per workload:
- `insert-one`: table `t(id BIGINT PRIMARY KEY, v BIGINT, pad VARCHAR(100))`. Thread `i` inserts autocommit rows with ids `i*10^9 + n`.
- `update-one`: preload `--rows` rows, then autocommit `UPDATE t SET v = v + 1 WHERE id = ?` on random ids. Use an xorshift seeded per thread; no `rand` crate.
- `insert-many`: like `insert-one`, but thread `i` uses its own table `t{i}`.
- `point-select`: preload, then autocommit `SELECT v FROM t WHERE id = ?`.
- On error 1213 or 1205, roll back, count it, and retry the same transaction.
- Defaults: frames large enough for the data (`--rows` × ~150 bytes / 16 KiB × 2, at least 4096), `checkpoint_bytes = 1 GiB`, directory under `std::env::temp_dir()`.

- [ ] **Step 1: Write the unit tests in `main.rs`**, under `#[cfg(test)]`:
  - `parse_args_defaults` checks threads `[1,2,4,8]`, secs 5, Sync, rows 100000, and all 4 workloads.
  - `parse_args_flags` checks that `--threads 2,4 --nosync --secs 1` parses as given.
  - `xorshift_is_deterministic_per_seed`.
  - `table_renders_markdown`: the header row and one row per workload, with 4 cells.
- [ ] **Step 2: Run them and confirm they fail.** `cargo test -p rustql-bench`. Expected: they fail to compile, because nothing is defined yet.
- [ ] **Step 3: Implement** the argument parser, xorshift, the workloads, the timed loop (each thread counts committed transactions until a shared deadline), and the table renderer.
- [ ] **Step 4: Run the tests.** Then do a smoke run: `cargo run --release -p rustql-bench -- --threads 1,2 --secs 1 --rows 2000`. Expected: a table with 4 rows and no panic.
- [ ] **Step 5: Baseline.**
  - Create a worktree: `git worktree add /tmp/rustql-baseline abddac0`. Copy `crates/bench` into it and add it to that worktree's `members`.
  - Run `cargo run --release -p rustql-bench -- --threads 1,2,4,8 --secs 5` there, in WSL, with `--dir` under `/tmp`. Run it once with the default Sync policy and once with `--nosync`.
  - Put both tables, the machine line and the exact command into `docs/benchmarks/5c-baseline.md`.
  - Remove the worktree with `git worktree remove`.
- [ ] **Step 6: Commit** with message `feat(bench): rustql-bench and pre-5c baseline numbers`.

### Task 2: WAL group commit

**Files:**
- Modify: `crates/storage/src/wal.rs`
- Test: `crates/storage/src/wal.rs` tests

**Interfaces:**
- Unchanged public API: `append(&[Record]) -> Result<Vec<Lsn>>`, `flush_to(Lsn)`, `write_to(Lsn)`, `durable_lsn()`, `end_lsn()`, `reset()`, `truncate_to`, `scan`, `read_at`.
- `Wal` gets a buffer/LSN state under the **append mutex**, and the file handle plus `file_end` under a separate **file mutex**. The two are never held together. It also gets a `flushing: bool` and a `Condvar` for `durable_end`.
- Leader protocol, from spec §6:
  1. Under the append mutex, if `durable_end ≥ lsn`, return.
  2. If `flushing` is set, wait on the condvar and loop.
  3. Otherwise set `flushing`, take the buffer bytes up to the current end, and release the append mutex.
  4. Write and fsync under the file mutex.
  5. Re-take the append mutex. Advance `durable_end`, drop the written bytes from the buffer (appends made meanwhile stay), clear `flushing`, and `notify_all`.
  6. On an error, poison the log, clear `flushing`, `notify_all`, and return the error. Waiters see the poison and return the error.
- `write_to` (NoSync) follows the same protocol without the fsync.
- `#[cfg(test)] pub(crate) fn sync_count(&self) -> u64`, counting fsyncs issued by `flush_to`.

- [ ] **Step 1: Write the failing tests.**
  - `appends_proceed_during_flush`: a test-only hook blocks the leader inside its fsync. Another thread's `append` returns while the leader is blocked, and its LSN is greater than the leader's target.
  - `group_commit_batches_syncs`: 8 threads each `append` then `flush_to` 50 times. Afterwards every LSN is ≤ `durable_lsn()`, and `sync_count() < 400`.
  - `leader_fsync_failure_fails_all_waiters`:
    - Set up a SimDisk with `set_fail_after` so the next sync fails. 4 threads call `flush_to` on their own appends.
    - All 4 return `Err`, and later calls return the poison error.
    - Every thread joins within the guard.
  - `flush_to_is_durable_across_crash`, existing: still passes.
- [ ] **Step 2: Run and confirm failures.** `cargo test -p rustql-storage wal`
- [ ] **Step 3: Implement.**
- [ ] **Step 4: Run.** `cargo test --workspace --no-fail-fast`. Everything passes.
- [ ] **Step 5: Commit** with message `feat(storage): WAL group commit; appends never wait on fsync`.

### Task 3: Buffer-pool I/O outside the pool mutex

**Files:**
- Modify: `crates/storage/src/buffer.rs`
- Test: `crates/storage/src/buffer.rs` tests

**Interfaces:**
- `FrameMeta` gains `state: FrameState`, where `enum FrameState { Free, Reading, Ready, Writing }`. `Inner` gains a `Condvar` (`io_done`) used with the pool mutex.
- `pin_page`, on a miss:
  1. Claim a victim, map the page with the state `Reading`, and pin it.
  2. Release the pool mutex and read the page from disk.
  3. Re-take the mutex, set the state to `Ready`, and `notify_all`.
  - A fetcher that finds the page `Reading` waits on `io_done`.
  - A failed read unmaps the page, sets the frame to `Free` with pin 0, and `notify_all`. Waiters retry the lookup. The first of them then retries the read, and its error propagates to the caller that issued it.
- `claim_victim`, for a dirty victim:
  1. Under the mutex, pick a frame with `pin_count == 0` and set the state to `Writing`.
  2. Release the mutex.
  3. Under the frame's read lock, copy the bytes and read the page LSN.
  4. `wal.flush_to(lsn + 1)`, then `disk.write_page`.
  5. Re-take the mutex, unmap the page, and return the frame.
  - A fetcher that finds the page `Writing` waits on `io_done`. Once the write is done, it reads the page back from disk.
  - `claim_victim` skips frames in the `Reading` and `Writing` states.
- `flush_all`: per page, the same `Writing` sequence. Pages with `mtr_pins > 0` are skipped. The final `disk.sync()` happens outside the mutex.
- Debug assertion: the `DiskManager` I/O wrappers and `Wal::flush_to`/`write_to` call `debug_assert!(!POOL_MUTEX_HELD.get())`. That flag is a thread-local set while a `BufferPool` pool-mutex guard is alive, so the guard type needs a small wrapper.
- `#[cfg(test)] pub(crate) fn disk_reads(&self) -> u64`, a counter.

- [ ] **Step 1: Write the failing tests.**
  - `concurrent_misses_read_once`: a 32-frame pool on a SimDisk. 8 threads `fetch_read` the same cold page at once. `disk_reads()` goes up by exactly 1.
  - `failed_read_wakes_all_waiters`: a test hook makes the next read of page P fail while it is in flight. 4 waiters all return `Err`. A later `fetch_read(P)` succeeds after the hook is cleared, and the frame was reused.
  - `eviction_write_does_not_block_other_hits`: a hook blocks the eviction write of page A. Meanwhile another thread's `fetch_read` of a cached page B returns.
  - `no_lost_write_under_eviction_pressure`: a 32-frame pool and 4 threads, each repeatedly writing its own counter pages (more pages than frames) through mtrs, still serialized by the mtr mutex. At the end every page holds its final value, also after `flush_all` and a reopen.
  - `io_under_pool_mutex_panics_in_debug`: calling a disk wrapper with the flag set panics. Mark it `#[cfg(debug_assertions)]` and `#[should_panic]`.
- [ ] **Step 2: Run and confirm failures.** `cargo test -p rustql-storage buffer`
- [ ] **Step 3: Implement.**
- [ ] **Step 4: Run.** The workspace suite passes, including `tests/crash.rs` (`random_crashes_during_eviction_match_model`).
- [ ] **Step 5: Commit** with message `feat(storage): buffer-pool I/O with the pool mutex released`.

### Task 4: Page latch and debug latch-order checker

**Files:**
- Create: `crates/storage/src/latch.rs`
- Modify: `crates/storage/src/buffer.rs` (`Frame` uses the new latch), `crates/storage/src/lib.rs`, every `fetch_read` / `PageReadGuard` user that depends on the std guard type

**Interfaces:**
- `pub(crate) struct PageLatch`: a hand-written RW latch over `Box<PageBuf>`, built from a `Mutex<LatchState>` plus a `Condvar`, with S and X modes. It has:
  - `lock_s(&self)`, `lock_x(&self)`, `try_lock_x(&self) -> bool`, `unlock_s(&self)`, `unlock_x(&self)`;
  - `unsafe fn data(&self) -> *mut PageBuf`. Callers may dereference only while holding a mode that permits it. This is the one `unsafe`, documented with its safety contract. If the builder can avoid `unsafe` with an equally simple design, it should and must document that design.
- `pub type Frame = PageLatch`. `PageReadGuard` keeps its public name and `Deref<Target = PageBuf>`; it unlocks S on drop.
- `pub(crate) enum Level { Tree = 30, TreeSecondary = 31, Gate = 40, Page = 50, Undo = 60, TrxSys = 70, Alloc = 80, Pool = 90, WalAppend = 100, WalFile = 101 }`. Purge, schema and catalog are engine or outer locks and are not tracked.
- `pub(crate) fn latch_acquired(level: Level, name: &'static str)` and `latch_released(level: Level)`. These are debug-only: release builds compile them to nothing. They keep a per-thread stack and panic when the level acquired is below the highest level held, with the message `latch order violation: acquiring {name} ({level}) while holding {held} ({held_level})`. Equal levels are allowed.
- Wire the checker into the tree latch (`Latched`), the checkpoint gate, page latches, the pool mutex wrapper from Task 3, and both WAL mutexes. Wire it into the Undo, TrxSys and Alloc levels in Tasks 6 and 7, when those latches exist. Until then the header, undo and trx_sys pages are plain `Page` level.

- [ ] **Step 1: Write the failing tests** in `latch.rs`:
  - `s_latches_share`;
  - `x_excludes_s_and_x` (threads with a bounded join);
  - `try_lock_x_fails_when_held`;
  - `latch_order_violation_panics_in_debug` (acquire `Pool`, then `Page` → panic; `#[cfg(debug_assertions)]`, `#[should_panic(expected = "latch order violation")]`);
  - `latch_order_allows_equal_levels`.
- [ ] **Step 2: Run and confirm failures.** `cargo test -p rustql-storage latch`
- [ ] **Step 3: Implement**, and switch `Frame` over to it. The existing frame-lock call sites keep their semantics.
- [ ] **Step 4: Run.** The workspace suite passes, with no latch-order panic anywhere. Any panic is a real order bug: fix it, or report it if fixing it changes the design.
- [ ] **Step 5: Commit** with message `feat(storage): hand-written page latch and debug latch-order checker`.

### Task 5: mtrs hold their latches until commit

**Files:**
- Modify: `crates/storage/src/mtr.rs`, `crates/storage/src/buffer.rs` (`mtr_keep`/`mtr_release`)
- Test: `crates/storage/src/mtr.rs` tests

**Interfaces:**
- The `Mtr` memo records each `(PageId, mode)` latched through the mtr.
  - `fetch_write(id) -> MtrGuard` X-latches the page on its first fetch in this mtr and records it. Later fetches of the same page in the same mtr reuse the held latch without re-locking.
  - New: `fetch_read(&self, id) -> Result<MtrReadGuard<'_>>`, which S-latches the page and records it.
  - Dropping an `MtrGuard`/`MtrReadGuard` releases nothing; the latch stays in the memo.
- New: `release_early(&self, id: PageId)`. It releases an S latch, or an X latch on a page whose bytes are unchanged since its first fetch. Releasing a modified page panics in debug with `release of modified page {id}`.
- `commit_lsns`, in this order:
  1. Build the image or diff records under the held latches, using the existing `imaged` logic.
  2. `wal.append`.
  3. Stamp the group end LSN into each changed page.
  4. Mark them dirty and `refresh_header` if the header page changed.
  5. Release every memo latch, then drop the gate.
- `Drop` (rollback):
  1. Restore the before-images while still latched.
  2. Undo the `imaged` removal and the unmapping of grown pages.
  3. Then release the memo latches.
- The mtr mutex stays in this task.

- [ ] **Step 1: Write the failing tests.**
  - `guard_drop_keeps_latch_until_commit`: mtr A writes page P and drops the guard. Another thread's `pool.fetch_read(P)` blocks until A commits; observe this with a channel and a bounded wait.
  - `release_early_unmodified`: A `fetch_write`s P, makes no change and calls `release_early(P)`. A reader then proceeds before commit.
  - `release_early_modified_panics_in_debug`.
  - `commit_stamps_lsn_before_release`: after another thread can read P, `page_lsn(P)` equals A's group end LSN.
  - `dropped_mtr_restores_pages` (existing) still passes.
  - `fetch_read_in_mtr_shares_with_readers`.
- [ ] **Step 2: Run and confirm failures.** `cargo test -p rustql-storage mtr`
- [ ] **Step 3: Implement.** Update the B+tree descent that currently drops guards early (`insert_into`, splits, `merge_child`) only where needed to keep working: under the mtr mutex every existing pattern is still safe.
- [ ] **Step 4: Run.** The workspace suite passes, with no latch-order panic.
- [ ] **Step 5: Commit** with message `feat(storage): mtrs hold page latches until commit`.

### Task 6: Transaction ids off the header page; trx-sys and allocator latches

**Files:**
- Modify: `crates/storage/src/txn.rs` (`log_undo`, `begin`), `crates/storage/src/buffer.rs` (checkpoint, open), `crates/storage/src/recovery.rs` (`finish_header`), `crates/storage/src/mtr.rs` (`new_page`/`free_page` level tagging), `crates/storage/src/undo.rs` (latch levels for trx_sys and history)

**Interfaces:**
- `BufferPool` gains `next_txn: Mutex<TxnIdState { next: u64, persisted: u64 }>`, the in-memory transaction-system mutex. It lives with or merges into the existing active-set mutex; that is the builder's call, but the nesting from the Global Constraints holds.
- `pub(crate) fn alloc_txn_id(&self) -> Result<u64>`:
  - Returns `next` and increments it.
  - When `next ≥ persisted`, it first runs a short mtr writing `HDR_NEXT_TXN = next + TXN_ID_MARGIN` and sets `persisted` to that value.
  - `const TXN_ID_MARGIN: u64 = 256`.
- `log_undo` no longer reads or writes `HDR_NEXT_TXN`. It calls `alloc_txn_id`.
- `checkpoint` writes `HDR_NEXT_TXN = next` inside the gate, before flushing, and sets `persisted = next`.
- Open/recovery sets `next = max(header HDR_NEXT_TXN, max txn id in log + 1)` and `persisted = header value`.
- Latch levels:
  - Fetching the trx_sys page through an mtr is tagged `Level::TrxSys`.
  - Fetching the header page through `new_page`/`free_page`/`set_root_pointer` is tagged `Level::Alloc`.
  - Undo-log pages are tagged `Level::Undo` from Task 7 on.
  - The header mirror refresh in commit (Task 5) keeps it consistent.

- [ ] **Step 1: Write the failing tests.**
  - `txn_ids_unique_across_threads`: 8 threads each begin and write 200 transactions. All ids are distinct and increasing per thread.
  - `next_txn_persisted_with_margin`: after 300 ids, `HDR_NEXT_TXN ≥ 300` is on the page, and the header page was written at most twice.
  - `next_txn_survives_crash_above_logged_ids`: SimDisk, commit transactions, crash without a checkpoint, reopen. The next id is greater than every id seen.
  - `next_txn_survives_checkpoint_then_crash`.
  - The existing txn tests that read `HDR_NEXT_TXN` (`next_txn_id` helper) are updated to the new semantics and keep their intent.
- [ ] **Step 2: Run and confirm failures.** `cargo test -p rustql-storage txn`
- [ ] **Step 3: Implement.**
- [ ] **Step 4: Run.** The workspace suite passes, including `tests/crash.rs`.
- [ ] **Step 5: Commit** with message `feat(storage): in-memory txn ids with write margin; trx-sys and allocator latch levels`.

### Task 7: Undo logging in its own mtr; log end in the undo header page; format v4

**Files:**
- Modify: `crates/storage/src/undo.rs` (layout docs, `append`, `pop`, `claim_slot`, `update_slot` removal or reduction, `active_slots`), `crates/storage/src/txn.rs` (`log_undo` split, `undo_to`, `rollback_to`, `finish_rollback`, commit), `crates/storage/src/btree/mod.rs` (callers: `insert`, `write_version`, `try_insert_entry`, `delete_mark`, `put_version`), `crates/storage/src/recovery.rs` (active-transaction rollback), `crates/storage/src/disk.rs` (`FORMAT_VERSION = 4`; refuse 3), `crates/storage/src/mvcc.rs` and `crates/storage/src/purge.rs` (where they read the log end)

**Interfaces:**
- **Layout v4.** In the undo log's first page, bytes `26..50` hold the live `UndoLog` (`first | last | count`) and are updated by every `append` and `pop`. Before v4 they were set only by `history_push`. The trx_sys slot holds `txn` plus the log's `first` page only. Its `last`/`count` bytes are unused (zeroed) and written only at claim time. Update the layout tables in the `undo.rs` module doc.
- **`pub(crate) fn log_undo(&self, tree: PageId, op: UndoOp) -> Result<UndoStep>`** takes no mtr and runs its own undo mtr:
  - On the first write: `alloc_txn_id`, create the log's first page, and claim the slot. The slot claim runs under `Level::TrxSys`, in that same undo mtr.
  - Append the record, update bytes `26..50` and commit.
  - Returns the roll pointer in `UndoStep` as today.
- **Index callers** call `log_undo` before opening their index mtr, which is a different mtr. Where today's code needs the op computed from the current record (old version bytes), the caller:
  1. reads the record under the tree latch it already holds;
  2. calls `log_undo`;
  3. opens the index mtr;
  4. re-reads the record and checks it is unchanged. It cannot change, because the tree latch X is held through Task 8 and row locks/leaf X are held from Task 10 on.
- **Commit:** `history_push` moves the log and frees the slot, as today, in the commit mtr under `TrxSys`.
- **Rollback and recovery:** `undo_to` and recovery read the log end from the first page. **An undo record whose index change is absent is skipped:**
  - for an insert: the key is absent;
  - for a version write: the record's roll pointer does not point at this undo record.

  Skipping counts as success. This is the newly reachable state from the spec §3a.
- **Format:**
  - `FORMAT_VERSION = 4`;
  - `disk.rs` refuses `v @ (1 | 2 | 3) => Error::OldFormat(v)`;
  - update `old_formats_refused` (undo.rs) and the error text test, if there is one.

- [ ] **Step 1: Write the failing tests.**
  - `undo_end_lives_in_log_header`: after 3 writes, the first page's `26..50` decodes to `count == 3`, and the slot's `last`/`count` bytes are zero.
  - `trx_sys_page_untouched_by_later_writes`: after the first write of a transaction, further writes don't dirty the trx_sys page. Check that its LSN is unchanged.
  - `crash_between_undo_and_index_change_rolls_back`:
    - A test hook (thread-local, as in purge.rs) fails the index mtr right after `log_undo` returns. Use SimDisk and crash.
    - Reopen succeeds. The transaction is rolled back, the table holds only committed rows, and `check_invariants` holds.
    - Cover an insert, an update (put_version) and a delete_mark.
  - `v3_file_refused`: a header with version 3 gives `Error::OldFormat(3)` and the exact message.
  - Existing undo, rollback, savepoint, MVCC and purge tests keep passing unchanged, except ones asserting slot contents, which are updated to the v4 layout with the same intent.
- [ ] **Step 2: Run and confirm failures.** `cargo test -p rustql-storage`
- [ ] **Step 3: Implement.**
- [ ] **Step 4: Run.** The workspace suite passes, including `tests/crash.rs`, the engine crash tests and the server tests.
- [ ] **Step 5: Commit** with message `feat(storage): undo in its own mtr, log end in the undo header page; data format v4`.

### Task 8: Remove the mtr mutex

**Files:**
- Modify: `crates/storage/src/mtr.rs` (remove `Serial`'s mutex, `mtrs_are_serialized`), `crates/storage/src/buffer.rs` (remove `mtr_lock`, fix the lock-order doc), every comment stating "one mtr at a time"
- Test: `crates/storage/src/mtr.rs`, `crates/storage/src/btree/mod.rs`, `crates/storage/tests/crash.rs`

**Interfaces:**
- `MTR_OPEN` (thread-local, nested-mtr check) stays.
- The checkpoint gate stays: S per mtr, X for a checkpoint.
- B+tree writes still take the tree latch X in this task, so the gain is across trees only.
- `new_page`/`free_page` hold the allocator (header) latch until commit via the memo. The "page in use" check must not hand out or free a page that another mtr holds latched or pinned.

- [ ] **Step 1: Write the failing tests.**
  - `mtrs_on_different_trees_overlap`: two threads each open an mtr on different trees, both reach a `Barrier` while their mtrs are open, then commit. The test completes within the guard; with the mutex it would hang. Run it with a bounded join that fails rather than hangs.
  - `concurrent_splits_in_different_trees_allocate_distinct_pages`: 4 threads × their own tree × 2000 inserts. Afterwards the union of `reachable_pages` across the trees plus the free list equals all pages exactly once, and `check_invariants` holds on every tree.
  - `concurrent_purge_frees_and_splits`: writers insert and delete in tree A while purge frees pages and tree B splits. Page accounting is exact at the end.
  - `concurrent_mtrs_crash_matches_model` in `tests/crash.rs`:
    - 4 threads, each running random transactions on its own table, all on one SimDisk pool.
    - Crash at a random point, chosen by a seeded `set_fail_after` or a crash after a random step count.
    - Recovery matches the committed model, using the same oracle as the existing property test.
    - Use at least 8 seeds.
  - Remove `mtrs_are_serialized`.
- [ ] **Step 2: Run and confirm failures.** `cargo test -p rustql-storage`
- [ ] **Step 3: Implement.**
- [ ] **Step 4: Run.** Run the workspace suite 3 times and report any flake.
- [ ] **Step 5: Commit** with message `feat(storage): mtrs run concurrently; remove the pool-wide mtr mutex`.

### Task 9: Readers latch-couple; implicit-lock conversion under the leaf latch

**Files:**
- Modify: `crates/storage/src/btree/mod.rs` (read paths: `get`, `get_row`, `latest`, `latest_range`/`LatestIter` refill, `key_after`, `RangeIter`/`RowIter` refill, `check_invariants`, `reachable_pages`), `crates/storage/src/txn.rs` (`holder`, `convert_implicit` call site)

**Interfaces:**
- Readers take the tree latch S, then descend with S latch coupling: latch the child, then release the parent. They read the leaf under its S latch and release everything before returning. Iterators still hold nothing between batches.
- `Txn::holder(tree, key)` reads the record's latest writer while holding that leaf's S latch, and calls `convert_implicit` before releasing it. The lock-system mutex is taken under a page latch, which is allowed. No wait happens while the latch is held: conversion never waits.
- Writers are still pessimistic, under tree X, in this task, so these changes are safe on their own.

- [ ] **Step 1: Write the failing tests.**
  - `reader_never_holds_two_non_adjacent_latches`: a debug counter of page latches held by the thread during descent never exceeds 2.
  - `holder_converts_under_leaf_latch`: a test hook between "read writer" and "convert" tries `try_lock_x` on the leaf from another thread. It fails, which proves the latch is held.
  - All 5b `holder` and implicit-lock tests still pass.
- [ ] **Step 2: Run and confirm failures.** `cargo test -p rustql-storage btree`
- [ ] **Step 3: Implement.**
- [ ] **Step 4: Run.** The workspace suite passes.
- [ ] **Step 5: Commit** with message `feat(storage): readers latch-couple; implicit-lock conversion under the leaf latch`.

### Task 10: Optimistic writes with pessimistic restart; row-lock protocols under the leaf latch

**Files:**
- Modify: `crates/storage/src/btree/mod.rs` (`insert`, `put_version`, `delete_mark`, `delete`, `try_insert_version`, `try_insert_entry`, the `duplicate` unique check, the split and merge paths)
- Test: `crates/storage/src/btree/mod.rs`, `crates/storage/tests/btree_props.rs`

**Interfaces:**
- Every write operation first tries **optimistic**:
  1. Take the tree latch S, then `pool.mtr()`.
  2. Descend with S latch coupling through internal pages, then `fetch_write` the leaf.
  3. **Fits** (insert or update without a split; delete leaving the leaf non-empty and at or above `MERGE_THRESHOLD`): apply the change, commit, and return.
  4. **Does not fit:** drop the mtr unchanged (rollback, nothing changed), release, then run the existing **pessimistic** path under tree X.
  - `MERGE_THRESHOLD` must equal the existing merge decision's threshold; reuse its constant or function.
- **Undo:** `log_undo` (Task 7) runs before the index mtr in both paths. If the optimistic attempt falls back, the same undo record is reused; it is logged once.
- **Checked inserts** (`try_insert_version`, `try_insert_entry`) run optimistically under the leaf X. The duplicate lookup, `successor` (S-latching the right sibling if needed), `insert_blocked`, the write and `on_insert` happen inside the index mtr while the leaf is latched. `Exists`/`GapLocked` outcomes commit the mtr unchanged, release, and return; the caller waits with nothing held, exactly as in 5b.
- **Unique check (`duplicate`):** runs optimistically only if no prefix-sharing entry can lie left of the X-latched leaf, meaning the leaf is leftmost, or its first key is strictly below the prefix. (A leaf whose first key is above the prefix can still have prefixed entries to its left after deletes.) Otherwise it falls back to pessimistic. Clustered-tree reads inside it take the clustered tree latch S. That is legal only because the caller already holds the clustered tree latch, or the order is clustered then secondary: assert it in debug.
- **Predecessor access** while holding a leaf X is not allowed. Any path that needs it goes pessimistic; name those paths in a code comment.
- Split, merge, root grow/collapse, `destroy`, purge and rollback stay pessimistic under tree X.

- [ ] **Step 1: Write the failing tests.**
  - `optimistic_insert_takes_tree_latch_shared`: while one thread holds an optimistic insert's leaf, test-hook paused, another thread's insert into a different leaf of the same tree completes.
  - `full_leaf_falls_back_to_pessimistic`: an insert that needs a split succeeds and the invariants hold. A test counter shows one optimistic attempt and one pessimistic run.
  - `optimistic_delete_respects_merge_threshold`: 4 threads delete random keys from a 20,000-key tree while 2 threads insert. Afterwards `check_invariants` holds and the key set matches the model.
  - `range_scan_during_concurrent_splits_sees_each_key_once`: preload keys 0..10,000 (even). 4 threads insert odd keys, causing splits. A scanner repeatedly runs a full `RangeIter`. Every scan returns every even key exactly once, in order, with no duplicates.
  - `concurrent_inserts_same_tree_all_present`: 8 threads × 5,000 disjoint keys. All 40,000 are present and the invariants hold.
  - `optimistic_insert_vs_gap_lock_same_leaf`: a raw txn holds a gap lock on key k's gap. An optimistic insert into that gap returns `GapLocked`, holds no latch afterwards (`latches_held() == 0`), and after the lock is released, a retry succeeds.
  - `implicit_conversion_races_optimistic_update`: thread A `put_version`s row r repeatedly under its own txns. Thread B runs `holder(r)` plus lock requests. No orphan lock remains, and `lock_count()` returns to 0 at the end.
  - `unique_check_near_left_boundary_goes_pessimistic`.
  - `btree_props.rs`: add a multi-thread variant of the existing property test (4 threads on disjoint key ranges plus a shared range), checked against the model.
- [ ] **Step 2: Run and confirm failures.** `cargo test -p rustql-storage`
- [ ] **Step 3: Implement.**
- [ ] **Step 4: Run.** Run the workspace suite 3 times. The 5b engine concurrency suite, `stress_transfers` and the server tests must stay green. Report any flake.
- [ ] **Step 5: Commit** with message `feat(storage): optimistic B+tree writes with pessimistic restart; row-lock checks under the leaf latch`.

### Task 11: Engine table-definition cache

**Files:**
- Modify: `crates/engine/src/database.rs`, `crates/engine/src/ddl.rs`, the statement paths that call `self.catalog().get(..)` for the table definition (find them with `grep -n "catalog().get" crates/engine/src`)

**Interfaces:**
- `Shared` gains `defs: RwLock<HashMap<String, Arc<TableDef>>>`.
- `pub(crate) fn table_def(&self, name: &str) -> Result<Option<Arc<TableDef>>>`:
  - On a hit, return the cached definition under the read lock.
  - On a miss, read through the catalog under the catalog mutex, insert it, and return it.
- DDL (CREATE, DROP, ALTER if present, CREATE/DROP INDEX) clears the affected entries while holding the exclusive schema lock, after its catalog write.
- `persist_counters` reads the fresh definition from the catalog, as 5b does, and then refreshes the cache entry's counters, or invalidates it. Pick whichever keeps `SHOW`/DDL output correct.

- [ ] **Step 1: Write the failing tests.**
  - `def_cache_hit_takes_no_catalog_mutex`: a test-only counter of catalog-mutex acquisitions stays flat across 100 point SELECTs on an unchanged table.
  - `ddl_invalidates_def_cache`: CREATE, SELECT, DROP, then CREATE with different columns. The SELECT sees the new columns.
  - `create_index_invalidates_def_cache`.
- [ ] **Step 2: Run and confirm failures.** `cargo test -p rustql-engine`
- [ ] **Step 3: Implement.**
- [ ] **Step 4: Run.** The workspace suite passes.
- [ ] **Step 5: Commit** with message `perf(engine): cache table definitions outside the catalog mutex`.

### Task 12: After-benchmark, docs, README

**Files:**
- Create: `docs/benchmarks/5c-after.md`
- Modify: `README.md`; the lock-order docs in `crates/storage/src/buffer.rs`, `crates/storage/src/mtr.rs`, `crates/storage/src/btree/mod.rs` and `crates/engine/src/locks.rs`

- [ ] **Step 1: Docs sweep.**
  - Run `grep -rn "one at a time\|mtr mutex\|mtr_lock\|single writer" crates/`. Every hit is either removed or made accurate.
  - The lock-order docs state the Global Constraints order and match the `Level` enum.
- [ ] **Step 2: Benchmark after.** On the same machine, with the same commands as `docs/benchmarks/5c-baseline.md`, run with Sync and with `--nosync`. Write `docs/benchmarks/5c-after.md`.
  - If the 4-thread throughput of `insert-one`, `update-one` or `insert-many` is not above the baseline, stop and report NEEDS_CONTEXT. Include the numbers and a diagnosis: where the threads wait, from a quick test-only counter or from timing per phase.
- [ ] **Step 3: README.**
  - Mark 5c done in the roadmap.
  - Add a section "Concurrency inside the storage engine" covering:
    - mtrs hold their latches until commit;
    - optimistic and pessimistic B+tree operations;
    - undo in its own mtr;
    - I/O states and group commit.
  - Add "Benchmark": how to run `rustql-bench`, the before and after tables side by side, and where the gains stop (sharp checkpoints, the allocator latch during splits, tree X during pessimistic operations, AUTO_INCREMENT persistence, no SX mode).
  - State the data format is v4 and that old files must be recreated.
- [ ] **Step 4: Run.** Run the workspace suite once, plus clippy and fmt.
- [ ] **Step 5: Commit** with message `docs: 5c benchmark results and storage concurrency walkthrough`.
