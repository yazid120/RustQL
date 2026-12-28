# Milestone 7b: vectorized execution (7a, 7b row-at-a-time, 7b vectorized, SQLite)

The 7a benchmark's data and seven queries, plus three new queries (Q8 to Q10) that exercise the
scan, filter, aggregate and hash-join operators 7b vectorized. The engines:

- **rustql-7a**: RustQL at `c50f6ce`, the finished 7a branch (cost-based optimizer, row-at-a-time
  execution).
- **rustql-7b-row**: the 7b branch (after the review fix wave, `a614c25`) with
  `SET rustql_vectorized = OFF`, sent as `--init` on every connection. Same optimizer,
  row-at-a-time operators.
- **rustql-7b-vec**: the same 7b binary with the default settings (`rustql_vectorized = ON`,
  `rustql_batch_size = 1024`).
- **sqlite**: SQLite 3.45.1 through Python 3.12.3's `sqlite3` module.

**MySQL was not re-run for 7b (pending).** The decision for this run was to skip the temporary
MySQL user and database that the 7a benchmark needed. This document therefore has no MySQL
column. MySQL 8.0.30's Q1 to Q7 numbers and plans, measured for 7a, are in
[7a-compare.md](7a-compare.md); they were not measured against the 7b binary or on this day,
so they are not repeated in the table below. Q8 to Q10 have no MySQL number at all.

**Two run dates.** The rustql-7a and sqlite columns were measured on 2026-12-27, together with
a first 7b run. After the final review, the batch path was changed to stop converting rows to
columns and back (see [What vectorization changed](#what-vectorization-changed)), and the two 7b
engines were re-measured on 2026-12-28 (08:01 to 08:04 UTC) on the same machine, same data
files and same method. Only the 7b-row against 7b-vec comparison is from one sitting; compare
the 7a and sqlite columns with the 7b ones only loosely (see
[7a against 7b-row](#7a-against-7b-row)).

All four engines returned the same results: the same row count and the same order-independent
checksum for every query. `rustql-bench compare report` over the four result files checks this
and exited 0.

## Machine and method

- Intel Core i5-1145G7 (4 cores, 8 threads), Windows 11 Pro. Everything ran in WSL2 (kernel
  6.18, 8 GB, data on the WSL ext4 `/tmp`).
- **Data:** `rustql-bench compare emit --scale 1`, with the fixed seed, as for 7a: 10,000
  customers, 1,000 products, 100,000 orders and 300,000 order_items. Skew: 10% of customers are
  `gold`, 2% were created in December 2024, and 90% of orders have `status = 3`. The secondary
  indexes are `customers(region)`, `products(category)`, `orders(customer_id)`,
  `orders(status)`, `orders(order_date)` and `order_items(product_id)`.
- **Statistics:** the three RustQL engines ran the same analyze file after the load: `ANALYZE
  TABLE` on all four tables, plus `ANALYZE TABLE customers UPDATE HISTOGRAM ON created, segment
  WITH 100 BUCKETS`. SQLite ran `ANALYZE`.
- **RustQL servers:** `rustql --serve <file> --port <n>` with default options (bind
  127.0.0.1, user `root` with no password, a buffer pool of 1024 frames (16 MiB), the log synced
  at every commit). The 300,000-row database is about 97 MB, so the larger scans read pages
  through the OS page cache, not only from the pool. Each server got a fresh database file and
  ran alone while it was being timed. `rustql-7a` is the only engine on a different server
  binary; it was built from a `git archive` of `c50f6ce` in a separate directory.
- **Clients:** all three RustQL engines were driven by the same `rustql-bench compare run`
  binary (this branch's) over the MySQL wire protocol on loopback, so 7a's server simply ran
  Q1 to Q10 too. SQLite was timed in-process by `crates/bench/compare_sqlite.py`: no wire
  protocol and no network.
- **Timing:** one untimed warm-up per query, then the median of `--repeat 5` runs, in
  milliseconds. Each time covers sending the query and reading the whole result. This is a
  single run of the whole benchmark per engine, so small differences (a few percent, or tenths
  of a millisecond) mean nothing. Within one engine the queries ran in order Q1 to Q10 on the same
  server process.

```sh
rustql-bench compare emit --scale 1 --out DATA
rustql --serve 7a.db --port 33211            # binary built at c50f6ce
rustql-bench compare run --engine rustql-7a --addr 127.0.0.1:33211 --user root \
    --dir DATA --load --analyze DATA/analyze-rustql.sql --repeat 5 --out rustql-7a.tsv
# 2026-12-28, binary at a614c25 (the 2026-12-27 run used ports 33212/33213 and 4d09c43)
rustql --serve 7b-row.db --port 33222        # this branch
rustql-bench compare run --engine rustql-7b-row --addr 127.0.0.1:33222 --user root \
    --dir DATA --load --analyze DATA/analyze-rustql.sql --repeat 5 \
    --init "SET rustql_vectorized = OFF" --out rustql-7b-row.tsv
rustql --serve 7b-vec.db --port 33223        # this branch
rustql-bench compare run --engine rustql-7b-vec --addr 127.0.0.1:33223 --user root \
    --dir DATA --load --analyze DATA/analyze-rustql.sql --repeat 5 --out rustql-7b-vec.tsv
python3 crates/bench/compare_sqlite.py DATA --repeat 5 --out sqlite.tsv
rustql-bench compare report rustql-7a.tsv rustql-7b-row.tsv rustql-7b-vec.tsv sqlite.tsv
```

## The queries

Q1 to Q7 are the 7a queries (see [7a-compare.md](7a-compare.md#the-queries)). Q8 to Q10 are new
and use integers only, so every engine renders the same text:

| id | name | SQL |
|---|---|---|
| Q8 | vector-filter | `SELECT COUNT(*), SUM(qty * 3 + line) FROM order_items WHERE qty >= 4 AND product_id <> 13 AND line <= 2` |
| Q9 | group-scan | `SELECT status, COUNT(*), SUM(total), MIN(total), MAX(total) FROM orders WHERE total > 500 GROUP BY status` |
| Q10 | hash-join-agg | `SELECT p.category, COUNT(*), SUM(oi.qty) FROM order_items oi JOIN products p ON oi.product_id = p.id GROUP BY p.category` |

Q10 is the plain equality `oi.product_id = p.id`. For it the optimizer picks a hash join that
probes with `oi` (a table scan) and builds on `p`, rather than an index nested loop through
`idx_product`.

## Times (median ms of 5)

| query | rustql-7a (12-27) | rustql-7b-row (12-28) | rustql-7b-vec (12-28) | sqlite (12-27) | 7b-row / 7b-vec |
|---|---:|---:|---:|---:|---:|
| Q1 bad-order | 13.558 | 17.840 | 12.390 | 2.859 | 1.44x |
| Q2 low-selectivity-index | 40.689 | 48.841 | 21.133 | 10.969 | 2.31x |
| Q3 narrow-range | 0.783 | 0.832 | 0.651 | 0.069 | 1.28x |
| Q4 wide-range | 47.777 | 55.225 | 26.602 | 71.925 | 2.08x |
| Q5 star-join | 59.936 | 73.090 | 58.511 | 26.543 | 1.25x |
| Q6 group-over-join | 91.668 | 110.220 | 85.114 | 93.996 | 1.29x |
| Q7 histogram-driven | 14.133 | 12.022 | 10.735 | 0.800 | 1.12x |
| Q8 vector-filter | 157.799 | 187.444 | 83.851 | 23.252 | 2.24x |
| Q9 group-scan | 56.568 | 66.648 | 40.032 | 24.321 | 1.66x |
| Q10 hash-join-agg | 210.773 | 268.050 | 204.718 | 353.315 | 1.31x |

The last column is the speed-up of vectorization: above 1.00x means 7b-vec is faster, below
means slower.

For reference, the first 7b run (2026-12-27, binary `4d09c43`, before the fix wave) measured,
7b-row then 7b-vec: Q1 15.746 / 17.799, Q2 44.419 / 28.741, Q3 0.848 / 1.241, Q4 48.583 /
33.948, Q5 64.674 / 62.439, Q6 95.755 / 117.384, Q7 10.573 / 10.466, Q8 163.500 / 89.863,
Q9 55.147 / 36.393, Q10 220.136 / 220.968.

Results (identical on all four engines):

| query | rows | checksum |
|---|---:|---|
| Q1 | 1 | 6332b902427068aa |
| Q2 | 1 | fbb0aa337c1ae6c4 |
| Q3 | 1 | a6fef847b98f13f7 |
| Q4 | 1 | f8917a72863f287d |
| Q5 | 1 | f7776dfc87b294c3 |
| Q6 | 10 | a4cb3b984e32e01a |
| Q7 | 1 | 1834180b35838290 |
| Q8 | 1 | bc7ed8970cb501bf |
| Q9 | 4 | c0abb68ecb0c5cac |
| Q10 | 50 | c41881ca0809ddfc |

Load times, for information only: 7a 63.3 s and SQLite 1.7 s (2026-12-27, SQLite in one
transaction); 7b-row 86.5 s and 7b-vec 89.7 s (2026-12-28; 65.5 s and 66.2 s on 2026-12-27).
RustQL loads 836 autocommit statements, each commit synced. The load path did not change
between the two 7b runs, so the slower loads on 2026-12-28 point to a slower machine state that
day, not to the code.

## Plans

The plans (`EXPLAIN`) are **identical on rustql-7a, rustql-7b-row and rustql-7b-vec** for all
ten queries, costs and row estimates included. Vectorization does not change plan choice; it
changes how some operators run. The 7a plans for Q1 to Q7 are described in
[7a-compare.md](7a-compare.md#plans). The new queries plan as:

- Q8: table scan on `order_items` under a `Filter` and an `Aggregate`.
- Q9: table scan on `orders` under a `Filter` and a `Group aggregate`.
- Q10: `Inner hash join (oi.product_id = p.id)` with `oi` on the probe side (a table scan) and
  `p` on the build side, under a `Group aggregate`.

SQLite plans Q8 as a scan, Q9 as a scan of `idx_status`, and Q10 as `p` through `idx_category`
and `oi` through `idx_product` (an index nested loop, not a hash join). Full plans are in the
[appendix](#appendix-full-plans).

### EXPLAIN ANALYZE on rustql-7b-vec

With vectorization on, `EXPLAIN ANALYZE` marks the operators that ran in batches with
`batches=N`. These excerpts come from a separate fresh load of the same data (on 2026-12-28,
with the 7b binary before the fix wave below), not from the databases that were timed. Each
`EXPLAIN ANALYZE` is a single, mostly cold run, so its times are not comparable with the
medians above (the row-path `EXPLAIN ANALYZE` of the same queries was slower in the same way,
for example Q8 256 ms against 150 ms). Use them for the shape: the plans, row counts and batch
counts.

Q8, the vector-filter case: 300,000 rows in 293 batches of at most 1,024.

```
-> Aggregate: count(*), sum(((order_items.qty * 3) + order_items.line))  (cost=35767.76 rows=1) (actual time=149.795..149.798 rows=1 loops=1 batches=1)
    -> Filter: (((order_items.qty >= 4) and (order_items.product_id <> 13)) and (order_items.line <= 2))  (cost=32768.60 rows=29992) (actual time=0.737..149.777 rows=139758 loops=1 batches=293)
        -> Table scan on order_items  (cost=32768.60 rows=299916) (actual time=0.529..149.776 rows=300000 loops=1 batches=293)
```

Q9, filter feeding a hash aggregate:

```
-> Group aggregate: count(*), sum(orders.total), min(orders.total), max(orders.total)  (cost=14194.27 rows=20) (actual time=63.889..63.894 rows=4 loops=1 batches=1)
    -> Filter: (orders.total > 500)  (cost=10861.20 rows=33331) (actual time=0.526..63.683 rows=94862 loops=1 batches=98)
        -> Table scan on orders  (cost=10861.20 rows=99992) (actual time=0.484..63.682 rows=100000 loops=1 batches=98)
```

Q1, the INLJ-heavy case: only the first access (`idx_region` and its filter) is batched. The
two nested-loop joins and their inner lookups run per row, as `loops=100` and `loops=1031`
show, and have no `batches=`.

```
-> Aggregate: count(*)  (cost=6922.62 rows=1) (actual time=31.603..31.604 rows=1 loops=1)
    -> Nested loop inner join  (cost=6588.29 rows=3343) (actual time=3.931..31.591 rows=3093 loops=1)
        -> Nested loop inner join  (cost=1879.68 rows=1094) (actual time=3.908..31.590 rows=1031 loops=1)
            -> Filter: (c.segment = 'gold')  (cost=351.70 rows=108) (actual time=3.748..31.566 rows=100 loops=1 batches=1)
                -> Index lookup on c using idx_region (c.region = 3)  (cost=351.70 rows=1117) (actual time=3.694..31.565 rows=1025 loops=1 batches=2)
            -> Index lookup on o using idx_customer (o.customer_id = c.id)  (cost=14.10 rows=10) (actual time=0.081..0.081 rows=10 loops=100)
        -> Index lookup on oi using PRIMARY (oi.order_id = o.id)  (cost=4.31 rows=3) (actual time=0.008..0.008 rows=3 loops=1031)
```

Q10, hash join: the probe-side scan is batched (293 batches).

```
-> Group aggregate: count(*), sum(oi.qty)  (cost=91680.63 rows=50) (actual time=337.068..337.074 rows=50 loops=1 batches=1)
    -> Inner hash join (oi.product_id = p.id)  (cost=63117.20 rows=285634) (actual time=2.508..336.841 rows=300000 loops=1 batches=293)
        -> Table scan on oi  (cost=32768.60 rows=299916) (actual time=0.428..335.222 rows=300000 loops=1 batches=293)
        -> Hash
            -> Table scan on p  (cost=107.00 rows=1000) (actual time=0.569..1.313 rows=1000 loops=1 batches=1)
```

## What vectorization changed

7b-row against 7b-vec, same binary, same plans, measured one after the other on 2026-12-28,
median ms.

**The fix wave.** The final review found that the batch hash join converted rows back and forth
between row and column form: it rebuilt every left row from the columns, copied the joined row,
then turned the joined rows back into columns, with two clones per cell. Bare column operands
were also cloned whole, in hash-join probe keys, aggregate group and argument columns, and
projections. After the fix, values are moved into column builders instead of cloned.
Bare columns are borrowed. The hash join gathers its left output columns straight from the
probe batches and builds the right ones from the bucket rows, so it never materializes a left
row. Results and errors are unchanged: the differential tests pass at every batch size.

- **Gain on every query, from 1.12x to 2.31x.**
  - Scan, filter and aggregate: Q2 48.8 to 21.1 ms (2.31x), Q8 187.4 to 83.9 ms (2.24x), Q4
    55.2 to 26.6 ms (2.08x), Q9 66.6 to 40.0 ms (1.66x).
  - Hash joins: Q10 268.1 to 204.7 ms (1.31x) and Q6 110.2 to 85.1 ms (1.29x). In the first
    run they were 1.00x and 0.82x.
  - Index nested-loop plans: Q1 17.8 to 12.4 ms (1.44x), Q5 73.1 to 58.5 ms (1.25x), Q7 12.0
    to 10.7 ms (1.12x). Q3 (164 rows) went from 0.83 to 0.65 ms (1.28x).
- **How much of this is noise.** Each number is one run of five repeats.
  - The 7b-row times on 2026-12-28 are 10 to 22% slower than on 2026-12-27 for every query
    except Q3, although the row path is the same code in both runs. The loads were slower by
    the same order. So the machine was slower that day, and the 2026-12-28 ratios may be
    somewhat inflated if 7b-row happened to run in a slower stretch than 7b-vec.
  - The first run's figures for the queries the fix did not target bound this. Q2 was 1.55x
    and Q8 1.82x; they are 2.31x and 2.24x now. Q1 was 0.88x and is 1.44x now. In Q1 only the
    first access (1,025 rows) is batched, so its swing in either direction is mostly noise.
  - What holds in both runs: the scan, filter and aggregate queries gain clearly, and Q8 needs
    about 84 to 90 ms on 7b-vec in both. The hash-join queries are the ones the fix changed.
    Q6 went from 22% slower to 29% faster and Q10 from even to 31% faster, against row-path
    times that grew only 15 to 22%. So the join gain is real, though its exact size is not
    pinned down.
- **What the plans show for the nested-loop queries.** In Q1, Q5 and Q7 only the first access
  of each plan runs in batches. The index lookups per outer row run on the row path
  (`loops=1031` on `oi` in Q1, `loops=5992` on `o` in Q5, `loops=204` on `o` in Q7), and each
  returns a handful of rows. So vectorization has little room there. I did not profile them
  further.
- **SQLite.** Its numbers are from 2026-12-27, so they are a rough comparison only. SQLite is
  faster than 7b-vec on Q8 (23.3 against 83.9 ms) and Q9 (24.3 against 40.0 ms), and slower on
  Q10 (353 against 205 ms), where it runs an index nested loop. On Q4 it is also slower (71.9
  against 26.6 ms), the case where SQLite keeps the index on a 98% range. Vectorization closes
  part of the scan gap to SQLite, but Q8 is still about 3.6x slower than SQLite's in-process
  scan.

### 7a against 7b-row

7b-row is 7a's optimizer and row path behind the new switch, so the two should match. The query
plans are identical. In the 2026-12-27 run, where both were measured on the same day, they were
close: within 2 to 9% on Q2 to Q6, Q8 and Q10, 3% faster on Q9, 16% slower on Q1 (13.6 to
15.7 ms) and 25% faster on Q7 (14.1 to 10.6 ms). With a single run these are within what I would
call noise. 7b-row was a little slower than 7a on 8 of 10 queries, and a single run cannot rule
that out as a small real cost. The 2026-12-28 7b-row column is slower again (Q8 187 against 158
ms on 7a). It was measured on a different day on a visibly slower machine, so it says nothing
about 7a against 7b.

## Appendix: full plans

As captured by `rustql-bench compare run` (`EXPLAIN` for RustQL, `EXPLAIN QUERY PLAN` for
SQLite). The three RustQL engines produced the same text, so only 7b-vec is shown.

### rustql-7b-vec

Q1

```
-> Aggregate: count(*)  (cost=6922.62 rows=1)
    -> Nested loop inner join  (cost=6588.29 rows=3343)
        -> Nested loop inner join  (cost=1879.68 rows=1094)
            -> Filter: (c.segment = 'gold')  (cost=351.70 rows=108)
                -> Index lookup on c using idx_region (c.region = 3)  (cost=351.70 rows=1117)
            -> Index lookup on o using idx_customer (o.customer_id = c.id)  (cost=14.10 rows=10)
        -> Index lookup on oi using PRIMARY (oi.order_id = o.id)  (cost=4.31 rows=3)
```

Q2

```
-> Aggregate: count(*), sum(orders.total)  (cost=11361.16 rows=1)
    -> Filter: (orders.status = 3)  (cost=10861.20 rows=5000)
        -> Table scan on orders  (cost=10861.20 rows=99992)
```

Q3

```
-> Aggregate: count(*), sum(orders.total)  (cost=199.80 rows=1)
    -> Index range scan on orders using idx_date over ('2024-03-01' <= orders.order_date <= '2024-03-03')  (cost=183.40 rows=164)
```

Q4

```
-> Aggregate: count(*), sum(orders.total)  (cost=14194.27 rows=1)
    -> Filter: (orders.order_date >= '2020-02-01')  (cost=10861.20 rows=33331)
        -> Table scan on orders  (cost=10861.20 rows=99992)
```

Q5

```
-> Group aggregate: count(*)  (cost=31060.70 rows=50)
    -> Inner hash join (o.customer_id = c.id)  (cost=31000.58 rows=601)
        -> Nested loop inner join  (cost=29810.97 rows=5713)
            -> Nested loop inner join  (cost=6388.95 rows=5713)
                -> Index lookup on p using idx_category (p.category = 7)  (cost=25.00 rows=20)
                -> Index lookup on oi using idx_product (oi.product_id = p.id)  (cost=318.20 rows=286)
            -> Single-row index lookup on o using PRIMARY (o.id = oi.order_id)  (cost=4.10 rows=1)
        -> Hash
            -> Index lookup on c using idx_region (c.region = 2)  (cost=348.10 rows=1081)
```

Q6

```
-> Group aggregate: sum(o.total)  (cost=34533.15 rows=13)
    -> Inner hash join (o.customer_id = c.id)  (cost=24533.95 rows=99992)
        -> Table scan on o  (cost=10861.20 rows=99992)
        -> Hash
            -> Table scan on c  (cost=1105.30 rows=10273)
```

Q7

```
-> Aggregate: count(*)  (cost=4130.58 rows=1)
    -> Nested loop inner join  (cost=3928.53 rows=2021)
        -> Filter: (c.created >= '2024-12-01')  (cost=1105.30 rows=200)
            -> Table scan on c  (cost=1105.30 rows=10273)
        -> Index lookup on o using idx_customer (o.customer_id = c.id)  (cost=14.10 rows=10)
```

Q8

```
-> Aggregate: count(*), sum(((order_items.qty * 3) + order_items.line))  (cost=35767.76 rows=1)
    -> Filter: (((order_items.qty >= 4) and (order_items.product_id <> 13)) and (order_items.line <= 2))  (cost=32768.60 rows=29992)
        -> Table scan on order_items  (cost=32768.60 rows=299916)
```

Q9

```
-> Group aggregate: count(*), sum(orders.total), min(orders.total), max(orders.total)  (cost=14194.27 rows=20)
    -> Filter: (orders.total > 500)  (cost=10861.20 rows=33331)
        -> Table scan on orders  (cost=10861.20 rows=99992)
```

Q10

```
-> Group aggregate: count(*), sum(oi.qty)  (cost=91680.63 rows=50)
    -> Inner hash join (oi.product_id = p.id)  (cost=63117.20 rows=285634)
        -> Table scan on oi  (cost=32768.60 rows=299916)
        -> Hash
            -> Table scan on p  (cost=107.00 rows=1000)
```

### sqlite

Q1

```
SEARCH c USING INDEX idx_region (region=?)
SEARCH o USING INDEX idx_customer (customer_id=?)
SEARCH oi USING COVERING INDEX sqlite_autoindex_order_items_1 (order_id=?)
```

Q2

```
SEARCH orders USING INDEX idx_status (status=?)
```

Q3

```
SEARCH orders USING INDEX idx_date (order_date>? AND order_date<?)
```

Q4

```
SEARCH orders USING INDEX idx_date (order_date>?)
```

Q5

```
SEARCH p USING INDEX idx_category (category=?)
SEARCH oi USING INDEX idx_product (product_id=?)
SEARCH o USING INDEX sqlite_autoindex_orders_1 (id=?)
SEARCH c USING INDEX sqlite_autoindex_customers_1 (id=?)
```

Q6

```
SCAN c USING INDEX idx_region
SEARCH o USING INDEX idx_customer (customer_id=?)
```

Q7

```
SCAN c
SEARCH o USING COVERING INDEX idx_customer (customer_id=?)
```

Q8

```
SCAN order_items
```

Q9

```
SCAN orders USING INDEX idx_status
```

Q10

```
SCAN p USING INDEX idx_category
SEARCH oi USING INDEX idx_product (product_id=?)
```
