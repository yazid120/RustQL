# Milestone 5b: Row Locks and Concurrent Writers Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Add an InnoDB-style lock manager (record, gap, next-key and insert-intention locks, implicit locks, deadlock detection), locking reads, and remove the single write lock, so transactions write concurrently.

**Architecture:** The lock manager lives in the storage crate (`crates/storage/src/lock.rs`), owned by the `BufferPool` next to the transaction system. The engine decides which locks each statement takes and calls `Txn::lock`. Page changes stay one at a time, under a pool-wide mtr mutex (5c lifts that). The write lock stays in place until Task 10, so every task in between lands on a working system. Engine tests before Task 10 create conflicts with a second raw `Txn` on the pool, or with locking reads, which don't take the write lock.

**Tech Stack:** Rust (edition as in the workspace, rust-version 1.88), std only.

**Spec:** `docs/superpowers/specs/2026-12-20-milestone-5b-row-locks-design.md`

## Global Constraints

- Zero external crates, dev-dependencies included. No build scripts or proc macros.
- Every commit passes `cargo check --workspace --all-targets`,
  `cargo clippy --workspace --all-targets -- -D warnings` and `cargo fmt --check`.
- Tests run in WSL (Windows Smart App Control blocks cargo-built exes):
  `wsl.exe -e bash -lc 'export PATH=$HOME/.cargo/bin:$PATH; cd /mnt/c/laragon/www/RustQL && cargo test --target-dir /tmp/rustql-target <ARGS>'`.
  "Run: `cargo test X`" below means that command with `<ARGS>` = `X`. Never claim an unrun
  test passed.
- Don't touch the untracked `demo.db`, `demo.db.wal` and `test.sql` in the repo root.
- Existing tests keep passing. The only rewrites allowed are the ones a task names: the
  AUTO_INCREMENT tests in Task 6, and the write-lock tests in Task 10.
- Data format stays v3. No on-disk change is planned. Locks live in memory only.
- Errors, with their exact texts and SQLSTATEs:
  - 1205 `Lock wait timeout exceeded; try restarting transaction` (HY000).
  - 1213 `Deadlock found when trying to get lock; try restarting transaction` (40001).
  - 3572 `Statement aborted because lock(s) could not be acquired immediately and NOWAIT is set.` (HY000).
- `innodb_lock_wait_timeout`:
  - Default 50, range 1..=1073741824, session-settable.
  - GLOBAL gives 1227. Out of range gives 1231.
- Lock order: schema lock → (row-lock waits happen with nothing below held) → tree latches
  (a clustered tree's before any of its secondary trees') → mtr mutex → checkpoint gate →
  pool mutex → frame lock → WAL mutex. The lock-system mutex may take the
  transaction-system mutex inside it, never the reverse. Neither is held across a wait
  except the lock-system mutex inside its own condvar wait.
- Every test that waits for a lock uses a lock-wait timeout ≤ 2 s and asserts within a
  bounded deadline, so a regression fails rather than hangs.

## Review Focus

1. **Waiting for a row lock while holding a tree latch or the mtr mutex.** That deadlock is invisible to the detector; the reasonable expectation is that it can never happen. A thread-local latch counter plus a `debug_assert!` in the lock request path catches it in tests (Task 2, used from Task 4 on).
2. **A 1213 inside an explicit transaction** must leave the session with no open transaction: the whole transaction was rolled back, and the next statement starts fresh (autocommit). A 1205 must leave it open with its earlier work and locks. Tested in Task 6.
3. **A connection that disappears while waiting or holding locks.** Its locks are released, its waiters wake, and its own pending wait is cancelled. Tested in Task 2 (release wakes waiters), and in Task 11 over the wire.
4. **Lock-table growth.** After commit or rollback the owner has zero locks. Under READ COMMITTED, rejected rows hold none. `BufferPool::lock_count()` is checked in tests (Tasks 2, 8, 9).
5. **A waiter whose record is physically removed** (by a rollback of an insert, or by purge) wakes, re-finds its record, and keeps the inherited gap lock. Tested in Task 4 at the storage level and in Task 11 by the classic insert deadlock.

---

### Task 1: SQL — locking clauses and `innodb_lock_wait_timeout`

**Files:**
- Modify: `crates/sql/src/ast.rs`, `crates/sql/src/parser.rs`, `crates/sql/src/lexer.rs` (keywords if needed), `crates/sql/src/display.rs`
- Modify: `crates/engine/src/sysvars.rs`, `crates/engine/src/session.rs`, `crates/engine/src/database.rs`, `crates/engine/src/query/mod.rs`
- Test: parser tests in `crates/sql/src/parser.rs`; `crates/engine/tests/slt/locking_sql.slt` (new); sysvar tests in `crates/engine/src/sysvars.rs`

**Interfaces:**
- Produces (sql):
  - `pub struct LockClause { pub mode: LockStrength, pub wait: LockWaitPolicy }`
  - `pub enum LockStrength { Share, Update }`
  - `pub enum LockWaitPolicy { Wait, NoWait, SkipLocked }`
  - a new field `Select.lock: Option<LockClause>`
- Produces (engine):
  - `SessionState.lock_wait_timeout: Duration`, initialised from `Shared::lock_wait_timeout()` when the session is created.
  - `Exec::lock_wait_timeout(&self) -> Duration`, the session's value. The schema-lock waits in `lock_for`/`lock_for_ddl` use it instead of the shared value.

- [ ] **Step 1: Write failing parser tests.**
  - `SELECT a FROM t WHERE a = 1 FOR UPDATE` gives `lock = Some(LockClause{mode: Update, wait: Wait})`.
  - `... FOR SHARE NOWAIT` gives `Share`/`NoWait`.
  - `... LOCK IN SHARE MODE` gives `Share`/`Wait`.
  - `... ORDER BY a LIMIT 1 FOR UPDATE SKIP LOCKED` parses, with the clause after LIMIT.
  - `FOR UPDATE OF t` is a ParseError whose message the engine maps to 1235. Return a dedicated error the engine can match, or parse it into `LockClause` with a flag; the implementer chooses, and the test asserts 1235 at the engine level.
  - `LOCK IN SHARE MODE NOWAIT` is a parse error, as in MySQL.
  - The display round-trip prints the clause.
- [ ] **Step 2: Write failing engine tests.**
  - In the slt:
    - `SELECT @@innodb_lock_wait_timeout` gives 50.
    - `SET innodb_lock_wait_timeout = 3` then reading it gives 3.
    - `= 0` gives 1231.
    - `SET GLOBAL innodb_lock_wait_timeout = 3` gives 1227.
    - `@@session.innodb_lock_wait_timeout` works.
    - A locking SELECT gives 1235 `This version of RustQL doesn't yet support 'locking reads'` for now. That stub is replaced in Task 9.
  - A sysvar unit test: a session's `SET innodb_lock_wait_timeout = 1` makes its schema-lock wait time out in about 1 s (DDL waiting on an open transaction). Use the existing `ddl_waits_for_open_transactions` shape.
- [ ] **Step 3: Run, confirm failures.** Run: `cargo test -p rustql-sql` and `cargo test -p rustql-engine`
- [ ] **Step 4: Implement.**
  - Parser.
  - `SetAction::LockWaitTimeout(u64)` in sysvars.
  - The session field.
  - `read_var` arm.
  - The stub in `Exec::select` when `sel.lock.is_some()`.
- [ ] **Step 5: Run.** Run: `cargo test --workspace`. Everything passes.
- [ ] **Step 6: Commit** `feat(sql): locking clauses, innodb_lock_wait_timeout`

### Task 2: Storage — lock manager core

**Files:**
- Create: `crates/storage/src/lock.rs`
- Modify: `crates/storage/src/lib.rs`, `crates/storage/src/buffer.rs` (own a `LockSys`), `crates/storage/src/txn.rs` (owner id, `lock`, release at commit/rollback/abandon/drop), `crates/storage/src/error.rs`, `crates/storage/src/btree/mod.rs` (latch guards count into the thread-local)
- Test: unit tests in `lock.rs`; `Txn` tests in `txn.rs`

**Interfaces (Produces, all `pub` and re-exported from `lib.rs`):**
- `pub enum LockMode { Shared, Exclusive }`
- `pub enum LockKind { NextKey, RecordOnly, GapOnly, InsertIntention }`
- `pub enum LockKey { Key(Vec<u8>), Supremum }`
- `pub enum LockWait { Wait(Duration), NoWait, SkipLocked }`
- `pub enum Locked { Granted, Skipped }`
- New `Error` variants: `LockWaitTimeout`, `Deadlock`, `LockNotAvailable`.
- `Txn::lock(&self, tree: &BTree, key: LockKey, mode: LockMode, kind: LockKind, wait: LockWait) -> Result<Locked>`
  - `NoWait` returns `Err(LockNotAvailable)` if the lock can't be granted at once.
  - `SkipLocked` returns `Ok(Skipped)` in that case.
- `Txn::unlock_record(&self, tree: &BTree, key: &[u8])`. It drops this transaction's record and next-key locks on that key. This is RC early release. It never releases a lock the transaction needs for a write it made: the caller only uses it on rows it didn't change.
- `BufferPool::lock_count(&self) -> usize`, for tests.
- Internal:
  - `pub(crate) struct LockSys`.
  - Every `Txn` gets a lock-owner id at `begin`, from a counter in `LockSys`. It is not its trx id, because read-only and locking-read transactions have no trx id.
  - Commit, rollback, `abandon` and `Drop` call `LockSys::release_all(owner)`:
    - commit, after its id leaves `active`;
    - rollback, after the last undo step.

**Rules (from the spec's "Lock objects and compatibility"):**
- Gap parts never conflict with each other.
- A waiting insert-intention request conflicts with other owners' gap and next-key locks on that key.
- A granted insert-intention lock blocks nothing.
- Record parts conflict S/X.
- An owner never conflicts with itself.
- A request already covered by a lock the owner holds (same or stronger) is granted with no new entry.
- FIFO: a new request that conflicts with an earlier waiting request on the same key waits behind it.
- A wait sleeps on a condvar until granted or until its timeout expires (`LockWaitTimeout`; the request is removed and the waiters behind it re-examined).
- A thread-local `LATCHES_HELD` counter is incremented by the tree-latch guards (`BTree::shared`/`exclusive` and the range-iterator batches). `LockSys` `debug_assert!`s it is zero before waiting.

- [ ] **Step 1: Write failing unit tests** in `lock.rs`, using `LockSys` directly with owner ids and a fake tree id:
  - `compat_matrix`: every pair of (mode, kind) from two owners, against a table literal in the test copied from the spec's rules.
  - `same_owner_never_conflicts`.
  - `stronger_lock_covers_weaker` (X next-key held; S record requested: granted, no new entry).
  - `fifo_waiter_blocks_later_compatible_request`.
  - `release_all_wakes_waiter` (thread: B waits, A releases, B granted within 1 s).
  - `wait_times_out` (200 ms gives `LockWaitTimeout`; the queue has no entry for B afterwards).
  - `nowait_and_skip_locked`.
  - `insert_intention_waits_for_gap_then_is_granted_on_release`.
  - `granted_insert_intention_blocks_nothing`.
  - `unlock_record_releases_only_record_locks`.
  - `lock_count_zero_after_release_all`.
  - `waiting_with_latch_held_panics_in_debug` (`#[should_panic]`, with the latch counter bumped manually).
- [ ] **Step 2: Write failing `Txn` tests** in `txn.rs`:
  - `commit_releases_locks` (`lock_count()` returns to 0).
  - `rollback_releases_locks`.
  - `dropped_txn_releases_locks`.
  - `read_only_txn_can_lock` (no write, `lock` works, commit releases).
- [ ] **Step 3: Run, confirm failures.** Run: `cargo test -p rustql-storage lock`
- [ ] **Step 4: Implement.** The lock-table structure is the implementer's call, for example a `HashMap<(PageId, LockKey), Vec<Request>>` plus a per-owner list for `release_all`.
- [ ] **Step 5: Run.** Run: `cargo test --workspace`. Everything passes.
- [ ] **Step 6: Commit** `feat(storage): lock manager with record, gap, next-key and insert-intention locks`

### Task 3: Storage — deadlock detection

**Files:**
- Modify: `crates/storage/src/lock.rs`, `crates/storage/src/txn.rs` (undo-count reporting)
- Test: unit tests in `lock.rs`

**Interfaces:**
- Consumes Task 2.
- Produces:
  - `Err(Error::Deadlock)` from `Txn::lock` for the victim.
  - `LockSys::set_weight_source(owner, undo: Arc<AtomicU64>)`, or an equivalent the implementer picks: the transaction's undo-record count, updated by `Txn` as records are logged.

**Rules:**
- Detection runs when a request is about to wait: a DFS over the wait-for graph. A waiter waits for the holders and the earlier waiters it conflicts with.
- On a cycle, the victim is the member with the lowest weight (undo records + locks held), and the requester on a tie.
- If the victim is the requester, its request returns `Deadlock` at once.
- Otherwise the victim's waiting request is removed, marked, and its thread woken. Its `lock` call returns `Deadlock`. The requester then waits normally.
- The victim's locks are not released by the lock manager: the engine rolls the victim's transaction back from its own thread (Task 6), and rollback releases them.

- [ ] **Step 1: Write failing tests:**
  - `two_owner_cycle_victim_is_requester_on_tie`
  - `two_owner_cycle_lighter_holder_is_victim` (the heavier one waits and is granted after the victim's `release_all`)
  - `three_owner_cycle_detected`
  - `no_false_deadlock_on_chain` (A→B→C with no cycle: nobody gets `Deadlock`)
  - `victim_thread_wakes_with_deadlock_within_1s`
- [ ] **Step 2: Run, confirm failures.** Run: `cargo test -p rustql-storage deadlock`
- [ ] **Step 3: Implement.**
- [ ] **Step 4: Run.** Run: `cargo test --workspace`. Everything passes.
- [ ] **Step 5: Commit** `feat(storage): wait-for-graph deadlock detection`

### Task 4: Storage — implicit locks, inheritance on removal, latest-version reads, mtr mutex

**Files:**
- Modify: `crates/storage/src/lock.rs`, `crates/storage/src/txn.rs` (`TxnSys.active` becomes a map from trx id to lock owner), `crates/storage/src/btree/mod.rs`, `crates/storage/src/mvcc.rs`, `crates/storage/src/purge.rs` (call the removal hook), `crates/storage/src/buffer.rs` (mtr mutex), `crates/storage/src/mtr.rs`
- Test: unit tests in `lock.rs` and `btree/mod.rs`; `txn.rs` tests

**Interfaces (Produces):**
- `pub struct LatestVersion { pub trx: u64, pub deleted: bool, pub row: Vec<u8> }`
- `BTree::latest(&self, key: &[u8]) -> Result<Option<LatestVersion>>`. Versioned trees only. It takes the shared latch.
- `BTree::latest_range(&self, start: Bound<&[u8]>, end: Bound<&[u8]>) -> Result<LatestIter>`. It yields `(Vec<u8>, LatestVersion)` for every record, delete-marked ones included, batched like `RangeIter` with no latch between `next()` calls.
- `BTree::key_after(&self, key: Bound<&[u8]>) -> Result<LockKey>`: the first key after the bound, or `Supremum`. It takes the shared latch.
- `pub enum Implicit<'a> { None, Record, Clustered { tree: &'a BTree, key: &'a [u8] } }` and a new parameter `implicit: Implicit<'_>` on `Txn::lock` (Task 2's signature gains it):
  - `Record`: the locked tree is versioned; the holder is the latest version's trx at `key`.
  - `Clustered`: the locked tree is secondary; the holder is the latest version's trx of the clustered record `key` in `tree`.
- `TxnSys.active: BTreeMap<u64, u64>` (trx id → lock owner). Every existing use of the set adapts.

**Rules:**
- **Implicit conversion.**
  - Before queueing a request, read the holder's trx under the tree's shared latch, then release the latch.
  - With the lock-system mutex held, check whether that trx is in `active` and is not the requester's own. If it is, create a granted X record-only lock in its owner's name (if missing), then queue the request.
  - After a grant, the caller re-reads the record. If its latest trx is now another active transaction, the caller requests again; `Txn::lock` loops internally until the holder is stable.
  - Commit and rollback remove the id from `active` and then `release_all` (Task 2 order). The conversion holds the lock-system mutex across "is it active?" and "create the lock", so a lock is never created for a transaction that has already left `active`. Order: lock-system mutex, then transaction-system mutex inside.
- **Inheritance on physical removal.**
  - `LockSys::on_remove(tree, removed: &[u8], next: &LockKey)` turns every lock on `removed` except insert-intention ones (granted *and waiting*) into a granted gap-only lock of the same mode and owner on `next`, then wakes `removed`'s waiters. Their `lock` call re-runs from the start: it re-reads, and if the record is gone, takes the lock on the new position as the caller asks.
  - It is called, under the tree's exclusive latch, from `apply_inverse`'s physical delete (rollback of an insert, full or to a savepoint) and from purge's two `delete_in` calls.
  - `next` is found with a `pub(crate)` no-latch successor lookup.
- **Inheritance on insert.** When a key K is inserted before N, `LockSys::on_insert(tree, k, n)` copies the gap locks the inserting owner holds on N onto K. Only the inserter's own gap locks can exist there: the others would have blocked the insert-intention check (Task 5). Task 5 calls this.
- **Mtr mutex.**
  - `BufferPool.mtr_lock: Mutex<()>` is taken by `BufferPool::mtr()` and held by the `Mtr` until commit or drop, before the gate.
  - The implementer audits every `pool.mtr()` call site for an mtr opened while another is alive on the same thread. That would self-deadlock. Fix any found, by sequencing or by passing the outer mtr, and report them.

- [ ] **Step 1: Write failing tests:**
  - `latest_returns_trx_and_deleted_flag`
  - `latest_range_includes_delete_marked`
  - `key_after_gives_next_or_supremum`
  - `implicit_lock_of_active_writer_blocks` (T1 writes key k via `put_version`; T2's X record-only `lock` with `Implicit::Record` times out at 200 ms)
  - `implicit_lock_gone_after_commit` (T2 is granted at once once T1 commits)
  - `implicit_via_clustered`
  - `own_implicit_lock_never_blocks`
  - `rollback_of_insert_moves_waiters_to_gap`: T1 inserts k; T2 and T3 wait for S next-key on k; T1 rolls back. Then T2 and T3 each hold an S gap lock on the next key. Assert through `lock_count`, and through an insert-intention request by a third owner on that next key timing out.
  - `purge_removal_moves_gap_locks`
  - `no_mtr_nesting_deadlock`: the whole existing suite passing is the evidence; state it in the report.
- [ ] **Step 2: Run, confirm failures.** Run: `cargo test -p rustql-storage`
- [ ] **Step 3: Implement.**
- [ ] **Step 4: Run.** Run: `cargo test --workspace`. Everything passes.
- [ ] **Step 5: Commit** `feat(storage): implicit locks, gap inheritance on removal, mtr mutex`

### Task 5: Storage — checked inserts (duplicate check and insert-intention in one latched step)

**Files:**
- Modify: `crates/storage/src/btree/mod.rs`, `crates/storage/src/lock.rs`, `crates/storage/src/lib.rs`
- Test: unit tests in `btree/mod.rs`

**Interfaces (Produces):**
- `pub enum TryInsert { Inserted, Exists(Vec<u8>), GapLocked(LockKey) }`
- `BTree::try_insert_version(&mut self, txn: &Txn, key: &[u8], row: &[u8]) -> Result<TryInsert>`. Versioned tree. Under the exclusive latch:
  - If a record exists at `key`, live or delete-marked: return `Exists(key)`. The exception is a delete-marked record on which `txn` holds an X record lock (record-only or next-key); then write the new version over it (as `put_version` does) and return `Inserted`.
  - If no record exists: let N = `key_after(key)`. If another owner holds a gap or next-key lock on N, and `txn` holds no granted insert-intention lock on N, return `GapLocked(N)`.
  - Otherwise write the version (as `put_version` does, with undo), call `on_insert`, and return `Inserted`.
- `pub struct UniqueCheck<'a> { pub prefix_len: usize, pub clustered: &'a BTree, pub live: &'a dyn Fn(&[u8], Option<&LatestVersion>) -> bool }`. `live(clustered_key, latest)` reports whether that row's latest version still has these index values and is not deleted.
- `BTree::try_insert_entry(&mut self, txn: &Txn, key: &[u8], value: &[u8], unique: Option<UniqueCheck<'_>>) -> Result<TryInsert>`. Secondary tree, unversioned, with undo as `insert` today.
  - With `unique`: take `clustered`'s shared latch first, then this tree's exclusive latch (latch order: clustered first).
  - Look at every entry whose first `prefix_len` bytes equal `key[..prefix_len]`. The value of each is its clustered key.
  - The first one whose `live(...)` holds, or whose clustered record's latest trx is active and not `txn`'s, gives `Exists(that_entry_key)`. That case is conservative: the engine locks it and re-checks.
  - Then the insert-intention rule as above, then insert and `on_insert`.
- Document the clustered-before-secondary latch order in the btree module docs, and check every existing two-tree path against it (purge's `LeftEntry` check reads the table tree, then deletes from the index tree).

- [ ] **Step 1: Write failing tests:**
  - `try_insert_version_inserts_into_empty_gap`
  - `try_insert_version_exists_live`
  - `try_insert_version_exists_delete_marked_without_lock`
  - `try_insert_version_over_delete_marked_with_x_lock`
  - `gap_locked_by_other_owner` (another owner holds S gap on N: returns `GapLocked(N)`)
  - `own_insert_intention_lets_insert_through`
  - `on_insert_copies_own_gap_locks`
  - `try_insert_entry_unique_finds_live_duplicate`
  - `try_insert_entry_unique_ignores_stale_entry` (`live` false, writer committed)
  - `try_insert_entry_unique_conservative_on_active_writer`
  - `try_insert_entry_non_unique_only_checks_gap`
- [ ] **Step 2: Run, confirm failures.** Run: `cargo test -p rustql-storage try_insert`
- [ ] **Step 3: Implement.**
- [ ] **Step 4: Run.** Run: `cargo test --workspace`. Everything passes.
- [ ] **Step 5: Commit** `feat(storage): checked inserts with duplicate and insert-intention checks`

### Task 6: Engine — lock plumbing, 1205/1213/3572, non-transactional AUTO_INCREMENT

**Files:**
- Modify: `crates/engine/src/error.rs`, `crates/engine/src/session.rs`, `crates/engine/src/database.rs`, `crates/engine/src/dml.rs` (counter allocation only), `crates/engine/src/ddl.rs` (forget counters on DROP)
- Create: `crates/engine/src/rowlock.rs` (engine-side helpers)
- Test: `crates/engine/src/rowlock.rs` tests; `crates/engine/tests/slt/atomic.slt` (rewrite lines 129-150); `crates/engine/src/dml.rs` test `auto_increment` (rewrite the "failed statement does not consume values" part); new tests in `crates/engine/src/mvcc_tests.rs`

**Interfaces (Produces):**
- `From<rustql_storage::Error>` maps:
  - `LockWaitTimeout` → 1205;
  - `Deadlock` → 1213;
  - `LockNotAvailable` → 3572;
  - with the Global Constraints texts. 1213 → 40001 already exists in `sqlstate()`.
- `Exec::lock_row(&mut self, tree: &BTree, key: LockKey, mode: LockMode, kind: LockKind, wait: LockWaitPolicy, implicit: Implicit<'_>) -> Result<Locked>`. It uses the open transaction and `Exec::lock_wait_timeout()`, and maps `LockWaitPolicy` to the storage `LockWait`.
- Session rules:
  - A statement that fails with 1213 rolls back the **whole** open transaction, explicit or autocommit-off, releases its locks, and leaves no transaction open.
  - 1205 and 3572 roll back the statement only (the existing savepoint path), keeping the transaction and its locks.
  - Under autocommit, all three end the statement's own transaction, as any error does today.
- Counters:
  - `Shared.counters: Mutex<HashMap<PageId, Counters>>` with `struct Counters { auto_inc: u64, row_id: u64 }`, initialised from the catalog `TableDef` the first time a table is used.
  - `Exec::alloc_auto_inc(&self, def: &TableDef, explicit: Option<u64>) -> Result<Option<u64>>` returns the generated value (None for an explicit value). An explicit value moves the counter to `max(counter, v + 1)`.
  - `Exec::alloc_row_id(&self, def: &TableDef) -> Result<u64>` (1467 at the limit, as today).
  - `Exec::persist_counters(&self, def: &TableDef) -> Result<()>` writes the table's catalog `TableDef` with counters `max(stored, in-memory)`, **redo-only** (`Catalog::put(None, ...)`), re-reading the stored def under the catalog mutex so it never writes a stale clone.
  - INSERT allocates during phase 1 and calls `persist_counters` once, after phase 1 and before phase 2. Counters are never written through the transaction and never restored by rollback.
  - DROP TABLE removes the map entry.

- [ ] **Step 1: Write failing tests:**
  - `deadlock_error_rolls_back_whole_txn`. Using a second raw storage `Txn` on the pool and a locking pattern that makes the session's transaction the victim, assert:
    - the session's statement gets 1213;
    - `SELECT` afterwards shows its earlier writes gone;
    - no transaction is open (a following `COMMIT` is a no-op, and the next statement runs under autocommit).

    If staging a real cycle with a raw txn is impractical, inject: let a test hook make `lock_row` return `Error::Deadlock`. Report which.
  - `lock_timeout_keeps_txn_and_locks` (1205 on a key held by the raw txn: earlier statements' writes still visible to the session; the transaction is still open; its locks are still held, per `lock_count`).
  - `nowait_maps_to_3572` (through `lock_row` directly).
  - `auto_increment_rollback_leaves_gap`: BEGIN; INSERT gives id 1; ROLLBACK; INSERT gives id 2.
  - `failed_insert_consumes_values`, replacing the old assertion: ids 1, 2, then a failed multi-row insert, then the next gets the value after the failed ones. Write the expected ids explicitly in the test.
  - `counters_survive_crash` (crash-reopen helper from `crash_tests.rs`: insert, crash before any commit of a later txn; after reopen new ids are larger than any id handed out to a committed row).
  - `hidden_row_id_not_reused_after_rollback`.
  - Rewrite `atomic.slt` 129-150 to MySQL's behaviour (a failed INSERT consumes values), with the expected ids written out.
- [ ] **Step 2: Run, confirm failures.** Run: `cargo test -p rustql-engine`
- [ ] **Step 3: Implement.**
- [ ] **Step 4: Run.** Run: `cargo test --workspace`. Everything passes.
- [ ] **Step 5: Commit** `feat(engine): row-lock plumbing, lock errors, non-transactional AUTO_INCREMENT`

### Task 7: Engine — INSERT through checked inserts

**Files:**
- Modify: `crates/engine/src/dml.rs` (insert), `crates/engine/src/index.rs` (`add_entries` through `try_insert_entry`; `unique_conflict` is kept for UPDATE's own-row checks until Task 8 replaces it)
- Test: `crates/engine/src/mvcc_tests.rs` (new tests), existing slt

**Interfaces:**
- Consumes Tasks 5 and 6.
- Produces `Exec::insert_row(&mut self, def: &TableDef, tree: &mut BTree, key: &[u8], row: &[Value], bytes: &[u8]) -> Result<()>`, which Task 8 reuses for a primary-key change. It loops:
  - `try_insert_version`:
    - `Inserted`: continue.
    - `Exists(k)`: `lock_row(S, NextKey, Implicit::Record)`, then `latest(k)`. Live gives 1062 (`duplicate`). Delete-marked gives `lock_row(X, RecordOnly)` and retry.
    - `GapLocked(n)`: `lock_row(X, InsertIntention, Implicit::None)` on `n`, then retry.
  - Then each secondary index through `try_insert_entry`, with `UniqueCheck` for unique indexes (`live` decodes the clustered row and compares `index_values`). `Exists(e)` gives `lock_row(S, NextKey, Implicit::Clustered)` on `e`, then re-check; still live gives 1062 (`unique_violation`). `GapLocked` is as above.
  - `leave_entries` for a dead row, as today.
- Phase 1 keeps the non-key checks (types, NOT NULL, row size, counters). The duplicate checks move into `insert_row`. The in-statement `batch_keys`/`seen` sets may stay, for the early error on duplicates within one statement.

- [ ] **Step 1: Write failing tests** (single session plus a raw `Txn`):
  - `insert_waits_for_gap_lock`: the raw txn holds S gap-only on the next key; INSERT times out with 1205 at 300 ms.
  - `insert_into_other_gap_proceeds`.
  - `insert_over_uncommitted_insert_waits`: the raw txn inserts key 5 via `try_insert_version`; the session's INSERT of 5 times out.
  - `insert_duplicate_after_holder_commits_is_1062`: thread; the raw txn commits after 200 ms; the INSERT gets 1062.
  - `insert_after_holder_rolls_back_succeeds`.
  - `unique_secondary_duplicate_waits_then_1062`.
  - `statement_failing_midway_changes_nothing` (multi-row INSERT where row 3 is a duplicate: rows 1-2 are gone afterwards; under autocommit and inside BEGIN).
  - All existing slt pass unchanged.
- [ ] **Step 2: Run, confirm failures.** Run: `cargo test -p rustql-engine insert`
- [ ] **Step 3: Implement.**
- [ ] **Step 4: Run.** Run: `cargo test --workspace`. Everything passes.
- [ ] **Step 5: Commit** `feat(engine): INSERT takes insert-intention and duplicate-check locks`

### Task 8: Engine — UPDATE and DELETE: index access paths and locking scans

**Files:**
- Modify: `crates/engine/src/dml.rs` (replace `matching`), `crates/engine/src/query/access.rs` (expose access choice for one table + WHERE)
- Create: `crates/engine/src/locking_scan.rs`
- Test: `crates/engine/src/mvcc_tests.rs`; `crates/engine/tests/slt/` (existing, unchanged results); new `crates/engine/tests/slt/update_access.slt` (EXPLAIN-free: results only)

**Interfaces:**
- Consumes Tasks 4–7.
- Produces:
  - `pub(crate) fn choose_table_access(def: &TableDef, selection: Option<&Expr>) -> Access`, reusing `choose_access`. `Access` is `Full`, `Primary{lower, upper, eq_unique: bool}` or `Secondary{index, lower, upper, eq_unique: bool}`; reuse the existing type if one fits.
  - `pub(crate) struct LockingScan` / `fn locking_scan(exec: &mut Exec, def: &TableDef, access: &Access, mode: LockMode, wait: LockWaitPolicy, visit: &mut dyn FnMut(&mut Exec, &[u8], Vec<Value>) -> Result<ScanStep>) -> Result<()>`, with `enum ScanStep { Keep, Reject }`. Task 9 reuses this.
- Locking rules (spec "Which locks a statement takes"):
  - For each record the access path visits (via `latest_range` or the secondary `range`), delete-marked included:
    - RR: next-key. RC: record-only.
    - Except an `eq_unique` lookup that finds a live record, which takes record-only.
    - Through a secondary index, also take record-only on the clustered record, same mode.
  - After the grant, re-read with `latest`. Skip deleted rows, still locked. Call `visit` with the decoded row.
  - On `Reject` under RC, `unlock_record` both locks.
  - After the range, under RR: next-key on `key_after(range end)`. That is `Supremum` for a full scan, or GapOnly when an `eq_unique` lookup found nothing.
  - SKIP LOCKED skips a row whose record lock is not granted. NOWAIT gives 3572.
- UPDATE and DELETE use `locking_scan` with X and `Wait`, collecting the matching rows, then write as today. A primary-key change marks the old key deleted and calls `insert_row` (Task 7) for the new one. The new-key duplicate check moves there.

- [ ] **Step 1: Write failing tests** (single session plus a raw `Txn`):
  - `update_by_pk_waits_only_for_that_row` (raw txn holds X record on key 1: `UPDATE ... WHERE id = 2` succeeds at once, `WHERE id = 1` times out).
  - `update_full_scan_rr_locks_supremum` (after `UPDATE t SET v = v` in an open RR txn, a raw txn's insert-intention on `Supremum` times out).
  - `update_rc_releases_rejected_rows` (RC, `UPDATE t SET v=0 WHERE v = 7` on a full scan: afterwards `lock_count()` equals the locks on the matched rows only).
  - `delete_through_secondary_locks_clustered` (raw txn holds X on the clustered key: `DELETE WHERE sec = x` times out).
  - `update_pk_change_checks_duplicate`.
  - `update_access_slt`: results of UPDATE/DELETE with PK equality, PK range, secondary equality, unique secondary, and no usable index, all identical to before.
  - All existing tests pass.
- [ ] **Step 2: Run, confirm failures.** Run: `cargo test -p rustql-engine`
- [ ] **Step 3: Implement.**
- [ ] **Step 4: Run.** Run: `cargo test --workspace`. Everything passes.
- [ ] **Step 5: Commit** `feat(engine): UPDATE/DELETE use index access paths and lock what they scan`

### Task 9: Engine — locking reads

**Files:**
- Modify: `crates/engine/src/query/mod.rs`, `crates/engine/src/query/exec.rs`, `crates/engine/src/locking_scan.rs`
- Test: `crates/engine/src/mvcc_tests.rs` (threads: locking reads don't take the write lock, so two sessions can conflict now); `crates/engine/tests/slt/locking_sql.slt` (the stub cases become real)

**Interfaces:**
- Consumes Task 8's `locking_scan` rules.
- Produces: `query::exec::build(plan, db, mode, lock: Option<&RowLocking<'_>>)`, with `pub(crate) struct RowLocking<'a> { txn: &'a Txn, mode: LockMode, wait: LockWaitPolicy, timeout: Duration, read_committed: bool }`.
  - `TableScan` and `IndexScan` (primary and secondary) under `Some(lock)` lock as Task 8's rules, and read `ReadMode::Latest` after each grant.
  - Every table read in the SELECT is locked (joins included).
  - `trait Operator` gains `fn reject_last(&mut self) {}`, a default no-op. A `Filter` directly over a locking scan calls it when its condition rejects a row. Under RC the scan then `unlock_record`s that row.
- `Exec::select` removes Task 1's stub. With `sel.lock` it builds with `RowLocking`. A locking SELECT under autocommit runs in its own transaction; commit releases the locks.

- [ ] **Step 1: Write failing tests:**
  - `for_update_blocks_update` (session A `BEGIN; SELECT ... WHERE id=1 FOR UPDATE`; session B's `UPDATE ... id=1` times out at 300 ms; after A commits it succeeds).
  - `for_share_compatible_with_for_share`.
  - `for_share_blocks_for_update`.
  - `rr_range_for_update_blocks_insert_in_range_only` (A: `SELECT ... WHERE id BETWEEN 10 AND 20 FOR UPDATE`; B's INSERT of 15 times out; B's INSERT of 100 succeeds).
  - `rc_range_for_update_does_not_block_insert`.
  - `rc_rejected_rows_unlocked` (`lock_count`).
  - `nowait_gives_3572`.
  - `skip_locked_returns_unlocked_rows`.
  - `locking_read_sees_latest_committed` (under RR, after another session commits a change, a plain SELECT shows the old value and `FOR SHARE` shows the new one).
  - `autocommit_locking_read_releases`.
  - The slt: the locking clauses return correct rows in a single session.
- [ ] **Step 2: Run, confirm failures.** Run: `cargo test -p rustql-engine`
- [ ] **Step 3: Implement.**
- [ ] **Step 4: Run.** Run: `cargo test --workspace`. Everything passes.
- [ ] **Step 5: Commit** `feat(engine): SELECT ... FOR UPDATE / FOR SHARE / NOWAIT / SKIP LOCKED`

### Task 10: Remove the write lock; purge under row locks

**Files:**
- Modify: `crates/engine/src/locks.rs` (delete `WriteLock`), `crates/engine/src/session.rs`, `crates/engine/src/database.rs`, `crates/storage/src/purge.rs`, `crates/storage/src/buffer.rs`
- Test: `crates/engine/src/mvcc_tests.rs` (rewrite the write-lock tests), `crates/engine/src/locks.rs` (remove the WriteLock tests), purge tests in `crates/storage/src/purge.rs`

**Interfaces:**
- Remove:
  - the `WriteLock` type and `Shared.write`;
  - `SessionState.holds_write`;
  - the write-lock branch of `lock_for` and `lock_for_ddl`.

  DDL keeps the exclusive schema lock and the full purge.
- Purge:
  - A purge mutex (`BufferPool.purge_lock: Mutex<()>`). `purge` and `purge_all` take it, `purge` with `try_lock` (skip if busy).
  - Purge gets its own lock owner.
  - Before checking each `Version`/`LeftEntry` record, purge requests X record-only on the row's clustered key with `NoWait`. If that fails, it stops this round, leaving the log at the head, and returns the count so far. It releases the lock after the record's step.
  - The doc comments saying "the caller must run no writer alongside purge" are replaced.
- `Session::purge_step` no longer checks or takes a write lock. `Database::purge` (tests) no longer takes it.
- Rewrite the 5a tests that assumed one writer:
  - `second_writer_waits_then_proceeds` becomes `second_writer_on_same_row_waits_then_proceeds`;
  - add `writers_on_different_rows_run_concurrently`;
  - `second_writer_times_out_1205` and `second_writer_timeout_keeps_earlier_writes` use the same row.

  Keep each test's intent.

- [ ] **Step 1: Write failing / rewritten tests:**
  - `writers_on_different_rows_run_concurrently` (A and B each `BEGIN; UPDATE` a different row; both succeed while both are open).
  - `same_row_second_writer_sees_first_commit` (no lost update: A sets v=v+1, B sets v=v+1 and waits; after both commit, v rose by 2).
  - `purge_skips_row_held_by_writer` (storage: a writer holds X on a delete-marked row's key; `purge` returns 0 and the history is unchanged; after the writer commits, `purge` removes it).
  - `concurrent_purge_steps_dont_overlap`.
  - The rewritten 5a tests.
- [ ] **Step 2: Run, confirm failures.** Run: `cargo test -p rustql-engine mvcc` and `cargo test -p rustql-storage purge`
- [ ] **Step 3: Implement.**
- [ ] **Step 4: Run.** Run: `cargo test --workspace`. Everything passes.
- [ ] **Step 5: Commit** `feat: remove the single write lock; purge under row locks`

### Task 11: Concurrency suite, stress test, crash, wire, README

**Files:**
- Create: `crates/engine/src/concurrency_tests.rs` (registered in `lib.rs` under `#[cfg(test)]`)
- Modify: `crates/engine/src/crash_tests.rs`, `crates/server/tests/sessions.rs`, `README.md`
- Test: as listed

- [ ] **Step 1: Write the tests** (threads; each with a lock timeout ≤ 2 s and a hard deadline):
  - `duplicate_new_key_second_waits_then_1062`
  - `duplicate_new_key_second_inserts_after_rollback`
  - `classic_insert_deadlock`: three sessions. T1 inserts k. T2 and T3 insert k and wait. T1 rolls back. Exactly one of T2/T3 gets 1213, the other inserts and commits; k exists once.
  - `cross_update_deadlock`: A updates row 1 then 2, B updates 2 then 1. Exactly one 1213; the victim's changes are gone; the other commits.
  - `rr_no_phantom_for_locking_reads` (a repeated `FOR UPDATE` range read in A returns the same rows while B's insert into the range waits).
  - `lock_table_empty_after_all_commit` (`lock_count() == 0`).
  - `stress_transfers`: 8 threads × 200 random transfers between 10 accounts with 1000 each, in transactions, retrying on 1213 (and on 1205). At the end the sum is 10000 and every balance ≥ 0, checked by `SELECT ... WHERE balance >= amount` before debit under `FOR UPDATE`. Bounded to a reasonable runtime in debug, under 30 s.
  - Crash: `two_writers_active_at_crash`: both transactions' changes are gone after reopen, committed ones stay, purge and new writes work.
  - Wire (`sessions.rs`): `two_connections_deadlock_one_gets_1213_40001`.
- [ ] **Step 2: Run.** Run: `cargo test --workspace`. Everything passes. These tests exercise finished code; a failure here is a bug in Tasks 2–10, fixed in this task.
- [ ] **Step 3: README.**
  - Mark 5b done in the roadmap. Leave 5c listed.
  - Add a section "Watching locks and deadlocks" with two mysql.exe windows: FOR UPDATE blocking an UPDATE, then a cross-update deadlock showing `ERROR 1213 (40001)`.
  - Mention `innodb_lock_wait_timeout`.
  - Note that AUTO_INCREMENT values are no longer reused after a rollback.
- [ ] **Step 4: Commit** `test: concurrency suite, stress, crash and wire deadlock tests; docs: locking walkthrough`
