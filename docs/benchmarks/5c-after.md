# Milestone 5c after (concurrent storage)

Measured on commit 1b80929 (the finished 5c branch; the NoSync run was built
with this task's comment-only doc edits on top, which change no code), on the
same machine and with the same commands, build profile and data directory as
[`5c-baseline.md`](5c-baseline.md): 8 cores (WSL2 on Windows 11), data under
`/tmp` (WSL ext4), frames 4096, `--rows 100000`, checkpoint at 1 GiB, 5 s per
cell after a 1 s warmup, a fresh database per run, the median of 3 runs per
cell. Lock waits (1205) and deadlock retries (1213) were 0 in every cell of
both runs.

```
cargo run --release --target-dir /tmp/rustql-target -p rustql-bench -- --repeat 3 --threads 1,2,4,8 --secs 5 --dir /tmp/rustql-bench-data
cargo run --release --target-dir /tmp/rustql-target -p rustql-bench -- --repeat 3 --threads 1,2,4,8 --secs 5 --nosync --dir /tmp/rustql-bench-data
```

Transactions per second; each cell is "before → after" (before is the
baseline table at abddac0).

## Sync (log synced at every commit)

| workload | 1 | 2 | 4 | 8 |
|---|---:|---:|---:|---:|
| insert-one | 138 → 165 | 144 → 187 | 166 → **345** | 147 → **648** |
| update-one | 137 → 162 | 103 → 153 | 157 → **282** | 141 → **474** |
| insert-many | 132 → 129 | 135 → 165 | 144 → **224** | 143 → **589** |
| point-select | 5680 → 5179 | 8922 → 7126 | 8512 → 6891 | 6742 → 5865 |

## NoSync

| workload | 1 | 2 | 4 | 8 |
|---|---:|---:|---:|---:|
| insert-one | 1627 → 2289 | 2227 → 2993 | 1849 → **2802** | 1853 → 1889 |
| update-one | 1915 → 2064 | 2243 → 2985 | 1389 → **3178** | 1266 → 1790 |
| insert-many | 1842 → 2749 | 2109 → 2968 | 1971 → **3893** | 1945 → 1889 |
| point-select | 6270 → 5003 | 8086 → 7691 | 8083 → 6898 | 6706 → 5708 |

## Cells re-run with `--repeat 7`

Two groups of cells came out near or below the baseline, within the tens of
percent the baseline notes as noise: the NoSync 8-thread writes and
point-select. Both were re-run with `--repeat 7` (median of 7, NoSync), on
the 5c code and on abddac0 (the bench crate copied into a clone at that
commit, as in the baseline procedure), back to back:

| cell (NoSync, median of 7) | abddac0 | 1b80929 | change |
|---|---:|---:|---:|
| insert-one, 8 threads | 1871 | 2323 | +24% |
| update-one, 8 threads | 1381 | 1907 | +38% |
| insert-many, 8 threads | 1983 | 2171 | +9% |
| point-select, 1 thread | 5721 | 5613 | -2% |
| point-select, 2 threads | 8568 | 7863 | -8% |
| point-select, 4 threads | 9291 | 7395 | -20% |
| point-select, 8 threads | 6944 | 5875 | -15% |

So the NoSync 8-thread writes are modestly above the baseline (insert-many
within noise), and the point-select regression at 2 or more threads is real.

## Reading the results

- **Sync writes scale with threads now.** At 4 threads they run 1.6 to 2.1
  times the baseline, at 8 threads 3.4 to 4.4 times. Before 5c every commit
  paid its own fsync behind the global mtr mutex (about 100-170 tps whatever
  the thread count). With WAL group commit, one leader's fsync makes every
  commit appended meanwhile durable, and appends never wait for an fsync, so
  throughput grows with the number of committers. One thread still pays one
  fsync per commit (about 130-165 tps): group commit cannot help a lone
  writer.
- **NoSync writes peak at 4 threads**, 1.5 to 2.3 times the baseline there.
  update-one gains most (1389 → 3178), probably because its writes never
  change a tree's shape (the new version of a fixed-size row fits in its
  leaf), so the optimistic path nearly always succeeds and no update takes a
  tree X latch. Single-thread NoSync is also up (8 to 49%), most likely from
  cheaper per-statement work: transaction ids handed out from memory instead
  of a header write per transaction, the table-definition cache, and Task
  10's faster page diffing (not profiled per item).
- **At 8 threads NoSync gains little** (+9 to +38% at `--repeat 7`). The
  write path still has serialisation points that every transaction crosses,
  whatever its tree (unmeasured; candidates in order of suspicion):
  - the transaction-system page, X-latched twice per write transaction (an
    undo slot claimed at its first write, the history-list push at commit);
  - purge, tried after every commit, which pops the history list under the
    same latch and frees undo pages under the allocator latch;
  - the WAL append mutex and file mutex (a `write` per commit in NoSync);
  - the lock-system mutex.

  With 8 threads on 8 cores and condition-variable latches (no spinning),
  each contended hand-off is a sleep and a wake-up, so convoys cost more as
  threads are added. insert-one and insert-many both land at about 1900 tps
  in the median-of-3 run, which points at a shared point rather than one
  tree. A per-latch wait counter would settle it; that is left for later.
- **Point-select got slower at 2 to 8 threads** (-8 to -20% at `--repeat 7`;
  single-thread is level). The read path now takes the tree latch and
  latch-couples down the tree through the hand-written page latch, whose
  `lock_s`/`unlock_s` each lock the latch's internal mutex. Before 5c a
  read guard was a std `RwLock` read lock (an atomic fast path). Every
  reader passes the meta and root pages, so their latch mutexes are shared
  hot spots. This is a hypothesis, not measured; a reader-side fast path
  (an atomic state word, or optimistic version-validated reads of the upper
  levels) is the obvious fix and is out of scope for 5c.
- **Within-noise caveat.** Medians of 3 vary by some tens of percent between
  runs on this machine (see the baseline doc). Every 4-thread write cell is
  well outside that range (+52% or more); the cells that were not are in the
  re-run table above.
