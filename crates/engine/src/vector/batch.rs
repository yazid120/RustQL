//! Column batches and the batch-to-row adapter.

use rustql_sql::DataType;

use crate::error::Result;
use crate::query::exec::{Operator, Row};
use crate::value::Value;

/// The values of one column. TINYINT/BOOLEAN/INT/BIGINT are `Int`,
/// VARCHAR/TEXT are `Text`. `Values` holds results whose type depends on the
/// data; kernels that do not know it fall back per row. NULL slots in the
/// typed variants hold a default and are marked in `Column::nulls`.
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum ColumnData {
    Int(Vec<i64>),
    Double(Vec<f64>),
    Text(Vec<String>),
    Date(Vec<i32>),
    DateTime(Vec<i64>),
    Values(Vec<Value>),
}

/// One column of a batch. `nulls` is `None` when no row is NULL.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Column {
    pub data: ColumnData,
    pub nulls: Option<Vec<bool>>,
}

impl Column {
    pub fn len(&self) -> usize {
        match &self.data {
            ColumnData::Int(v) => v.len(),
            ColumnData::Double(v) => v.len(),
            ColumnData::Text(v) => v.len(),
            ColumnData::Date(v) => v.len(),
            ColumnData::DateTime(v) => v.len(),
            ColumnData::Values(v) => v.len(),
        }
    }

    pub fn is_null(&self, i: usize) -> bool {
        if self.nulls.as_ref().is_some_and(|n| n[i]) {
            return true;
        }
        matches!(&self.data, ColumnData::Values(v) if v[i] == Value::Null)
    }

    pub fn get(&self, i: usize) -> Value {
        if self.is_null(i) {
            return Value::Null;
        }
        match &self.data {
            ColumnData::Int(v) => Value::Int(v[i]),
            ColumnData::Double(v) => Value::Double(v[i]),
            ColumnData::Text(v) => Value::Text(v[i].clone()),
            ColumnData::Date(v) => Value::Date(v[i]),
            ColumnData::DateTime(v) => Value::DateTime(v[i]),
            ColumnData::Values(v) => v[i].clone(),
        }
    }

    /// A typed column when every non-NULL value has the same variant,
    /// `Values` otherwise. All NULL (or empty) gives `Int` with every row NULL.
    #[allow(dead_code)] // Compiled expressions (Task 5) build their results with it.
    pub fn from_values(values: Vec<Value>) -> Column {
        let first = values.iter().find(|v| **v != Value::Null);
        let same = |a: &Value, b: &Value| std::mem::discriminant(a) == std::mem::discriminant(b);
        let uniform = match first {
            Some(f) => values.iter().all(|v| *v == Value::Null || same(v, f)),
            None => true,
        };
        if !uniform {
            return Column {
                data: ColumnData::Values(values),
                nulls: None,
            };
        }
        let mut b = match first {
            Some(Value::Int(_)) | None => ColumnBuilder::new(ColumnData::Int(Vec::new())),
            Some(Value::Double(_)) => ColumnBuilder::new(ColumnData::Double(Vec::new())),
            Some(Value::Text(_)) => ColumnBuilder::new(ColumnData::Text(Vec::new())),
            Some(Value::Date(_)) => ColumnBuilder::new(ColumnData::Date(Vec::new())),
            Some(Value::DateTime(_)) => ColumnBuilder::new(ColumnData::DateTime(Vec::new())),
            Some(Value::Null) => unreachable!("first is a non-NULL value"),
        };
        for v in &values {
            b.push_value(v);
        }
        b.finish()
    }

    /// The rows at `idx`, in that order.
    #[allow(dead_code)] // Through `Batch::compact` (batch Filter/Project, Task 6).
    fn gather(&self, idx: &[usize]) -> Column {
        fn pick<T: Clone>(v: &[T], idx: &[usize]) -> Vec<T> {
            idx.iter().map(|&i| v[i].clone()).collect()
        }
        let data = match &self.data {
            ColumnData::Int(v) => ColumnData::Int(pick(v, idx)),
            ColumnData::Double(v) => ColumnData::Double(pick(v, idx)),
            ColumnData::Text(v) => ColumnData::Text(pick(v, idx)),
            ColumnData::Date(v) => ColumnData::Date(pick(v, idx)),
            ColumnData::DateTime(v) => ColumnData::DateTime(pick(v, idx)),
            ColumnData::Values(v) => ColumnData::Values(pick(v, idx)),
        };
        let nulls = self.nulls.as_ref().map(|n| pick(n, idx));
        Column { data, nulls }
    }
}

/// Appends values to a column, one at a time.
pub(crate) struct ColumnBuilder {
    data: ColumnData,
    nulls: Vec<bool>,
    any_null: bool,
}

impl ColumnBuilder {
    fn new(data: ColumnData) -> ColumnBuilder {
        ColumnBuilder {
            data,
            nulls: Vec::new(),
            any_null: false,
        }
    }

    pub fn for_type(ty: &DataType, capacity: usize) -> ColumnBuilder {
        let data = match ty {
            DataType::TinyInt | DataType::Boolean | DataType::Int | DataType::BigInt => {
                ColumnData::Int(Vec::with_capacity(capacity))
            }
            DataType::Double => ColumnData::Double(Vec::with_capacity(capacity)),
            DataType::Varchar(_) | DataType::Text => ColumnData::Text(Vec::with_capacity(capacity)),
            DataType::Date => ColumnData::Date(Vec::with_capacity(capacity)),
            DataType::DateTime => ColumnData::DateTime(Vec::with_capacity(capacity)),
        };
        let mut b = ColumnBuilder::new(data);
        b.nulls.reserve(capacity);
        b
    }

    pub fn push_null(&mut self) {
        match &mut self.data {
            ColumnData::Int(v) => v.push(0),
            ColumnData::Double(v) => v.push(0.0),
            ColumnData::Text(v) => v.push(String::new()),
            ColumnData::Date(v) => v.push(0),
            ColumnData::DateTime(v) => v.push(0),
            ColumnData::Values(v) => v.push(Value::Null),
        }
        self.nulls.push(true);
        self.any_null = true;
    }

    pub fn push_int(&mut self, x: i64) {
        match &mut self.data {
            ColumnData::Int(v) => {
                v.push(x);
                self.nulls.push(false);
            }
            _ => self.push_value(&Value::Int(x)),
        }
    }

    pub fn push_double(&mut self, x: f64) {
        match &mut self.data {
            ColumnData::Double(v) => {
                v.push(x);
                self.nulls.push(false);
            }
            _ => self.push_value(&Value::Double(x)),
        }
    }

    pub fn push_text(&mut self, x: String) {
        match &mut self.data {
            ColumnData::Text(v) => {
                v.push(x);
                self.nulls.push(false);
            }
            _ => self.push_value(&Value::Text(x)),
        }
    }

    pub fn push_date(&mut self, x: i32) {
        match &mut self.data {
            ColumnData::Date(v) => {
                v.push(x);
                self.nulls.push(false);
            }
            _ => self.push_value(&Value::Date(x)),
        }
    }

    pub fn push_datetime(&mut self, x: i64) {
        match &mut self.data {
            ColumnData::DateTime(v) => {
                v.push(x);
                self.nulls.push(false);
            }
            _ => self.push_value(&Value::DateTime(x)),
        }
    }

    /// Append `v`. A variant the builder does not hold converts it to `Values`.
    pub fn push_value(&mut self, v: &Value) {
        match (&mut self.data, v) {
            (_, Value::Null) => self.push_null(),
            (ColumnData::Int(c), Value::Int(x)) => {
                c.push(*x);
                self.nulls.push(false);
            }
            (ColumnData::Double(c), Value::Double(x)) => {
                c.push(*x);
                self.nulls.push(false);
            }
            (ColumnData::Text(c), Value::Text(x)) => {
                c.push(x.clone());
                self.nulls.push(false);
            }
            (ColumnData::Date(c), Value::Date(x)) => {
                c.push(*x);
                self.nulls.push(false);
            }
            (ColumnData::DateTime(c), Value::DateTime(x)) => {
                c.push(*x);
                self.nulls.push(false);
            }
            (ColumnData::Values(c), _) => {
                c.push(v.clone());
                self.nulls.push(false);
            }
            _ => {
                self.convert_to_values();
                self.push_value(v);
            }
        }
    }

    /// Switch to the `Values` representation, keeping what was pushed.
    fn convert_to_values(&mut self) {
        let data = std::mem::replace(&mut self.data, ColumnData::Values(Vec::new()));
        let nulls = if self.any_null {
            Some(std::mem::take(&mut self.nulls))
        } else {
            None
        };
        let col = Column { data, nulls };
        let values: Vec<Value> = (0..col.len()).map(|i| col.get(i)).collect();
        self.nulls = vec![false; values.len()];
        self.any_null = false;
        for (i, v) in values.iter().enumerate() {
            if *v == Value::Null {
                self.nulls[i] = true;
                self.any_null = true;
            }
        }
        self.data = ColumnData::Values(values);
    }

    pub fn finish(self) -> Column {
        Column {
            data: self.data,
            nulls: if self.any_null {
                Some(self.nulls)
            } else {
                None
            },
        }
    }
}

/// A set of equally long columns with an optional selection vector. `sel`
/// lists the active positions in ascending order; `None` means all `len`.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Batch {
    pub columns: Vec<Column>,
    pub len: usize,
    pub sel: Option<Vec<u32>>,
}

impl Batch {
    pub fn active(&self) -> usize {
        self.sel.as_ref().map_or(self.len, Vec::len)
    }

    /// The active positions, ascending.
    #[allow(dead_code)] // Compiled expressions (Task 5) evaluate per active row.
    pub fn rows_iter(&self) -> impl Iterator<Item = usize> + '_ {
        let sel = self.sel.as_deref();
        (0..self.active()).map(move |k| sel.map_or(k, |s| s[k] as usize))
    }

    /// All columns at position `i`.
    pub fn row(&self, i: usize) -> Row {
        self.columns.iter().map(|c| c.get(i)).collect()
    }

    /// Drop the inactive rows; the result has no selection vector.
    #[allow(dead_code)] // Batch Filter/Project (Task 6).
    pub fn compact(self) -> Batch {
        let Some(sel) = &self.sel else {
            return self;
        };
        let idx: Vec<usize> = sel.iter().map(|&i| i as usize).collect();
        Batch {
            columns: self.columns.iter().map(|c| c.gather(&idx)).collect(),
            len: idx.len(),
            sel: None,
        }
    }

    #[allow(dead_code)] // Compiled-expression tests (Task 5).
    pub fn from_rows(rows: &[Row], width: usize) -> Batch {
        let columns = (0..width)
            .map(|c| Column::from_values(rows.iter().map(|r| r[c].clone()).collect()))
            .collect();
        Batch {
            columns,
            len: rows.len(),
            sel: None,
        }
    }
}

/// A source of batches.
pub(crate) trait BatchOperator {
    /// The next batch, or `None` once the input is exhausted.
    fn next_batch(&mut self) -> Result<Option<Batch>>;
}

pub(crate) type BOp<'a> = Box<dyn BatchOperator + 'a>;

/// Presents a batch operator as a row operator. It pulls the next batch only
/// once the current one is exhausted.
pub(crate) struct BatchesToRows<'a> {
    input: BOp<'a>,
    current: Option<Batch>,
    pos: usize,
}

impl<'a> BatchesToRows<'a> {
    pub fn new(input: BOp<'a>) -> BatchesToRows<'a> {
        BatchesToRows {
            input,
            current: None,
            pos: 0,
        }
    }
}

impl Operator for BatchesToRows<'_> {
    fn next(&mut self) -> Result<Option<Row>> {
        loop {
            if let Some(b) = &self.current
                && self.pos < b.active()
            {
                let i = b.sel.as_ref().map_or(self.pos, |s| s[self.pos] as usize);
                self.pos += 1;
                return Ok(Some(b.row(i)));
            }
            match self.input.next_batch()? {
                Some(b) => {
                    self.current = Some(b);
                    self.pos = 0;
                }
                None => {
                    self.current = None;
                    return Ok(None);
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::cell::Cell;
    use std::rc::Rc;

    use super::*;

    #[test]
    fn builder_round_trips_each_type() {
        let cases: Vec<(DataType, Value)> = vec![
            (DataType::TinyInt, Value::Int(7)),
            (DataType::Boolean, Value::Int(1)),
            (DataType::Int, Value::Int(-5)),
            (DataType::BigInt, Value::Int(1 << 40)),
            (DataType::Double, Value::Double(2.5)),
            (DataType::Varchar(10), Value::Text("hi".into())),
            (DataType::Text, Value::Text("long".into())),
            (DataType::Date, Value::Date(19000)),
            (DataType::DateTime, Value::DateTime(1_600_000_000)),
        ];
        for (ty, v) in cases {
            let mut b = ColumnBuilder::for_type(&ty, 4);
            b.push_null();
            b.push_value(&v);
            b.push_null();
            match &v {
                Value::Int(x) => b.push_int(*x),
                Value::Double(x) => b.push_double(*x),
                Value::Text(x) => b.push_text(x.clone()),
                Value::Date(x) => b.push_date(*x),
                Value::DateTime(x) => b.push_datetime(*x),
                Value::Null => unreachable!(),
            }
            let c = b.finish();
            assert_eq!(c.len(), 4, "{ty:?}");
            assert!(!matches!(c.data, ColumnData::Values(_)), "{ty:?}");
            assert_eq!(c.get(0), Value::Null);
            assert!(c.is_null(0) && c.is_null(2) && !c.is_null(1));
            assert_eq!(c.get(1), v);
            assert_eq!(c.get(2), Value::Null);
            assert_eq!(c.get(3), v);
        }
    }

    #[test]
    fn mixed_values_fall_back() {
        let c = Column::from_values(vec![Value::Int(1), Value::Text("a".into()), Value::Null]);
        assert!(matches!(c.data, ColumnData::Values(_)));
        assert_eq!(c.get(0), Value::Int(1));
        assert_eq!(c.get(1), Value::Text("a".into()));
        assert!(c.is_null(2));

        let all_null = Column::from_values(vec![Value::Null, Value::Null]);
        assert!(matches!(all_null.data, ColumnData::Int(_)));
        assert!(all_null.is_null(0) && all_null.is_null(1));

        // A builder switching to Values keeps earlier rows and NULLs.
        let mut b = ColumnBuilder::for_type(&DataType::Int, 2);
        b.push_null();
        b.push_int(3);
        b.push_text("x".into());
        let c = b.finish();
        assert!(matches!(c.data, ColumnData::Values(_)));
        assert_eq!(
            (c.get(0), c.get(1), c.get(2)),
            (Value::Null, Value::Int(3), Value::Text("x".into()))
        );
    }

    fn five_rows() -> Batch {
        let rows: Vec<Row> = (0..5)
            .map(|i| vec![Value::Int(i), Value::Text(format!("r{i}"))])
            .collect();
        Batch::from_rows(&rows, 2)
    }

    #[test]
    fn selection_and_compact() {
        let mut b = five_rows();
        b.sel = Some(vec![1, 3]);
        assert_eq!(b.active(), 2);
        assert_eq!(b.rows_iter().collect::<Vec<_>>(), vec![1, 3]);
        let c = b.compact();
        assert_eq!(c.len, 2);
        assert!(c.sel.is_none());
        assert_eq!(c.row(0), vec![Value::Int(1), Value::Text("r1".into())]);
        assert_eq!(c.row(1), vec![Value::Int(3), Value::Text("r3".into())]);
    }

    struct Stub {
        batches: Vec<Batch>,
        pulls: Rc<Cell<usize>>,
    }

    impl BatchOperator for Stub {
        fn next_batch(&mut self) -> Result<Option<Batch>> {
            self.pulls.set(self.pulls.get() + 1);
            Ok(if self.batches.is_empty() {
                None
            } else {
                Some(self.batches.remove(0))
            })
        }
    }

    #[test]
    fn batches_to_rows_honours_sel_and_stops_pulling() {
        let mut a = five_rows();
        a.sel = Some(vec![1, 3]);
        let mut b = five_rows();
        b.sel = Some(vec![4]);
        let pulls = Rc::new(Cell::new(0));
        let stub = Stub {
            batches: vec![a, b],
            pulls: pulls.clone(),
        };
        let mut op = BatchesToRows::new(Box::new(stub));
        let first = op.next().unwrap().unwrap();
        assert_eq!(first[0], Value::Int(1));
        assert_eq!(pulls.get(), 1);
        let mut ids = vec![first[0].clone()];
        while let Some(r) = op.next().unwrap() {
            ids.push(r[0].clone());
        }
        assert_eq!(ids, vec![Value::Int(1), Value::Int(3), Value::Int(4)]);
        assert_eq!(pulls.get(), 3);
        assert!(op.next().unwrap().is_none());
    }
}
