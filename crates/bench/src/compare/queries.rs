//! The ten comparison queries and the `queries.sql` file that carries them.

/// (id, name, SQL). Every query selects only integers and strings, so all
/// engines render the same text.
pub const QUERIES: [(&str, &str, &str); 10] = [
    (
        "Q1",
        "bad-order",
        "SELECT COUNT(*) FROM order_items oi JOIN orders o ON oi.order_id = o.id \
         JOIN customers c ON o.customer_id = c.id WHERE c.region = 3 AND c.segment = 'gold'",
    ),
    (
        "Q2",
        "low-selectivity-index",
        "SELECT COUNT(*), SUM(total) FROM orders WHERE status = 3",
    ),
    (
        "Q3",
        "narrow-range",
        "SELECT COUNT(*), SUM(total) FROM orders \
         WHERE order_date BETWEEN '2024-03-01' AND '2024-03-03'",
    ),
    (
        "Q4",
        "wide-range",
        "SELECT COUNT(*), SUM(total) FROM orders WHERE order_date >= '2020-02-01'",
    ),
    (
        "Q5",
        "star-join",
        "SELECT p.category, COUNT(*) FROM order_items oi JOIN products p ON oi.product_id = p.id \
         JOIN orders o ON oi.order_id = o.id JOIN customers c ON o.customer_id = c.id \
         WHERE p.category = 7 AND c.region = 2 GROUP BY p.category",
    ),
    (
        "Q6",
        "group-over-join",
        "SELECT c.region, SUM(o.total) FROM customers c JOIN orders o ON o.customer_id = c.id \
         GROUP BY c.region",
    ),
    (
        "Q7",
        "histogram-driven",
        "SELECT COUNT(*) FROM orders o JOIN customers c ON o.customer_id = c.id \
         WHERE c.created >= '2024-12-01'",
    ),
    (
        "Q8",
        "vector-filter",
        "SELECT COUNT(*), SUM(qty * 3 + line) FROM order_items \
         WHERE qty >= 4 AND product_id <> 13 AND line <= 2",
    ),
    (
        "Q9",
        "group-scan",
        "SELECT status, COUNT(*), SUM(total), MIN(total), MAX(total) FROM orders \
         WHERE total > 500 GROUP BY status",
    ),
    (
        "Q10",
        "hash-join-agg",
        "SELECT p.category, COUNT(*), SUM(oi.qty) FROM order_items oi \
         JOIN products p ON oi.product_id = p.id GROUP BY p.category",
    ),
];

/// `queries.sql`: each query on one line, preceded by `-- Q<n> <name>`.
pub fn queries_sql() -> String {
    let mut out = String::new();
    for (id, name, sql) in QUERIES {
        out.push_str(&format!("-- {id} {name}\n{sql};\n"));
    }
    out
}

/// Reads `queries.sql` back as (id, SQL without the `;`) pairs.
pub fn parse_queries(text: &str) -> Result<Vec<(String, String)>, String> {
    let mut out = Vec::new();
    let mut pending: Option<String> = None;
    for line in text.lines().map(str::trim).filter(|l| !l.is_empty()) {
        if let Some(header) = line.strip_prefix("--") {
            let id = header.split_whitespace().next().unwrap_or("");
            if id.is_empty() {
                return Err(format!("query header without an id: '{line}'"));
            }
            pending = Some(id.to_string());
        } else {
            let id = pending
                .take()
                .ok_or_else(|| format!("query without a '-- Q<n> <name>' header: '{line}'"))?;
            out.push((id, line.trim_end_matches(';').trim_end().to_string()));
        }
    }
    if out.is_empty() {
        return Err("no queries".into());
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn queries_file_round_trips() {
        let parsed = parse_queries(&queries_sql()).unwrap();
        assert_eq!(parsed.len(), 10);
        for ((id, sql), (qid, _, qsql)) in parsed.iter().zip(QUERIES) {
            assert_eq!(id, qid);
            assert_eq!(sql, qsql);
        }
    }
}
