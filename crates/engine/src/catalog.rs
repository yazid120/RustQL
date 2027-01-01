//! The persistent catalog: table definitions stored in one B+tree.

use std::sync::Arc;

use rustql_sql::DataType;
use rustql_storage::{BTree, BufferPool, PageId, Txn};

use crate::encoding::{RowShape, decode_row, encode_row};
use crate::error::{Error, Result};
use crate::value::Value;

const FORMAT_VERSION: u8 = 3;

/// The reserved catalog key under which the statistics tree's meta page
/// id is stored (u64 LE). Table names cannot contain NUL, so no table can
/// have it; every reserved key starts with NUL (see `is_reserved`).
pub(crate) const STATS_KEY: &str = "\0stats";

/// Whether a catalog key is reserved (not a table's).
fn is_reserved(key: &[u8]) -> bool {
    key.first() == Some(&0)
}

const FLAG_NULLABLE: u8 = 1;
const FLAG_AUTO_INC: u8 = 2;
const FLAG_DEFAULT: u8 = 4;

#[derive(Debug, Clone, PartialEq)]
pub struct Column {
    pub name: String,
    pub ty: DataType,
    pub nullable: bool,
    pub default: Option<Value>,
    pub auto_increment: bool,
    /// `Some(v)` for a column added instantly: a stored row that ends
    /// before it reads `v`. `None` for a regular column. The instant
    /// columns are always a suffix of the table's `columns`.
    pub instant: Option<Value>,
}

/// A secondary (or UNIQUE) index: its own B+tree keyed by the indexed values
/// followed by the row's clustered key.
#[derive(Debug, Clone, PartialEq)]
pub struct IndexDef {
    pub name: String,
    pub unique: bool,
    /// Indexes into the table's `columns`, in key order.
    pub columns: Vec<usize>,
    pub tree_meta: PageId,
}

#[derive(Debug, Clone, PartialEq)]
pub struct TableDef {
    /// Lowercased.
    pub name: String,
    pub columns: Vec<Column>,
    /// Indexes into `columns`, in key order. Empty means a hidden row id.
    pub primary_key: Vec<usize>,
    pub tree_meta: PageId,
    pub next_auto_inc: u64,
    pub next_row_id: u64,
    /// In creation order.
    pub indexes: Vec<IndexDef>,
    /// Lowercased name of the other database this definition was read
    /// from, when a statement reads a table of a database other than its
    /// session's own; `None` for a table of the session's own database.
    /// Never stored: name resolution sets it, so that plans and estimates
    /// reach the table through its own database.
    pub other_db: Option<String>,
}

fn corrupt(msg: &str) -> Error {
    Error::Storage(rustql_storage::Error::Corrupt(format!(
        "catalog entry: {msg}"
    )))
}

fn put_str(out: &mut Vec<u8>, s: &str) {
    out.extend_from_slice(&(s.len() as u32).to_le_bytes());
    out.extend_from_slice(s.as_bytes());
}

/// `v` as a length-prefixed one-value row.
fn put_value(out: &mut Vec<u8>, v: &Value) {
    let row = encode_row(std::slice::from_ref(v));
    out.extend_from_slice(&(row.len() as u32).to_le_bytes());
    out.extend_from_slice(&row);
}

fn put_type(out: &mut Vec<u8>, ty: &DataType) {
    match ty {
        DataType::TinyInt => out.push(0),
        DataType::Boolean => out.push(1),
        DataType::Int => out.push(2),
        DataType::BigInt => out.push(3),
        DataType::Double => out.push(4),
        DataType::Varchar(n) => {
            out.push(5);
            out.extend_from_slice(&n.to_le_bytes());
        }
        DataType::Text => out.push(6),
        DataType::Date => out.push(7),
        DataType::DateTime => out.push(8),
    }
}

struct Reader<'a> {
    bytes: &'a [u8],
}

impl<'a> Reader<'a> {
    fn take(&mut self, n: usize) -> Result<&'a [u8]> {
        if self.bytes.len() < n {
            return Err(corrupt("truncated"));
        }
        let (head, tail) = self.bytes.split_at(n);
        self.bytes = tail;
        Ok(head)
    }

    fn array<const N: usize>(&mut self) -> Result<[u8; N]> {
        <[u8; N]>::try_from(self.take(N)?).map_err(|_| corrupt("truncated"))
    }

    fn u8(&mut self) -> Result<u8> {
        Ok(u8::from_le_bytes(self.array::<1>()?))
    }

    fn u16(&mut self) -> Result<u16> {
        Ok(u16::from_le_bytes(self.array::<2>()?))
    }

    fn u32(&mut self) -> Result<u32> {
        Ok(u32::from_le_bytes(self.array::<4>()?))
    }

    fn u64(&mut self) -> Result<u64> {
        Ok(u64::from_le_bytes(self.array::<8>()?))
    }

    fn bytes(&mut self) -> Result<&'a [u8]> {
        let n = self.u32()? as usize;
        self.take(n)
    }

    fn string(&mut self) -> Result<String> {
        String::from_utf8(self.bytes()?.to_vec()).map_err(|_| corrupt("invalid UTF-8"))
    }

    /// A value stored as a length-prefixed one-value row of type `ty`.
    fn value(&mut self, ty: &DataType, what: &str) -> Result<Value> {
        let row = self.bytes()?;
        let mut vals = decode_row(row, &RowShape::plain(vec![ty.clone()]))?;
        match (vals.pop(), vals.is_empty()) {
            (Some(v), true) => Ok(v),
            _ => Err(corrupt(what)),
        }
    }

    fn data_type(&mut self) -> Result<DataType> {
        Ok(match self.u8()? {
            0 => DataType::TinyInt,
            1 => DataType::Boolean,
            2 => DataType::Int,
            3 => DataType::BigInt,
            4 => DataType::Double,
            5 => DataType::Varchar(self.u32()?),
            6 => DataType::Text,
            7 => DataType::Date,
            8 => DataType::DateTime,
            _ => return Err(corrupt("unknown column type")),
        })
    }
}

impl TableDef {
    /// Layout: version byte, name, u16 column count, per column (name, type,
    /// flags, optional default as a length-prefixed one-value row, then
    /// (version 3) a presence byte and, when it is 1, the instant default
    /// in the same form), u16 key count and u16 indexes, then tree meta
    /// page, next auto-increment value and next row id (u64 LE), then
    /// (version 2) u16 index count and per index: name, unique (u8), u16
    /// column count, u16 positions, tree meta (u64 LE). Strings are u32
    /// length-prefixed.
    ///
    /// Written as version 3 only when a column is instant; otherwise as
    /// version 2, byte for byte what the writer before instant columns
    /// wrote, so a definition is no bigger than it was then.
    pub fn encode(&self) -> Vec<u8> {
        debug_assert!(
            self.instant_is_suffix(),
            "instant columns of {} are not a suffix",
            self.name
        );
        self.encode_unchecked()
    }

    /// `encode` without the instant-suffix check (tests write bad entries
    /// with it).
    fn encode_unchecked(&self) -> Vec<u8> {
        let has_instant = self.columns.iter().any(|c| c.instant.is_some());
        let mut out = vec![if has_instant { FORMAT_VERSION } else { 2 }];
        put_str(&mut out, &self.name);
        out.extend_from_slice(&(self.columns.len() as u16).to_le_bytes());
        for c in &self.columns {
            put_str(&mut out, &c.name);
            put_type(&mut out, &c.ty);
            let mut flags = 0;
            if c.nullable {
                flags |= FLAG_NULLABLE;
            }
            if c.auto_increment {
                flags |= FLAG_AUTO_INC;
            }
            if c.default.is_some() {
                flags |= FLAG_DEFAULT;
            }
            out.push(flags);
            if let Some(d) = &c.default {
                put_value(&mut out, d);
            }
            match &c.instant {
                Some(v) => {
                    out.push(1);
                    put_value(&mut out, v);
                }
                None if has_instant => out.push(0),
                None => {}
            }
        }
        out.extend_from_slice(&(self.primary_key.len() as u16).to_le_bytes());
        for &i in &self.primary_key {
            out.extend_from_slice(&(i as u16).to_le_bytes());
        }
        out.extend_from_slice(&self.tree_meta.0.to_le_bytes());
        out.extend_from_slice(&self.next_auto_inc.to_le_bytes());
        out.extend_from_slice(&self.next_row_id.to_le_bytes());
        out.extend_from_slice(&(self.indexes.len() as u16).to_le_bytes());
        for idx in &self.indexes {
            put_str(&mut out, &idx.name);
            out.push(u8::from(idx.unique));
            out.extend_from_slice(&(idx.columns.len() as u16).to_le_bytes());
            for &c in &idx.columns {
                out.extend_from_slice(&(c as u16).to_le_bytes());
            }
            out.extend_from_slice(&idx.tree_meta.0.to_le_bytes());
        }
        out
    }

    /// Test helper: the version 2 writer, as it was before instant
    /// defaults (no per-column presence byte); ignores `instant`.
    #[cfg(test)]
    pub(crate) fn encode_v2(&self) -> Vec<u8> {
        let mut out = vec![2];
        put_str(&mut out, &self.name);
        out.extend_from_slice(&(self.columns.len() as u16).to_le_bytes());
        for c in &self.columns {
            put_str(&mut out, &c.name);
            put_type(&mut out, &c.ty);
            let mut flags = 0;
            if c.nullable {
                flags |= FLAG_NULLABLE;
            }
            if c.auto_increment {
                flags |= FLAG_AUTO_INC;
            }
            if c.default.is_some() {
                flags |= FLAG_DEFAULT;
            }
            out.push(flags);
            if let Some(d) = &c.default {
                put_value(&mut out, d);
            }
        }
        out.extend_from_slice(&(self.primary_key.len() as u16).to_le_bytes());
        for &i in &self.primary_key {
            out.extend_from_slice(&(i as u16).to_le_bytes());
        }
        out.extend_from_slice(&self.tree_meta.0.to_le_bytes());
        out.extend_from_slice(&self.next_auto_inc.to_le_bytes());
        out.extend_from_slice(&self.next_row_id.to_le_bytes());
        out.extend_from_slice(&(self.indexes.len() as u16).to_le_bytes());
        for idx in &self.indexes {
            put_str(&mut out, &idx.name);
            out.push(u8::from(idx.unique));
            out.extend_from_slice(&(idx.columns.len() as u16).to_le_bytes());
            for &c in &idx.columns {
                out.extend_from_slice(&(c as u16).to_le_bytes());
            }
            out.extend_from_slice(&idx.tree_meta.0.to_le_bytes());
        }
        out
    }

    pub fn decode(b: &[u8]) -> Result<TableDef> {
        let mut r = Reader { bytes: b };
        let version = r.u8()?;
        if !(1..=FORMAT_VERSION).contains(&version) {
            return Err(corrupt("unsupported format version"));
        }
        let name = r.string()?;
        let ncols = usize::from(r.u16()?);
        let mut columns = Vec::new();
        for _ in 0..ncols {
            let cname = r.string()?;
            let ty = r.data_type()?;
            let flags = r.u8()?;
            let default = if flags & FLAG_DEFAULT != 0 {
                Some(r.value(&ty, "bad default value")?)
            } else {
                None
            };
            let instant = match version {
                3.. => match r.u8()? {
                    0 => None,
                    1 => Some(r.value(&ty, "bad instant default value")?),
                    _ => return Err(corrupt("bad instant default flag")),
                },
                _ => None,
            };
            // Checked column by column, so the previous one speaks for all before it.
            if instant.is_none() && columns.last().is_some_and(|c: &Column| c.instant.is_some()) {
                return Err(corrupt("instant columns are not a suffix"));
            }
            columns.push(Column {
                name: cname,
                ty,
                nullable: flags & FLAG_NULLABLE != 0,
                default,
                auto_increment: flags & FLAG_AUTO_INC != 0,
                instant,
            });
        }
        let nkeys = usize::from(r.u16()?);
        let mut primary_key = Vec::new();
        for _ in 0..nkeys {
            let i = usize::from(r.u16()?);
            if i >= columns.len() {
                return Err(corrupt("primary key column out of range"));
            }
            primary_key.push(i);
        }
        let tree_meta = PageId(r.u64()?);
        let next_auto_inc = r.u64()?;
        let next_row_id = r.u64()?;
        let mut indexes = Vec::new();
        if version >= 2 {
            let nidx = usize::from(r.u16()?);
            for _ in 0..nidx {
                let iname = r.string()?;
                let unique = match r.u8()? {
                    0 => false,
                    1 => true,
                    _ => return Err(corrupt("bad index unique flag")),
                };
                let ncols_idx = usize::from(r.u16()?);
                let mut cols = Vec::new();
                for _ in 0..ncols_idx {
                    let i = usize::from(r.u16()?);
                    if i >= columns.len() {
                        return Err(corrupt("index column out of range"));
                    }
                    cols.push(i);
                }
                indexes.push(IndexDef {
                    name: iname,
                    unique,
                    columns: cols,
                    tree_meta: PageId(r.u64()?),
                });
            }
        }
        if !r.bytes.is_empty() {
            return Err(corrupt("trailing bytes"));
        }
        Ok(TableDef {
            name,
            columns,
            primary_key,
            tree_meta,
            next_auto_inc,
            next_row_id,
            indexes,
            other_db: None,
        })
    }

    /// Whether the instant columns (`Column::instant`) form a suffix of
    /// `columns`, as the row format requires (true when there are none).
    pub(crate) fn instant_is_suffix(&self) -> bool {
        self.columns
            .iter()
            .skip_while(|c| c.instant.is_none())
            .all(|c| c.instant.is_some())
    }

    /// Index of the column called `name`, ASCII case-insensitively.
    pub fn column_index(&self, name: &str) -> Option<usize> {
        self.columns
            .iter()
            .position(|c| c.name.eq_ignore_ascii_case(name))
    }
}

/// Table definitions keyed by lowercased table name.
pub struct Catalog {
    tree: BTree,
}

impl Catalog {
    pub fn create(pool: Arc<BufferPool>) -> Result<Catalog> {
        Ok(Catalog {
            tree: BTree::create(pool, None)?,
        })
    }

    pub fn open(pool: Arc<BufferPool>, meta: PageId) -> Result<Catalog> {
        Ok(Catalog {
            tree: BTree::open(pool, meta)?,
        })
    }

    pub fn meta_page(&self) -> PageId {
        self.tree.meta_page()
    }

    pub fn get(&self, name: &str) -> Result<Option<TableDef>> {
        match self.tree.get(name.to_ascii_lowercase().as_bytes())? {
            Some(bytes) => Ok(Some(TableDef::decode(&bytes)?)),
            None => Ok(None),
        }
    }

    pub fn put(&mut self, txn: Option<&Txn>, def: &TableDef) -> Result<()> {
        self.tree
            .insert(txn, def.name.to_ascii_lowercase().as_bytes(), &def.encode())?;
        Ok(())
    }

    /// Test helper: stores raw entry bytes (e.g. a v1-encoded definition).
    #[cfg(test)]
    pub(crate) fn put_raw(&mut self, txn: Option<&Txn>, name: &str, bytes: &[u8]) -> Result<()> {
        self.tree
            .insert(txn, name.to_ascii_lowercase().as_bytes(), bytes)?;
        Ok(())
    }

    /// The value of the reserved key `key` (see `STATS_KEY`), if present.
    pub(crate) fn get_reserved(&self, key: &str) -> Result<Option<Vec<u8>>> {
        debug_assert!(is_reserved(key.as_bytes()));
        Ok(self.tree.get(key.as_bytes())?)
    }

    /// Stores `value` under the reserved key `key`.
    pub(crate) fn put_reserved(
        &mut self,
        txn: Option<&Txn>,
        key: &str,
        value: &[u8],
    ) -> Result<()> {
        debug_assert!(is_reserved(key.as_bytes()));
        self.tree.insert(txn, key.as_bytes(), value)?;
        Ok(())
    }

    pub fn remove(&mut self, txn: Option<&Txn>, name: &str) -> Result<()> {
        self.tree
            .delete(txn, name.to_ascii_lowercase().as_bytes())?;
        Ok(())
    }

    /// Every table definition, in name order (reserved records skipped).
    pub fn tables(&self) -> Result<Vec<TableDef>> {
        let mut defs = Vec::new();
        for entry in self.tree.iter()? {
            let (key, bytes) = entry?;
            if is_reserved(&key) {
                continue;
            }
            defs.push(TableDef::decode(&bytes)?);
        }
        Ok(defs)
    }

    /// Lowercased table names in sorted order (reserved records skipped).
    pub fn list(&self) -> Result<Vec<String>> {
        let mut names = Vec::new();
        for entry in self.tree.iter()? {
            let (key, _) = entry?;
            if is_reserved(&key) {
                continue;
            }
            names.push(String::from_utf8(key).map_err(|_| corrupt("table name is not UTF-8"))?);
        }
        Ok(names)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn def(indexes: Vec<IndexDef>) -> TableDef {
        let col = |name: &str| Column {
            name: name.to_string(),
            ty: DataType::Int,
            nullable: true,
            default: None,
            auto_increment: false,
            instant: None,
        };
        TableDef {
            name: "t".to_string(),
            columns: vec![col("a"), col("b"), col("c")],
            primary_key: vec![0],
            tree_meta: PageId(5),
            next_auto_inc: 1,
            next_row_id: 1,
            indexes,
            other_db: None,
        }
    }

    fn idx(name: &str, unique: bool, columns: Vec<usize>, meta: u64) -> IndexDef {
        IndexDef {
            name: name.to_string(),
            unique,
            columns,
            tree_meta: PageId(meta),
        }
    }

    #[test]
    fn v2_roundtrip_with_indexes() {
        let d = def(vec![
            idx("ib", false, vec![1], 10),
            idx("uac", true, vec![0, 2], 11),
        ]);
        assert_eq!(TableDef::decode(&d.encode()).unwrap(), d);
    }

    #[test]
    fn decodes_v1_entries() {
        let mut bytes = def(Vec::new()).encode_v2();
        bytes[0] = 1;
        bytes.truncate(bytes.len() - 2);
        let d = TableDef::decode(&bytes).unwrap();
        assert!(d.indexes.is_empty());
        assert_eq!(d, def(Vec::new()));
    }

    #[test]
    fn bad_index_column_is_corrupt() {
        let bytes = def(vec![idx("ib", false, vec![3], 10)]).encode();
        assert!(matches!(
            TableDef::decode(&bytes),
            Err(Error::Storage(rustql_storage::Error::Corrupt(_)))
        ));
    }

    /// `def` with a text column `d` appended, and the last two columns
    /// (`c` and `d`) added instantly.
    fn instant_def() -> TableDef {
        let mut d = def(vec![idx("ib", false, vec![1], 10)]);
        d.columns.push(Column {
            name: "d".to_string(),
            ty: DataType::Varchar(10),
            nullable: false,
            default: Some(Value::Text("x".into())),
            auto_increment: false,
            instant: None,
        });
        d.columns[2].instant = Some(Value::Int(0));
        d.columns[3].instant = Some(Value::Text(String::new()));
        d
    }

    #[test]
    fn instant_default_round_trips() {
        let d = instant_def();
        let bytes = d.encode();
        assert_eq!(bytes[0], 3);
        assert_eq!(TableDef::decode(&bytes).unwrap(), d);
        // Through the catalog tree, too.
        let (_guard, path) = crate::test_util::tmp();
        let pool = BufferPool::open(&path, rustql_storage::StorageOptions::default()).unwrap();
        let mut cat = Catalog::create(pool).unwrap();
        cat.put(None, &d).unwrap();
        assert_eq!(cat.get("t").unwrap(), Some(d));
    }

    #[test]
    fn def_without_instant_columns_encodes_as_v2() {
        let d = def(vec![idx("ib", false, vec![1], 10)]);
        let mut with_default = d.clone();
        with_default.columns[1].default = Some(Value::Int(4));
        for d in [d, with_default] {
            let bytes = d.encode();
            assert_eq!(bytes[0], 2);
            assert_eq!(bytes, d.encode_v2());
            assert_eq!(TableDef::decode(&bytes).unwrap(), d);
        }
    }

    #[test]
    fn v2_entry_still_decodes() {
        let d = def(vec![idx("ib", false, vec![1], 10)]);
        let mut with_default = d.clone();
        with_default.columns[1].default = Some(Value::Int(4));
        for d in [d, with_default] {
            let got = TableDef::decode(&d.encode_v2()).unwrap();
            assert!(got.columns.iter().all(|c| c.instant.is_none()));
            assert_eq!(got, d);
        }
    }

    #[test]
    fn instant_columns_must_be_suffix() {
        let mut d = instant_def();
        d.columns[3].instant = None;
        assert!(matches!(
            TableDef::decode(&d.encode_unchecked()),
            Err(Error::Storage(rustql_storage::Error::Corrupt(_)))
        ));
    }

    #[test]
    #[cfg(debug_assertions)]
    #[should_panic(expected = "not a suffix")]
    fn encode_refuses_instant_gap() {
        let mut d = instant_def();
        d.columns[3].instant = None;
        d.encode();
    }

    #[test]
    #[cfg(debug_assertions)]
    #[should_panic(expected = "not a suffix")]
    fn row_shape_refuses_instant_gap() {
        let mut d = instant_def();
        d.columns[3].instant = None;
        RowShape::of(&d);
    }
}
