# Milestone 5c — Concurrent storage: parallel mtrs, B+tree latch coupling, I/O outside the pool mutex

Status: design, agreed in conversation 2026-12-23 (builder check answered). Branch `milestone-5c-concurrency`, off `milestone-1-storage` at abddac0 (5b merged as PR #9).

## Intent

RustQL is a learning/portfolio DBMS that rebuilds InnoDB's core layers from scratch in Rust, using std only and no crates. Milestone 5b made row locking concurrent. Underneath it, though, the storage engine still runs one page change at a time:

- A pool-wide mtr mutex lets one mini-transaction (mtr) exist at a time.
- Every B+tree insert or delete holds the whole tree exclusively.
- Disk reads, evictions and log fsyncs happen under the buffer pool mutex or the WAL mutex.

So two sessions that never conflict on a row still queue behind each other.

5c makes the storage engine itself concurrent, the way InnoDB does it. Success means both of these:

1. **The mechanisms are right.** InnoDB's mtr latching rules, latch coupling with optimistic/pessimistic B+tree operations, I/O-fix states in the buffer pool, and group commit. Concurrency and crash tests prove them.
2. **The speedup is measurable.** A benchmark shows writers and readers actually running in parallel, with before and after numbers recorded in the README.

## Goals

- Several mtrs run at once. An mtr keeps its page latches until its log records are appended and its pages are stamped, then releases them. The pool-wide mtr mutex is removed.
- InnoDB's index-lock scheme for the B+tree:
  - Optimistic operations take the tree latch shared, descend with latch coupling, and X-latch only the leaf.
  - Operations that may change the tree's shape (split, merge, root change) restart as pessimistic operations under the tree latch exclusive.
  - Readers descend with S latch coupling.
- The shared metadata pages get their own short latches instead of relying on the mtr mutex:
  - an allocator (file-space) latch for the free list and page count;
  - a transaction-system latch for the next transaction id, the trx_sys slots and the history list.
- Undo logging is restructured the InnoDB way (§3a). The undo record is written in its own mtr before the index change. A transaction's undo-log end lives in its own undo-log header page, not in the shared trx_sys slot. The shared trx_sys page is therefore touched only when a transaction starts and when it commits or rolls back, not on every write.
- The 5b row-lock protocols run under the leaf page latch inside the mtr, the way InnoDB does it (§4a), instead of relying on writers holding the tree latch X.
- Buffer-pool I/O happens with the pool mutex released. Frames get an I/O-fix state (being read, being written) that other threads wait on: page misses, dirty-page eviction and `flush_all`.
- WAL group commit. Appends never wait on an fsync. One fsync makes everyone waiting at that moment durable.
- A debug-only latch-order checker that panics on an out-of-order acquisition.
- A `rustql-bench` program and before/after numbers in the README.

## Non-goals

- **Fuzzy checkpoints.** Checkpoints stay sharp: the checkpoint gate blocks new mtrs while all dirty pages are flushed. The benchmark configures a log size that keeps checkpoints rare during a run, and the README says so.
- **InnoDB's SX index-lock mode.** Pessimistic operations here take the tree latch X and so block readers of that tree. This is InnoDB 5.6 behaviour; 5.7+ uses SX, which lets readers continue.
- **Adaptive hash index, change buffer, multiple buffer pool instances, read-ahead, a background page cleaner.**
- **Parallelising recovery.** It stays single-threaded and runs before the pool is shared.
- **Any change to SQL behaviour, row locking (5b), MVCC visibility (5a) or the wire protocol.**
- **On-disk format changes beyond what §3a needs.** If moving the undo-log end into the undo-log header page changes what an existing field means, or adds one, the data format becomes **v4**. A v3 file is then refused with the existing "recreate the database" error, as at earlier format bumps. If §3a fits within v3 unchanged, the format stays v3. Either way the README states which.

## Anti-goals (these would make 5c a failure even if every test passed)

- **A correctness regression for speed.** That includes a lost update to a page, a log record order that differs from page-change order, a torn split visible to a reader, or a crash-recovery result that differs from the committed model.
- **A deadlock between latches.** Every latch acquisition follows the documented order, and the debug checker enforces it in every test run.
- **A benchmark that shows no multi-thread gain over the pre-5c baseline** on the write workloads at 4 threads. If that happens, it gets investigated and explained before the milestone is called done.
- **Flaky concurrency tests.** Timeouts are only guards; tests assert on outcomes, never on tight wall-clock bounds.

## Constraints

- std only, zero external crates (this includes the benchmark: no criterion).
- Rust edition and toolchain as the workspace has them. `cargo clippy --workspace --all-targets -- -D warnings` and `cargo fmt --check` are clean.
- Tests run in WSL, because Windows Smart App Control blocks cargo-built executables. The benchmark runs in release mode in WSL on the Linux filesystem (`/tmp`), not on `/mnt/c`.
- All existing tests keep passing (641 at abddac0), including the SimDisk crash property tests.
- Row-lock waits still happen with no latch held. The `LATCHES_HELD` debug assert stays.

## Approaches considered

| | What it is | Trade-off |
|---|---|---|
| **A. InnoDB index lock with latch coupling (chosen)** | Tree latch S for reads and optimistic writes, with latch coupling down to an X-latched leaf. A split or merge restarts under tree latch X. | Faithful to InnoDB, and same-table writers run in parallel. Splits briefly exclude the whole tree. Keeps the tree latch that purge, rollback and MVCC version walks already rely on. |
| B. Textbook latch crabbing with no tree latch | Writers latch-couple down and release ancestors once a child is "safe". | More parallel splits, but not InnoDB's design. Purge, rollback and MVCC reads would all have to be reworked around a tree latch that no longer exists. |
| C. Keep the whole-tree X latch; only make mtrs concurrent | Smallest change. | Same-table writers stay serial, so the benchmark could only show gains across different tables. |

Chosen by the user: **A, as one milestone** (not split further).

## Design

### 1. Mini-transactions hold their latches until commit

Today an mtr releases a page's frame lock when the page's guard drops, and it is only safe because one mtr runs at a time. The new rule, InnoDB's mtr memo:

- **An mtr owns every page latch it takes.** Fetching a page S or X through the mtr records the latch in the mtr's memo. The guard handed to the caller borrows the page; dropping that guard does not release the latch.
- **Commit, in this order:**
  1. Build the log records from the X-latched pages: an image or a diff, decided as today with the `imaged` set.
  2. Append them to the WAL as one contiguous group. The append returns the group's end LSN.
  3. Stamp that LSN into each changed page.
  4. Mark the pages dirty.
  5. Release every latch in the memo.

  The pages stay X-latched from first change to stamped LSN, so **log order equals change order for every page**. Recovery's assumptions (recovery.rs: groups replayed in log order, a page LSN gating a group, an image always replaying) keep holding unchanged.
- **Early release.** An mtr may release an S latch, or an X latch on a page it has not modified, before commit. Latch coupling needs this. Releasing a modified page early is a bug and is a debug panic.
- **Rollback of a failed mtr** keeps today's before-image restore. It is safe because the pages are still X-latched by the failing mtr, so nobody else has seen or changed them. `imaged` removal and unmapping of grown pages also happen before the latches are released.
- **The pool-wide mtr mutex (`mtr_lock`) and the `mtrs_are_serialized` test are removed.** The thread-local nested-mtr debug check (`MTR_OPEN`) stays: a thread still runs one mtr at a time.
- **The checkpoint gate stays.** Every mtr holds it shared and checkpoint takes it exclusive.
- **Readers outside an mtr** (`fetch_read`, MVCC version walks, the B+tree read paths) take page S latches. Today's frame `RwLock` semantics stay: S is shared with other readers, and excluded by an X holder.

A page latch that an mtr can hold beyond a guard's lexical scope cannot be a plain std `RwLockWriteGuard`. A hand-written RW latch (`Mutex` + `Condvar`, with explicit `lock_s`/`lock_x`/`unlock`) is the expected implementation. How it stores the page bytes is the builder's call.

### 2. Latch order

From outermost to innermost:

1. Schema lock (engine) → purge mutex → catalog mutex (engine).
2. *Row-lock waits happen here, with nothing below held.*
3. **Tree latches.** The clustered tree comes before its secondary indexes, as in 5b.
4. **Checkpoint gate (S).** It is taken when an mtr starts, so it now comes after the tree latch, exactly as today.
5. **Page latches of B+tree pages**, in this order within one tree:
   - parent before child;
   - left sibling before right sibling;
   - a page newly allocated during a split counts as a right sibling of the page being split.

   Across trees, the tree-latch order applies: an mtr that latches pages of two trees holds both tree latches in tree order first. Page latches across trees go one way only, from a secondary index to its table's clustered tree: the optimistic unique check (§4a) reads clustered pages (S) while it holds the index leaf X. Nothing latches a secondary-index page while holding a clustered page: `Txn::holder` releases the index leaf before it latches the clustered one (Task 10 ruling).
6. **Undo-log pages** of the mtr's own transaction.
7. **Transaction-system latch:** next transaction id, the trx_sys slots, and the history list head and tail pages; then a history-list end log's first page (unchecked; only under trx_sys X). History push and pop latch the first page of the log at the list's end *after* the trx_sys page, so the end they read can't change or be freed meanwhile (Task 8). Every other holder of such a page is a reader that waits for nothing while holding it.
8. **Allocator latch:** the free list head and page count in the header page, and the link inside a free page being popped or pushed.
9. **Buffer pool mutex.**
10. **WAL mutexes:** the append mutex, then the flush/file state (see §5).

The lock-system mutex (row locks) may still be taken under a tree latch or a page latch. Inside it, it nests only the transaction-system *mutex* (the in-memory active-transaction set). That mutex is distinct from the trx-sys *page latch* in item 7: an mtr may hold the trx-sys page latch and then take the active-set mutex, never the reverse.

**Debug latch-order checker.** In debug builds, every latch in the list above records its level in a thread-local stack. Acquiring a latch whose level is below the highest level held is a panic that names both latches. Within level 5 (pages of one tree), the parent→child and left→right rule cannot be checked from levels alone. The checker allows any order there, and the tree code's own debug assertions cover it. `Latched`/`LATCHES_HELD` from 5b stays; the checker sits next to it.

### 3. Shared metadata pages

- **Allocator.** `Mtr::new_page` and `Mtr::free_page` take the allocator latch (level 8). It is held, like any X page latch, until the mtr commits, as InnoDB holds the space latch for the mtr. Two allocating mtrs therefore serialise on it, but only allocating mtrs: splits, undo-log creation and growth, and the frees done by purge and DROP. An optimistic B+tree *index* change never allocates. A transaction's first write does allocate its undo-log page, but in the undo mtr (§3a), a separate short mtr, not in the index change. The "is this page in use" check in `new_page`/`free_page`, which compares pin counts today, must stay correct when other threads hold pins. The allocator never hands out a page another mtr holds latched or pinned.
- **One physical page, one latch.** This is a hard rule. No sub-page latches: a whole-page before-image rollback, full-page images in the log and page-LSN stamping all assume one writer per page.
- **Transaction ids** come from an in-memory counter under the transaction-system mutex. `HDR_NEXT_TXN` in the header is persisted lazily, InnoDB's write margin:
  - When the counter crosses the persisted value, a short mtr writes `next + margin` (margin is the builder's call, e.g. 256). Taking a new id normally touches no page.
  - Every checkpoint also persists the current counter, because the checkpoint resets the log that recovery would otherwise take the maximum id from.
  - Recovery sets the counter above both the persisted header value and every id in the log (today's `finish_header(max_txn)`).
- **History list.** It is appended at commit and popped by purge under the trx-sys latch (level 7). History readers (`has_history`, `history_len`, `history_pages`) keep the 5b purge-mutex rule.
- **Header mirror in the pool** (`page_count`, `root_pointer`, `trx_sys`, refreshed by `refresh_header`). It must not go stale under concurrent mtrs. It is refreshed from the page while the mtr holding the relevant latch commits, or removed and read from the page under its latch. **Builder's call.**

### 3a. Undo logging, the InnoDB way

Today, `Txn::log_undo` runs inside the same mtr as the index change. It updates the transaction's slot on the shared trx_sys page on every write, and on the first write it also latches the header page and allocates. Under §1's rule this would X-latch the trx_sys page (and often the header) for the whole of every write mtr in the system. Every write would serialise. The new structure:

- **Undo first, in its own mtr.** A write appends its undo record in an *undo mtr* that touches only the transaction's own undo-log pages, plus the allocator when the log needs a new page. The undo mtr commits. Then the *index mtr* applies the change, and the record it writes carries the roll pointer returned by the undo mtr. Only the transaction itself writes its undo log, so the two mtrs need no coordination between them.
- **Log end in the log's own header page.** The current end of a transaction's undo log, plus whatever else today's slot is rewritten for on each write, is kept in the undo log's first (header) page, which the transaction owns. The trx_sys slot is written only:
  - when the transaction claims a slot, on its first write;
  - when the transaction commits, moving the log to the history list;
  - when a rollback finishes.
- **Crash consistency.** A crash between the undo mtr and the index mtr leaves an undo record whose change never happened. Rollback and recovery must therefore tolerate an undo record whose index change is absent, the way InnoDB's rollback does. This is a newly reachable state that needs its own tests.
- **Downstream users of the undo-log end.** Rollback (`undo_to`, statement savepoints), crash recovery of active transactions, MVCC version walks and purge all now find the log end in the log header page. Each keeps today's behaviour and tests.
- **Format.** See Non-goals: v4 if the meaning of a field changes or a field is added, otherwise v3.

### 4. B+tree: optimistic and pessimistic operations

**Readers** (`get`, `get_row`, `latest`, `latest_range`, `key_after`, iterator refills, `check_invariants`):
- Take the tree latch S.
- Descend with S latch coupling: latch the child, then release the parent.
- Read the leaf under its S latch.

The 5b re-seek iterators already hold nothing between batches, and stay that way.

**Optimistic writes:** insert, `put_version`, `delete_mark`, `try_insert_version`, `try_insert_entry`, and a delete that leaves the leaf above the merge threshold.
- Take the tree latch S, then the checkpoint gate via `pool.mtr()`.
- Descend with S latch coupling through internal pages, then X-latch the leaf.
- If the change fits in the leaf without a split, and for a delete leaves the leaf above the merge threshold and non-empty, apply it and commit.
- Otherwise commit or roll back the mtr without changes, release everything, and restart pessimistically.

**Neighbour reads during an optimistic write.** The 5b checked inserts and the gap-lock checks may need the record after the leaf's last key, which lives in the right sibling. The write then S-latches the right sibling while holding the leaf X, which follows the left→right rule. Reaching left (the predecessor) while holding a leaf X is not allowed: an operation that needs its predecessor across a leaf boundary must be done pessimistically, or restructured to look rightward. **Builder's call** which, documented in the code.

**Pessimistic writes** (split, merge, root grow or collapse, `destroy`) take the tree latch X, then run today's algorithms. Under tree X no other operation is inside that tree, so the order among its pages is free. Purge (`purge.rs`) and rollback steps (`txn.rs` `undo_to`) keep taking the tree latch X, as in 5b. They are pessimistic operations.

### 4a. Row-lock protocols under page latches

Several 5b paths are correct today only because every writer takes the tree latch X. Under §4, optimistic writers hold only tree S plus the leaf's X page latch. These protocols therefore move under the leaf page latch, inside the mtr, as in InnoDB.

- **Implicit-lock conversion** (`Txn::holder` → `convert_implicit`): read the record's latest writer and convert, all while holding the record's leaf page latch (S). No writer can change that record while the latch is held, which is what the tree latch X guaranteed before.
- **Checked inserts** (`try_insert_version`, `try_insert_entry`): the duplicate lookup, the `successor` read (with a right-sibling S latch if needed, §4), `insert_blocked`, the write and `on_insert` stay one atomic unit. They run under the leaf X latch inside the index mtr instead of under tree X.
- **Lock inheritance on removal** (`on_remove` from rollback and purge): these remain pessimistic operations under tree X, so the 5b reasoning is unchanged.
- **Unique secondary-index check** (`duplicate`): it scans the entries sharing the unique prefix and reads the clustered tree.
  - If all prefix-sharing entries lie within the X-latched leaf and its right sibling, the check runs optimistically. Clustered reads happen under that tree's S latch and the clustered leaf's S latch, which follows the clustered-before-secondary order. A clustered *tree latch* is therefore already held, or taken before the secondary one, in the order of §2.
  - The check runs optimistically only if the leaf is leftmost, or its first key is strictly below the prefix. Otherwise the prefix range might extend into the left neighbour, and the insert runs pessimistically under tree X. A first key that merely does not share the prefix is not enough: a leaf whose first key is above the prefix can still have prefixed entries to its left after deletes, since separators are not updated when a leaf's smallest keys are removed.
- **Lock order:** the lock-system mutex is taken under page latches, as §2 already allows. No row-lock *wait* ever happens under a page latch. A conflict releases all latches by committing or rolling back the mtr unchanged, waits with nothing held, then retries from the top, exactly as 5b already does after a tree-latch release.
- **Tests:** the 5b row-lock tests stay green. New concurrency tests cover an optimistic insert racing a locking read's gap lock on the same leaf, and implicit-lock conversion racing an optimistic update of the same record.

**Readers of undo pages** (MVCC version walks): they keep running under the tree latch S of the tree whose record they started from, and take S latches on undo pages. A transaction writes its own undo pages under X in its mtrs. Purge frees only logs no reader can still need (5a/5b rules).

**`BTree::create`** needs no tree latch, because nothing else can see the tree yet.

### 5. Buffer pool I/O outside the pool mutex

- **Frame states:** free, reading, ready, writing.
  - The page table maps a page to its frame as soon as a read starts, with the frame in the reading state.
  - Another fetcher of the same page finds the mapping and waits on a condvar until the frame is ready or the read fails. A failed read removes the mapping, frees the frame, and wakes the waiters; each waiter retries the lookup (and so the read), getting its own read's error if the failure persists, or the page if it was transient.
- **Miss** (`pin_page`): claim a victim and map the page as reading under the pool mutex. Release the mutex. Read from disk. Re-take the mutex, mark the frame ready and notify.
- **Eviction of a dirty victim** (`claim_victim`):
  - Under the pool mutex, pick a frame with `pin_count == 0` and mark it writing, so nobody can pin it or reuse it.
  - Release the mutex. Take the frame's S latch to copy the bytes. `flush_to` the WAL up to the page LSN. Write the page. Re-take the mutex, unmap, and reuse the frame.
  - An X-latched page is always pinned by its mtr, so it is never a victim.
- **`flush_all`:** the same per-page sequence. A page with `mtr_pins > 0` is skipped, as today. The final file sync happens outside the pool mutex.
- **Rule:** no disk read, write, sync or WAL flush happens while holding the pool mutex. This is a debug assertion in the I/O wrappers.
- **SimDisk** is internally serialised and stays that way. It is a test device, not part of the concurrency claim.

### 6. WAL group commit

- **The append mutex guards the in-memory buffer and LSN assignment.** An append encodes the group under it, contiguously as today, and never does I/O.
- **Flushing:** `flush_to(lsn)` returns at once if `durable_end ≥ lsn`. Otherwise:
  - If a flush is already in progress, it waits on a condvar for `durable_end` to change and re-checks.
  - If not, it becomes the **leader**:
    1. Under the append mutex, it takes the current buffer contents up to the buffer end and marks a flush as in progress.
    2. It releases the append mutex, then writes and fsyncs. The file handle is under its own mutex, which is never held together with the append mutex.
    3. It re-takes the append mutex, advances `durable_end` to what it wrote, clears the in-progress flag and notifies everyone.

  Appends continue while the leader is in its fsync.
- **`write_to` (the NoSync policy), `reset`, the poisoned flag and `base_lsn`** keep their current meaning. A failed write or fsync poisons the log and wakes every waiter with the error.
- **Eviction's `flush_to`** joins the same protocol and so benefits from group commit too.

### 7. Tests

**Storage concurrency tests** (std threads, bounded joins, outcomes asserted). Each test asserts the outcome, then runs `check_invariants` on every tree it touched.

- **Concurrent optimistic inserts:** N threads insert disjoint key ranges into one tree, enough to force splits.
  - Expect every key present exactly once and the tree invariants to hold.
  - Also covers splits racing optimistic inserts and readers.
- **Concurrent mixed operations:** inserts, deletes (forcing merges and root collapse) and point and range reads on one tree.
  - A reader never sees a missing committed key, a duplicate, or a torn page.
- **Different trees:** writers on different trees really overlap. Shown by a barrier-style test in which two mtrs are open at once, never by timing.
- **Allocator:** concurrent splits in different trees plus frees by purge.
  - Expect no page handed out twice, every page reachable from exactly one tree or the free list, and a page-accounting check at the end.
- **Buffer pool:** a pool much smaller than the working set, with many threads reading and writing.
  - Expect no lost write after eviction, and concurrent misses on the same page to read it once.
  - A test-only counter on the disk wrapper is acceptable.
- **WAL group commit:**
  - N threads commit concurrently and every committed transaction is durable after a SimDisk crash.
  - A test-only fsync counter shows fewer fsyncs than commits under concurrency (asserted as `<`, not as a ratio).
- **Latch-order checker:** a deliberate out-of-order acquisition panics in debug.

**Crash tests:**
- The existing SimDisk property tests stay unchanged and green.
- New: several threads run random transactions against a SimDisk pool, then crash at a random point. Recovery must match the committed model, the same oracle `tests/crash.rs` uses.

**Engine and server:** the 5b concurrency suite, the `stress_transfers` test and the wire tests stay green unchanged.

**Debug asserts** stay enabled in every test run:
- latch order;
- no I/O under the pool mutex;
- no early release of a modified page;
- `LATCHES_HELD` on row-lock waits.

### 8. Benchmark

**A new workspace binary crate, `crates/bench`, building `rustql-bench`.**
- std only. It drives the engine through `Database`/`Session` executing SQL, the same public API the CLI uses.
- That API already exists at the baseline commit abddac0, so the same benchmark source can run against the pre-5c code.

**Workloads:** each runs at 1, 2, 4 and 8 threads, for a fixed duration per cell (default 5 s, configurable), after a warm-up. Each thread has its own session.
1. **insert-one-table:** autocommit `INSERT`s into one table, each thread on its own key range.
2. **update-one-table:** autocommit `UPDATE ... WHERE id = ?` on random ids of a pre-loaded table (default 100,000 rows). Conflicts are possible and rare. Lock waits and deadlock retries are counted and reported.
3. **insert-many-tables:** like 1, but each thread has its own table.
4. **point-select:** `SELECT ... WHERE id = ?` on random ids of the pre-loaded table.

**Options:**
- flush policy: Sync, the default, which exercises group commit; or NoSync.
- buffer pool size: default large enough to hold the data.
- WAL size before checkpoint: default large, so checkpoints are rare; the count is reported.
- data directory: default a fresh temp dir under `/tmp`.

**Output:** a Markdown table of transactions per second per workload and thread count, plus the machine's core count, the flush policy and the git commit.

**Baseline procedure:**
- Build the benchmark in a temporary git worktree at abddac0, with the bench crate copied in and nothing else changed.
- Run it once there, and once on the finished 5c branch, on the same machine with the same options.
- Record both tables in the README, with a short explanation of where the gains come from and where they stop (checkpoints, the allocator latch during splits, tree X during pessimistic operations).

The benchmark reports numbers. It is not a pass/fail test. The anti-goal above is the bar: no multi-thread gain on the write workloads at 4 threads means investigate before finishing.

### 8a. Engine bottlenecks

Engine-level serialisation is in scope only where removing it is cheap:

- **Table definitions.** Every statement reads them from the catalog under the global catalog mutex. They get an in-memory cache, invalidated by DDL, which already runs under the exclusive schema lock. With the cache, a statement on an unchanged schema takes no global mutex for its definitions.
- **AUTO_INCREMENT / row-id persistence** (`persist_counters`, a catalog write under the catalog mutex on every INSERT that advances a counter) stays as 5b built it. The benchmark tables use explicit primary keys and no AUTO_INCREMENT, and the README states this limit.
- **Any other engine bottleneck the benchmark reveals** is reported and explained, not fixed in 5c.

### 9. Documentation

- Lock-order comments in `buffer.rs`, `mtr.rs`, `btree/mod.rs` and `engine/src/locks.rs` are updated to §2.
- Every "mtrs run one at a time" statement is removed or corrected.
- **README:**
  - mark 5c done;
  - add a "Concurrency inside the storage engine" section (mtr latching, optimistic/pessimistic B+tree operations, I/O-fix states, group commit);
  - add the benchmark tables with how to run `rustql-bench`;
  - state the non-goals (sharp checkpoints, no SX).

## Left to the builder

These are explicitly open. Decide each one, document it in code, and report it:

- the page-latch implementation and how guards borrow page bytes from a latch held in the mtr memo;
- the transaction-id write margin (§3);
- the exact undo-log header fields, and whether that forces format v4 (§3a);
- the header-mirror strategy (§3);
- predecessor access during optimistic writes (§4);
- the merge threshold used to choose optimistic vs pessimistic delete. It must agree with the existing merge code, so that an optimistic delete never leaves a node the pessimistic path would have merged;
- the exact frame-state representation and condvar layout (§5);
- the benchmark's CLI flag names.

## Calls made in conversation (for the record)

- One milestone, not split.
- InnoDB index-lock approach (A) over textbook crabbing (B) and keeping the tree X latch (C).
- Group commit is in scope, because without it the benchmark measures fsync.
- Sharp checkpoints and the lack of SX are accepted non-goals.
- The benchmark reports numbers and has no threshold. Results are recorded before and after 5c.
- The debug latch-order checker is in scope.
- After the builder check (user decision): undo logging is restructured the InnoDB way (§3a), not kept in the same mtr as the index change. It may cost a format bump to v4.
- After the builder check (my calls, confirmed by the user):
  - the 5b row-lock protocols move under leaf page latches, and a unique-index insert that may reach its left neighbour runs pessimistically (§4a);
  - one page has one latch, and transaction ids come from an in-memory counter persisted lazily with a write margin (§3);
  - engine bottlenecks are fixed only when cheap: a table-definition cache, and explicit primary keys in the benchmark (§8a).
