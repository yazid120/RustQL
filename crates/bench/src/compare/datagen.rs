//! Deterministic benchmark data: the schema, the rows (fixed seed, sizes
//! times `scale`) and the per-engine analyze scripts.

/// The generator's fixed seed.
const SEED: u64 = 0x7A_C0_57_B0;

/// Base row counts at scale 1.
const CUSTOMERS: usize = 10_000;
const PRODUCTS: usize = 1_000;
const ORDERS: usize = 100_000;
/// `order_items` holds this many lines per order (300 000 rows at scale 1).
const LINES_PER_ORDER: usize = 3;

/// Rows per `INSERT` in `data.sql`.
const ROWS_PER_INSERT: usize = 500;

/// splitmix64: a small deterministic generator.
pub struct SplitMix64(u64);

impl SplitMix64 {
    pub fn new(seed: u64) -> SplitMix64 {
        SplitMix64(seed)
    }

    pub fn next_u64(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }

    /// A value in `0..n` (`n > 0`; the modulo bias is irrelevant here).
    pub fn below(&mut self, n: u64) -> u64 {
        self.next_u64() % n
    }
}

/// One table's generated rows, each a SQL tuple such as `(1, 3, 'gold')`.
pub struct Table {
    pub name: &'static str,
    pub rows: Vec<String>,
}

/// `base * scale`, rounded, at least 1.
fn scaled(base: usize, scale: f64) -> usize {
    ((base as f64) * scale).round().max(1.0) as usize
}

/// Days since 1970-01-01 of a civil date (proleptic Gregorian).
fn days_from_civil(y: i64, m: i64, d: i64) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let mp = (m + 9) % 12;
    let doy = (153 * mp + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

/// `'YYYY-MM-DD'` of days since 1970-01-01.
fn date_literal(days: i64) -> String {
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = yoe + era * 400 + i64::from(m <= 2);
    format!("'{y:04}-{m:02}-{d:02}'")
}

/// A uniform day in `lo..=hi`.
fn day_between(rng: &mut SplitMix64, lo: i64, hi: i64) -> i64 {
    lo + rng.below((hi - lo + 1) as u64) as i64
}

/// The four tables at `scale` (1.0 = the full sizes), in load order.
pub fn generate(scale: f64) -> Vec<Table> {
    let mut rng = SplitMix64::new(SEED);
    let n_customers = scaled(CUSTOMERS, scale);
    let n_products = scaled(PRODUCTS, scale);
    let n_orders = scaled(ORDERS, scale);
    let first_day = days_from_civil(2020, 1, 1);
    let last_month = days_from_civil(2024, 12, 1);
    let last_day = days_from_civil(2024, 12, 31);

    let customers = (1..=n_customers)
        .map(|id| {
            let region = rng.below(10);
            let segment = match rng.below(10) {
                0 => "gold",
                r if r % 2 == 1 => "silver",
                _ => "bronze",
            };
            // The last month holds 2% of the customers.
            let created = if rng.below(100) < 2 {
                day_between(&mut rng, last_month, last_day)
            } else {
                day_between(&mut rng, first_day, last_month - 1)
            };
            format!("({id}, {region}, '{segment}', {})", date_literal(created))
        })
        .collect();

    // category = id % 50, so category 7 (Q5) exists at every scale >= 0.007.
    let products = (1..=n_products)
        .map(|id| format!("({id}, {}, {})", id % 50, 1 + rng.below(1000)))
        .collect();

    let orders = (1..=n_orders)
        .map(|id| {
            let customer = 1 + rng.below(n_customers as u64);
            let date = day_between(&mut rng, first_day, last_day);
            let status = if rng.below(10) < 9 { 3 } else { rng.below(3) };
            let total = 1 + rng.below(10_000);
            format!(
                "({id}, {customer}, {}, {status}, {total})",
                date_literal(date)
            )
        })
        .collect();

    let mut items = Vec::with_capacity(n_orders * LINES_PER_ORDER);
    for order in 1..=n_orders {
        for line in 1..=LINES_PER_ORDER {
            let product = 1 + rng.below(n_products as u64);
            let qty = 1 + rng.below(10);
            items.push(format!("({order}, {line}, {product}, {qty})"));
        }
    }

    vec![
        Table {
            name: "customers",
            rows: customers,
        },
        Table {
            name: "products",
            rows: products,
        },
        Table {
            name: "orders",
            rows: orders,
        },
        Table {
            name: "order_items",
            rows: items,
        },
    ]
}

/// `schema.sql`: drops and re-creates the four tables and their indexes.
/// Secondary indexes are separate `CREATE INDEX` statements (SQLite has no
/// `INDEX` clause in `CREATE TABLE`).
pub fn schema_sql() -> String {
    [
        "DROP TABLE IF EXISTS order_items;",
        "DROP TABLE IF EXISTS orders;",
        "DROP TABLE IF EXISTS products;",
        "DROP TABLE IF EXISTS customers;",
        "CREATE TABLE customers (id INT PRIMARY KEY, region INT, segment VARCHAR(10), created DATE);",
        "CREATE INDEX idx_region ON customers (region);",
        "CREATE TABLE products (id INT PRIMARY KEY, category INT, price INT);",
        "CREATE INDEX idx_category ON products (category);",
        "CREATE TABLE orders (id INT PRIMARY KEY, customer_id INT, order_date DATE, status INT, total INT);",
        "CREATE INDEX idx_customer ON orders (customer_id);",
        "CREATE INDEX idx_status ON orders (status);",
        "CREATE INDEX idx_date ON orders (order_date);",
        "CREATE TABLE order_items (order_id INT, line INT, product_id INT, qty INT, PRIMARY KEY (order_id, line));",
        "CREATE INDEX idx_product ON order_items (product_id);",
    ]
    .iter()
    .map(|s| format!("{s}\n"))
    .collect()
}

/// `data.sql`: one multi-row `INSERT` of up to 500 rows per line.
pub fn data_sql(tables: &[Table]) -> String {
    let mut out = String::new();
    for t in tables {
        for chunk in t.rows.chunks(ROWS_PER_INSERT) {
            out.push_str("INSERT INTO ");
            out.push_str(t.name);
            out.push_str(" VALUES ");
            out.push_str(&chunk.join(", "));
            out.push_str(";\n");
        }
    }
    out
}

/// `analyze-rustql.sql` and `analyze-mysql.sql` (the same statements).
pub fn analyze_mysql_sql() -> String {
    "ANALYZE TABLE customers;\n\
     ANALYZE TABLE products;\n\
     ANALYZE TABLE orders;\n\
     ANALYZE TABLE order_items;\n\
     ANALYZE TABLE customers UPDATE HISTOGRAM ON created, segment WITH 100 BUCKETS;\n"
        .to_string()
}

/// `analyze-sqlite.sql`.
pub fn analyze_sqlite_sql() -> String {
    "ANALYZE;\n".to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn counts(scale: f64) -> Vec<(&'static str, usize)> {
        generate(scale)
            .iter()
            .map(|t| (t.name, t.rows.len()))
            .collect()
    }

    #[test]
    fn row_counts_follow_scale() {
        assert_eq!(
            counts(1.0),
            [
                ("customers", 10_000),
                ("products", 1_000),
                ("orders", 100_000),
                ("order_items", 300_000)
            ]
        );
        assert_eq!(
            counts(0.1),
            [
                ("customers", 1_000),
                ("products", 100),
                ("orders", 10_000),
                ("order_items", 30_000)
            ]
        );
    }

    #[test]
    fn dates_round_trip() {
        assert_eq!(days_from_civil(1970, 1, 1), 0);
        assert_eq!(date_literal(days_from_civil(2024, 2, 29)), "'2024-02-29'");
        assert_eq!(date_literal(days_from_civil(2024, 12, 31)), "'2024-12-31'");
        assert_eq!(date_literal(days_from_civil(2020, 1, 1)), "'2020-01-01'");
    }

    #[test]
    fn data_sql_batches_500_rows() {
        let tables = generate(0.01);
        let data = data_sql(&tables);
        let lines: Vec<&str> = data.lines().collect();
        // 100 customers, 10 products, 1000 orders (2 lines), 3000 items (6 lines).
        assert_eq!(lines.len(), 1 + 1 + 2 + 6);
        assert!(lines[0].starts_with("INSERT INTO customers VALUES (1, "));
        assert!(lines.iter().all(|l| l.ends_with(");")));
        assert_eq!(lines[2].matches("), (").count(), 499);
    }

    #[test]
    fn skewed_columns_have_their_shares() {
        let tables = generate(1.0);
        let customers = &tables[0].rows;
        let gold = customers.iter().filter(|r| r.contains("'gold'")).count();
        assert!((800..1200).contains(&gold), "gold {gold}");
        let december = customers.iter().filter(|r| r.contains("'2024-12-")).count();
        assert!((150..260).contains(&december), "december {december}");
        let orders = &tables[2].rows;
        let status3 = orders
            .iter()
            .filter(|r| r.trim_matches(['(', ')']).split(", ").nth(3) == Some("3"))
            .count();
        assert!((88_000..92_000).contains(&status3), "status 3 {status3}");
    }
}
