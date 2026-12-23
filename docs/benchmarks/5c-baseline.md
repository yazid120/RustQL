# Milestone 5c baseline (before concurrent storage)

Measured on commit abddac0 (the code just before 5c), with the `rustql-bench`
crate from this branch copied into a worktree at that commit. Transactions per
second of autocommit statements, 5 s per cell after a 1 s warmup, fresh
database per workload and thread count. Machine: 8 cores (WSL2 on Windows 11).
Data under `/tmp` (WSL ext4). Frames 4096, `--rows 100000`, checkpoint at 1 GiB.

Lock waits (1205) and deadlock retries (1213) were 0 in every cell of both runs.

Reproduce (the 5c "after" run must use exactly these):

```
rustql-bench --threads 1,2,4,8 --secs 5 --dir /tmp/rustql-bench-data
rustql-bench --threads 1,2,4,8 --secs 5 --nosync --dir /tmp/rustql-bench-data
```

## Sync (log synced at every commit)

| workload | 1 | 2 | 4 | 8 |
|---|---:|---:|---:|---:|
| insert-one | 154 | 158 | 183 | 186 |
| update-one | 160 | 182 | 150 | 185 |
| insert-many | 107 | 159 | 171 | 175 |
| point-select | 4631 | 6736 | 7172 | 4910 |

## NoSync

| workload | 1 | 2 | 4 | 8 |
|---|---:|---:|---:|---:|
| insert-one | 1226 | 1377 | 1487 | 1365 |
| update-one | 1170 | 1924 | 1591 | 1594 |
| insert-many | 1653 | 1666 | 1952 | 1943 |
| point-select | 5510 | 7038 | 7046 | 6226 |

## Reading the baseline

Storage work is still serialised behind a global mtr mutex, so throughput is
nearly flat from 1 to 8 threads. Sync writes are bound by the per-commit fsync
(about 150-190 tps); point-select peaks at 2-4 threads and falls at 8. Each
cell is a single 5 s sample and varies by tens of percent between runs, so
only large changes are meaningful.
