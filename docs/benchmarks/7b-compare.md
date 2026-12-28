# Milestone 7b: vectorized execution (7a, 7b row-at-a-time, 7b vectorized, SQLite)

The 7a benchmark's data and seven queries, plus three new queries (Q8 to Q10) that exercise the
scan, filter, aggregate and hash-join operators 7b vectorized. The engines:

- **rustql-7a**: RustQL at `c50f6ce`, the finished 7a branch (cost-based optimizer, row-at-a-time
  execution).
- **rustql-7b-row**: the 7b branch with `SET rustql_vectorized = OFF`, sent as `--init` on
  every connection. Same optimizer, row-at-a-time operators.
- **rustql-7b-vec**: the 7b branch with the default settings (`rustql_vectorized = ON`,
  `rustql_batch_size = 1024`).
- **sqlite**: SQLite 3.45.1 through Python 3.12.3's `sqlite3` module.

**MySQL was not re-run for 7b (pending).** The decision for this run was to skip the temporary
MySQL user and database that the 7a benchmark needed. This document therefore has no MySQL
column. MySQL 8.0.30's Q1 to Q7 numbers and plans, measured for 7a, are in
[7a-compare.md](7a-compare.md); they were not measured against the 7b binary or on this day,
so they are not repeated in the table below. Q8 to Q10 have no MySQL number at all.

All four engines returned the same results: the same row count and the same order-independent
checksum for every query. `rustql-bench compare report` checks this and exited 0.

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
  single run of the whole benchmark, so small differences (a few percent, or tenths of a
  millisecond) mean nothing. Within one engine the queries ran in order Q1 to Q10 on the same
  server process.

```sh
rustql-bench compare emit --scale 1 --out DATA
rustql --serve 7a.db --port 33211            # binary built at c50f6ce
rustql-bench compare run --engine rustql-7a --addr 127.0.0.1:33211 --user root \
    --dir DATA --load --analyze DATA/analyze-rustql.sql --repeat 5 --out rustql-7a.tsv
rustql --serve 7b-row.db --port 33212        # this branch
rustql-bench compare run --engine rustql-7b-row --addr 127.0.0.1:33212 --user root \
    --dir DATA --load --analyze DATA/analyze-rustql.sql --repeat 5 \
    --init "SET rustql_vectorized = OFF" --out rustql-7b-row.tsv
rustql --serve 7b-vec.db --port 33213        # this branch
rustql-bench compare run --engine rustql-7b-vec --addr 127.0.0.1:33213 --user root \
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
| Q10 | hash-join-agg | `SELECT p.category, COUNT(*), SUM(oi.qty) FROM order_items oi JOIN products p ON oi.product_id + 0 = p.id GROUP BY p.category` |

Q10's `+ 0` keeps the join off the `idx_product` index, so the optimizer plans a hash join with
`order_items` on the probe side, which is the intent.

## Times (median ms of 5)

| query | rustql-7a | rustql-7b-row | rustql-7b-vec | sqlite | 7b-row / 7b-vec |
|---|---:|---:|---:|---:|---:|
| Q1 bad-order | 13.558 | 15.746 | 17.799 | 2.859 | 0.88x |
| Q2 low-selectivity-index | 40.689 | 44.419 | 28.741 | 10.969 | 1.55x |
| Q3 narrow-range | 0.783 | 0.848 | 1.241 | 0.069 | 0.68x |
| Q4 wide-range | 47.777 | 48.583 | 33.948 | 71.925 | 1.43x |
| Q5 star-join | 59.936 | 64.674 | 62.439 | 26.543 | 1.04x |
| Q6 group-over-join | 91.668 | 95.755 | 117.384 | 93.996 | 0.82x |
| Q7 histogram-driven | 14.133 | 10.573 | 10.466 | 0.800 | 1.01x |
| Q8 vector-filter | 157.799 | 163.500 | 89.863 | 23.252 | 1.82x |
| Q9 group-scan | 56.568 | 55.147 | 36.393 | 24.321 | 1.52x |
| Q10 hash-join-agg | 210.773 | 220.136 | 220.968 | 353.315 | 1.00x |

The last column is the speed-up of vectorization: above 1.00x means 7b-vec is faster, below
means slower.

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

Load times, for information only: 7a 63.3 s, 7b-row 65.5 s, 7b-vec 66.2 s (836 autocommit
statements, each commit synced); SQLite 1.7 s, in one transaction.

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
`batches=N`. These were taken from the loaded 7b database after the run, with one
`EXPLAIN ANALYZE` per query in a fresh process, so the times are single, mostly cold runs and
are not comparable with the medians above (the row-path `EXPLAIN ANALYZE` of the same queries
was slower in the same way, for example Q8 256 ms against 150 ms). Use them for the shape.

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

7b-row against 7b-vec, same binary, same plans, median ms:

- **Gain on the scan, filter and aggregate queries.**
  - Q8 vector-filter: 163.5 to 89.9 ms (1.82x). This is the cleanest case: one scan, three
    comparisons and an arithmetic expression, all evaluated by typed kernels over a batch.
  - Q9 group-scan: 55.1 to 36.4 ms (1.52x).
  - Q2 low-selectivity-index: 44.4 to 28.7 ms (1.55x), a filtered scan feeding an aggregate.
  - Q4 wide-range: 48.6 to 33.9 ms (1.43x), the same shape.
  - These all have a table scan with a `Filter` and an aggregate on top and nothing else, and
    each moves about 100,000 to 300,000 rows through the filter.
- **No gain on the join queries.**
  - Q5 (64.7 to 62.4 ms), Q7 (10.6 to 10.5 ms) and Q10 (220.1 to 221.0 ms) are the same within
    noise.
  - Q1 (15.7 to 17.8 ms), Q3 (0.85 to 1.24 ms) and Q6 (95.8 to 117.4 ms) are slower with
    vectorization on. For Q3 the absolute difference is 0.4 ms on a 164-row query, which is the
    batch setup plus run-to-run noise. For Q1 and Q6, 2 and 22 ms, I did not investigate the
    cause. With one run of five repeats I cannot say whether these are real regressions or
    noise; Q6 (+22%) is the one most worth re-running.
- **Why Q1, Q5 and Q7 gain little.** Their plans are index nested-loop joins, and the
  `EXPLAIN ANALYZE` above shows what that means for batching. The work is dominated by index
  lookups per outer row (`loops=1031` lookups on `oi` in Q1, `loops=5992` primary-key lookups
  on `o` in Q5, `loops=204` `idx_customer` lookups in Q7), and each lookup returns a handful of
  rows, so there is no batch to amortize anything over. Only the first access of each plan (at
  most the 10,000-row `customers` scan in Q7, 20 rows in Q5) is batched.
- **Why Q10 does not gain, and Q6 loses.** Both are hash joins with a batched probe-side scan
  (293 and 98 batches), yet the times do not improve. Q10 is 220 ms for 300,000 probe rows and
  Q6 is 96 to 117 ms for 100,000. I did not profile them. They show that the benefit seen on
  Q8 and Q9 does not carry to the hash-join path as built in 7b.
- **SQLite.** On the three new queries SQLite is faster than 7b-vec on Q8 (23.3 against 89.9 ms)
  and Q9 (24.3 against 36.4 ms), and slower on Q10 (353 against 221 ms), where it runs an index
  nested loop. On Q4 it is also slower (71.9 against 33.9 ms), the case where SQLite keeps the
  index on a 98% range. Vectorization closes part of the scan gap to SQLite but not all of it.
  Q8 is still 3.9x slower than SQLite's in-process scan.

### 7a against 7b-row

7b-row is 7a's optimizer and row path behind the new switch, so the two should match. They are
close: within 2 to 9% on Q2 to Q6, Q8 and Q10, 3% faster on Q9, 16% slower on Q1 (13.6 to
15.7 ms) and 25% faster on Q7 (14.1 to 10.6 ms). The query plans are identical. With a single
run these are within what I would call noise; I do not see a systematic cost from the 7b
changes on the row path, but 7b-row is a little slower than 7a on 8 of 10 queries, which a
single run cannot rule out as a small real cost.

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
