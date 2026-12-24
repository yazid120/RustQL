# Milestone 5c baseline (before concurrent storage)

Measured on commit abddac0 (the code just before 5c), with the `rustql-bench`
crate from this branch (after the fix round) copied into a worktree at that
commit. Transactions per second of autocommit statements: 5 s per cell after a
1 s warmup, a fresh database per run, and the median of 3 runs per cell.
Machine: 8 cores (WSL2 on Windows 11). Data under `/tmp` (WSL ext4). Frames
4096, `--rows 100000`, checkpoint at 1 GiB. Lock waits (1205) and deadlock
retries (1213), summed over the measured windows, were 0 in every cell of both
runs.

Reproduce (the 5c "after" run must use the same commands; steps 1-3 are only
needed to measure the old code):

```
git worktree add /tmp/rustql-baseline abddac0
cp -r crates/bench /tmp/rustql-baseline/crates/bench      # from the 5c branch
# in /tmp/rustql-baseline: add "crates/bench" to the root Cargo.toml `members`
cd /tmp/rustql-baseline
cargo run --release --target-dir /tmp/rustql-baseline-target -p rustql-bench -- --repeat 3 --threads 1,2,4,8 --secs 5 --dir /tmp/rustql-bench-data
cargo run --release --target-dir /tmp/rustql-baseline-target -p rustql-bench -- --repeat 3 --threads 1,2,4,8 --secs 5 --nosync --dir /tmp/rustql-bench-data
git worktree remove --force /tmp/rustql-baseline && git worktree prune
```

## Sync (log synced at every commit)

| workload | 1 | 2 | 4 | 8 |
|---|---:|---:|---:|---:|
| insert-one | 138 | 144 | 166 | 147 |
| update-one | 137 | 103 | 157 | 141 |
| insert-many | 132 | 135 | 144 | 143 |
| point-select | 5680 | 8922 | 8512 | 6742 |

## NoSync

| workload | 1 | 2 | 4 | 8 |
|---|---:|---:|---:|---:|
| insert-one | 1627 | 2227 | 1849 | 1853 |
| update-one | 1915 | 2243 | 1389 | 1266 |
| insert-many | 1842 | 2109 | 1971 | 1945 |
| point-select | 6270 | 8086 | 8083 | 6706 |

## Reading the baseline

Storage work is still serialised behind a global mtr mutex, so throughput does
not scale with threads. Sync writes are bound by the per-commit fsync (about
100-170 tps); NoSync writes peak at 2 threads and update-one falls by a third
at 4 and 8; point-select peaks at 2-4 threads and falls at 8. Medians of 3 still
vary by some tens of percent (update-one Sync at 2 threads is the outlier), so
only large changes are meaningful.
