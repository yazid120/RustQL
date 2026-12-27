//! Batch scans: table and index reads that decode straight into columns.

use rustql_sql::DataType;
use rustql_storage::RowIter;

use crate::encoding::decode_row_into;
use crate::error::Result;
use crate::query::exec::{Entries, IndexReader};
use crate::vector::batch::{Batch, BatchOperator, ColumnBuilder};

fn builders(types: &[DataType], capacity: usize) -> Vec<ColumnBuilder> {
    types
        .iter()
        .map(|ty| ColumnBuilder::for_type(ty, capacity))
        .collect()
}

fn finish(builders: Vec<ColumnBuilder>, len: usize) -> Batch {
    Batch {
        columns: builders.into_iter().map(ColumnBuilder::finish).collect(),
        len,
        sel: None,
    }
}

/// Every row of a table in key order, `batch_size` rows at a time.
pub(crate) struct BatchTableScan {
    iter: RowIter,
    types: Vec<DataType>,
    batch_size: usize,
}

impl BatchTableScan {
    pub fn new(iter: RowIter, types: Vec<DataType>, batch_size: usize) -> BatchTableScan {
        BatchTableScan {
            iter,
            types,
            batch_size: batch_size.max(1),
        }
    }
}

impl BatchOperator for BatchTableScan {
    fn next_batch(&mut self) -> Result<Option<Batch>> {
        let mut cols = builders(&self.types, self.batch_size);
        let types = &self.types;
        let n = self.iter.next_batch(self.batch_size, |_, row| {
            decode_row_into(row, types, &mut cols)
        })?;
        Ok((n > 0).then(|| finish(cols, n)))
    }
}

/// The rows of a key range in key order, `batch_size` rows at a time.
pub(crate) struct BatchIndexScan {
    reader: IndexReader,
    iter: Entries,
    batch_size: usize,
}

impl BatchIndexScan {
    pub fn new(reader: IndexReader, iter: Entries, batch_size: usize) -> BatchIndexScan {
        BatchIndexScan {
            reader,
            iter,
            batch_size: batch_size.max(1),
        }
    }
}

impl BatchOperator for BatchIndexScan {
    fn next_batch(&mut self) -> Result<Option<Batch>> {
        let mut cols = builders(&self.reader.types, self.batch_size);
        let mut n = 0;
        while n < self.batch_size {
            let Some(entry) = self.iter.next() else { break };
            if self.reader.secondary.is_none() {
                // Over the table tree an entry's value is the row itself.
                let (_, value) = entry?;
                decode_row_into(&value, &self.reader.types, &mut cols)?;
                n += 1;
            } else if let Some(row) = self.reader.row(entry)? {
                for (col, v) in cols.iter_mut().zip(&row) {
                    col.push_value(v);
                }
                n += 1;
            }
        }
        Ok((n > 0).then(|| finish(cols, n)))
    }
}

#[cfg(test)]
mod tests {
    use std::ops::Bound;

    use rustql_storage::ReadMode;

    use super::*;
    use crate::database::Database;
    use crate::query::exec::{Operator, Row, TableScan};
    use crate::query::plan::IndexChoice;

    fn rows_of(mut op: impl Operator) -> Vec<Row> {
        let mut out = Vec::new();
        while let Some(r) = op.next().unwrap() {
            out.push(r);
        }
        out
    }

    fn drain(op: &mut dyn BatchOperator, max: usize) -> Vec<Row> {
        let mut out = Vec::new();
        while let Some(b) = op.next_batch().unwrap() {
            assert!((1..=max).contains(&b.len), "batch of {}", b.len);
            out.extend(b.rows_iter().map(|i| b.row(i)));
        }
        out
    }

    #[test]
    fn table_scan_batches_equal_rows() {
        let (_g, p) = crate::test_util::tmp();
        let mut db = Database::open(&p).unwrap();
        db.execute(
            "CREATE TABLE t (id INT PRIMARY KEY, s VARCHAR(10), d DOUBLE, dt DATE); \
             INSERT INTO t VALUES (1, 'a', 1.5, '2024-01-01'), (2, NULL, 2.5, '2024-01-02'), \
             (3, 'c', NULL, '2024-01-03'), (4, 'd', 4.5, NULL), (5, NULL, NULL, NULL), \
             (6, 'f', 6.5, '2024-02-01'), (7, 'g', 7.5, '2024-02-02'), (8, '', 8.5, '2024-02-03'), \
             (9, 'i', 9.5, '2024-03-01'), (10, 'j', 10.5, '2024-03-02')",
        )
        .unwrap();
        let def = db.shared.lookup("t").unwrap();
        let types: Vec<DataType> = def.columns.iter().map(|c| c.ty.clone()).collect();
        let open = || {
            db.shared
                .tree(&def)
                .unwrap()
                .rows(Bound::Unbounded, Bound::Unbounded, ReadMode::Latest)
                .unwrap()
        };
        let want = rows_of(TableScan {
            iter: open(),
            types: types.clone(),
        });
        assert_eq!(want.len(), 10);
        for size in [1, 3, 1024] {
            let mut scan = BatchTableScan::new(open(), types.clone(), size);
            assert_eq!(drain(&mut scan, size), want, "batch size {size}");
        }
    }

    #[test]
    fn index_scan_secondary_skips_stale() {
        let (_g, p) = crate::test_util::tmp();
        let mut db = Database::open(&p).unwrap();
        db.execute(
            "CREATE TABLE t2 (id INT PRIMARY KEY, k INT, INDEX ik (k)); \
             INSERT INTO t2 VALUES (1, 10), (2, 20), (3, 30), (4, 40); \
             UPDATE t2 SET k = k + 100 WHERE id = 1",
        )
        .unwrap();
        let def = db.shared.lookup("t2").unwrap();
        let range = crate::index::KeyRange {
            lower: Bound::Unbounded,
            upper: Bound::Unbounded,
        };
        let reader = IndexReader::open(
            &db.shared,
            &def,
            IndexChoice::Secondary(0),
            &ReadMode::Latest,
        )
        .unwrap();
        let iter = reader.range(&range).unwrap();
        let mut scan = BatchIndexScan::new(reader, iter, 2);
        let mut got = drain(&mut scan, 2);
        got.sort_by_key(|r| format!("{:?}", r[0]));
        use crate::value::Value::Int;
        assert_eq!(
            got,
            vec![
                vec![Int(1), Int(110)],
                vec![Int(2), Int(20)],
                vec![Int(3), Int(30)],
                vec![Int(4), Int(40)],
            ]
        );
    }
}
