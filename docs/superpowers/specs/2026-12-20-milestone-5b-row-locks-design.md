# Milestone 5b: Row locks and concurrent writers

Date: 2026-12-20. Branch: `milestone-5b-locks`, off `milestone-1-storage` at 622d224 (M6
merged as PR #8). Parent design: `2026-12-05-rustql-design.md`, milestone 5. Previous
concurrency milestone: `2026-12-17-milestone-5a-mvcc-design.md`.

## Intent

RustQL is a learning and portfolio project: a MySQL-like DBMS in Rust in which every core
layer is hand-written, the InnoDB way. Milestone 5 (concurrency) was split at the user's
request into 5a (sessions, MVCC reads, purge, one write lock: done) and the rest, which
the user has now split again:

- **5b (this document):** a lock manager with InnoDB's record, gap, next-key and
  insert-intention locks; locking reads; deadlock detection; and the single write lock
  removed, so transactions write concurrently. Everything a user can see from SQL.
- **5c (later):** B+tree latch crabbing, concurrent mtrs, disk I/O outside the buffer
  pool mutex. Throughput only: no SQL-visible change.

The point is to learn how InnoDB actually locks: which records a statement locks and why,
how gap locks stop phantoms, why a duplicate-key check takes a shared lock (and how that
produces the classic insert deadlock), how implicit locks avoid a lock-table entry per
inserted row, and how a wait-for graph picks a deadlock victim. So the rules below follow
InnoDB's, and where RustQL differs it says so.

## Goals

1. Two sessions can both have write transactions open at once. A writer only waits for
   another when they want conflicting locks on the same index records or gaps.
2. Row locks as InnoDB has them: shared (S) and exclusive (X); record-only, gap-only and
   next-key (record plus the gap before it); insert-intention. Held until the transaction
   ends (two-phase locking), kept after a statement rollback.
3. Locking reads: `SELECT ... FOR UPDATE`, `SELECT ... FOR SHARE`,
   `SELECT ... LOCK IN SHARE MODE`, each optionally with `NOWAIT` or `SKIP LOCKED`.
4. Under REPEATABLE READ, locking reads, UPDATE and DELETE take next-key locks on what
   they scan, so a repeated locking read sees no phantoms. Under READ COMMITTED they take
   record locks only, and release a record's lock as soon as the WHERE clause rejects the
   row.
5. Deadlock detection: a lock wait that would close a cycle in the wait-for graph fails
   one transaction, chosen as InnoDB does, with ERROR 1213; that transaction is rolled
   back whole.
6. Lock waits time out after `innodb_lock_wait_timeout` seconds (default 50, settable per
   session) with ERROR 1205; only the statement is rolled back.
7. AUTO_INCREMENT and hidden row ids become non-transactional, as in MySQL: a rolled-back
   insert leaves a gap.
8. Plain `SELECT` stays a non-locking consistent read: it never waits for a row lock.
9. Everything from M1 to M6 keeps working: SQL behaviour, crash safety, the wire protocol,
   and the existing tests, rewritten only where they assert on the write lock or on
   AUTO_INCREMENT rollback.

## Non-goals (5b)

- B+tree latch crabbing, concurrent mtrs, I/O outside the pool mutex: 5c (see Approaches).
- Table-level intention locks (IS/IX) and `LOCK TABLES`. With no `LOCK TABLES`, IS/IX can
  never conflict with anything; the existing schema lock already keeps DDL away from open
  transactions. (My call: this drops the IS/IX line from the sketch the user approved,
  because it would be code that never acts.)
- `FOR UPDATE OF tbl`, locking reads inside subqueries with their own locking clause.
- Semi-consistent reads (InnoDB's RC trick of letting UPDATE skip a locked row whose
  committed version doesn't match).
- READ UNCOMMITTED and SERIALIZABLE (still refused with 1235).
- Lock introspection: `performance_schema.data_locks`, `SHOW ENGINE INNODB STATUS`.
- `innodb_deadlock_detect = OFF`, `innodb_rollback_on_timeout = ON`, autoinc lock modes
  other than InnoDB's default "interleaved".
- Spatial or predicate locks; foreign keys (RustQL has none).

## Anti-goals

- A lost update or a write skew that InnoDB would prevent: two transactions both
  modifying the latest version of a row, a write over another transaction's uncommitted
  version, or two transactions both inserting the same primary or unique key.
- Under REPEATABLE READ, a locking read or UPDATE/DELETE whose scanned range gets a new
  row inserted by another transaction before the first one ends.
- Waiting for a row lock while holding a tree latch, the mtr mutex, the catalog mutex or
  any other mutex. Lock waits happen only with no latch held.
- A deadlock between threads that the lock manager doesn't see (an undetected cycle
  through latches, or between a row lock and the schema lock that never times out).
- Purge removing a record or index entry that a running writer is relying on.
- Any regression of crash safety, MVCC reads, purge correctness or the wire protocol.

## Constraints

- Zero external crates, as in the rest of the workspace.
- Data format stays v3 if at all possible: locks live in memory only (as in InnoDB), and
  recovery runs before any session, so it needs none. If the counter change (Goal 7)
  needs a format change, it bumps to v4 and refuses v3, as before.
- Tests run in WSL (Smart App Control blocks cargo-built executables on Windows).
- Lock tests need threads. Every test that waits uses a short `innodb_lock_wait_timeout`
  (or `Database::set_lock_wait_timeout`) and a bounded deadline, so a regression fails
  instead of hanging the suite.

## Approaches considered

How far 5b goes into the storage layer's concurrency:

1. **Row locks + one mtr at a time (chosen).** Writers interleave at the transaction
   level: each holds row locks for its lifetime, but the physical page changes (mtrs) of
   all sessions run one at a time under a pool-wide mtr mutex. Today's per-tree latch
   (exclusive for a whole write) stays. Every SQL-visible behaviour of concurrent writers
   is there; throughput is not. Since no 5a code path ever ran two mtrs at once (readers
   make none; purge held the write lock), this avoids defining a page-latch order for
   concurrent mtrs on shared pages (header, transaction-system slots, history list, free
   list) in the same milestone as the lock manager.
2. **Row locks + concurrent mtrs + crabbing in one go.** Rejected by the user's 5b/5c
   split: it lands the two riskiest concurrency changes together.

Where the lock manager lives:

1. **In the storage crate, next to the transaction system (chosen).** Locks are keyed by
   index records, implicit locks need the row's `trx_id` and the active-transaction set,
   purge needs to test locks, and the deadlock victim's weight (undo records) lives
   there. The engine decides *which* locks a statement takes; storage provides *how*.
2. In the engine. Rejected: it would need storage internals (trx ids, active set, undo
   sizes) pushed up through the API.

How freshly inserted rows are locked:

1. **Implicit locks (chosen, as InnoDB).** A clustered record whose latest version was
   written by a still-active transaction other than you is X-locked by that transaction,
   without any lock-table entry. A session that needs to wait for it first converts it
   into an explicit lock owned by the writer, then waits. A secondary-index entry is
   implicitly locked when its row's clustered record is.
2. Explicit X lock on every write. Simpler, but loses the most InnoDB-specific idea in
   the milestone and grows the lock table by one entry per written row.

## Design

### Lock objects and compatibility

- A lock is on one index record or the gap before it, named by
  `(tree, key)`: the tree's meta page id and the record's full key bytes (for a secondary
  index, the entry key, which includes the primary key). Each tree also has a
  *supremum*, a pseudo-record after its last key, whose "record" part is never locked;
  locking it locks the gap after the last key.
- Modes: S or X. Kinds: next-key (record + gap before it), record-only, gap-only,
  insert-intention (a gap kind used only by inserts).
- Conflicts, InnoDB's matrix: gap-only and the gap part of next-key locks never conflict
  with each other (S or X), only with insert-intention requests of other transactions;
  a granted insert-intention lock blocks nothing (not even a later gap or next-key
  request), and insert-intention locks never conflict with each other; the record parts
  conflict S/X as usual. A transaction never conflicts with itself.
- Gap identity follows records: a gap is "the gap before key K". When a record K is
  inserted into the gap before N, K's gap inherits the gap locks held on N (so a gap
  locked before the insert stays locked after it).
- **Physical removal (rollback of an insert, statement or full, and purge).** When a
  record K is physically removed from a tree, every lock on K except insert-intention
  ones, granted *or waiting*, is inherited as a granted gap-only lock of the same mode
  and owner on the next record (or the supremum), InnoDB's `lock_rec_inherit_to_gap`;
  then K's waiters are woken and re-find their record. This is what makes the classic
  insert deadlock happen (T1 inserts k; T2 and T3 wait for S on k; T1 rolls back; T2
  and T3 now both hold S gap locks where k was, and each one's insert-intention waits
  for the other's: one gets 1213). (My call, settling a builder-check question.)
- Delete-marked records stay lockable until purge removes them, as in InnoDB.
- Waits are FIFO per record among conflicting requests: a new request that conflicts
  with an earlier *waiting* request waits behind it.

### Which locks a statement takes

Under REPEATABLE READ ("RR") and READ COMMITTED ("RC"):

| Statement | Locks |
|---|---|
| Plain SELECT | none (consistent read, unchanged) |
| `FOR SHARE` / `LOCK IN SHARE MODE` | S on each scanned index record: next-key (RR) or record-only (RC); RR also takes S on the supremum (or the record after the range) to close the range |
| `FOR UPDATE` | the same with X |
| UPDATE, DELETE | X, as `FOR UPDATE`, on the records of the index used to find the rows (and, through a secondary index, X record-only on each reached row's clustered record); the secondary entries it writes are covered by the clustered record's lock (implicit locks) |
| INSERT | an insert-intention lock on the gap the new key goes into (waits for other transactions' gap locks there); the new record is then implicitly locked |
| INSERT duplicate check | finding an existing key (live or delete-marked) for a primary or unique key: S lock on it, next-key under both RR and RC (InnoDB's rule), then 1062 if it is live after the lock is granted; check and write are one step (see Transactions) |

- **Through a secondary index**, every row the scan reaches (matching or not, before the
  WHERE clause is evaluated) also gets a record-only lock of the same mode on its
  clustered record, for locking reads and for UPDATE/DELETE alike, as InnoDB does.
  Otherwise `SELECT ... WHERE sec_col = x FOR UPDATE` and `UPDATE ... WHERE pk = ...`
  would never conflict. Under RC both locks are released when the WHERE clause rejects
  the row. (My call, settling a builder-check question.)
- "Scanned" means every record the chosen access path visits, matching or not: a full
  table scan under RR locks every row and the supremum, as in InnoDB. That's the lesson,
  not a bug. An equality lookup on a unique index of a row that exists takes a
  record-only lock (InnoDB's unique-search optimization); one that finds nothing locks
  the gap.
- Under RC, once a scanned row has been evaluated and rejected by the WHERE clause, its
  lock is released at once (InnoDB parity). Under RR it is kept.
- Locking reads and writes are *current reads*: they read the latest version, after the
  lock is granted. If a lock had to be waited for, the record is re-read after the wait
  (it may have changed, or gone, meanwhile).
- `NOWAIT`: a lock that can't be granted immediately fails the statement with ERROR 3572
  "Statement aborted because lock(s) could not be acquired immediately and NOWAIT is
  set." `SKIP LOCKED`: a row whose record lock can't be granted immediately is skipped
  (no gap lock is taken for it).
- A locking read with autocommit on, outside a transaction, locks for the duration of
  its own statement transaction (as MySQL).
- Reads of other tables inside a write statement (subqueries in UPDATE/DELETE WHERE
  clauses) are consistent reads. (My call: MySQL takes S locks there under RR; RustQL
  has no `INSERT ... SELECT`, so the cases are few and it's documented as a gap.)

### Implicit locks

- On a lock request for a clustered record, the lock manager reads the latest version's
  `trx_id`. If that transaction is active (in `TxnSys.active`) and isn't the requester,
  the record is X-locked by it: the manager creates that explicit X record lock in its
  name (if not there yet) and the request then queues as any other.
- For a secondary entry, the implicit holder is found through the row's clustered record
  (the entry key carries the primary key): the entry is treated as implicitly X-locked
  by the clustered record's latest writer if that transaction is active and isn't the
  requester. (My call: this is conservative, since that writer may not have touched this
  entry, but it can only cause an extra wait, never a missed conflict.)
- The check and the conversion must be atomic with respect to that transaction's commit:
  the writer can't finish committing and release its locks between "is it active?" and
  "create a lock in its name". (A lock created for a transaction that has already left
  `active` would never be released.) The plan must say how: for example, the commit path
  removes the id from `active` and releases locks under the lock-system mutex, and the
  conversion holds that mutex across the check.

### Waiting, timeouts, deadlocks

- A lock request is made with no latch and no mtr held. If the B+tree operation that
  found the record holds a latch, it releases it before waiting, and the caller re-finds
  the record after the grant.
- A wait sleeps on a condition variable until granted, chosen as a deadlock victim, or
  `innodb_lock_wait_timeout` passes.
- Timeout: ERROR 1205 "Lock wait timeout exceeded; try restarting transaction"
  (SQLSTATE HY000). The statement is rolled back to its savepoint; the transaction stays
  open and keeps every lock it holds, including any the failed statement took (InnoDB).
- Deadlock detection runs when a request is about to wait: a depth-first search of the
  wait-for graph (each waiting transaction waits for the holders and earlier waiters it
  conflicts with). If the new wait closes a cycle, a victim is chosen: the transaction in
  the cycle with the lower *weight* (undo records written plus locks held), the requester
  on a tie. The victim's wait (or its request, if it is the requester) fails with
  ERROR 1213 "Deadlock found when trying to get lock; try restarting transaction"
  (SQLSTATE 40001), and its session rolls the whole transaction back, releasing its
  locks. Under autocommit that is the statement's own transaction.
- The victim is always rolled back by its own session's thread: the lock manager only
  marks it and wakes it.
- The schema lock and row locks never wait for each other in a cycle the detector can't
  see: a transaction takes the schema lock shared before any row lock, and DDL waits for
  the schema lock exclusively with the existing 1205 timeout.
- `innodb_lock_wait_timeout` becomes a session system variable (default 50, range
  1..1073741824, `SET [SESSION] innodb_lock_wait_timeout = N`; `GLOBAL` refused with 1227
  as other variables). `Database::set_lock_wait_timeout` stays as the test override of
  the default.

### Transactions, statements, the write lock

- The `WriteLock` is removed. The schema lock stays as it is (shared per transaction,
  exclusive for DDL, which still purges everything first).
- Commit releases every row lock after the commit mtr has committed (the commit's
  durability point per the flush policy). Rollback releases them after the last undo
  step.
- Statement rollback after an error keeps the transaction's locks.
- **Duplicate check and insert are one step (InnoDB's behaviour).** Today `dml.rs`
  checks every row (phase 1) and then writes (phase 2), with no latch held in between, so
  two transactions could both find key k free and both write it; for a unique secondary
  index the entries `(v, pk1)` and `(v, pk2)` are different keys, so nothing would even
  collide. So for every key an INSERT (or a primary-key-changing UPDATE) writes, per row
  and per index tree, the duplicate check and the write happen in one B+tree operation
  under that tree's exclusive latch: look for a conflicting key (for a unique secondary
  index, every entry with the same index values, stale ones included, whose row's latest
  version still has those values); if one is found, or the insert-intention lock on the
  target gap can't be granted, release the latch, take the needed lock (S next-key on
  the conflicting record, or the insert-intention lock), and retry the operation from
  the start. If the conflicting record is still live after the S lock is granted:
  ERROR 1062. Then two sessions inserting the same new key behave as in InnoDB: the
  second finds the first's record, waits on its implicit lock, and gets 1062 when the
  first commits, or inserts when it rolls back.
- Non-key checks (types, NOT NULL, row size) still run for every row before any write. A
  key error found mid-statement is undone by statement rollback, so "a failed statement
  changes nothing" still holds. (My call, settling a builder-check question.)
- Every lock taken is held to the end of the transaction (except RC's early release of
  rejected rows), so what was checked stays true.

### AUTO_INCREMENT and hidden row ids

- Both counters become in-memory per table, behind a short mutex, handed out at insert
  time, and never restored by rollback (MySQL's interleaved mode: concurrent inserts
  interleave, rollbacks leave gaps). The rule "an explicit value larger than the counter
  moves the counter" stays.
- They must still survive a crash without ever handing out a value twice. The plan
  chooses how (for example, a redo-only mtr writing the new high value to the table's
  catalog record or a per-table counter page, or recovering the counter as `max(key)+1`
  per table at open, which is what MySQL 5.7 did). They must not be written through the
  transaction's undo, which is what makes them roll back today.
- The M4/5a tests that assert "rollback restores the counter" are rewritten to assert the
  gap.

### Purge without the write lock

- Purge keeps its check-then-act steps, but they are now protected by row locks instead
  of the write lock: before checking a record of the history log (the row key it names),
  purge requests an X record-only lock on that row's clustered record *without waiting*.
  If the request can't be granted at once (a writer has the row locked, explicitly or
  implicitly), purge stops this round and leaves the log at the head, to be retried by a
  later purge step. Purge holds that lock only around the record's check and removal.
- Only one purge runs at a time (a purge mutex taken with `try_lock`; a session that
  can't take it skips its purge step).
- When purge physically removes a delete-marked record, gap locks on it move to the next
  record (see Lock objects), and a record lock request waiting on it is woken to re-find
  its record.
- DDL still purges everything under the exclusive schema lock, when no transaction is
  open.

### One mtr at a time

- A pool-wide mtr mutex: every mtr holds it from start to commit. Lock order: schema lock
  → (row lock waits, with nothing held) → tree latch → mtr mutex → checkpoint gate →
  pool mutex → frame lock → WAL mutex. The lock-system mutex may take the
  transaction-system mutex inside it, never the reverse. Neither is held across a wait
  except the lock-system mutex inside its own condvar wait.
- Readers take no mtr and are unaffected.
- 5c replaces this with concurrent mtrs and a page-latch order.

### SQL surface and errors

- Parser: `FOR UPDATE`, `FOR SHARE`, `LOCK IN SHARE MODE` at the end of a SELECT (after
  ORDER BY / LIMIT), optional `NOWAIT` | `SKIP LOCKED` after `FOR UPDATE`/`FOR SHARE`.
  `FOR UPDATE OF ...` gives 1235.
- `innodb_lock_wait_timeout` system variable (above).
- Errors: 1205 (HY000), 1213 (40001), 3572 (HY000), with their MySQL texts. The wire
  server's SQLSTATE table gains 40001 for 1213 if it lacks it.
- EXPLAIN is unchanged.

## Testing

- Lock-manager unit tests in storage: the compatibility matrix, FIFO waits, gap
  inheritance on insert and on purge removal, implicit-lock conversion, deadlock
  detection and victim choice (two- and three-transaction cycles), timeouts.
- Engine tests with two or three sessions on threads, each with a short lock-wait
  timeout and a hard test deadline:
  - two UPDATEs of the same row: the second waits, then sees the first's committed value
    (no lost update); of different rows: both proceed;
  - `FOR UPDATE` then UPDATE by another session waits; `FOR SHARE` + `FOR SHARE` don't;
  - RR phantom protection: a range `FOR UPDATE` blocks an INSERT into the range, not
    outside it; RC does not block it;
  - RC releases locks on rows the WHERE rejected;
  - duplicate-key: two sessions inserting the same new key: the second waits and gets
    1062 on commit of the first, or succeeds on its rollback;
  - the classic insert deadlock (three sessions, duplicate key, first rolls back) and a
    two-row cross-update deadlock: exactly one 1213, the victim's changes gone, the other
    commits;
  - NOWAIT gives 3572; SKIP LOCKED returns the unlocked rows;
  - 1205 rolls back only the statement and keeps the transaction and its locks;
  - AUTO_INCREMENT: concurrent inserts get distinct values; a rollback leaves a gap;
    values stay unique across a crash and reopen;
  - purge with concurrent writers: purge skips a row a writer holds, and finishes later.
- A stress test: N threads running random transfers between accounts in transactions,
  retrying on 1213; at the end the sum is unchanged and every account non-negative.
- Crash tests from 5a keep passing; add one with two writers active at the crash.
- Wire: one test that two connections deadlock and one of them gets 1213 / 40001.
- README: a short "watch a deadlock" walkthrough with two mysql.exe windows.

## Left to the builder (the plan)

- The lock table's data structure, and how a waiting request is represented and woken.
- The exact API between engine and storage for "lock this record / this gap / the
  supremum", and how a range iterator hands records to the engine for locking without
  holding the latch.
- How the AUTO_INCREMENT counter survives a crash (see above).
- The implicit-lock check for secondary entries (exact or conservative).
- Weight counting for victim choice beyond "undo records plus locks held".
- Task split. Expected shape: parser + sysvar; lock manager core (matrix, queues,
  waits, timeouts); deadlock detection; implicit locks + insert/duplicate locking; scans
  and locking reads (RR/RC rules, NOWAIT/SKIP LOCKED); UPDATE/DELETE + write-lock
  removal + mtr mutex; AUTO_INCREMENT; purge; stress/wire/README.

## Decisions log

- Split 5b/5c (user, 2026-12-20): row locks and concurrent writers first; crabbing,
  concurrent mtrs and I/O outside the pool mutex in 5c.
- InnoDB lock semantics: next-key under RR, record locks under RC with early release,
  insert-intention, S lock on duplicate check, implicit locks, wait-for-graph deadlock
  detection with weight-based victim, 1205 rolls back the statement, 1213 the
  transaction (proposed, approved by the user).
- AUTO_INCREMENT non-transactional, MySQL parity (proposed, approved).
- No IS/IX table locks (my call, see Non-goals).
- One mtr at a time in 5b (my call, see Approaches).
- Subquery reads inside writes are consistent reads (my call).
- After the builder check (my calls, all InnoDB parity): duplicate check and insert in one
  latched step per index with retry after a lock wait; physical removal turns locks on
  the removed record into gap locks on the next one; rows reached through a secondary
  index also lock their clustered record.
