//! DML statements: INSERT, UPDATE and DELETE (SELECT lives in `query`).
//!
//! Writes happen in two phases: every row is built and checked first (types,
//! NOT NULL, row size, keys the statement's own rows repeat), and only then
//! is the tree touched. INSERT, and an UPDATE for each key it writes, check
//! keys against other rows as they write (`insert_row`, `add_entries`),
//! under row locks; a failure partway rolls the statement back (see
//! `Exec::run_in_txn`), so a constraint error changes nothing.
//!
//! Rows are versioned (see `rustql_storage`'s mvcc module). Writes are
//! *current reads* of the latest versions: UPDATE and DELETE find their
//! rows through an access path, X-locking what it scans
//! (`locking_scan`). An INSERT writes a new version (over a
//! delete-marked record of the same key, if any), an UPDATE a new version
//! (for a primary-key change, a delete mark of the old key plus a version
//! of the new one), a DELETE a delete mark. Secondary entries are never
//! deleted here: new ones are inserted (with undo), and each entry a row's
//! new version no longer has is left in place and noted for purge with
//! `Txn::leave_entry`, always after the version write of that row (see
//! `index::leave_entries`).

use std::borrow::Cow;
use std::collections::HashSet;
use std::sync::Arc;

use rustql_sql::{
    DataType, Delete, Expr, Insert, InsertSource, LockWaitPolicy, Select, TableName, Update,
};
use rustql_storage::{BTree, Implicit, LockKey, LockKind, LockMode, ReadMode, TryInsert, Txn};

use crate::catalog::TableDef;
use crate::coltype::Outside;
use crate::database::{QueryResult, Shared};
use crate::encoding::{RowShape, decode_row, encode_key, encode_row, row_id_key};
use crate::error::{Error, Result};
use crate::eval::{EvalCtx, Scope, WHERE_CLAUSE, eval_ctx, is_true};
use crate::foreign::Chain;
use crate::functions::annotate;
use crate::index::{add_entries, has_null, index_values, leave_entries, unique_violation};
use crate::locking_scan::{ScanStep, locking_scan};
use crate::names;
use crate::query::access::choose_table_access;
use crate::query::bind::{BoundTable, qualify};
use crate::query::cost::Estimator;
use crate::query::subquery::{
    SubqueryPlan, SubqueryRun, has_subquery, plan_exprs, subquery_selects,
};
use crate::session::Exec;
use crate::sysvars::rewrite_session_exprs;
use crate::types::coerce;
use crate::value::Value;

/// The B+tree's limit on key length plus value length.
const MAX_ENTRY: usize = 4000;
/// The B+tree's key length limit.
const MAX_KEY: usize = 1024;
/// Hidden row ids are stored in 6 bytes.
const ROW_ID_LIMIT: u64 = 1 << 48;

const FIELD_LIST: &str = "field list";

/// ERROR 1136 for row `row` of an INSERT, whose value count differs from
/// its column count.
pub(crate) fn column_count(row: usize) -> Error {
    Error::sql(
        1136,
        format!("Column count doesn't match value count at row {row}"),
    )
}

/// The rows an INSERT writes, before phase 1 (`prepare_rows`): `VALUES`
/// expressions, or the rows an `INSERT ... SELECT` source returned.
enum Supplied<'r> {
    Exprs(Cow<'r, [Vec<Expr>]>),
    Rows(Vec<Vec<Value>>),
}

/// What phase 1 of an INSERT made: each row's clustered key, encoding and
/// values, and the first AUTO_INCREMENT value generated.
type Prepared = (Vec<(Vec<u8>, Vec<u8>, Vec<Value>)>, Option<u64>);

/// A write's expressions with subqueries, planned (`Exec::plan_write`):
/// the bound expressions, in the order given, their subqueries' plans, and
/// how those read (`Exec::write_reads`).
struct WriteExprs {
    exprs: Vec<Expr>,
    subqueries: Vec<SubqueryPlan>,
    mode: ReadMode,
    default: Option<LockMode>,
}

fn unknown_column(name: &str, clause: &str) -> Error {
    Error::sql(1054, format!("Unknown column '{name}' in '{clause}'"))
}

fn cannot_be_null(column: &str) -> Error {
    Error::sql(1048, format!("Column '{column}' cannot be null"))
}

pub(crate) fn row_too_large() -> Error {
    Error::sql(
        1118,
        format!(
            "Row size too large. The maximum row size for the used table type is {MAX_ENTRY} bytes"
        ),
    )
}

fn out_of_range(column: &str, row: usize) -> Error {
    Error::sql(
        1264,
        format!("Out of range value for column '{column}' at row {row}"),
    )
}

/// ERROR 1062 for `values` (joined with `-`) in the key called `key`.
pub(crate) fn duplicate_entry(values: &[Value], key: &str) -> Error {
    let entry = values
        .iter()
        .map(Value::to_string)
        .collect::<Vec<_>>()
        .join("-");
    Error::sql(1062, format!("Duplicate entry '{entry}' for key '{key}'"))
}

/// ERROR 1062 naming the row's primary-key values joined with `-`.
pub(crate) fn duplicate(def: &TableDef, row: &[Value]) -> Error {
    let values: Vec<Value> = def
        .primary_key
        .iter()
        .map(|&i| row.get(i).cloned().unwrap_or(Value::Null))
        .collect();
    duplicate_entry(&values, "PRIMARY")
}

fn table_scope(def: &TableDef, db: &str) -> Scope {
    let names: Vec<String> = def.columns.iter().map(|c| c.name.clone()).collect();
    Scope::single_in(Some(db), Some(&def.name), &names)
}

fn empty_scope() -> Scope {
    Scope::default()
}

/// What typing a write's expressions needs beyond its table: the types of
/// its subqueries. A write is the outermost query, so it has no parameters.
struct WriteTypes<'a>(&'a [SubqueryPlan]);

impl Outside for WriteTypes<'_> {
    fn subquery_type(&self, id: usize) -> Option<DataType> {
        let p = self.0.iter().find(|p| p.id == id)?;
        p.planned.types.first()?.ty.clone()
    }

    fn param_type(&self, _: usize, _: usize) -> Option<DataType> {
        None
    }
}

/// The write's target table under the label its qualified expressions use
/// (see `table_scope`), for typing them.
fn target_table(def: &Arc<TableDef>) -> BoundTable {
    let label = def.name.to_ascii_lowercase();
    BoundTable {
        def: Arc::clone(def),
        db: None,
        label: label.clone(),
        written: label,
        derived: None,
    }
}

/// `e` (qualified over `tables`: the target's, or none for `VALUES`) with
/// its function calls and CASE typed as a SELECT's are, so their values are
/// converted to their result types (see `functions::annotate`);
/// `subqueries` are the write's planned subqueries.
fn typed_write(e: &Expr, tables: &[BoundTable], subqueries: &[SubqueryPlan]) -> Expr {
    annotate(e, tables, &WriteTypes(subqueries))
}

/// The clustered key of a row in a table with a primary key.
pub(crate) fn pk_key(def: &TableDef, row: &[Value]) -> Vec<u8> {
    let values: Vec<Value> = def
        .primary_key
        .iter()
        .map(|&i| row.get(i).cloned().unwrap_or(Value::Null))
        .collect();
    encode_key(&values)
}

/// Encodes `row` and checks that it fits in one B+tree entry under `key`.
/// CREATE TABLE already bounds key length; the key check is defense in depth.
pub(crate) fn encode_checked(key: &[u8], row: &[Value]) -> Result<Vec<u8>> {
    if key.len() > MAX_KEY {
        return Err(Error::sql(
            1071,
            format!("Specified key was too long; max key length is {MAX_KEY} bytes"),
        ));
    }
    let bytes = encode_row(row);
    if key.len() + bytes.len() > MAX_ENTRY {
        return Err(row_too_large());
    }
    Ok(bytes)
}

/// The row of the delete-marked record under `key` that `txn` is about to
/// write over, if any: one it X-locks (`Txn::x_locks_record`, the
/// condition `BTree::try_insert_version` writes over a delete-marked
/// record on). The lock keeps that record as read here until the write:
/// nobody else may change it, and purge, which needs the same X lock,
/// can't remove it. A delete-marked record `txn` doesn't X-lock is not
/// read: `try_insert_version` won't write over it (it returns `Exists`),
/// and purge may remove it meanwhile, which turns the write into a fresh
/// insert with no dead row.
fn dead_row(txn: &Txn, tree: &BTree, key: &[u8], shape: &RowShape) -> Result<Option<Vec<Value>>> {
    match tree.latest(key)? {
        Some(l) if l.deleted && txn.x_locks_record(tree, key, l.trx) => {
            Ok(Some(decode_row(&l.row, shape)?))
        }
        _ => Ok(None),
    }
}

/// Delete-marks the live row under `key`.
fn delete_mark(tree: &mut BTree, txn: &Txn, key: &[u8]) -> Result<()> {
    if tree.delete_mark(txn, key)? {
        Ok(())
    } else {
        Err(Error::sql(1105, "Unknown error: row to delete is gone"))
    }
}

impl Shared {
    pub(crate) fn tree(&self, def: &TableDef) -> Result<BTree> {
        Ok(BTree::open(Arc::clone(&self.pool), def.tree_meta)?)
    }
}

/// The clustered key of `new`, a new version of the row stored under `key`:
/// its primary key, or `key` itself for a table with a hidden row id.
fn row_key(def: &TableDef, key: &[u8], new: &[Value]) -> Vec<u8> {
    if def.primary_key.is_empty() {
        key.to_vec()
    } else {
        pk_key(def, new)
    }
}

impl Exec<'_> {
    /// The latest version of the clustered record `key` of `def`'s table,
    /// decoded (the caller holds its X lock, so it stays so); `None` if it
    /// is delete-marked or gone. UPDATE and DELETE re-read each collected
    /// row with it before writing: a cascade earlier in the statement may
    /// have changed or deleted it.
    pub(crate) fn current_row(&self, def: &TableDef, key: &[u8]) -> Result<Option<Vec<Value>>> {
        match self.tree(def)?.latest(key)? {
            Some(l) if !l.deleted => Ok(Some(decode_row(&l.row, &RowShape::of(def))?)),
            _ => Ok(None),
        }
    }

    /// Deletes the row `row` stored under `key` (the caller holds its X
    /// lock): delete-marks it and leaves its index entries, noted for purge.
    pub(crate) fn delete_one(&self, def: &TableDef, key: &[u8], row: &[Value]) -> Result<()> {
        let mut tree = self.tree(def)?;
        delete_mark(&mut tree, self.txn()?, key)?;
        leave_entries(self, def, row, key, None)
    }

    /// Writes `new` over `old`, the row stored under `key` (the caller
    /// holds its X lock), as one row of UPDATE's phase 2: a new version
    /// when the clustered key stays, else a delete mark of `key` and an
    /// insert under the new key (`insert_row`); new index entries are
    /// added (checked under row locks) and the ones `new` lacks noted for
    /// purge.
    pub(crate) fn update_one(
        &self,
        def: &TableDef,
        key: &[u8],
        old: &[Value],
        new: &[Value],
    ) -> Result<()> {
        let new_key = row_key(def, key, new);
        let bytes = encode_checked(&new_key, new)?;
        let mut tree = self.tree(def)?;
        if new_key == key {
            tree.put_version(self.txn()?, key, &bytes)?;
            add_entries(self, def, &tree, new, key, Some(old))?;
            leave_entries(self, def, old, key, Some(new))
        } else {
            delete_mark(&mut tree, self.txn()?, key)?;
            self.insert_row(def, &mut tree, &new_key, new, &bytes)?;
            leave_entries(self, def, old, key, None)
        }
    }

    /// The foreign-key work of an UPDATE's row `old` once its new version
    /// `new` is written: its changed child columns are checked against
    /// their parents, then its changed referenced columns walk its
    /// children, the statement's table counting as updating.
    fn row_updated(&self, def: &TableDef, old: &[Value], new: &[Value]) -> Result<()> {
        self.check_parents_changed(def, new, old, None)?;
        self.on_parent_update(def, old, new, &mut Chain::for_update(&def.name))
    }

    /// Live rows (clustered key and decoded values, latest versions) of
    /// `def`'s table for which `selection` is TRUE, in clustered-key order:
    /// the current read of UPDATE and DELETE. Found through the access
    /// path `selection` allows (`choose_table_access`), X-locking what it
    /// scans (`locking_scan`); the whole clause is still evaluated on each
    /// row the path yields, its subqueries through `ctx`.
    fn matching(
        &self,
        def: &Arc<TableDef>,
        scope: &Scope,
        selection: Option<&Expr>,
        ctx: Option<&EvalCtx<'_>>,
    ) -> Result<Vec<(Vec<u8>, Vec<Value>)>> {
        let access = choose_table_access(&Estimator::new(self.shared), def, selection);
        let mut out = Vec::new();
        locking_scan(
            self,
            def,
            &access,
            LockMode::Exclusive,
            LockWaitPolicy::Wait,
            &mut |key, row| {
                let keep = match selection {
                    Some(cond) => is_true(&eval_ctx(cond, scope, &row, ctx)?),
                    None => true,
                };
                if !keep {
                    return Ok(ScanStep::Reject);
                }
                out.push((key.to_vec(), row));
                Ok(ScanStep::Keep)
            },
        )?;
        // An index scan yields rows in index order: row numbers in errors,
        // and which duplicate is reported first, follow the table's order.
        out.sort_by(|a, b| a.0.cmp(&b.0));
        Ok(out)
    }

    /// The next AUTO_INCREMENT value of `def`'s table, handed out for good
    /// (see `Counters`), for a row whose AUTO_INCREMENT column is NULL or 0
    /// (`explicit` None). An explicit value `v` hands out nothing (None)
    /// and moves the counter past it: `max(counter, v + 1)`.
    pub(crate) fn alloc_auto_inc(
        &self,
        def: &TableDef,
        explicit: Option<u64>,
    ) -> Result<Option<u64>> {
        Ok(self.with_counters(def, |c| match explicit {
            None => {
                let n = c.auto_inc;
                c.auto_inc = n.saturating_add(1);
                Some(n)
            }
            Some(v) => {
                c.auto_inc = c.auto_inc.max(v.saturating_add(1));
                None
            }
        }))
    }

    /// The next hidden row id of `def`'s table, handed out for good (see
    /// `Counters`); ERROR 1467 once the 6-byte ids run out.
    pub(crate) fn alloc_row_id(&self, def: &TableDef) -> Result<u64> {
        self.with_counters(def, |c| {
            if c.row_id >= ROW_ID_LIMIT {
                return Err(Error::sql(
                    1467,
                    "Failed to read auto-increment value from storage engine",
                ));
            }
            c.row_id += 1;
            Ok(c.row_id - 1)
        })
    }

    /// Writes `def`'s table's counters to its catalog entry, each the
    /// larger of the stored and the in-memory value, redo-only (not undone
    /// by any rollback). The entry is read again under the catalog mutex,
    /// so a stale `def` is never written. INSERT calls it before writing
    /// any row: a commit makes the log durable up to its commit record, so
    /// a committed row's values are below the counters recovery finds.
    pub(crate) fn persist_counters(&self, def: &TableDef) -> Result<()> {
        let mem = self.with_counters(def, |c| *c);
        let mut catalog = self.catalog();
        let Some(mut stored) = catalog.get(&def.name)? else {
            return Ok(());
        };
        if stored.tree_meta != def.tree_meta {
            return Ok(());
        }
        let auto_inc = stored.next_auto_inc.max(mem.auto_inc);
        let row_id = stored.next_row_id.max(mem.row_id);
        if (auto_inc, row_id) == (stored.next_auto_inc, stored.next_row_id) {
            return Ok(());
        }
        stored.next_auto_inc = auto_inc;
        stored.next_row_id = row_id;
        catalog.put(None, &stored)?;
        // Still under the catalog mutex: a miss can't cache an older entry
        // over this one.
        self.refresh_def(&stored);
        Ok(())
    }

    /// INSERT: `VALUES` rows (their subqueries planned and run through an
    /// `EvalCtx`, see `plan_write`), or the rows of an `INSERT ... SELECT`
    /// source, planned and run to completion first (`read_select`), so the
    /// rows it inserts never feed back into it. Either way the rows go
    /// through the same two-phase insert (`prepare_rows`, then
    /// `insert_row`).
    pub(crate) fn insert(&mut self, ins: &Insert) -> Result<QueryResult> {
        let def = self.lookup(names::local(&ins.table, &self.name)?)?;
        let targets: Vec<usize> = match &ins.columns {
            None => (0..def.columns.len()).collect(),
            Some(names) => {
                let mut targets = Vec::with_capacity(names.len());
                for name in names {
                    let i = def
                        .column_index(name)
                        .ok_or_else(|| unknown_column(name, FIELD_LIST))?;
                    if targets.contains(&i) {
                        return Err(Error::sql(1110, format!("Column '{name}' specified twice")));
                    }
                    targets.push(i);
                }
                targets
            }
        };
        let (prepared, first_generated) = match &ins.source {
            InsertSource::Select(sel) => {
                let sel = rewrite_session_exprs(sel, &self.session_ctx())?;
                let (rows, _) = self.read_select(&sel, Some(targets.len()))?;
                self.prepare_rows(&def, &targets, Supplied::Rows(rows), None)?
            }
            InsertSource::Values(rows) if !rows.iter().flatten().any(has_subquery) => {
                let rows: Vec<Vec<Expr>> = rows
                    .iter()
                    .map(|r| r.iter().map(|e| typed_write(e, &[], &[])).collect())
                    .collect();
                self.prepare_rows(&def, &targets, Supplied::Exprs(Cow::Owned(rows)), None)?
            }
            InsertSource::Values(rows) => {
                let exprs: Vec<(&Expr, &str)> =
                    rows.iter().flatten().map(|e| (e, FIELD_LIST)).collect();
                let w = self.plan_write(&ins.table, &def.name, &empty_scope(), &exprs)?;
                let mut bound = w.exprs.iter().map(|e| typed_write(e, &[], &w.subqueries));
                let rows: Vec<Vec<Expr>> = rows
                    .iter()
                    .map(|r| bound.by_ref().take(r.len()).collect())
                    .collect();
                let src = self.sources(w.mode, w.default)?;
                let ctx = EvalCtx::new(SubqueryRun::new(&w.subqueries), &src);
                self.prepare_rows(
                    &def,
                    &targets,
                    Supplied::Exprs(Cow::Owned(rows)),
                    Some(&ctx),
                )?
            }
        };
        let mut tree = self.tree(&def)?;

        // The counters reach the log before any row that holds their values.
        let auto = def.columns.iter().any(|c| c.auto_increment);
        if auto || def.primary_key.is_empty() {
            self.persist_counters(&def)?;
        }

        // Phase 2: write, checking keys under row locks.
        for (key, bytes, row) in &prepared {
            self.insert_row(&def, &mut tree, key, row, bytes)?;
            self.check_parents(&def, row, None)?;
        }
        if let Some(id) = first_generated {
            self.st.stmt_insert_id = id;
            self.st.last_insert_id = id;
        }
        let rows = prepared.len() as u64;
        self.note_changes(&def, rows);
        Ok(QueryResult::Affected { rows })
    }

    /// Phase 1 of INSERT: builds and checks every row of `supplied`, whose
    /// values go to the columns `targets` of `def`'s table (the others get
    /// their defaults), in order: each value is evaluated (a `VALUES`
    /// expression, its subqueries through `ctx`) and coerced, then the
    /// AUTO_INCREMENT value is handed out, NOT NULL checked, the key made
    /// and the row encoded; keys the statement's own rows repeat fail here,
    /// before any write. Returns each row's key, encoding and values, and
    /// the first AUTO_INCREMENT value generated (for `LAST_INSERT_ID()`).
    fn prepare_rows(
        &self,
        def: &TableDef,
        targets: &[usize],
        mut supplied: Supplied<'_>,
        ctx: Option<&EvalCtx<'_>>,
    ) -> Result<Prepared> {
        let auto = def.columns.iter().position(|c| c.auto_increment);
        let mut first_generated = None;
        let scope = empty_scope();
        let count = match &supplied {
            Supplied::Exprs(rows) => rows.len(),
            Supplied::Rows(rows) => rows.len(),
        };
        let mut prepared: Vec<(Vec<u8>, Vec<u8>, Vec<Value>)> = Vec::with_capacity(count);
        let mut batch_keys: HashSet<Vec<u8>> = HashSet::new();
        let mut batch_unique: Vec<HashSet<Vec<u8>>> = vec![HashSet::new(); def.indexes.len()];
        for r in 0..count {
            let rownum = r + 1;
            let mut row: Vec<Value> = def
                .columns
                .iter()
                .map(|c| c.default.clone().unwrap_or(Value::Null))
                .collect();
            let mut put = |i: usize, v: Value| -> Result<()> {
                if let (Some(slot), Some(col)) = (row.get_mut(i), def.columns.get(i)) {
                    *slot = coerce(v, &col.ty, &col.name, rownum)?;
                }
                Ok(())
            };
            match &mut supplied {
                Supplied::Exprs(rows) => {
                    let exprs = rows.get(r).map(Vec::as_slice).unwrap_or_default();
                    if exprs.len() != targets.len() {
                        return Err(column_count(rownum));
                    }
                    for (expr, &i) in exprs.iter().zip(targets) {
                        put(i, eval_ctx(expr, &scope, &[], ctx)?)?;
                    }
                }
                Supplied::Rows(rows) => {
                    let values = rows.get_mut(r).map(std::mem::take).unwrap_or_default();
                    for (v, &i) in values.into_iter().zip(targets) {
                        put(i, v)?;
                    }
                }
            }
            // Values are handed out for good, even if the statement fails.
            if let Some(a) = auto
                && let (Some(slot), Some(col)) = (row.get_mut(a), def.columns.get(a))
            {
                let explicit = match *slot {
                    Value::Null | Value::Int(0) => Some(None),
                    Value::Int(v) if v > 0 => Some(Some(v as u64)),
                    _ => None,
                };
                if let Some(explicit) = explicit
                    && let Some(n) = self.alloc_auto_inc(def, explicit)?
                {
                    first_generated.get_or_insert(n);
                    let n = i64::try_from(n).map_err(|_| out_of_range(&col.name, rownum))?;
                    *slot = coerce(Value::Int(n), &col.ty, &col.name, rownum)?;
                }
            }
            for (i, (v, col)) in row.iter().zip(&def.columns).enumerate() {
                if *v == Value::Null && !col.nullable {
                    // An omitted column got its default; NULL here means it
                    // has none (MySQL strict mode: 1364, not 1048).
                    if targets.contains(&i) {
                        return Err(cannot_be_null(&col.name));
                    }
                    return Err(Error::sql(
                        1364,
                        format!("Field '{}' doesn't have a default value", col.name),
                    ));
                }
            }
            let key = if def.primary_key.is_empty() {
                row_id_key(self.alloc_row_id(def)?)
            } else {
                pk_key(def, &row)
            };
            let bytes = encode_checked(&key, &row)?;
            // Duplicates within the statement fail here, before any write;
            // those of stored rows fail in `insert_row`.
            if !def.primary_key.is_empty() && batch_keys.contains(&key) {
                return Err(duplicate(def, &row));
            }
            for (idx, seen) in def.indexes.iter().zip(batch_unique.iter_mut()) {
                if !idx.unique {
                    continue;
                }
                let values = index_values(idx, &row);
                if !has_null(&values) && !seen.insert(encode_key(&values)) {
                    return Err(unique_violation(idx, &row));
                }
            }
            batch_keys.insert(key.clone());
            prepared.push((key, bytes, row));
        }
        Ok((prepared, first_generated))
    }

    /// Plans the subqueries of a write's expressions `exprs` (each with the
    /// clause its errors name), bound against `scope`, for a write to
    /// `target` as written (`table`, its table in the current database):
    /// - a subquery reading the target is ERROR 1093 (`refuse_target_read`;
    ///   one inside a derived table is not, the derived table being
    ///   materialized first);
    /// - the other databases the subqueries read are held (ERROR 1235 for a
    ///   lock clause over one), and planning sees them;
    /// - the subqueries are planned with the write's row as their outer
    ///   query (`plan_exprs`), then the reads prepared (`write_reads`).
    fn plan_write(
        &mut self,
        target: &TableName,
        table: &str,
        scope: &Scope,
        exprs: &[(&Expr, &str)],
    ) -> Result<WriteExprs> {
        self.refuse_target_read(target, table, exprs.iter().map(|(e, _)| *e))?;
        let sels: Vec<&Select> = exprs
            .iter()
            .flat_map(|(e, _)| subquery_selects(e))
            .collect();
        for sel in &sels {
            self.refuse_other_locking(sel)?;
            self.hold_others(sel)?;
        }
        let session = self.session_ctx();
        let est = Estimator::over(self.databases());
        let (exprs, subqueries) = plan_exprs(&est, scope, exprs, &|s: &Select| {
            rewrite_session_exprs(s, &session)
        })?;
        let (mode, default) = self.write_reads(&sels)?;
        Ok(WriteExprs {
            exprs,
            subqueries,
            mode,
            default,
        })
    }

    /// Inserts `row` (encoded `bytes`) under `key` of `tree`, `def`'s table,
    /// then its index entries (`add_entries`), checking for duplicates as
    /// it writes, through `BTree::try_insert_version` and the loop
    /// `TryInsert` requires:
    ///
    /// - `Exists(k)`: an S next-key lock on `k` (its writer, if active, is
    ///   waited for), then `k` is read again: live is ERROR 1062;
    ///   delete-marked takes an X record-only lock on it, to write over it;
    /// - `GapLocked(n)`: an X insert-intention lock on `n`.
    ///
    /// After each lock, whatever it returned, the insert is tried again.
    /// A key that held a delete-marked record: that row's entries the new
    /// row lacks are noted for purge (`dead_row`).
    pub(crate) fn insert_row(
        &self,
        def: &TableDef,
        tree: &mut BTree,
        key: &[u8],
        row: &[Value],
        bytes: &[u8],
    ) -> Result<()> {
        let shape = RowShape::of(def);
        loop {
            // Read only under this transaction's X lock on the record,
            // which keeps it as read until `try_insert_version` writes
            // over it (see `dead_row`).
            let dead = dead_row(self.txn()?, tree, key, &shape)?;
            match tree.try_insert_version(self.txn()?, key, bytes)? {
                TryInsert::Inserted => {
                    add_entries(self, def, tree, row, key, None)?;
                    if let Some(dead) = &dead {
                        leave_entries(self, def, dead, key, Some(row))?;
                    }
                    return Ok(());
                }
                TryInsert::Exists(k) => {
                    self.lock_row(
                        tree,
                        LockKey::Key(k.clone()),
                        LockMode::Shared,
                        LockKind::NextKey,
                        LockWaitPolicy::Wait,
                        Implicit::Record,
                    )?;
                    match tree.latest(&k)? {
                        Some(l) if !l.deleted => return Err(duplicate(def, row)),
                        Some(_) => {
                            self.lock_row(
                                tree,
                                LockKey::Key(k),
                                LockMode::Exclusive,
                                LockKind::RecordOnly,
                                LockWaitPolicy::Wait,
                                Implicit::Record,
                            )?;
                        }
                        // Removed while we waited (its insert rolled back).
                        None => {}
                    }
                }
                TryInsert::GapLocked(next) => {
                    self.lock_row(
                        tree,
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

    /// UPDATE. Expressions with subqueries are planned with the target's row
    /// as their outer query (`plan_write`) and run through an `EvalCtx`
    /// while the rows are found and the new values computed (phase 1),
    /// before anything is written.
    pub(crate) fn update(&mut self, upd: &Update) -> Result<QueryResult> {
        let def = self.lookup(names::local(&upd.table, &self.name)?)?;
        let scope = table_scope(&def, &self.name);
        let with_subqueries = upd.assignments.iter().any(|(_, e)| has_subquery(e))
            || upd.selection.as_ref().is_some_and(has_subquery);
        // Each target column, its expression qualified as it comes unless
        // `plan_write` binds the expressions below.
        let mut columns = Vec::with_capacity(upd.assignments.len());
        let mut qualified = Vec::with_capacity(upd.assignments.len());
        for (name, expr) in &upd.assignments {
            let i = def
                .column_index(name)
                .ok_or_else(|| unknown_column(name, FIELD_LIST))?;
            if !with_subqueries {
                qualified.push(qualify(expr, &scope, FIELD_LIST)?);
            }
            columns.push(i);
        }
        // Qualified: the access path and the scan see the table's label.
        let (sets, cond, write): (Vec<Expr>, Option<Expr>, Option<WriteExprs>) = if with_subqueries
        {
            let mut exprs: Vec<(&Expr, &str)> = upd
                .assignments
                .iter()
                .map(|(_, e)| (e, FIELD_LIST))
                .collect();
            exprs.extend(upd.selection.iter().map(|c| (c, WHERE_CLAUSE)));
            let mut w = self.plan_write(&upd.table, &def.name, &scope, &exprs)?;
            let cond = upd.selection.as_ref().and_then(|_| w.exprs.pop());
            (std::mem::take(&mut w.exprs), cond, Some(w))
        } else {
            let cond = upd
                .selection
                .as_ref()
                .map(|c| qualify(c, &scope, WHERE_CLAUSE))
                .transpose()?;
            (qualified, cond, None)
        };
        let tables = [target_table(&def)];
        let subqueries = write.as_ref().map_or(&[][..], |w| &w.subqueries);
        let sets: Vec<Expr> = sets
            .iter()
            .map(|e| typed_write(e, &tables, subqueries))
            .collect();
        let cond = cond.map(|c| typed_write(&c, &tables, subqueries));
        let mut tree = self.tree(&def)?;

        // Phase 1: compute every changed row; expressions see the old row.
        // Each change is (old key, new key, encoded new row, new row, old
        // row).
        let mut changes = Vec::new();
        {
            let src = match &write {
                Some(w) => Some(self.sources(w.mode.clone(), w.default)?),
                None => None,
            };
            let ctx = write
                .as_ref()
                .zip(src.as_ref())
                .map(|(w, src)| EvalCtx::new(SubqueryRun::new(&w.subqueries), src));
            let ctx = ctx.as_ref();
            let matches = self.matching(&def, &scope, cond.as_ref(), ctx)?;
            for (r, (key, _)) in matches.into_iter().enumerate() {
                let rownum = r + 1;
                // Re-read under the X lock `matching` took (see `current_row`).
                let Some(old) = self.current_row(&def, &key)? else {
                    continue;
                };
                let mut new = old.clone();
                for (&i, expr) in columns.iter().zip(&sets) {
                    let v = eval_ctx(expr, &scope, &old, ctx)?;
                    if let (Some(slot), Some(col)) = (new.get_mut(i), def.columns.get(i)) {
                        let v = coerce(v, &col.ty, &col.name, rownum)?;
                        if v == Value::Null && !col.nullable {
                            return Err(cannot_be_null(&col.name));
                        }
                        *slot = v;
                    }
                }
                if new == old {
                    continue;
                }
                let new_key = row_key(&def, &key, &new);
                let bytes = encode_checked(&new_key, &new)?;
                changes.push((key, new_key, bytes, new, old));
            }
        }

        // Keys the new rows repeat among themselves fail here, before any
        // write. Keys of other rows are checked as they are written
        // (`insert_row`, `add_entries`), under row locks, as INSERT's are.
        let mut seen: HashSet<&[u8]> = HashSet::new();
        for (_, new_key, _, new, _) in &changes {
            if !seen.insert(new_key.as_slice()) {
                return Err(duplicate(&def, new));
            }
        }
        for idx in def.indexes.iter().filter(|i| i.unique) {
            let mut seen_values: HashSet<Vec<u8>> = HashSet::new();
            for (_, _, _, new, _) in &changes {
                let values = index_values(idx, new);
                if !has_null(&values) && !seen_values.insert(encode_key(&values)) {
                    return Err(unique_violation(idx, new));
                }
            }
        }

        // Phase 2, in this order, so that a value or key another changed
        // row gives up is free when it is checked:
        // 1. delete-mark moved rows' old keys;
        // 2. write the new version of every row that keeps its key (its X
        //    lock is held);
        // 3. insert every moved row under its new key with its entries
        //    (`insert_row`: duplicate checks, insert-intention locks, and
        //    the entries of a delete-marked record it writes over noted for
        //    purge);
        // 4. add the new entries of the rows that kept their key.
        // Each row's entries its new version no longer has are noted for
        // purge once that row is written (3 or 4), after its version write.
        // `update_one` is the same write for one row. Then, still in 3 or 4,
        // its foreign keys are checked and its children walked
        // (`row_updated`), seeing the rows written before it.
        for (old_key, new_key, _, _, _) in &changes {
            if new_key != old_key {
                delete_mark(&mut tree, self.txn()?, old_key)?;
            }
        }
        for (old_key, new_key, bytes, _, _) in &changes {
            if new_key == old_key {
                tree.put_version(self.txn()?, new_key, bytes)?;
            }
        }
        for (old_key, new_key, bytes, new, old) in &changes {
            if new_key != old_key {
                self.insert_row(&def, &mut tree, new_key, new, bytes)?;
                leave_entries(self, &def, old, old_key, None)?;
                self.row_updated(&def, old, new)?;
            }
        }
        for (old_key, new_key, _, new, old) in &changes {
            if new_key == old_key {
                add_entries(self, &def, &tree, new, new_key, Some(old))?;
                leave_entries(self, &def, old, old_key, Some(new))?;
                self.row_updated(&def, old, new)?;
            }
        }
        let rows = changes.len() as u64;
        self.note_changes(&def, rows);
        Ok(QueryResult::Affected { rows })
    }

    /// DELETE; subqueries in its `WHERE` as in `update`.
    pub(crate) fn delete(&mut self, del: &Delete) -> Result<QueryResult> {
        let def = self.lookup(names::local(&del.table, &self.name)?)?;
        let scope = table_scope(&def, &self.name);
        let doomed = match &del.selection {
            Some(c) if has_subquery(c) => {
                let w = self.plan_write(&del.table, &def.name, &scope, &[(c, WHERE_CLAUSE)])?;
                let src = self.sources(w.mode, w.default)?;
                let ctx = EvalCtx::new(SubqueryRun::new(&w.subqueries), &src);
                let cond = w
                    .exprs
                    .first()
                    .map(|c| typed_write(c, &[target_table(&def)], &w.subqueries));
                self.matching(&def, &scope, cond.as_ref(), Some(&ctx))?
            }
            selection => {
                let cond = selection
                    .as_ref()
                    .map(|c| qualify(c, &scope, WHERE_CLAUSE))
                    .transpose()?
                    .map(|c| typed_write(&c, &[target_table(&def)], &[]));
                self.matching(&def, &scope, cond.as_ref(), None)?
            }
        };
        let mut rows = 0;
        for (key, _) in &doomed {
            // Re-read under the X lock `matching` took: a row already gone
            // is skipped, a changed one deleted as it is now.
            let Some(row) = self.current_row(&def, key)? else {
                continue;
            };
            self.delete_one(&def, key, &row)?;
            self.on_parent_delete(&def, &row, &mut Chain::for_delete())?;
            rows += 1;
        }
        self.note_changes(&def, rows);
        Ok(QueryResult::Affected { rows })
    }
}

#[cfg(test)]
mod tests {
    use super::encode_checked;
    use crate::database::{Database, QueryResult};
    use crate::test_util::tmp;
    use crate::value::Value;

    #[test]
    fn key_too_long_rejected_before_write() {
        let row = [Value::Int(1)];
        // A 1024-byte key with a small row fits the B+tree.
        assert!(encode_checked(&[0u8; 1024], &row).is_ok());
        assert_eq!(
            encode_checked(&[0u8; 1025], &row).unwrap_err().to_string(),
            "ERROR 1071: Specified key was too long; max key length is 1024 bytes"
        );
    }

    fn t(s: &str) -> Value {
        Value::Text(s.to_string())
    }

    fn i(n: i64) -> Value {
        Value::Int(n)
    }

    fn one(db: &mut Database, sql: &str) -> QueryResult {
        let mut r = db.execute(sql).unwrap();
        assert_eq!(r.len(), 1);
        r.pop().unwrap()
    }

    fn rows(db: &mut Database, sql: &str) -> Vec<Vec<Value>> {
        match one(db, sql) {
            QueryResult::Rows { rows, .. } => rows,
            other => panic!("expected rows, got {other:?}"),
        }
    }

    fn affected(db: &mut Database, sql: &str) -> u64 {
        match one(db, sql) {
            QueryResult::Affected { rows } => rows,
            other => panic!("expected affected, got {other:?}"),
        }
    }

    fn err(db: &mut Database, sql: &str) -> String {
        db.execute(sql).unwrap_err().to_string()
    }

    fn ids(db: &mut Database, sql: &str) -> Vec<Value> {
        rows(db, sql).into_iter().map(|r| r[0].clone()).collect()
    }

    fn names(v: &[&str]) -> Vec<String> {
        v.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn insert_select_roundtrip() {
        let (_g, p) = tmp();
        let mut db = Database::open(&p).unwrap();
        db.execute("CREATE TABLE t (id INT PRIMARY KEY, name VARCHAR(10), score DOUBLE)")
            .unwrap();
        assert_eq!(
            affected(
                &mut db,
                "INSERT INTO t VALUES (2, 'b', 1.5), (1, 'a', NULL)"
            ),
            2
        );
        let all = vec![
            vec![i(1), t("a"), Value::Null],
            vec![i(2), t("b"), Value::Double(1.5)],
        ];
        assert_eq!(
            one(&mut db, "SELECT * FROM t"),
            QueryResult::Rows {
                columns: names(&["id", "name", "score"]),
                rows: all.clone(),
            }
        );
        assert_eq!(rows(&mut db, "SELECT T.* FROM t"), all);
        assert_eq!(
            one(&mut db, "SELECT 'k', id FROM t WHERE id = 1"),
            QueryResult::Rows {
                columns: names(&["k", "id"]),
                rows: vec![vec![t("k"), i(1)]],
            }
        );
        assert_eq!(
            one(&mut db, "SELECT name, id * 2 AS d FROM T"),
            QueryResult::Rows {
                columns: names(&["name", "d"]),
                rows: vec![vec![t("a"), i(2)], vec![t("b"), i(4)]],
            }
        );
        assert_eq!(
            err(&mut db, "SELECT x FROM t"),
            "ERROR 1054: Unknown column 'x' in 'field list'"
        );
        assert_eq!(
            err(&mut db, "SELECT * FROM t WHERE y = 1"),
            "ERROR 1054: Unknown column 'y' in 'where clause'"
        );
        assert_eq!(
            err(&mut db, "SELECT u.* FROM t"),
            "ERROR 1051: Unknown table 'u'"
        );
        assert_eq!(
            err(&mut db, "SELECT * FROM nope"),
            format!("ERROR 1146: Table '{}.nope' doesn't exist", db.shared.name)
        );
        assert_eq!(
            err(&mut db, "INSERT INTO t VALUES (1, 'z', 0)"),
            "ERROR 1062: Duplicate entry '1' for key 'PRIMARY'"
        );
        assert_eq!(
            err(&mut db, "INSERT INTO t VALUES (5, 'x', 0), (5, 'y', 0)"),
            "ERROR 1062: Duplicate entry '5' for key 'PRIMARY'"
        );
        assert_eq!(rows(&mut db, "SELECT * FROM t"), all);

        // Composite keys name every key value.
        db.execute("CREATE TABLE c (a INT, b VARCHAR(5), PRIMARY KEY (a, b))")
            .unwrap();
        db.execute("INSERT INTO c VALUES (1, 'a')").unwrap();
        assert_eq!(
            err(&mut db, "INSERT INTO c VALUES (1, 'a')"),
            "ERROR 1062: Duplicate entry '1-a' for key 'PRIMARY'"
        );
    }

    #[test]
    fn select_without_from() {
        let (_g, p) = tmp();
        let mut db = Database::open(&p).unwrap();
        assert_eq!(
            one(&mut db, "SELECT 1+1, 'a'"),
            QueryResult::Rows {
                columns: names(&["1+1", "a"]),
                rows: vec![vec![i(2), t("a")]],
            }
        );
        // Only a bare string literal shows its value; an alias still wins.
        assert_eq!(
            one(&mut db, "SELECT \"dq\", 'x' AS y, 'a' = 'a', ''"),
            QueryResult::Rows {
                columns: names(&["dq", "y", "'a' = 'a'", ""]),
                rows: vec![vec![t("dq"), t("x"), i(1), t("")]],
            }
        );
        assert_eq!(err(&mut db, "SELECT *"), "ERROR 1096: No tables used");
        assert_eq!(
            err(&mut db, "SELECT x"),
            "ERROR 1054: Unknown column 'x' in 'field list'"
        );
    }

    #[test]
    fn auto_increment() {
        let (_g, p) = tmp();
        let mut db = Database::open(&p).unwrap();
        db.execute("CREATE TABLE a (id INT AUTO_INCREMENT PRIMARY KEY, v TEXT)")
            .unwrap();
        db.execute("INSERT INTO a (v) VALUES ('x')").unwrap();
        db.execute("INSERT INTO a VALUES (NULL, 'y')").unwrap();
        assert_eq!(ids(&mut db, "SELECT id FROM a"), vec![i(1), i(2)]);
        db.execute("INSERT INTO a VALUES (10, 'z')").unwrap();
        db.close().unwrap();
        let mut db = Database::open(&p).unwrap();
        db.execute("INSERT INTO a (v) VALUES ('w')").unwrap();
        db.execute("INSERT INTO a VALUES (0, 'q')").unwrap();
        // An explicit value below the counter does not move it.
        db.execute("INSERT INTO a VALUES (5, 'r')").unwrap();
        db.execute("INSERT INTO a (v) VALUES ('s')").unwrap();
        assert_eq!(
            ids(&mut db, "SELECT id FROM a"),
            vec![i(1), i(2), i(5), i(10), i(11), i(12), i(13)]
        );
        // A failed statement consumes the values it took (MySQL): the NULL
        // got 14 before the duplicate failed the statement.
        assert!(
            db.execute("INSERT INTO a VALUES (NULL, 'k'), (1, 'dup')")
                .is_err()
        );
        db.execute("INSERT INTO a (v) VALUES ('m')").unwrap();
        assert_eq!(
            rows(&mut db, "SELECT id FROM a WHERE v = 'm'"),
            vec![vec![i(15)]]
        );
        db.close().unwrap();
    }

    #[test]
    fn hidden_row_id_table() {
        let (_g, p) = tmp();
        let mut db = Database::open(&p).unwrap();
        db.execute("CREATE TABLE h (x INT, y TEXT)").unwrap();
        assert_eq!(
            affected(&mut db, "INSERT INTO h VALUES (3, 'c'), (1, 'a'), (3, 'c')"),
            3
        );
        assert_eq!(
            rows(&mut db, "SELECT * FROM h"),
            vec![vec![i(3), t("c")], vec![i(1), t("a")], vec![i(3), t("c")]]
        );
        // UPDATE keeps each row's key, so the order is unchanged.
        assert_eq!(affected(&mut db, "UPDATE h SET y = 'z' WHERE x = 1"), 1);
        db.close().unwrap();
        let mut db = Database::open(&p).unwrap();
        db.execute("INSERT INTO h VALUES (0, 'd')").unwrap();
        assert_eq!(
            rows(&mut db, "SELECT * FROM h"),
            vec![
                vec![i(3), t("c")],
                vec![i(1), t("z")],
                vec![i(3), t("c")],
                vec![i(0), t("d")]
            ]
        );
        db.close().unwrap();
    }

    #[test]
    fn where_filters() {
        let (_g, p) = tmp();
        let mut db = Database::open(&p).unwrap();
        db.execute("CREATE TABLE t (id INT PRIMARY KEY, v INT)")
            .unwrap();
        db.execute("INSERT INTO t VALUES (1, 10), (2, NULL), (3, 30), (4, 40), (5, 50)")
            .unwrap();
        assert_eq!(
            ids(&mut db, "SELECT id FROM t WHERE id > 2 AND id <> 4"),
            vec![i(3), i(5)]
        );
        assert!(rows(&mut db, "SELECT id FROM t WHERE v = NULL").is_empty());
        assert_eq!(ids(&mut db, "SELECT id FROM t WHERE v IS NULL"), vec![i(2)]);
        assert_eq!(
            ids(&mut db, "SELECT id FROM t WHERE v BETWEEN 20 AND 40"),
            vec![i(3), i(4)]
        );
    }

    #[test]
    fn long_operator_chains() {
        let (_g, p) = tmp();
        let mut db = Database::open(&p).unwrap();
        db.execute("CREATE TABLE t (id INT PRIMARY KEY)").unwrap();
        db.execute("INSERT INTO t VALUES (1), (250), (500), (501)")
            .unwrap();
        let terms: Vec<String> = (1..=500).map(|n| format!("id={n}")).collect();
        let sql = format!("SELECT id FROM t WHERE {}", terms.join(" OR "));
        assert_eq!(ids(&mut db, &sql), vec![i(1), i(250), i(500)]);
        let e = err(&mut db, &format!("SELECT 1{}", "+1".repeat(5000)));
        assert!(e.starts_with("ERROR 1064: "), "{e}");
    }

    #[test]
    fn update_changes_pk() {
        let (_g, p) = tmp();
        let mut db = Database::open(&p).unwrap();
        db.execute("CREATE TABLE t (id INT PRIMARY KEY, v INT)")
            .unwrap();
        db.execute("INSERT INTO t VALUES (1, 10), (2, 20), (3, 30)")
            .unwrap();
        assert_eq!(affected(&mut db, "UPDATE t SET id = id + 10"), 3);
        assert_eq!(
            rows(&mut db, "SELECT * FROM t"),
            vec![vec![i(11), i(10)], vec![i(12), i(20)], vec![i(13), i(30)]]
        );
        // Keys that collide only with keys being moved away are fine.
        assert_eq!(affected(&mut db, "UPDATE t SET id = id + 1"), 3);
        assert_eq!(ids(&mut db, "SELECT id FROM t"), vec![i(12), i(13), i(14)]);
        // A moved row may take a key another changed row is vacating.
        assert_eq!(affected(&mut db, "UPDATE t SET id = id - 1, v = v + 1"), 3);
        assert_eq!(
            rows(&mut db, "SELECT * FROM t"),
            vec![vec![i(11), i(11)], vec![i(12), i(21)], vec![i(13), i(31)]]
        );
    }

    #[test]
    fn update_pk_conflict_changes_nothing() {
        let (_g, p) = tmp();
        let mut db = Database::open(&p).unwrap();
        db.execute("CREATE TABLE t (id INT PRIMARY KEY, v INT)")
            .unwrap();
        db.execute("INSERT INTO t VALUES (1, 10), (2, 20), (3, 30)")
            .unwrap();
        let before = rows(&mut db, "SELECT * FROM t");
        assert_eq!(
            err(&mut db, "UPDATE t SET id = 2, v = 0 WHERE id = 1"),
            "ERROR 1062: Duplicate entry '2' for key 'PRIMARY'"
        );
        assert_eq!(
            err(&mut db, "UPDATE t SET id = 5, v = 0"),
            "ERROR 1062: Duplicate entry '5' for key 'PRIMARY'"
        );
        // Key 3 belongs to a row that is not changing.
        assert_eq!(
            err(&mut db, "UPDATE t SET id = 3 WHERE id = 1"),
            "ERROR 1062: Duplicate entry '3' for key 'PRIMARY'"
        );
        assert_eq!(rows(&mut db, "SELECT * FROM t"), before);
    }

    #[test]
    fn update_counts_changed_rows_only() {
        let (_g, p) = tmp();
        let mut db = Database::open(&p).unwrap();
        db.execute("CREATE TABLE t (id INT PRIMARY KEY, v INT)")
            .unwrap();
        db.execute("INSERT INTO t VALUES (1, 10), (2, 20), (3, 10)")
            .unwrap();
        assert_eq!(affected(&mut db, "UPDATE t SET v = 10"), 1);
        assert_eq!(affected(&mut db, "UPDATE t SET v = v WHERE id = 1"), 0);
        assert_eq!(affected(&mut db, "UPDATE t SET v = 7 WHERE id >= 2"), 2);
        assert_eq!(
            rows(&mut db, "SELECT v FROM t"),
            vec![vec![i(10)], vec![i(7)], vec![i(7)]]
        );
        assert_eq!(
            err(&mut db, "UPDATE t SET zz = 1"),
            "ERROR 1054: Unknown column 'zz' in 'field list'"
        );
        assert_eq!(
            err(&mut db, "UPDATE t SET v = 1 WHERE zz = 1"),
            "ERROR 1054: Unknown column 'zz' in 'where clause'"
        );
    }

    #[test]
    fn delete_where() {
        let (_g, p) = tmp();
        let mut db = Database::open(&p).unwrap();
        db.execute("CREATE TABLE t (id INT PRIMARY KEY)").unwrap();
        db.execute("INSERT INTO t VALUES (1), (2), (3), (4)")
            .unwrap();
        assert_eq!(
            err(&mut db, "DELETE FROM t WHERE nope = 1"),
            "ERROR 1054: Unknown column 'nope' in 'where clause'"
        );
        assert_eq!(affected(&mut db, "DELETE FROM t WHERE id % 2 = 0"), 2);
        assert_eq!(ids(&mut db, "SELECT id FROM t"), vec![i(1), i(3)]);
        assert_eq!(affected(&mut db, "DELETE FROM t"), 2);
        assert!(rows(&mut db, "SELECT * FROM t").is_empty());
    }

    #[test]
    fn not_null_and_defaults() {
        let (_g, p) = tmp();
        let mut db = Database::open(&p).unwrap();
        db.execute(
            "CREATE TABLE n (id INT PRIMARY KEY, a VARCHAR(5) NOT NULL DEFAULT 'dflt', \
             b INT DEFAULT 7, c INT, d INT NOT NULL)",
        )
        .unwrap();
        db.execute("INSERT INTO n (id, d) VALUES (1, 0)").unwrap();
        assert_eq!(
            rows(&mut db, "SELECT * FROM n"),
            vec![vec![i(1), t("dflt"), i(7), Value::Null, i(0)]]
        );
        assert_eq!(
            err(&mut db, "INSERT INTO n (id) VALUES (2)"),
            "ERROR 1364: Field 'd' doesn't have a default value"
        );
        assert_eq!(
            err(&mut db, "INSERT INTO n (id, d) VALUES (2, NULL)"),
            "ERROR 1048: Column 'd' cannot be null"
        );
        assert_eq!(
            err(&mut db, "INSERT INTO n (id, a, d) VALUES (3, NULL, 1)"),
            "ERROR 1048: Column 'a' cannot be null"
        );
        assert_eq!(
            err(&mut db, "UPDATE n SET a = NULL"),
            "ERROR 1048: Column 'a' cannot be null"
        );
        assert_eq!(
            err(&mut db, "INSERT INTO n (id, zz) VALUES (4, 1)"),
            "ERROR 1054: Unknown column 'zz' in 'field list'"
        );
        assert_eq!(
            err(&mut db, "INSERT INTO n (id, d) VALUES (5, id)"),
            "ERROR 1054: Unknown column 'id' in 'field list'"
        );
        assert_eq!(
            err(&mut db, "INSERT INTO n (id, d, D) VALUES (6, 1, 2)"),
            "ERROR 1110: Column 'D' specified twice"
        );
        assert_eq!(rows(&mut db, "SELECT id FROM n"), vec![vec![i(1)]]);
    }

    /// INSERT ... SELECT reports the rows inserted and sets
    /// `LAST_INSERT_ID()` as VALUES does.
    #[test]
    fn insert_select_affected_rows() {
        let (_g, p) = tmp();
        let mut db = Database::open(&p).unwrap();
        db.execute(
            "CREATE TABLE s (a INT); INSERT INTO s VALUES (1), (2), (3); \
             CREATE TABLE t (id INT PRIMARY KEY AUTO_INCREMENT, a INT)",
        )
        .unwrap();
        assert_eq!(affected(&mut db, "INSERT INTO t (a) SELECT a FROM s"), 3);
        assert_eq!(rows(&mut db, "SELECT LAST_INSERT_ID()"), vec![vec![i(1)]]);
        assert_eq!(
            affected(&mut db, "INSERT INTO t (a) SELECT a FROM s WHERE a > 9"),
            0
        );
        assert_eq!(
            affected(&mut db, "INSERT INTO t (a) VALUES ((SELECT MAX(a) FROM s))"),
            1
        );
        assert_eq!(rows(&mut db, "SELECT LAST_INSERT_ID()"), vec![vec![i(4)]]);
        assert_eq!(
            affected(&mut db, "UPDATE t SET a = 0 WHERE a IN (SELECT a FROM s)"),
            4
        );
        assert_eq!(
            affected(&mut db, "DELETE FROM t WHERE id > (SELECT COUNT(*) FROM s)"),
            1
        );
        assert_eq!(ids(&mut db, "SELECT id FROM t"), vec![i(1), i(2), i(3)]);
    }

    #[test]
    fn column_count_mismatch() {
        let (_g, p) = tmp();
        let mut db = Database::open(&p).unwrap();
        db.execute("CREATE TABLE c (a INT, b INT)").unwrap();
        assert_eq!(
            err(&mut db, "INSERT INTO c VALUES (1)"),
            "ERROR 1136: Column count doesn't match value count at row 1"
        );
        assert_eq!(
            err(&mut db, "INSERT INTO c (a) VALUES (1), (2, 3)"),
            "ERROR 1136: Column count doesn't match value count at row 2"
        );
        assert!(rows(&mut db, "SELECT * FROM c").is_empty());
    }

    #[test]
    fn row_too_large() {
        let (_g, p) = tmp();
        let mut db = Database::open(&p).unwrap();
        db.execute("CREATE TABLE r (a TEXT, b TEXT)").unwrap();
        // Key 6 bytes + row (2 count + 1 bitmap + 4 length + n) = n + 13.
        let fits = "x".repeat(3987);
        let over = "x".repeat(3988);
        db.execute(&format!("INSERT INTO r (a) VALUES ('{fits}')"))
            .unwrap();
        let e = err(
            &mut db,
            &format!("INSERT INTO r (a) VALUES ('ok'), ('{over}')"),
        );
        assert_eq!(
            e,
            "ERROR 1118: Row size too large. The maximum row size for the used table type is 4000 bytes"
        );
        assert_eq!(rows(&mut db, "SELECT * FROM r").len(), 1);
        assert_eq!(err(&mut db, &format!("UPDATE r SET b = '{over}'")), e);
    }

    fn check(db: &Database, table: &str) {
        crate::index::check_indexes(db, table).unwrap();
    }

    #[test]
    fn insert_maintains_indexes() {
        let (_g, p) = tmp();
        let mut db = Database::open(&p).unwrap();
        db.execute("CREATE TABLE t (id INT PRIMARY KEY, email VARCHAR(10), n INT, KEY (n))")
            .unwrap();
        db.execute("INSERT INTO t VALUES (1, 'a@x', 5), (2, 'b@x', 5), (3, NULL, 7)")
            .unwrap();
        check(&db, "t");
        assert_eq!(
            ids(&mut db, "SELECT id FROM t WHERE n = 5"),
            vec![i(1), i(2)]
        );
    }

    #[test]
    fn unique_insert_conflict_changes_nothing() {
        let (_g, p) = tmp();
        let mut db = Database::open(&p).unwrap();
        db.execute("CREATE TABLE t (id INT PRIMARY KEY, email VARCHAR(10), UNIQUE (email))")
            .unwrap();
        db.execute("INSERT INTO t VALUES (1, 'a@x')").unwrap();
        assert_eq!(
            err(
                &mut db,
                "INSERT INTO t VALUES (2, 'b@x'), (3, 'c@x'), (4, 'a@x')"
            ),
            "ERROR 1062: Duplicate entry 'a@x' for key 'email'"
        );
        assert_eq!(ids(&mut db, "SELECT id FROM t"), vec![i(1)]);
        check(&db, "t");
    }

    #[test]
    fn unique_within_statement() {
        let (_g, p) = tmp();
        let mut db = Database::open(&p).unwrap();
        db.execute("CREATE TABLE t (id INT PRIMARY KEY, email VARCHAR(10) UNIQUE)")
            .unwrap();
        assert_eq!(
            err(&mut db, "INSERT INTO t VALUES (1, 'a'), (2, 'a')"),
            "ERROR 1062: Duplicate entry 'a' for key 'email'"
        );
        assert!(rows(&mut db, "SELECT * FROM t").is_empty());
        check(&db, "t");
    }

    #[test]
    fn nulls_do_not_conflict() {
        let (_g, p) = tmp();
        let mut db = Database::open(&p).unwrap();
        db.execute("CREATE TABLE t (id INT PRIMARY KEY, u INT UNIQUE)")
            .unwrap();
        assert_eq!(
            affected(&mut db, "INSERT INTO t VALUES (1, NULL), (2, NULL)"),
            2
        );
        check(&db, "t");
    }

    #[test]
    fn multi_column_duplicate_text() {
        let (_g, p) = tmp();
        let mut db = Database::open(&p).unwrap();
        db.execute(
            "CREATE TABLE t (id INT PRIMARY KEY, a INT, b VARCHAR(5), UNIQUE KEY ab (a, b))",
        )
        .unwrap();
        db.execute("INSERT INTO t VALUES (1, 1, 'x'), (2, 1, 'y')")
            .unwrap();
        assert_eq!(
            err(&mut db, "INSERT INTO t VALUES (3, 1, 'x')"),
            "ERROR 1062: Duplicate entry '1-x' for key 'ab'"
        );
        check(&db, "t");
    }

    #[test]
    fn update_swap_succeeds() {
        let (_g, p) = tmp();
        let mut db = Database::open(&p).unwrap();
        db.execute("CREATE TABLE t (id INT PRIMARY KEY, u INT UNIQUE)")
            .unwrap();
        db.execute("INSERT INTO t VALUES (1, 1), (2, 2)").unwrap();
        assert_eq!(affected(&mut db, "UPDATE t SET u = 3 - u"), 2);
        assert_eq!(
            rows(&mut db, "SELECT id, u FROM t"),
            vec![vec![i(1), i(2)], vec![i(2), i(1)]]
        );
        check(&db, "t");
    }

    #[test]
    fn update_conflict_changes_nothing() {
        let (_g, p) = tmp();
        let mut db = Database::open(&p).unwrap();
        db.execute("CREATE TABLE t (id INT PRIMARY KEY, u INT UNIQUE)")
            .unwrap();
        db.execute("INSERT INTO t VALUES (1, 1), (2, 2), (3, 3)")
            .unwrap();
        let before = rows(&mut db, "SELECT * FROM t");
        // Hits a row that is not being updated.
        assert_eq!(
            err(&mut db, "UPDATE t SET u = 3 WHERE id = 1"),
            "ERROR 1062: Duplicate entry '3' for key 'u'"
        );
        // New values repeat each other.
        assert_eq!(
            err(&mut db, "UPDATE t SET u = 9 WHERE id < 3"),
            "ERROR 1062: Duplicate entry '9' for key 'u'"
        );
        assert_eq!(rows(&mut db, "SELECT * FROM t"), before);
        check(&db, "t");
    }

    #[test]
    fn pk_change_moves_index_entries() {
        let (_g, p) = tmp();
        let mut db = Database::open(&p).unwrap();
        db.execute("CREATE TABLE t (id INT PRIMARY KEY, v INT, KEY (v))")
            .unwrap();
        db.execute("INSERT INTO t VALUES (1, 10), (2, 10), (3, 30)")
            .unwrap();
        assert_eq!(affected(&mut db, "UPDATE t SET id = id + 10"), 3);
        check(&db, "t");
        assert_eq!(
            ids(&mut db, "SELECT id FROM t WHERE v = 10"),
            vec![i(11), i(12)]
        );
    }

    #[test]
    fn delete_removes_entries() {
        let (_g, p) = tmp();
        let mut db = Database::open(&p).unwrap();
        db.execute("CREATE TABLE t (id INT PRIMARY KEY, v INT UNIQUE, w INT, KEY (w))")
            .unwrap();
        db.execute("INSERT INTO t VALUES (1, 1, 1), (2, 2, 1), (3, 3, 2)")
            .unwrap();
        assert_eq!(affected(&mut db, "DELETE FROM t WHERE w = 1"), 2);
        check(&db, "t");
        // The unique value is free again.
        db.execute("INSERT INTO t VALUES (4, 1, 9)").unwrap();
        check(&db, "t");
    }

    #[test]
    fn hidden_row_id_index() {
        let (_g, p) = tmp();
        let mut db = Database::open(&p).unwrap();
        db.execute("CREATE TABLE h (a INT, b INT, KEY (b))")
            .unwrap();
        db.execute("INSERT INTO h VALUES (1, 5), (2, 5), (3, 6)")
            .unwrap();
        check(&db, "h");
        assert_eq!(affected(&mut db, "UPDATE h SET b = 6 WHERE a = 1"), 1);
        check(&db, "h");
        assert_eq!(affected(&mut db, "DELETE FROM h WHERE b = 5"), 1);
        check(&db, "h");
        assert_eq!(
            ids(&mut db, "SELECT a FROM h WHERE b = 6"),
            vec![i(1), i(3)]
        );
    }
}
