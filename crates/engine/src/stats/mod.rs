//! Persistent sampled statistics (InnoDB's persistent statistics): per
//! table an estimated row count and per index its leaf pages, height and
//! the distinct count of each key prefix (`n_diff`). `ANALYZE TABLE`
//! computes them (`analyze`) and stores them in the statistics tree
//! (`store`); the optimizer reads them through `Shared::table_stats`.
//! They are advisory: missing or unreadable statistics mean "no
//! statistics", never an error to a query.

pub(crate) mod histogram;
pub(crate) mod recalc;
pub(crate) mod store;

use std::sync::Arc;

use rustql_storage::{BTree, LeafSample};

use crate::catalog::TableDef;
use crate::database::Shared;
use crate::encoding::key_column_end;
use crate::error::{Error, Result};
use crate::index::open_tree;
use histogram::Histogram;

/// Leaf pages sampled per index (InnoDB's `innodb_stats_persistent_sample_pages`
/// default); an index with this many leaves or fewer is read whole.
pub(crate) const SAMPLE_PAGES: usize = 20;

/// The name of the clustered index's statistics.
pub(crate) const PRIMARY: &str = "PRIMARY";

/// One index's statistics.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct IndexStats {
    /// `PRIMARY` for the clustered tree, else the index name.
    pub name: String,
    pub leaf_pages: u64,
    /// The tree's levels, the leaf level included.
    pub height: usize,
    /// `n_diff[k - 1]`: the estimated distinct values of the first `k`
    /// index columns (a secondary index's columns only, not the clustered
    /// key appended to its entries). `[rows]` for a hidden row id.
    pub n_diff: Vec<u64>,
}

/// One table's statistics.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct TableStats {
    /// The estimated number of rows.
    pub rows: u64,
    /// `PRIMARY` first, then the secondary indexes in definition order.
    pub indexes: Vec<IndexStats>,
    /// The column histograms (`ANALYZE TABLE ... UPDATE HISTOGRAM`), by
    /// column name as the table declares it, in the order they were made.
    pub histograms: Vec<(String, Histogram)>,
}

impl TableStats {
    /// The statistics of the index called `name` (ASCII case-insensitively).
    pub fn index(&self, name: &str) -> Option<&IndexStats> {
        self.indexes
            .iter()
            .find(|i| i.name.eq_ignore_ascii_case(name))
    }
}

/// A change to the stored statistics that an `ALTER TABLE` or `RENAME
/// TABLE` queues, to apply only once its commit is durable (the stats store
/// is not transactional). Table names are lowercased.
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum StatsChange {
    RenameTable {
        from: String,
        to: String,
    },
    RenameColumn {
        table: String,
        from: String,
        to: String,
    },
    RenameIndex {
        table: String,
        from: String,
        to: String,
    },
    DropHistogram {
        table: String,
        column: String,
    },
    /// Recalculate the table's statistics (after a rebuild, or a change to
    /// its indexes).
    Refresh {
        table: String,
    },
}

/// The sampling seed of index `index` of table `table`: FNV-1a (64-bit) of
/// `"<table>.<index>"`.
pub(crate) fn seed(table: &str, index: &str) -> u64 {
    fnv1a64(format!("{table}.{index}").as_bytes())
}

/// FNV-1a, 64-bit.
fn fnv1a64(bytes: &[u8]) -> u64 {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for &b in bytes {
        h ^= u64::from(b);
        h = h.wrapping_mul(0x0000_0100_0000_01b3);
    }
    h
}

/// Computes `def`'s statistics from a seeded sample of each tree's leaves
/// (`SAMPLE_PAGES` per tree). The caller holds the schema lock (shared),
/// so the trees stay the table's while they are read.
pub(crate) fn analyze(db: &Shared, def: &TableDef) -> Result<TableStats> {
    let clustered = BTree::open(Arc::clone(&db.pool), def.tree_meta)?;
    let sample = clustered.sample_leaves(SAMPLE_PAGES, seed(&def.name, PRIMARY), true)?;
    let rows = estimate_rows(&sample);
    let n_diff = if def.primary_key.is_empty() {
        vec![rows]
    } else {
        estimate_n_diff(&sample, def.primary_key.len(), rows)?
    };
    let mut indexes = vec![IndexStats {
        name: PRIMARY.to_string(),
        leaf_pages: sample.leaf_pages,
        height: sample.height,
        n_diff,
    }];
    for idx in &def.indexes {
        let tree = open_tree(db, idx)?;
        let sample = tree.sample_leaves(SAMPLE_PAGES, seed(&def.name, &idx.name), false)?;
        indexes.push(IndexStats {
            name: idx.name.clone(),
            leaf_pages: sample.leaf_pages,
            height: sample.height,
            n_diff: estimate_n_diff(&sample, idx.columns.len(), rows)?,
        });
    }
    Ok(TableStats {
        rows,
        indexes,
        histograms: Vec::new(),
    })
}

impl Shared {
    /// Re-analyzes table `name` and saves the result, keeping its
    /// histograms (`save_analyzed`); with `only_if_analyzed`, a table
    /// without statistics is left without. A table that does not exist is
    /// skipped. The caller holds the schema lock, shared or exclusive.
    /// Errors are dropped (statistics are advisory), except that one
    /// reporting the log poisoned breaks the database, as any does.
    pub(crate) fn refresh_stats(&self, name: &str, only_if_analyzed: bool) {
        if only_if_analyzed && self.table_stats(name).is_none() {
            return;
        }
        let r = self.table_def(name).and_then(|def| match def {
            Some(def) => self.save_analyzed(&def.name, analyze(self, &def)?),
            None => Ok(()),
        });
        if let Err(Error::Storage(rustql_storage::Error::WalPoisoned)) = r {
            self.set_broken();
        }
    }

    /// Applies `c`, queued by an `ALTER TABLE` or `RENAME TABLE` whose
    /// commit is durable. The renames and drops rewrite the table's stored
    /// statistics, if it has any. The caller holds the schema lock. Errors
    /// are dropped (statistics are advisory), except that one reporting the
    /// log poisoned breaks the database, as any does.
    pub(crate) fn apply_stats_change(&self, c: &StatsChange) {
        let r = match c {
            StatsChange::RenameTable { from, to } => self.rename_stats(from, to),
            StatsChange::RenameColumn { table, from, to } => self.rewrite_stats(table, |s| {
                let mut changed = false;
                for (name, _) in &mut s.histograms {
                    if name.eq_ignore_ascii_case(from) {
                        name.clone_from(to);
                        changed = true;
                    }
                }
                changed
            }),
            StatsChange::RenameIndex { table, from, to } => self.rewrite_stats(table, |s| {
                let mut changed = false;
                for i in &mut s.indexes {
                    if i.name.eq_ignore_ascii_case(from) && i.name != *to {
                        i.name.clone_from(to);
                        changed = true;
                    }
                }
                changed
            }),
            StatsChange::DropHistogram { table, column } => self.rewrite_stats(table, |s| {
                let before = s.histograms.len();
                s.histograms
                    .retain(|(c, _)| !c.eq_ignore_ascii_case(column));
                s.histograms.len() != before
            }),
            StatsChange::Refresh { table } => {
                self.refresh_stats(table, true);
                Ok(())
            }
        };
        if let Err(Error::Storage(rustql_storage::Error::WalPoisoned)) = r {
            self.set_broken();
        }
    }

    /// Rewrites table `name`'s stored statistics by `f`, which reports
    /// whether it changed them (only then are they written).
    fn rewrite_stats(&self, name: &str, f: impl FnOnce(&mut TableStats) -> bool) -> Result<()> {
        self.update_stats(name, |current| {
            let mut s = current?.clone();
            f(&mut s).then_some(s)
        })
    }
}

/// The records of the clustered sample: exact when every leaf was read,
/// else the average per sampled leaf times the leaves, rounded.
fn estimate_rows(sample: &LeafSample) -> u64 {
    let total: u64 = sample.leaves.iter().map(|l| l.len() as u64).sum();
    if sample.all_leaves || sample.leaves.is_empty() {
        total
    } else {
        (total as f64 / sample.leaves.len() as f64 * sample.leaf_pages as f64).round() as u64
    }
}

/// The byte offset just past each of the first `n` columns of `key`.
fn prefix_ends(key: &[u8], n: usize) -> Result<Vec<usize>> {
    let mut ends = Vec::with_capacity(n);
    let mut at = 0;
    for _ in 0..n {
        at = key_column_end(key, at)?;
        ends.push(at);
    }
    Ok(ends)
}

/// How many leading columns (of the first `ends.len()`) two keys share.
fn shared_columns(a: &[u8], a_ends: &[usize], b: &[u8], b_ends: &[usize]) -> usize {
    a_ends
        .iter()
        .zip(b_ends)
        .take_while(|&(&ea, &eb)| ea == eb && a.get(..ea) == b.get(..eb))
        .count()
}

/// `n_diff` for the first `n` columns of the sample's keys, clamped to
/// `[min(1, rows), rows]`.
///
/// Every leaf read: the exact distinct count of each prefix over the whole
/// key sequence. Else from `d_k` per sampled leaf, 1 + the positions whose
/// `k`-prefix differs from the previous key in that leaf (0 for an empty
/// leaf), scaled to all `L` leaves: `S = Σ d_k / sampled × L`. A value
/// spanning several leaves is counted once in each, so `S` is not the
/// distinct count itself: with `r` records per leaf, a value of `G`
/// records touches `1 + (G - 1) / r` leaves on average, so over `D` values
/// of `R` records in all `S ≈ D + (R - D) / r = D (1 - 1/r) + L`, giving
/// `D = (S - L) / (1 - 1/r)` (exact for a unique key). The sampled leaves
/// are in key order, so the distinct prefixes seen across them all are a
/// lower bound the estimate is raised to.
fn estimate_n_diff(sample: &LeafSample, n: usize, rows: u64) -> Result<Vec<u64>> {
    // `seen[k - 1]`: positions starting a new `k`-prefix in the sampled
    // keys taken as one sequence; `per_leaf[k - 1]`: the same, each leaf
    // on its own (`Σ d_k`).
    let mut seen = vec![0u64; n];
    let mut per_leaf = vec![0u64; n];
    let mut records = 0u64;
    let mut prev: Option<(&[u8], Vec<usize>)> = None;
    for leaf in &sample.leaves {
        for (i, key) in leaf.iter().enumerate() {
            let ends = prefix_ends(key, n)?;
            let same = match &prev {
                Some((p, p_ends)) => shared_columns(p, p_ends, key, &ends),
                None => 0,
            };
            for c in &mut seen[same..] {
                *c += 1;
            }
            let same_in_leaf = if i == 0 { 0 } else { same };
            for c in &mut per_leaf[same_in_leaf..] {
                *c += 1;
            }
            prev = Some((key, ends));
        }
        records += leaf.len() as u64;
    }
    let lo = rows.min(1);
    let estimate = |seen: u64, per_leaf: u64| -> u64 {
        if sample.all_leaves || sample.leaves.is_empty() {
            return seen;
        }
        let s = sample.leaves.len() as f64;
        let leaves = sample.leaf_pages as f64;
        let scaled = per_leaf as f64 / s * leaves;
        let r = records as f64 / s;
        let d = if r > 1.0 {
            (scaled - leaves).max(0.0) / (1.0 - 1.0 / r)
        } else {
            scaled
        };
        (d.round() as u64).max(seen)
    };
    Ok(seen
        .into_iter()
        .zip(per_leaf)
        .map(|(seen, per_leaf)| estimate(seen, per_leaf).clamp(lo, rows))
        .collect())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::catalog::STATS_KEY;
    use crate::database::{Database, QueryResult};
    use crate::error::Error;
    use crate::test_util::{query, run, tmp};
    use crate::value::Value;
    use std::time::Duration;

    fn text(s: &str) -> Value {
        Value::Text(s.to_string())
    }

    fn table_stats(db: &Database) -> Option<TableStats> {
        db.shared.table_stats("t").map(|s| (*s).clone())
    }

    fn fill(db: &mut Database, n: i64) {
        db.execute("CREATE TABLE t (a INT PRIMARY KEY, b INT, c INT, INDEX ib (b, c))")
            .unwrap();
        let mut start = 0;
        while start < n {
            let end = (start + 500).min(n);
            let values: Vec<String> = (start..end)
                .map(|a| format!("({a}, {}, {})", a % 10, a % 3))
                .collect();
            db.execute(&format!("INSERT INTO t VALUES {}", values.join(", ")))
                .unwrap();
            start = end;
        }
    }

    fn stats(db: &Database) -> TableStats {
        let def = db.shared.table_def("t").unwrap().unwrap();
        analyze(&db.shared, &def).unwrap()
    }

    #[test]
    fn seed_is_fnv1a64() {
        // The published FNV-1a 64 test vectors.
        assert_eq!(fnv1a64(b""), 0xcbf2_9ce4_8422_2325);
        assert_eq!(fnv1a64(b"a"), 0xaf63_dc4c_8601_ec8c);
        assert_eq!(fnv1a64(b"foobar"), 0x8594_4171_f739_67e8);
        assert_eq!(seed("t", PRIMARY), fnv1a64(b"t.PRIMARY"));
    }

    #[test]
    fn analyze_exact_small_table() {
        let (_g, p) = tmp();
        let mut db = Database::open(&p).unwrap();
        fill(&mut db, 100);
        let s = stats(&db);
        assert_eq!(s.rows, 100);
        assert_eq!(s.index(PRIMARY).unwrap().n_diff, vec![100]);
        assert_eq!(s.index("ib").unwrap().n_diff, vec![10, 30]);
        assert_eq!(s.index("IB").unwrap().leaf_pages, 1);
        assert_eq!(s.index(PRIMARY).unwrap().height, 1);
        db.close().unwrap();
    }

    #[test]
    fn analyze_hidden_row_id_and_empty_table() {
        let (_g, p) = tmp();
        let mut db = Database::open(&p).unwrap();
        db.execute("CREATE TABLE h (x INT, INDEX ix (x))").unwrap();
        let def = db.shared.table_def("h").unwrap().unwrap();
        let s = analyze(&db.shared, &def).unwrap();
        assert_eq!(s.rows, 0);
        assert_eq!(s.index(PRIMARY).unwrap().n_diff, vec![0]);
        assert_eq!(s.index("ix").unwrap().n_diff, vec![0]);
        db.execute("INSERT INTO h VALUES (1), (1), (2), (NULL)")
            .unwrap();
        let def = db.shared.table_def("h").unwrap().unwrap();
        let s = analyze(&db.shared, &def).unwrap();
        assert_eq!(s.rows, 4);
        assert_eq!(s.index(PRIMARY).unwrap().n_diff, vec![4]);
        assert_eq!(s.index("ix").unwrap().n_diff, vec![3]);
        db.close().unwrap();
    }

    #[test]
    fn analyze_sampled_large_table() {
        let (_g, p) = tmp();
        let mut db = Database::open(&p).unwrap();
        fill(&mut db, 20_000);
        let s = stats(&db);
        let primary = s.index(PRIMARY).unwrap();
        assert!(primary.leaf_pages > SAMPLE_PAGES as u64, "{s:?}");
        assert!((15_000..=25_000).contains(&s.rows), "{s:?}");
        let ib = s.index("ib").unwrap();
        assert!((8..=12).contains(&ib.n_diff[0]), "{s:?}");
        assert!((20..=40).contains(&ib.n_diff[1]), "{s:?}");
        assert_eq!(stats(&db), s);
        db.close().unwrap();
    }

    #[test]
    fn analyze_statement_rows() {
        let (_g, p) = tmp();
        let mut db = Database::open(&p).unwrap();
        fill(&mut db, 10);
        let r = db.execute("ANALYZE TABLE t, missing").unwrap();
        let name = db.name().to_string();
        let row = |t: &str, kind: &str, msg: &str| {
            vec![
                text(&format!("{name}.{t}")),
                text("analyze"),
                text(kind),
                text(msg),
            ]
        };
        assert_eq!(
            r,
            vec![QueryResult::Rows {
                columns: ["Table", "Op", "Msg_type", "Msg_text"]
                    .iter()
                    .map(|s| s.to_string())
                    .collect(),
                rows: vec![
                    row("t", "status", "OK"),
                    row(
                        "missing",
                        "Error",
                        &format!("Table '{name}.missing' doesn't exist")
                    ),
                    row("missing", "status", "Operation failed"),
                ],
            }]
        );
        assert_eq!(table_stats(&db).unwrap().rows, 10);
        assert_eq!(db.shared.table_stats("missing"), None);
        db.close().unwrap();
    }

    fn analyze_rows(r: &[QueryResult]) -> Vec<Vec<String>> {
        let QueryResult::Rows { rows, .. } = &r[0] else {
            panic!("{r:?}")
        };
        rows.iter()
            .map(|row| row.iter().map(|v| v.to_string()).collect())
            .collect()
    }

    fn histogram_row(name: &str, kind: &str, msg: &str) -> Vec<String> {
        vec![
            format!("{name}.t"),
            "histogram".to_string(),
            kind.to_string(),
            msg.to_string(),
        ]
    }

    #[test]
    fn histogram_statements() {
        let (_g, p) = tmp();
        let mut db = Database::open(&p).unwrap();
        db.execute("CREATE TABLE t (a INT PRIMARY KEY, b INT, c INT, u INT, w INT, UNIQUE (u), UNIQUE (b, w))")
            .unwrap();
        let values: Vec<String> = (0..300)
            .map(|a| format!("({a}, {}, {}, {a}, {a})", a % 7, a % 5))
            .collect();
        db.execute(&format!("INSERT INTO t VALUES {}", values.join(", ")))
            .unwrap();
        let name = db.name().to_string();
        let row = |kind: &str, msg: &str| histogram_row(&name, kind, msg);
        assert_eq!(table_stats(&db), None);

        // Created; the table had no statistics, so it gets them too.
        let r = db
            .execute("ANALYZE TABLE t UPDATE HISTOGRAM ON b, c WITH 4 BUCKETS")
            .unwrap();
        assert_eq!(
            analyze_rows(&r),
            vec![
                row("status", "Histogram statistics created for column 'b'."),
                row("status", "Histogram statistics created for column 'c'."),
            ]
        );
        let s = table_stats(&db).unwrap();
        assert_eq!(s.rows, 300);
        assert_eq!(s.indexes.len(), 3);
        let names: Vec<_> = s.histograms.iter().map(|(n, _)| n.as_str()).collect();
        assert_eq!(names, ["b", "c"]);
        // 7 distinct values over 4 buckets: equi-height.
        assert!(matches!(s.histograms[0].1, Histogram::EquiHeight { .. }));
        // Re-made with the default 100 buckets: 5 distinct, singleton.
        let r = db.execute("ANALYZE TABLE t UPDATE HISTOGRAM ON c").unwrap();
        assert_eq!(analyze_rows(&r).len(), 1);
        let s = table_stats(&db).unwrap();
        assert_eq!(s.histograms.len(), 2);
        assert!(matches!(s.histograms[1].1, Histogram::Singleton { .. }));
        assert_eq!(s.histograms[1].1.eq_fraction(&Value::Int(0)), 0.2);

        // The error rows, each column on its own.
        let r = db
            .execute("ANALYZE TABLE t UPDATE HISTOGRAM ON nope, a, u, w, b")
            .unwrap();
        assert_eq!(
            analyze_rows(&r),
            vec![
                row("Error", "The column 'nope' does not exist."),
                row(
                    "Error",
                    "The column 'a' is covered by a single-part unique index."
                ),
                row(
                    "Error",
                    "The column 'u' is covered by a single-part unique index."
                ),
                row("status", "Histogram statistics created for column 'w'."),
                row("status", "Histogram statistics created for column 'b'."),
            ]
        );
        for n in ["0", "1025", "99999999999"] {
            let r = db
                .execute(&format!(
                    "ANALYZE TABLE t UPDATE HISTOGRAM ON b WITH {n} BUCKETS"
                ))
                .unwrap();
            assert_eq!(
                analyze_rows(&r),
                vec![row(
                    "Error",
                    "The number of buckets must be between 1 and 1024."
                )],
                "{n}"
            );
        }
        db.execute("ANALYZE TABLE t UPDATE HISTOGRAM ON b WITH 1024 BUCKETS")
            .unwrap();
        db.execute("ANALYZE TABLE t UPDATE HISTOGRAM ON b WITH 1 BUCKETS")
            .unwrap();

        // Survives a plain ANALYZE and a reopen.
        let before = table_stats(&db).unwrap().histograms;
        assert_eq!(before.len(), 3);
        db.execute("ANALYZE TABLE t").unwrap();
        assert_eq!(table_stats(&db).unwrap().histograms, before);
        db.close().unwrap();
        let mut db = Database::open(&p).unwrap();
        assert_eq!(table_stats(&db).unwrap().histograms, before);

        // Dropped.
        let r = db
            .execute("ANALYZE TABLE t DROP HISTOGRAM ON c, nope")
            .unwrap();
        assert_eq!(
            analyze_rows(&r),
            vec![
                row("status", "Histogram statistics removed for column 'c'."),
                row("Error", "The column 'nope' does not exist."),
            ]
        );
        let names: Vec<_> = table_stats(&db)
            .unwrap()
            .histograms
            .into_iter()
            .map(|(n, _)| n)
            .collect();
        assert_eq!(names, ["b", "w"]);
        db.close().unwrap();
    }

    #[test]
    fn stats_survive_reopen() {
        let (_g, p) = tmp();
        let mut db = Database::open(&p).unwrap();
        fill(&mut db, 100);
        assert_eq!(table_stats(&db), None);
        db.execute("ANALYZE TABLE T").unwrap();
        let before = table_stats(&db).unwrap();
        assert_eq!(before, stats(&db));
        db.close().unwrap();
        let mut db = Database::open(&p).unwrap();
        assert_eq!(table_stats(&db), Some(before));
        assert_eq!(
            db.execute("SHOW TABLES").unwrap(),
            vec![QueryResult::Rows {
                columns: vec![format!("Tables_in_{}", db.name())],
                rows: vec![vec![text("t")]],
            }]
        );
        db.close().unwrap();
    }

    #[test]
    fn drop_table_forgets_stats() {
        let (_g, p) = tmp();
        let mut db = Database::open(&p).unwrap();
        fill(&mut db, 50);
        db.execute("ANALYZE TABLE t").unwrap();
        let analyzed = table_stats(&db).unwrap();
        {
            let mut s = db.session();
            // A DROP rolled back with its transaction keeps them.
            run(&mut s, "BEGIN");
            s.run_test_statement(|x| x.drop_tables(&["t".to_string()], false))
                .unwrap();
            run(&mut s, "ROLLBACK");
            // So does a DROP whose statement fails and is rolled back,
            // though its transaction commits.
            run(&mut s, "BEGIN");
            let e = s
                .run_test_statement(|x| {
                    x.drop_tables(&["t".to_string()], false)?;
                    Err(Error::sql(1105, "Unknown error: test failure"))
                })
                .unwrap_err();
            assert_eq!(e.code(), 1105);
            run(&mut s, "COMMIT");
            assert_eq!(
                query(&mut s, "SELECT COUNT(*) FROM t"),
                vec![vec![Value::Int(50)]]
            );
        }
        assert_eq!(table_stats(&db), Some(analyzed));
        db.execute("DROP TABLE t").unwrap();
        assert_eq!(table_stats(&db), None);
        db.execute("CREATE TABLE t (a INT PRIMARY KEY, b INT, c INT, INDEX ib (b, c))")
            .unwrap();
        assert_eq!(table_stats(&db), None);
        db.close().unwrap();
        let db = Database::open(&p).unwrap();
        assert_eq!(table_stats(&db), None);
        db.close().unwrap();
    }

    #[test]
    fn analyze_in_transaction_commits() {
        let (_g, p) = tmp();
        let mut db = Database::open(&p).unwrap();
        fill(&mut db, 10);
        db.set_lock_wait_timeout(Duration::from_secs(2));
        let mut a = db.session();
        let mut b = db.session();
        run(&mut a, "BEGIN");
        run(&mut a, "INSERT INTO t VALUES (1000, 1, 1)");
        run(&mut a, "ANALYZE TABLE t");
        assert!(!a.in_transaction());
        assert_eq!(
            query(&mut b, "SELECT COUNT(*) FROM t WHERE a = 1000"),
            vec![vec![Value::Int(1)]]
        );
        // With autocommit off it leaves no transaction open either.
        run(&mut a, "SET autocommit = 0");
        run(&mut a, "ANALYZE TABLE t");
        assert!(!a.in_transaction());
        // It takes the schema lock shared: another session's open
        // transaction (holding it shared) does not block it.
        run(&mut b, "BEGIN");
        query(&mut b, "SELECT COUNT(*) FROM t");
        run(&mut a, "ANALYZE TABLE t");
        run(&mut b, "COMMIT");
        drop((a, b));
        assert_eq!(table_stats(&db).unwrap().rows, 11);
        db.close().unwrap();
    }

    #[test]
    fn v4_database_gets_stats_tree() {
        let (_g, p) = tmp();
        let mut db = Database::open(&p).unwrap();
        fill(&mut db, 30);
        // A database made before statistics: no statistics record.
        db.shared.catalog().remove(None, STATS_KEY).unwrap();
        assert_eq!(db.shared.catalog().get_reserved(STATS_KEY).unwrap(), None);
        db.close().unwrap();
        let mut db = Database::open(&p).unwrap();
        assert!(
            db.shared
                .catalog()
                .get_reserved(STATS_KEY)
                .unwrap()
                .is_some()
        );
        db.execute("ANALYZE TABLE t").unwrap();
        assert_eq!(table_stats(&db).unwrap().rows, 30);
        db.close().unwrap();
        let db = Database::open(&p).unwrap();
        assert_eq!(table_stats(&db).unwrap().rows, 30);
        db.close().unwrap();
    }

    #[test]
    fn nul_in_identifier_is_1064() {
        let (_g, p) = tmp();
        let mut db = Database::open(&p).unwrap();
        let e = db.execute("CREATE TABLE `a\0b` (x INT)").unwrap_err();
        assert_eq!(e.code(), 1064, "{e}");
        let e = db.execute("ANALYZE TABLE `\0stats`").unwrap_err();
        assert_eq!(e.code(), 1064, "{e}");
        db.close().unwrap();
    }
}
