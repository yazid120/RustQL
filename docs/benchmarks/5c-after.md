# Milestone 5c after (concurrent storage)

Measured on commit 587294a (the finished 5c branch, including the final
review's fixes: the page latch no longer issues a wake-up syscall on an
uncontended release, and `flush_all` copies pages outside the pool mutex),
on the same machine and with the same commands, build profile and data
directory as [`5c-baseline.md`](5c-baseline.md): 8 cores (WSL2 on Windows
11), data under `/tmp` (WSL ext4), frames 4096, `--rows 100000`, checkpoint
at 1 GiB, 5 s per cell after a 1 s warmup, a fresh database per run, the
median of 3 runs per cell. Lock waits (1205) and deadlock retries (1213)
were 0 in every cell of every run, the re-runs included.

```
cargo run --release --target-dir /tmp/rustql-target -p rustql-bench -- --repeat 3 --threads 1,2,4,8 --secs 5 --dir /tmp/rustql-bench-data
cargo run --release --target-dir /tmp/rustql-target -p rustql-bench -- --repeat 3 --threads 1,2,4,8 --secs 5 --nosync --dir /tmp/rustql-bench-data
```

Transactions per second; each cell is "before → after" (before is the
baseline table at abddac0).

## Sync (log synced at every commit)

| workload | 1 | 2 | 4 | 8 |
|---|---:|---:|---:|---:|
| insert-one | 138 → 181 | 144 → 190 | 166 → **380** | 147 → 385 |
| update-one | 137 → 165 | 103 → 179 | 157 → **328** | 141 → **563** |
| insert-many | 132 → 163 | 135 → 166 | 144 → **321** | 143 → **563** |
| point-select | 5680 → 6002 | 8922 → 8353 | 8512 → 7759 | 6742 → 6496 |

## NoSync

| workload | 1 | 2 | 4 | 8 |
|---|---:|---:|---:|---:|
| insert-one | 1627 → 3172 | 2227 → 3436 | 1849 → **3732** | 1853 → 1952 |
| update-one | 1915 → 2748 | 2243 → 3181 | 1389 → **3427** | 1266 → 2292 |
| insert-many | 1842 → 3187 | 2109 → 3482 | 1971 → **3506** | 1945 → 2606 |
| point-select | 6270 → 5950 | 8086 → 8217 | 8083 → 8085 | 6706 → 6478 |

## Cells re-run with `--repeat 7`

Point-select was re-run in both modes, and the Sync insert-one 8-thread
cell (which came out far below its neighbours in the run above), with
`--repeat 7` (median of 7), on abddac0 and on 587294a back to back, right
after the runs above. abddac0 was built from a throwaway clone at that
commit with the bench crate copied in, as in the baseline procedure; the
clone was deleted afterwards. (Its output header names 587294a, because the
bench reads the commit from the directory it is run in; the code measured
was abddac0's.)

| cell (median of 7) | abddac0 | 587294a | change |
|---|---:|---:|---:|
| point-select Sync, 1 thread | 5532 | 5478 | -1% |
| point-select Sync, 2 threads | 8451 | 7878 | -7% |
| point-select Sync, 4 threads | 8388 | 7422 | -12% |
| point-select Sync, 8 threads | 6223 | 6185 | -1% |
| point-select NoSync, 1 thread | 6047 | 5485 | -9% |
| point-select NoSync, 2 threads | 8412 | 8123 | -3% |
| point-select NoSync, 4 threads | 7954 | 8191 | +3% |
| point-select NoSync, 8 threads | 6488 | 6500 | 0% |
| insert-one Sync, 8 threads | 183 | 698 | 3.8x |

The Sync insert-one 8-thread cell of the median-of-3 run (385) was noise:
at `--repeat 7` it is 698, against 183 for the old code. Point-select is
still below the old code in most cells, by 1 to 12%, and level or above in
two; the medians move by some percent between back-to-back runs of the same
code (abddac0's 1-thread NoSync was 5721 in the earlier re-run and 6047
here), so only the 2- and 4-thread Sync and the 1-thread NoSync cells are
clearly lower.

Before the review fixes (commit 1b80929), NoSync point-select at
`--repeat 7` was 2% to 20% below the old code (-20% at 4 threads; Sync was
not re-run then), and NoSync 1-thread writes (median of 3) were 2064 to
2749 tps against 2748 to 3187 now.

## Reading the results

- **Sync writes scale with threads now.** At 4 threads they run 2.1 to 2.3
  times the baseline; at 8 threads update-one and insert-many run about 4
  times the baseline, and insert-one 3.8 times at `--repeat 7`. Before 5c
  every commit paid its own fsync behind the global mtr mutex (about
  100-170 tps whatever the thread count). With WAL group commit, one
  leader's fsync makes every commit appended meanwhile durable, and appends
  never wait for an fsync, so throughput grows with the number of
  committers. One thread still pays one fsync per commit (about 160-180
  tps): group commit cannot help a lone writer.
- **NoSync writes peak at 4 threads**, 1.8 to 2.5 times the baseline there.
  update-one gains most (1389 → 3427), probably because its writes never
  change a tree's shape (the new version of a fixed-size row fits in its
  leaf), so the optimistic path nearly always succeeds and an update rarely
  takes a tree X latch. Single-thread NoSync is up 43 to 95%, most likely
  from cheaper per-statement work: transaction ids handed out from memory
  instead of a header write per transaction, the table-definition cache,
  Task 10's faster page diffing, and (new with the review fix) no
  `futex_wake` syscall on each uncontended page-latch release, which every
  statement makes dozens of times (not profiled per item; the single-thread
  numbers rose by 16 to 39% between 1b80929 and 587294a, and the latch
  change is the only code change between them that runs on that path in
  release builds).
- **At 8 threads NoSync gains less**: +5% (insert-one, within noise), +34%
  (insert-many) and +81% (update-one), all below the 4-thread numbers. The
  write path still has serialisation points that every transaction
  crosses, whatever its tree (unmeasured; candidates in order of
  suspicion):
  - the transaction-system page, X-latched twice per write transaction (an
    undo slot claimed at its first write, the history-list push at commit);
  - purge, tried after every commit, which pops the history list under the
    same latch and frees undo pages under the allocator latch;
  - the WAL append mutex and file mutex (a `write` per commit in NoSync);
  - the lock-system mutex.

  With 8 threads on 8 cores and condition-variable latches (no spinning),
  each contended hand-off is a sleep and a wake-up, so convoys cost more as
  threads are added. A per-latch wait counter would settle it; that is left
  for later.
- **Point-select is slightly slower than before 5c** in most cells (-1% to
  -12% at `--repeat 7`, level or +3% in two). Readers held the tree latch
  shared before 5c as well; what is new is the read path below it: the
  descent latch-couples (S on the child before the parent is released)
  through the hand-written page latch, whose `lock_s`/`unlock_s` each lock
  the latch's internal mutex, where before 5c a page read took a std
  `RwLock` read lock (an atomic fast path). Every reader passes the meta
  and root pages, so their latch mutexes are shared hot spots. Removing the
  wake-up syscall from uncontended releases narrowed the gap (it was up to
  -20% before the fix); the remaining cost is a hypothesis, not measured. A
  reader-side fast path (an atomic state word, or optimistic
  version-validated reads of the upper levels) is the obvious next step
  and is out of scope for 5c.
- **Within-noise caveat.** Medians of 3 vary by some tens of percent between
  runs on this machine (see the baseline doc, and the Sync insert-one
  8-thread cell above). Every 4-thread write cell is well outside that
  range (+78% or more); the cells that were not were re-run above.
