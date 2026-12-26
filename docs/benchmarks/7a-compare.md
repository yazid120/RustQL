# Milestone 7a: optimizer comparison (baseline, 7a, MySQL, SQLite)

The same data and the same seven queries on four engines. Each query is built to exercise one
optimizer decision. The engines:

- **baseline**: RustQL at `68959e5`, the commit 7a branched from. Rule-based plans: fixed
  access-path rules, joins in `FROM` order, no statistics.
- **7a**: RustQL at `d80a4b6`, the finished 7a branch. Cost-based plans from sampled statistics,
  index dives and histograms.
- **mysql**: MySQL 8.0.30 (Laragon, Windows), Laragon's configuration, not tuned.
- **sqlite**: SQLite 3.45.1 through Python 3.12.3's `sqlite3` module.

All four returned the same results: the same row count and the same order-independent
checksum for every query. `rustql-bench compare report` checks this and exited 0.

## Machine and method

- Intel Core i5-1145G7 (4 cores, 8 threads), Windows 11 Pro. RustQL, the harness and SQLite ran in
  WSL2 (kernel 6.18, 8 GB, data on the WSL ext4 `/tmp`). MySQL ran natively on Windows.
- **Data:** `rustql-bench compare emit --scale 1`, with a fixed seed: 10,000 customers, 1,000
  products, 100,000 orders and 300,000 order_items. Skew: 10% of customers are `gold`, 2% were
  created in December 2024, and 90% of orders have `status = 3`. The schema and indexes are in
  the emitted `schema.sql`. The secondary indexes are `customers(region)`,
  `products(category)`, `orders(customer_id)`, `orders(status)`, `orders(order_date)` and
  `order_items(product_id)`.
- **Statistics:** each engine got the best statistics it supports after the load.
  - 7a and MySQL ran the same analyze file: `ANALYZE TABLE` on all four tables, plus
    `ANALYZE TABLE customers UPDATE HISTOGRAM ON created, segment WITH 100 BUCKETS`.
  - SQLite ran `ANALYZE`. It has its own statistics and no MySQL-style histograms.
  - The baseline has no statistics to gather and ran no analyze file.
  - In 7a, `innodb_stats_auto_recalc` is ON by default, so tables were also re-analyzed in the
    background during the load. The explicit analyze file ran after the load in any case.
- **RustQL servers:** `rustql --serve <file> --port <n>` with default options. That means bind
  127.0.0.1, user `root` with no password, `--wait-timeout` 28800, a buffer pool of 1024 frames
  (16 MiB), the log synced at every commit and checkpoints every 8 MiB of log.
  - The 300,000-row database is a 97 MB file, so the larger scans read pages through the OS
    page cache, not only from the pool.
  - Each server got a fresh database file and ran alone while it was being timed.
- **Clients:**
  - RustQL and MySQL were driven by `rustql-bench compare run` over the MySQL wire protocol.
  - The RustQL servers were reached over loopback inside WSL.
  - MySQL was reached from WSL over the Windows host address (a WSL→Windows network hop on every
    round trip). It used a dedicated `mysql_native_password` user with rights on the benchmark
    database only.
  - SQLite was timed in-process by `crates/bench/compare_sqlite.py`: no wire protocol and no
    network.
- **Timing:** one untimed warm-up per query, then the median of `--repeat 5` runs, in
  milliseconds. Each time covers sending the query and reading the whole result.
  - Plans were captured with `EXPLAIN` (RustQL), `EXPLAIN FORMAT=TREE` (MySQL) and
    `EXPLAIN QUERY PLAN` (SQLite).
  - This is a single run of the whole benchmark, so small differences (a few percent, or tenths
    of a millisecond) mean nothing.

```sh
rustql-bench compare emit --scale 1 --out DATA
rustql --serve base.db --port 33201        # baseline binary, built at 68959e5
rustql-bench compare run --engine rustql-baseline --addr 127.0.0.1:33201 --user root \
    --dir DATA --load --repeat 5 --out baseline.tsv
rustql --serve 7a.db --port 33202          # 7a binary
rustql-bench compare run --engine rustql-7a --addr 127.0.0.1:33202 --user root \
    --dir DATA --load --analyze DATA/analyze-rustql.sql --repeat 5 --out 7a.tsv
rustql-bench compare run --engine mysql --addr <windows-host>:3306 --user <user> --password <pw> \
    --db rustql_bench --dir DATA --load --analyze DATA/analyze-mysql.sql --repeat 5 --out mysql.tsv
python3 crates/bench/compare_sqlite.py DATA --repeat 5 --out sqlite.tsv
rustql-bench compare report baseline.tsv 7a.tsv mysql.tsv sqlite.tsv
```

## The queries

| id | name | SQL |
|---|---|---|
| Q1 | bad-order | `SELECT COUNT(*) FROM order_items oi JOIN orders o ON oi.order_id = o.id JOIN customers c ON o.customer_id = c.id WHERE c.region = 3 AND c.segment = 'gold'` |
| Q2 | low-selectivity-index | `SELECT COUNT(*), SUM(total) FROM orders WHERE status = 3` |
| Q3 | narrow-range | `SELECT COUNT(*), SUM(total) FROM orders WHERE order_date BETWEEN '2024-03-01' AND '2024-03-03'` |
| Q4 | wide-range | `SELECT COUNT(*), SUM(total) FROM orders WHERE order_date >= '2020-02-01'` |
| Q5 | star-join | `SELECT p.category, COUNT(*) FROM order_items oi JOIN products p ON oi.product_id = p.id JOIN orders o ON oi.order_id = o.id JOIN customers c ON o.customer_id = c.id WHERE p.category = 7 AND c.region = 2 GROUP BY p.category` |
| Q6 | group-over-join | `SELECT c.region, SUM(o.total) FROM customers c JOIN orders o ON o.customer_id = c.id GROUP BY c.region` |
| Q7 | histogram-driven | `SELECT COUNT(*) FROM orders o JOIN customers c ON o.customer_id = c.id WHERE c.created >= '2024-12-01'` |

## Times (median ms of 5)

| query | baseline | 7a | mysql | sqlite | baseline / 7a |
|---|---:|---:|---:|---:|---:|
| Q1 bad-order | 899.267 | 12.010 | 4.992 | 2.323 | 74.9x |
| Q2 low-selectivity-index | 127.660 | 34.514 | 187.982 | 8.645 | 3.7x |
| Q3 narrow-range | 0.684 | 0.694 | 0.750 | 0.045 | 1.0x |
| Q4 wide-range | 199.058 | 37.353 | 46.866 | 50.334 | 5.3x |
| Q5 star-join | 404.589 | 47.540 | 29.924 | 19.497 | 8.5x |
| Q6 group-over-join | 222.292 | 67.053 | 246.017 | 64.317 | 3.3x |
| Q7 histogram-driven | 143.587 | 8.178 | 4.653 | 0.617 | 17.6x |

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

Load times, for information only (not part of the comparison):

- baseline 73.9 s, 7a 71.4 s: 836 autocommit statements, most of them 500-row INSERTs, each
  commit synced.
- MySQL 9.0 s.
- SQLite 1.4 s, in one transaction.
- 7a's load, with background statistics recalculation, was not slower than the baseline's in
  this run.

## Plans

The table abbreviates each plan as its join order (driving table first), with the access path
per table: `scan`, `ix(name)` for an index lookup or range, `pk` for a primary-key lookup, and
`hash(build)` for the build side of a hash join. The full trees are in the
[appendix](#appendix-full-plans).

| query | baseline (rules) | 7a (costs) | mysql | sqlite |
|---|---|---|---|---|
| Q1 | scan oi → pk o → pk c + filter | ix(idx_region) c + filter → ix(idx_customer) o → pk-prefix oi | same as 7a (covering lookups on o, oi) | same as 7a |
| Q2 | ix(idx_status) | scan + filter | ix(idx_status) | ix(idx_status) |
| Q3 | range ix(idx_date) | range ix(idx_date) | range ix(idx_date) | range ix(idx_date) |
| Q4 | range ix(idx_date) | scan + filter | scan + filter | range ix(idx_date) |
| Q5 | scan oi → pk p + filter → pk o → pk c + filter | ix(idx_category) p → ix(idx_product) oi → pk o → hash(ix(idx_region) c) | ix(idx_category) p → ix(idx_product) oi → pk o → pk c + filter | same as mysql |
| Q6 | scan c → ix(idx_customer) o | scan o, hash(scan c) | index scan c → ix(idx_customer) o | index scan c → ix(idx_customer) o |
| Q7 | scan o → pk c + filter | scan c + filter → ix(idx_customer) o | same as 7a | same as 7a |

7a's estimates against reality: these come from `EXPLAIN ANALYZE` on the loaded 7a database
after the run. "est" is the `rows=` of `EXPLAIN`, "actual" is the rows that line returned (per
loop, for inner lookups).

| query | line | est | actual |
|---|---|---:|---:|
| Q1 | c via idx_region (region = 3) | 1117 | 1025 |
| Q1 | filter segment = 'gold' (histogram) | 108 | 100 |
| Q1 | o via idx_customer, per loop | 10 | 10 |
| Q2 | filter status = 3 | 5000 | 89970 |
| Q3 | idx_date range | 164 | 164 |
| Q4 | filter order_date >= '2020-02-01' | 33331 | 98302 |
| Q5 | oi via idx_product, per loop (20 loops) | 286 | 300 |
| Q5 | c via idx_region (region = 2), hash build | 1081 | 1003 |
| Q5 | hash join output | 601 | 628 |
| Q7 | filter created >= '2024-12-01' (histogram) | 200 | 204 |

## What the optimizer changed, query by query

**Q1 bad-order (join order).** The query is written `order_items, orders, customers`, with
the only selective predicates on `customers`.

- The baseline joins in `FROM` order: it scans all 300,000 order_items rows and looks up an
  order and a customer for each one before filtering.
- 7a starts from `customers`:
  - `idx_region` finds about 1,100 rows.
  - The `segment` histogram estimates the `gold` filter at 108 rows (100 actual).
  - From there it goes through `idx_customer` to orders, then to order_items by the
    primary-key prefix `order_id`.
- MySQL and SQLite pick the same order and access paths.
- Cost: the 300,000-row scan becomes about 1,100 index lookups. Time: 899 ms → 12 ms.

**Q2 low-selectivity index (index vs scan).** `status = 3` holds for 90% of orders.

- The baseline's rule takes any usable index. It does 90,000 `idx_status` entries, each
  followed by a clustered-index lookup.
- 7a's index dive on `idx_status` estimates about 90,000 rows. At that size the per-row
  clustered lookups cost more than a table scan, so 7a scans: 128 ms → 35 ms.
- MySQL estimates 50,038 rows for the same lookup and keeps the index: 188 ms, the slowest of
  the four.
- SQLite also uses the index, but finishes in 8.6 ms.
- One weakness shows here. The **row estimate** on 7a's `Filter` line (5,000, actual 89,970)
  comes from `1 / n_diff` of `idx_status`, and the sampled `n_diff` overcounts this 4-value
  column (5,000 rows implies about 20 distinct values).
  - The access choice was not affected, because it is costed from the dive.
  - A filter estimate like this would carry into a join's cardinality if `orders` were joined.

**Q3 narrow range (range kept).** All engines use the `idx_date` range. 7a's dive estimates
164 rows, which is exact.

- Baseline and 7a run the same plan in the same time (0.68 vs 0.69 ms).
- MySQL (0.75 ms) is in the same range. At this size the time is mostly the round trip.
- SQLite, with no round trip, takes 0.045 ms.

**Q4 wide range (range vs scan).** `order_date >= '2020-02-01'` matches 98% of orders.

- The baseline's rule uses the `idx_date` range: 98,000 secondary entries plus clustered
  lookups.
- 7a's dive puts the range at about 98,000 rows and chooses the table scan: 199 ms → 37 ms.
- MySQL also scans (47 ms). SQLite keeps the index (50 ms).
- The `Filter` line's estimate (33,331) is the default 1/3 for a range on a column with no
  histogram. As in Q2, the access-path cost used the dive, not this figure.

**Q5 star join (join order, INLJ vs hash).** `FROM` order is `order_items, products, orders,
customers`.

- The baseline scans all of order_items and looks up the other three tables per row.
- 7a starts from the 20 products of category 7 (`idx_category`), reaches their order_items
  through `idx_product` (about 300 per product), then each order by primary key.
- For `customers` it chose a **hash join**: it builds from the `idx_region` lookup for
  region 2 (1,081 estimated, 1,003 actual). The alternative was an index nested-loop of about
  5,700 primary-key lookups, which the model priced higher.
- MySQL and SQLite use the same first three steps, then a primary-key lookup with a filter for
  `customers`.
- Times: 405 ms → 48 ms for 7a, against 30 ms for MySQL and 19 ms for SQLite.
- Where 7a's time goes, according to `EXPLAIN ANALYZE`: the hash build takes about 2 ms. Most
  of the rest is the 20 `idx_product` lookups, about 1.8 ms each, because each of the ~6,000
  order_items entries needs a clustered lookup. MySQL reads those entries from a **covering**
  index lookup instead. Covering-index access is a 7a non-goal, so this gap is outside the
  join choice.

**Q6 group over join (INLJ vs hash).** The query needs every order.

- The baseline's rule uses an index nested-loop as soon as the inner table has an index on the
  join key. It scans customers and does 10,000 `idx_customer` lookups. Those return 100,000
  entries, and each entry needs a clustered lookup.
- 7a costs both methods. It picks a hash join that probes with a scan of orders and builds
  from the smaller customers table (10,273 estimated): 222 ms → 67 ms.
- MySQL keeps the nested-loop plan (246 ms). SQLite does the same with its own engine (64 ms).

**Q7 histogram-driven (join order from a histogram).** The predicate is on
`customers.created`, which has no index. Only the histogram can estimate it.

- The baseline scans all 100,000 orders and looks up the customer of each.
- With the `created` histogram, 7a estimates the December-2024 customers at 200 (204 actual).
  It starts from a scan of customers with that filter, then goes through `idx_customer` to
  their orders: 144 ms → 8 ms.
- MySQL (same plan, same 200-row estimate from its histogram) takes 4.7 ms. SQLite takes
  0.6 ms.

## Where MySQL and SQLite are still faster

- **SQLite is faster than 7a on six of the seven queries.** The exception is Q4 (37 ms vs
  50 ms), where SQLite kept the index on a 98% range. Q6 is close (64 vs 67 ms).
  - On the selective queries the gap is large: 5x on Q1, 4x on Q2, 2.4x on Q5, 13x on Q7.
  - SQLite runs in-process, with no wire protocol and no network hop, so part of every gap is
    the protocol. That part is about 0.6 ms per query, judging by Q3, and it does not explain
    the gaps on the larger queries.
- **MySQL is faster than 7a on Q1 (2.4x), Q5 (1.6x) and Q7 (1.8x).** On Q1 and Q7 it chose the
  same plan, so the difference is in execution, not plan choice. The captured plans show one
  concrete difference: MySQL reads `orders` (and on Q1 `order_items`) through covering index
  lookups, where 7a fetches each clustered row. How much of the gap that explains was not
  measured. MySQL is faster here even though it pays the WSL→Windows hop on every round trip.
- **7a is faster than MySQL on Q2, Q4 and Q6.** On Q2 and Q6 this is a plan difference, not
  raw speed: MySQL chose the index for a 90% predicate and an index nested-loop over all
  orders, where 7a chose a scan and a hash join. On Q4 both scan.

## Appendix: full plans

As captured by `rustql-bench compare run`: `EXPLAIN` for RustQL, `EXPLAIN FORMAT=TREE` for
MySQL, and `EXPLAIN QUERY PLAN` for SQLite.

### baseline

Q1

```
-> Aggregate: count(*)
    -> Nested loop inner join
        -> Nested loop inner join
            -> Table scan on oi
            -> Single-row index lookup on o using PRIMARY (o.id = oi.order_id)
        -> Filter: ((c.region = 3) and (c.segment = 'gold'))
            -> Single-row index lookup on c using PRIMARY (c.id = o.customer_id)
```

Q2

```
-> Aggregate: count(*), sum(orders.total)
    -> Index lookup on orders using idx_status (orders.status = 3)
```

Q3

```
-> Aggregate: count(*), sum(orders.total)
    -> Index range scan on orders using idx_date over ('2024-03-01' <= orders.order_date <= '2024-03-03')
```

Q4

```
-> Aggregate: count(*), sum(orders.total)
    -> Index range scan on orders using idx_date over ('2020-02-01' <= orders.order_date)
```

Q5

```
-> Group aggregate: count(*)
    -> Nested loop inner join
        -> Nested loop inner join
            -> Nested loop inner join
                -> Table scan on oi
                -> Filter: (p.category = 7)
                    -> Single-row index lookup on p using PRIMARY (p.id = oi.product_id)
            -> Single-row index lookup on o using PRIMARY (o.id = oi.order_id)
        -> Filter: (c.region = 2)
            -> Single-row index lookup on c using PRIMARY (c.id = o.customer_id)
```

Q6

```
-> Group aggregate: sum(o.total)
    -> Nested loop inner join
        -> Table scan on c
        -> Index lookup on o using idx_customer (o.customer_id = c.id)
```

Q7

```
-> Aggregate: count(*)
    -> Nested loop inner join
        -> Table scan on o
        -> Filter: (c.created >= '2024-12-01')
            -> Single-row index lookup on c using PRIMARY (c.id = o.customer_id)
```

### 7a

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

### mysql

Q1

```
-> Aggregate: count(0)  (cost=1063.07 rows=1)
    -> Nested loop inner join  (cost=745.63 rows=3174)
        -> Nested loop inner join  (cost=162.32 rows=1059)
            -> Filter: (c.segment = 'gold')  (cost=30.50 rows=103)
                -> Index lookup on c using idx_region (region=3)  (cost=30.50 rows=1025)
            -> Covering index lookup on o using idx_customer (customer_id=c.id)  (cost=0.26 rows=10)
        -> Covering index lookup on oi using PRIMARY (order_id=o.id)  (cost=0.25 rows=3)
```

Q2

```
-> Aggregate: count(0), sum(orders.total)  (cost=10224.35 rows=1)
    -> Index lookup on orders using idx_status (status=3)  (cost=5220.55 rows=50038)
```

Q3

```
-> Aggregate: count(0), sum(orders.total)  (cost=90.46 rows=1)
    -> Index range scan on orders using idx_date over ('2024-03-01' <= order_date <= '2024-03-03'), with index condition: (orders.order_date between '2024-03-01' and '2024-03-03')  (cost=74.06 rows=164)
```

Q4

```
-> Aggregate: count(0), sum(orders.total)  (cost=15083.65 rows=1)
    -> Filter: (orders.order_date >= DATE'2020-02-01')  (cost=10079.85 rows=50038)
        -> Table scan on orders  (cost=10079.85 rows=100076)
```

Q5

```
-> Group aggregate: count(0)  (cost=5038.15 rows=636)
    -> Nested loop inner join  (cost=4974.58 rows=636)
        -> Nested loop inner join  (cost=2802.45 rows=6206)
            -> Nested loop inner join  (cost=630.31 rows=6206)
                -> Covering index lookup on p using idx_category (category=7)  (cost=2.26 rows=20)
                -> Covering index lookup on oi using idx_product (product_id=p.id)  (cost=1.92 rows=310)
            -> Filter: (o.customer_id is not null)  (cost=0.25 rows=1)
                -> Single-row index lookup on o using PRIMARY (id=oi.order_id)  (cost=0.25 rows=1)
        -> Filter: (c.region = 2)  (cost=0.25 rows=0.1)
            -> Single-row index lookup on c using PRIMARY (id=o.customer_id)  (cost=0.25 rows=1)
```

Q6

```
-> Group aggregate: sum(o.total)  (cost=46527.09 rows=101203)
    -> Nested loop inner join  (cost=36406.84 rows=101203)
        -> Index scan on c using idx_region  (cost=985.95 rows=9792)
        -> Index lookup on o using idx_customer (customer_id=c.id)  (cost=2.58 rows=10)
```

Q7

```
-> Aggregate: count(0)  (cost=1449.31 rows=1)
    -> Nested loop inner join  (cost=1242.85 rows=2065)
        -> Filter: (c.created >= DATE'2024-12-01')  (cost=985.95 rows=200)
            -> Table scan on c  (cost=985.95 rows=9792)
        -> Covering index lookup on o using idx_customer (customer_id=c.id)  (cost=0.26 rows=10)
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
