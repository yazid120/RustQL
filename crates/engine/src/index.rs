//! Helpers for secondary index keys: entry encoding, exact literal
//! conversion and byte ranges for index scans.

use std::cell::Cell;
use std::collections::HashMap;
use std::ops::Bound;
use std::sync::Arc;

use rustql_sql::{DataType, LockWaitPolicy};
use rustql_storage::{
    BTree, Implicit, IndexKeys, LatestVersion, LockKey, LockKind, LockMode, PageId, ReadMode,
    TryInsert, UniqueCheck,
};

use crate::catalog::{IndexDef, TableDef};
#[cfg(test)]
use crate::database::Database;
use crate::database::Shared;
use crate::ddl::{MAX_KEY, key_size};
use crate::dml::duplicate_entry;
use crate::encoding::{TAG_NULL, decode_row, encode_key};
use crate::error::{Error, Result};
use crate::session::Exec;
use crate::types::coerce;
use crate::value::{Value, parse_date, parse_datetime};

const SECS_PER_DAY: i64 = 86_400;
/// 2^53: integers with a magnitude above it do not all have an exact double, and
/// SQL compares an integer with a double as doubles. A conversion between the two
/// only keeps byte order equal to SQL order strictly inside `(-2^53, 2^53)` for
/// doubles, and within `[-2^53, 2^53]` for integers.
const EXACT_LIMIT: i64 = 1 << 53;

/// The row's values for the index columns, in index order. Positions outside
/// the row (a corrupt definition) yield NULL rather than panicking.
pub(crate) fn index_values(idx: &IndexDef, row: &[Value]) -> Vec<Value> {
    idx.columns
        .iter()
        .map(|&c| row.get(c).cloned().unwrap_or(Value::Null))
        .collect()
}

/// An index entry key: the encoded index values followed by the clustered key.
pub(crate) fn entry_key(idx: &IndexDef, row: &[Value], ck: &[u8]) -> Vec<u8> {
    let mut k = encode_key(&index_values(idx, row));
    k.extend_from_slice(ck);
    k
}

pub(crate) fn has_null(values: &[Value]) -> bool {
    values.contains(&Value::Null)
}

/// The smallest byte string greater than every string starting with `p`;
/// `None` if `p` is empty or all 0xFF.
pub(crate) fn prefix_successor(p: &[u8]) -> Option<Vec<u8>> {
    let mut out = p.to_vec();
    while let Some(last) = out.pop() {
        if last != 0xFF {
            out.push(last + 1);
            return Some(out);
        }
    }
    None
}

fn is_int_type(ty: &DataType) -> bool {
    matches!(
        ty,
        DataType::TinyInt | DataType::Boolean | DataType::Int | DataType::BigInt
    )
}

/// Converts `v` to the column type `ty` only when the conversion loses nothing.
pub(crate) fn exact(v: &Value, ty: &DataType) -> Option<Value> {
    if *v == Value::Null {
        return Some(Value::Null);
    }
    match (v, ty) {
        (Value::Int(_), t) if is_int_type(t) => coerce(v.clone(), t, "", 0).ok(),
        (Value::Int(i), DataType::Double) => {
            (i.unsigned_abs() <= EXACT_LIMIT as u64).then_some(Value::Double(*i as f64))
        }
        (Value::Double(d), DataType::Double) => Some(Value::Double(*d)),
        (Value::Double(d), t) if is_int_type(t) => {
            // An INT row beyond 2^53 can compare equal to an integral double near
            // 2^53 without being equal as an integer.
            if d.fract() == 0.0 && d.abs() < EXACT_LIMIT as f64 {
                coerce(Value::Int(*d as i64), t, "", 0).ok()
            } else {
                None
            }
        }
        (Value::Text(_), DataType::Varchar(_) | DataType::Text) => {
            coerce(v.clone(), ty, "", 0).ok()
        }
        (Value::Date(_), DataType::Date) | (Value::DateTime(_), DataType::DateTime) => {
            Some(v.clone())
        }
        (Value::Date(d), DataType::DateTime) => Some(Value::DateTime(i64::from(*d) * SECS_PER_DAY)),
        (Value::DateTime(_), DataType::Date) => coerce(v.clone(), ty, "", 0).ok(),
        (Value::Text(s), DataType::Date) => parse_date(s).map(Value::Date),
        (Value::Text(s), DataType::DateTime) => parse_datetime(s).map(Value::DateTime),
        _ => None,
    }
}

/// Byte bounds for an index scan.
pub(crate) struct KeyRange {
    pub lower: Bound<Vec<u8>>,
    pub upper: Bound<Vec<u8>>,
}

fn with(eq: &[Value], v: &Value) -> Vec<u8> {
    let mut vals = eq.to_vec();
    vals.push(v.clone());
    encode_key(&vals)
}

/// Bounds over entries whose leading values equal `eq` and whose next value is
/// within the optional bounds (`bool` = inclusive). A lower bound never admits NULL.
pub(crate) fn key_range(
    eq: &[Value],
    lower: Option<(&Value, bool)>,
    upper: Option<(&Value, bool)>,
) -> KeyRange {
    let p = encode_key(eq);
    let lower_b = match lower {
        Some((v, true)) => Bound::Included(with(eq, v)),
        Some((v, false)) => {
            let b = with(eq, v);
            match prefix_successor(&b) {
                Some(s) => Bound::Included(s),
                // Nothing can sort above an all-0xFF key.
                None => Bound::Excluded(b),
            }
        }
        None if upper.is_some() => {
            let mut b = p.clone();
            b.push(TAG_NULL + 1);
            Bound::Included(b)
        }
        None => Bound::Included(p.clone()),
    };
    let upper_b = match upper {
        Some((v, true)) => match prefix_successor(&with(eq, v)) {
            Some(s) => Bound::Excluded(s),
            None => Bound::Unbounded,
        },
        Some((v, false)) => Bound::Excluded(with(eq, v)),
        None => match prefix_successor(&p) {
            Some(s) => Bound::Excluded(s),
            None => Bound::Unbounded,
        },
    };
    KeyRange {
        lower: lower_b,
        upper: upper_b,
    }
}

/// Most columns one index may have.
const MAX_INDEX_COLUMNS: usize = 16;
/// Most indexes one table may have.
const MAX_INDEXES: usize = 64;
/// Worst-case size of a hidden row-id key: one tag byte and six id bytes.
const ROW_ID_KEY_SIZE: u64 = 7;

/// Resolves the name and column positions of a new index on `def` and applies
/// every rule of the index error table except duplicates in the data.
/// `def.indexes` must hold the indexes that already exist (including earlier
/// clauses of the same CREATE TABLE).
pub(crate) fn validate_index(
    def: &TableDef,
    name: Option<&str>,
    cols: &[String],
) -> Result<(String, Vec<usize>)> {
    if let Some(n) = name {
        if n.eq_ignore_ascii_case("PRIMARY") {
            return Err(Error::sql(1280, "Incorrect index name 'PRIMARY'"));
        }
        if def.indexes.iter().any(|i| i.name.eq_ignore_ascii_case(n)) {
            return Err(Error::sql(1061, format!("Duplicate key name '{n}'")));
        }
    }
    if cols.len() > MAX_INDEX_COLUMNS {
        return Err(Error::sql(
            1070,
            format!("Too many key parts specified; max {MAX_INDEX_COLUMNS} parts allowed"),
        ));
    }
    let mut positions: Vec<usize> = Vec::with_capacity(cols.len());
    let mut size = 0u64;
    for c in cols {
        let i = def
            .column_index(c)
            .ok_or_else(|| Error::sql(1072, format!("Key column '{c}' doesn't exist in table")))?;
        if positions.contains(&i) {
            return Err(Error::sql(1060, format!("Duplicate column name '{c}'")));
        }
        if let Some(col) = def.columns.get(i) {
            if col.ty == DataType::Text {
                return Err(Error::sql(
                    1170,
                    format!(
                        "BLOB/TEXT column '{c}' used in key specification without a key length"
                    ),
                ));
            }
            size += key_size(&col.ty);
        }
        positions.push(i);
    }
    size += if def.primary_key.is_empty() {
        ROW_ID_KEY_SIZE
    } else {
        def.primary_key
            .iter()
            .filter_map(|&i| def.columns.get(i))
            .map(|c| key_size(&c.ty))
            .sum()
    };
    if size > MAX_KEY {
        return Err(Error::sql(
            1071,
            format!("Specified key was too long; max key length is {MAX_KEY} bytes"),
        ));
    }
    if def.indexes.len() >= MAX_INDEXES {
        return Err(Error::sql(
            1069,
            format!("Too many keys specified; max {MAX_INDEXES} keys allowed"),
        ));
    }
    let resolved = match name {
        Some(n) => n.to_string(),
        None => {
            // Named after the first column, as spelled in the table definition;
            // PRIMARY counts as taken.
            let base = positions
                .first()
                .and_then(|&i| def.columns.get(i))
                .map(|c| c.name.clone())
                .unwrap_or_default();
            let taken = |n: &str| {
                n.eq_ignore_ascii_case("PRIMARY")
                    || def.indexes.iter().any(|i| i.name.eq_ignore_ascii_case(n))
            };
            let mut candidate = base.clone();
            let mut k = 2;
            while taken(&candidate) {
                candidate = format!("{base}_{k}");
                k += 1;
            }
            candidate
        }
    };
    Ok((resolved, positions))
}

/// ERROR 1062 for a row that repeats the indexed values of `idx`.
pub(crate) fn unique_violation(idx: &IndexDef, row: &[Value]) -> Error {
    duplicate_entry(&index_values(idx, row), &idx.name)
}

pub(crate) fn open_tree(db: &Shared, idx: &IndexDef) -> Result<BTree> {
    Ok(BTree::open(Arc::clone(&db.pool), idx.tree_meta)?)
}

/// Bytes of the version header in front of the row in a table record
/// (`rustql_storage`'s `VERSION_HDR`): `trx_id` u64, `roll_ptr` u64, then
/// flags u8 whose bit 0 is the delete mark.
const VERSION_HDR: usize = 17;
const FLAG_DELETED: u8 = 1;

/// The row bytes of the latest record of `key` in the table tree `table`,
/// delete-marked or not, and whether it is delete-marked.
pub(crate) fn latest_record(table: &BTree, key: &[u8]) -> Result<Option<(bool, Vec<u8>)>> {
    let Some(rec) = table.get(key)? else {
        return Ok(None);
    };
    match rec.get(..VERSION_HDR) {
        Some(hdr) if hdr[VERSION_HDR - 1] & !FLAG_DELETED == 0 => Ok(Some((
            hdr[VERSION_HDR - 1] & FLAG_DELETED != 0,
            rec[VERSION_HDR..].to_vec(),
        ))),
        _ => Err(Error::Storage(rustql_storage::Error::Corrupt(
            "malformed versioned record header".to_string(),
        ))),
    }
}

/// Adds, with undo, the entry of `row` (stored under `ck` in `table`, the
/// tree of `def`) to every index of `def`, except those `old` (the version
/// it replaces under the same `ck`, if any) already has (see
/// `insert_entry`).
pub(crate) fn add_entries(
    db: &mut Exec<'_>,
    def: &TableDef,
    table: &BTree,
    row: &[Value],
    ck: &[u8],
    old: Option<&[Value]>,
) -> Result<()> {
    let types: Vec<DataType> = def.columns.iter().map(|c| c.ty.clone()).collect();
    for idx in &def.indexes {
        if old.is_some_and(|o| entry_key(idx, o, ck) == entry_key(idx, row, ck)) {
            continue;
        }
        insert_entry(db, table, &types, idx, row, ck)?;
    }
    Ok(())
}

/// Inserts, with undo, the entry of `row` (stored under `ck` in `table`,
/// whose column types are `types`) into `idx` through
/// `BTree::try_insert_entry`, looping as `TryInsert` requires:
///
/// - a unique index (unless the values hold a NULL) checks for a live row
///   with the same values; `Exists(e)` takes an S next-key lock on the
///   entry `e` (its row's writer, if active, is waited for), then checks
///   that row again: still live is ERROR 1062 (`unique_violation`);
/// - `GapLocked(n)` takes an X insert-intention lock on `n`.
///
/// After each lock, whatever it returned, the insert is tried again.
fn insert_entry(
    db: &mut Exec<'_>,
    table: &BTree,
    types: &[DataType],
    idx: &IndexDef,
    row: &[Value],
    ck: &[u8],
) -> Result<()> {
    let mut tree = open_tree(db, idx)?;
    let key = entry_key(idx, row, ck);
    let values = index_values(idx, row);
    let prefix = encode_key(&values);
    let unique = idx.unique && !has_null(&values);
    // A row that fails to decode inside `live` (which can't fail) is
    // reported after the call.
    let failed: Cell<Option<Error>> = Cell::new(None);
    let live = |_: &[u8], latest: Option<&LatestVersion>| match latest {
        Some(l) if !l.deleted => match decode_row(&l.row, types) {
            Ok(r) => encode_key(&index_values(idx, &r)) == prefix,
            Err(e) => {
                failed.set(Some(e));
                true
            }
        },
        _ => false,
    };
    loop {
        let check = unique.then_some(UniqueCheck {
            prefix_len: prefix.len(),
            clustered: table,
            live: &live,
        });
        let r = tree.try_insert_entry(db.txn()?, &key, ck, check)?;
        if let Some(e) = failed.take() {
            return Err(e);
        }
        match r {
            TryInsert::Inserted => return Ok(()),
            TryInsert::Exists(entry) => {
                // The entry's clustered key follows the values it shares.
                let other = entry.get(prefix.len()..).unwrap_or_default();
                db.lock_row(
                    &tree,
                    LockKey::Key(entry.clone()),
                    LockMode::Shared,
                    LockKind::NextKey,
                    LockWaitPolicy::Wait,
                    Implicit::Clustered {
                        tree: table,
                        key: other,
                    },
                )?;
                let latest = table.latest(other)?;
                let still = live(other, latest.as_ref());
                if let Some(e) = failed.take() {
                    return Err(e);
                }
                if still {
                    return Err(unique_violation(idx, row));
                }
            }
            TryInsert::GapLocked(next) => {
                db.lock_row(
                    &tree,
                    next,
                    LockMode::Exclusive,
                    LockKind::InsertIntention,
                    LockWaitPolicy::Wait,
                    Implicit::None,
                )?;
            }
        }
    }
}

/// Leaves in place the entries of `old`, a version of the row stored under
/// `ck`, that `new` (its new latest version, `None` if delete-marked) no
/// longer has, noting each for purge (`Txn::leave_entry`). Call it only
/// after this transaction's version write of `ck`: logged before, purge
/// would keep the entry forever.
pub(crate) fn leave_entries(
    db: &Exec<'_>,
    def: &TableDef,
    old: &[Value],
    ck: &[u8],
    new: Option<&[Value]>,
) -> Result<()> {
    let txn = db.txn()?;
    for idx in &def.indexes {
        let key = entry_key(idx, old, ck);
        if new.is_some_and(|n| entry_key(idx, n, ck) == key) {
            continue;
        }
        txn.leave_entry(idx.tree_meta, def.tree_meta, ck, &key)?;
    }
    Ok(())
}

/// The row an entry `key` of index `idx` (clustered key `ck`) leads to, as
/// `mode` sees it: `None` if the row is absent or delete-marked for `mode`,
/// or if its values no longer match the entry (a stale entry).
pub(crate) fn entry_row(
    table: &BTree,
    types: &[DataType],
    idx: &IndexDef,
    key: &[u8],
    ck: &[u8],
    mode: &ReadMode,
) -> Result<Option<Vec<Value>>> {
    let Some(bytes) = table.get_row(ck, mode)? else {
        return Ok(None);
    };
    let row = decode_row(&bytes, types)?;
    Ok((entry_key(idx, &row, ck) == key).then_some(row))
}

/// True if a live row (latest version) other than those `ignore` names
/// holds these (non-NULL) values in `idx`. Stale entries don't count.
pub(crate) fn unique_conflict(
    db: &Shared,
    def: &TableDef,
    idx: &IndexDef,
    values: &[Value],
    ignore: &dyn Fn(&[u8]) -> bool,
) -> Result<bool> {
    let tree = open_tree(db, idx)?;
    let table = db.tree(def)?;
    let types: Vec<DataType> = def.columns.iter().map(|c| c.ty.clone()).collect();
    let p = encode_key(values);
    let end = match prefix_successor(&p) {
        Some(s) => Bound::Excluded(s),
        None => Bound::Unbounded,
    };
    for entry in tree.range(
        Bound::Included(p.as_slice()),
        end.as_ref().map(Vec::as_slice),
    )? {
        let (key, ck) = entry?;
        if !ignore(&ck) && entry_row(&table, &types, idx, &key, &ck, &ReadMode::Latest)?.is_some() {
            return Ok(true);
        }
    }
    Ok(false)
}

/// Purge's view of the secondary indexes (`IndexKeys`): maps an index
/// tree's meta page to its definition and table column types, from one
/// catalog scan made at the first entry a purge call asks for.
pub(crate) struct CatalogKeys<'a> {
    db: &'a Shared,
    indexes: Option<HashMap<PageId, (IndexDef, Vec<DataType>)>>,
}

impl<'a> CatalogKeys<'a> {
    pub(crate) fn new(db: &'a Shared) -> CatalogKeys<'a> {
        CatalogKeys { db, indexes: None }
    }

    fn load(&self) -> Result<HashMap<PageId, (IndexDef, Vec<DataType>)>> {
        let mut map = HashMap::new();
        for def in self.db.catalog().tables()? {
            let types: Vec<DataType> = def.columns.iter().map(|c| c.ty.clone()).collect();
            for idx in def.indexes {
                map.insert(idx.tree_meta, (idx, types.clone()));
            }
        }
        Ok(map)
    }
}

fn to_storage(e: Error) -> rustql_storage::Error {
    match e {
        Error::Storage(e) => e,
        other => rustql_storage::Error::Corrupt(other.to_string()),
    }
}

impl IndexKeys for CatalogKeys<'_> {
    fn entry_key(
        &mut self,
        index: PageId,
        row: &[u8],
        row_key: &[u8],
    ) -> rustql_storage::Result<Vec<u8>> {
        if self.indexes.is_none() {
            self.indexes = Some(self.load().map_err(to_storage)?);
        }
        let Some((idx, types)) = self.indexes.as_ref().and_then(|m| m.get(&index)) else {
            return Err(rustql_storage::Error::Corrupt(format!(
                "purge: no index has meta page {}",
                index.0
            )));
        };
        let row = decode_row(row, types).map_err(to_storage)?;
        Ok(entry_key(idx, &row, row_key))
    }
}

/// Test helper: every live row (latest version) has exactly one entry per
/// index (key = entry key, value = clustered key) that leads back to it,
/// and unique indexes hold no repeated non-NULL values among live rows.
/// Other entries must be stale: their row is gone, delete-marked, or has
/// other values now.
#[cfg(test)]
pub(crate) fn check_indexes(db: &Database, table: &str) -> Result<()> {
    use std::collections::HashSet;

    let db = &db.shared;
    let bad = |msg: String| Error::sql(1105, format!("index check: {msg}"));
    let def = db.lookup(table)?;
    let tree = db.tree(&def)?;
    let types: Vec<_> = def.columns.iter().map(|c| c.ty.clone()).collect();
    let mut rows = Vec::new();
    for entry in tree.rows(Bound::Unbounded, Bound::Unbounded, ReadMode::Latest)? {
        let (ck, bytes) = entry?;
        rows.push((ck, decode_row(&bytes, &types)?));
    }
    for idx in &def.indexes {
        let itree = open_tree(db, idx)?;
        let mut live: HashSet<Vec<u8>> = HashSet::new();
        for entry in itree.iter()? {
            let (key, ck) = entry?;
            if !key.ends_with(&ck) {
                return Err(bad(format!(
                    "index '{}' entry value is not its clustered key",
                    idx.name
                )));
            }
            if entry_row(&tree, &types, idx, &key, &ck, &ReadMode::Latest)?.is_some() {
                live.insert(key);
            }
        }
        if live.len() != rows.len() {
            return Err(bad(format!(
                "index '{}' has {} live entries for {} rows",
                idx.name,
                live.len(),
                rows.len()
            )));
        }
        let mut seen: HashSet<Vec<u8>> = HashSet::new();
        for (ck, row) in &rows {
            if !live.contains(entry_key(idx, row, ck).as_slice()) {
                return Err(bad(format!("index '{}' misses a row", idx.name)));
            }
            let values = index_values(idx, row);
            if idx.unique && !has_null(&values) && !seen.insert(encode_key(&values)) {
                return Err(unique_violation(idx, row));
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn idx(columns: Vec<usize>) -> IndexDef {
        IndexDef {
            name: "i".into(),
            unique: false,
            columns,
            tree_meta: PageId(1),
        }
    }

    fn t(s: &str) -> Value {
        Value::Text(s.into())
    }

    #[test]
    fn entry_key_is_prefix_ordered() {
        let ix = idx(vec![0]);
        let a = entry_key(&ix, &[t("a")], &[9, 9]);
        let ab = entry_key(&ix, &[t("ab")], &[0]);
        assert!(a < ab);
        assert!(a.starts_with(&encode_key(&[t("a")])));
        assert!(has_null(&[Value::Int(1), Value::Null]));
        assert!(!has_null(&[Value::Int(1)]));
    }

    #[test]
    fn prefix_successor_cases() {
        assert_eq!(prefix_successor(&[1, 2]), Some(vec![1, 3]));
        assert_eq!(prefix_successor(&[1, 0xFF]), Some(vec![2]));
        assert_eq!(prefix_successor(&[0xFF]), None);
        assert_eq!(prefix_successor(&[]), None);
    }

    #[test]
    fn exact_conversions() {
        let i = &DataType::Int;
        assert_eq!(exact(&Value::Int(3), i), Some(Value::Int(3)));
        assert_eq!(exact(&Value::Double(2.5), i), None);
        assert_eq!(exact(&Value::Double(3.0), i), Some(Value::Int(3)));
        assert_eq!(exact(&Value::Double(1e30), i), None);
        let lim = 1i64 << 53;
        assert_eq!(
            exact(&Value::Double((lim - 1) as f64), &DataType::BigInt),
            Some(Value::Int(lim - 1))
        );
        assert_eq!(exact(&Value::Double(lim as f64), &DataType::BigInt), None);
        assert_eq!(
            exact(&Value::Int(-lim), &DataType::Double),
            Some(Value::Double(-lim as f64))
        );
        assert_eq!(exact(&Value::Int(lim + 1), &DataType::Double), None);
        assert_eq!(
            exact(&Value::Int(3), &DataType::Double),
            Some(Value::Double(3.0))
        );
        assert_eq!(
            exact(&t("2024-01-01"), &DataType::Date),
            parse_date("2024-01-01").map(Value::Date)
        );
        assert!(exact(&t("2024-01-01"), &DataType::Date).is_some());
        assert_eq!(exact(&t("2024-01-01 10:00:00"), &DataType::Date), None);
        assert_eq!(exact(&t("x"), i), None);
        assert_eq!(exact(&Value::Int(300), &DataType::TinyInt), None);
        assert_eq!(exact(&Value::Null, i), Some(Value::Null));
        assert_eq!(
            exact(&Value::DateTime(SECS_PER_DAY), &DataType::Date),
            Some(Value::Date(1))
        );
        assert_eq!(exact(&Value::DateTime(5), &DataType::Date), None);
        assert_eq!(
            exact(&t("2024-01-01 10:00:00"), &DataType::DateTime),
            parse_datetime("2024-01-01 10:00:00").map(Value::DateTime)
        );
        assert_eq!(exact(&t("abc"), &DataType::Varchar(2)), None);
    }

    fn in_range(r: &KeyRange, k: &[u8]) -> bool {
        let lo = match &r.lower {
            Bound::Included(b) => k >= b.as_slice(),
            Bound::Excluded(b) => k > b.as_slice(),
            Bound::Unbounded => true,
        };
        let hi = match &r.upper {
            Bound::Included(b) => k <= b.as_slice(),
            Bound::Excluded(b) => k < b.as_slice(),
            Bound::Unbounded => true,
        };
        lo && hi
    }

    #[test]
    fn key_range_contains() {
        let ix = idx(vec![0]);
        let vals = [
            Value::Null,
            Value::Int(-5),
            Value::Int(0),
            Value::Int(3),
            Value::Int(7),
        ];
        // Two entries per value with different clustered-key suffixes;
        // the tag is the position: 0=NULL, 1=-5, 2=0, 3=3, 4=7.
        let mut keys: Vec<(i64, Vec<u8>)> = Vec::new();
        for (n, v) in vals.iter().enumerate() {
            for ck in [[0u8, 1], [0xFF, 0xFF]] {
                keys.push((n as i64, entry_key(&ix, std::slice::from_ref(v), &ck)));
            }
        }
        let hits = |r: &KeyRange| -> Vec<i64> {
            let mut out: Vec<i64> = keys
                .iter()
                .filter(|(_, k)| in_range(r, k))
                .map(|(n, _)| *n)
                .collect();
            out.dedup();
            out
        };
        let v = Value::Int;
        assert_eq!(
            hits(&key_range(&[], Some((&v(3), true)), Some((&v(3), true)))),
            [3]
        );
        assert_eq!(hits(&key_range(&[], Some((&v(0), false)), None)), [3, 4]);
        assert_eq!(
            hits(&key_range(&[], Some((&v(0), true)), Some((&v(7), false)))),
            [2, 3]
        );
        assert_eq!(hits(&key_range(&[], None, Some((&v(3), false)))), [1, 2]);
        assert_eq!(hits(&key_range(&[], None, Some((&v(3), true)))), [1, 2, 3]);
        assert_eq!(hits(&key_range(&[], None, None)), [0, 1, 2, 3, 4]);
    }

    #[test]
    fn key_range_with_eq_prefix() {
        let ix = idx(vec![0, 1]);
        let mut keys = Vec::new();
        for a in [1i64, 2, 3] {
            for b in [Value::Null, Value::Int(1), Value::Int(5)] {
                keys.push((a, b.clone(), entry_key(&ix, &[Value::Int(a), b], &[7])));
            }
        }
        let r = key_range(&[Value::Int(2)], Some((&Value::Int(1), false)), None);
        let got: Vec<_> = keys
            .iter()
            .filter(|(_, _, k)| in_range(&r, k))
            .map(|(a, b, _)| (*a, b.clone()))
            .collect();
        assert_eq!(got, [(2, Value::Int(5))]);
        let r = key_range(&[Value::Int(2)], None, None);
        assert_eq!(keys.iter().filter(|(_, _, k)| in_range(&r, k)).count(), 3);
    }
}
