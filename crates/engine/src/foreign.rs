//! Foreign keys: the rules checked when one is created, generated names,
//! the index lookups they need, the clause text that error messages and
//! `SHOW CREATE TABLE` share, the check of child rows against their parents
//! and the parent-side walk (restrict, cascade, set null).

use std::ops::Bound;
use std::sync::Arc;

use rustql_sql::{DataType, LockWaitPolicy, RefAction};
use rustql_storage::{LockMode, ReadMode};

use crate::catalog::{ForeignKeyDef, TableDef};
use crate::encoding::{RowShape, decode_row};
use crate::error::{Error, Result};
use crate::locking_scan::{ScanStep, locking_scan};
use crate::query::access::{Access, index_access};
use crate::query::plan::IndexChoice;
use crate::session::Exec;
use crate::types::coerce;
use crate::value::Value;

/// `name` in backquotes, a backquote inside doubled.
pub(crate) fn quote_ident(name: &str) -> String {
    format!("`{}`", name.replace('`', "``"))
}

pub(crate) fn quote_list<'a>(names: impl Iterator<Item = &'a str>) -> String {
    names.map(quote_ident).collect::<Vec<_>>().join(",")
}

fn action_text(a: RefAction) -> Option<&'static str> {
    match a {
        RefAction::Restrict => Some("RESTRICT"),
        RefAction::Cascade => Some("CASCADE"),
        RefAction::SetNull => Some("SET NULL"),
        RefAction::SetDefault => Some("SET DEFAULT"),
        RefAction::NoAction => None,
    }
}

/// The `CONSTRAINT ... FOREIGN KEY ...` text of `fk` (a key of `child`), as
/// `SHOW CREATE TABLE` and the 1451/1452 messages print it.
pub fn clause_text(fk: &ForeignKeyDef, child: &TableDef) -> String {
    let cols = quote_list(
        fk.columns
            .iter()
            .filter_map(|&i| child.columns.get(i))
            .map(|c| c.name.as_str()),
    );
    let mut s = format!(
        "CONSTRAINT {} FOREIGN KEY ({cols}) REFERENCES {} ({})",
        quote_ident(&fk.name),
        quote_ident(&fk.parent),
        quote_list(fk.parent_columns.iter().map(String::as_str)),
    );
    if let Some(a) = action_text(fk.on_delete) {
        s.push_str(" ON DELETE ");
        s.push_str(a);
    }
    if let Some(a) = action_text(fk.on_update) {
        s.push_str(" ON UPDATE ");
        s.push_str(a);
    }
    s
}

/// ERROR 1452: a child row of `child` has no parent row.
pub fn child_violation(db: &str, child: &TableDef, fk: &ForeignKeyDef) -> Error {
    Error::sql(
        1452,
        format!(
            "Cannot add or update a child row: a foreign key constraint fails ({}.{}, {})",
            quote_ident(db),
            quote_ident(&child.name),
            clause_text(fk, child)
        ),
    )
}

/// ERROR 1451: a parent row is still referenced by a row of `child`.
pub fn parent_violation(db: &str, child: &TableDef, fk: &ForeignKeyDef) -> Error {
    Error::sql(
        1451,
        format!(
            "Cannot delete or update a parent row: a foreign key constraint fails ({}.{}, {})",
            quote_ident(db),
            quote_ident(&child.name),
            clause_text(fk, child)
        ),
    )
}

impl Exec<'_> {
    /// For every foreign key of `child` except one named `skip`: if no value
    /// of `row`'s key columns is NULL (MATCH SIMPLE), finds the parent row
    /// with a current read of the parent key, a Shared lock taken through
    /// `locking_scan` with an `eq_unique` access; no live row is ERROR 1452.
    /// A missing parent table (a dangling key) is 1452 too. Does nothing
    /// while `foreign_key_checks` is off.
    pub fn check_parents(&self, child: &TableDef, row: &[Value], skip: Option<&str>) -> Result<()> {
        for fk in &child.foreign_keys {
            if skip.is_some_and(|s| s.eq_ignore_ascii_case(&fk.name)) {
                continue;
            }
            self.check_parent(child, fk, row)?;
        }
        Ok(())
    }

    /// `check_parents` for an UPDATE's new row, only for the keys with a
    /// column whose value differs from `old`'s, except one named `skip`.
    pub fn check_parents_changed(
        &self,
        child: &TableDef,
        new: &[Value],
        old: &[Value],
        skip: Option<&str>,
    ) -> Result<()> {
        for fk in &child.foreign_keys {
            if skip.is_some_and(|s| s.eq_ignore_ascii_case(&fk.name)) {
                continue;
            }
            if fk.columns.iter().any(|&i| new.get(i) != old.get(i)) {
                self.check_parent(child, fk, new)?;
            }
        }
        Ok(())
    }

    /// `check_parent` of the foreign keys at `keys` (positions in
    /// `def.foreign_keys`) for every row of `def`'s table, as they are now
    /// (latest versions; DDL runs with no other transaction open). The
    /// first row without a parent is ERROR 1452.
    pub(crate) fn check_existing_rows(&self, def: &TableDef, keys: &[usize]) -> Result<()> {
        let shape = RowShape::of(def);
        for entry in self
            .tree(def)?
            .rows(Bound::Unbounded, Bound::Unbounded, ReadMode::Latest)?
        {
            let (_, bytes) = entry?;
            let row = decode_row(&bytes, &shape)?;
            for fk in keys.iter().filter_map(|&i| def.foreign_keys.get(i)) {
                self.check_parent(def, fk, &row)?;
            }
        }
        Ok(())
    }

    pub(crate) fn check_parent(
        &self,
        child: &TableDef,
        fk: &ForeignKeyDef,
        row: &[Value],
    ) -> Result<()> {
        if !self.st.foreign_key_checks {
            return Ok(());
        }
        let values: Vec<&Value> = fk.columns.iter().filter_map(|&i| row.get(i)).collect();
        if values.len() != fk.columns.len() || values.iter().any(|v| **v == Value::Null) {
            return Ok(());
        }
        if self.parent_exists(fk, &values)? {
            Ok(())
        } else {
            Err(child_violation(&self.name, child, fk))
        }
    }

    /// Whether the parent table has a live row whose key is `values` (the
    /// child's values, coerced to the parent's column types), locking it (or
    /// the gap it is not in) Shared.
    fn parent_exists(&self, fk: &ForeignKeyDef, values: &[&Value]) -> Result<bool> {
        let Some(parent) = self.shared.table_def(&fk.parent)? else {
            return Ok(false);
        };
        let mut positions = Vec::with_capacity(fk.parent_columns.len());
        for c in &fk.parent_columns {
            match parent.column_index(c) {
                Some(i) => positions.push(i),
                None => return Ok(false),
            }
        }
        let Some(key) = parent_key(&parent, &positions) else {
            return Ok(false);
        };
        let mut lookup = Vec::with_capacity(values.len());
        for (v, &pi) in values.iter().zip(&positions) {
            let Some(col) = parent.columns.get(pi) else {
                return Ok(false);
            };
            match coerce((*v).clone(), &col.ty, &col.name, 1) {
                Ok(v) => lookup.push(v),
                Err(_) => return Ok(false),
            }
        }
        let choice = key.map_or(IndexChoice::Primary, IndexChoice::Secondary);
        let access = index_access(choice, true, &lookup, None, None);
        let mut found = false;
        locking_scan(
            self,
            &parent,
            &access,
            LockMode::Shared,
            LockWaitPolicy::Wait,
            &mut |_, _| {
                found = true;
                Ok(ScanStep::Keep)
            },
        )?;
        Ok(found)
    }
}

/// The deepest cascade: a write 15 levels below the statement's own table
/// is ERROR 3008, so a chain of 16 tables fails and one of 15 runs.
const MAX_DEPTH: usize = 15;

/// Where a parent-side walk is: how many cascade levels below the
/// statement's table, and the tables (lowercased) that an `UPDATE` or an
/// `ON UPDATE CASCADE` / `SET NULL` up the chain is updating. An update
/// cascaded into one of them acts like RESTRICT (the spec's update-cycle
/// rule); deletes push nothing.
pub struct Chain {
    depth: usize,
    updating: Vec<String>,
}

impl Chain {
    /// The chain of a `DELETE` statement.
    pub fn for_delete() -> Chain {
        Chain {
            depth: 0,
            updating: Vec::new(),
        }
    }

    /// The chain of an `UPDATE` statement of `table`, which counts as the
    /// top of the chain.
    pub fn for_update(table: &str) -> Chain {
        Chain {
            depth: 0,
            updating: vec![table.to_ascii_lowercase()],
        }
    }
}

/// What a cascade does to a child row: delete it, or set its key columns
/// to these values (the parent's new key, or NULLs).
enum Act {
    Delete,
    Set(Vec<Value>),
}

/// `values` (a parent key, in `fk`'s column order) in the types of
/// `child`'s key columns.
fn in_child_types(child: &TableDef, fk: &ForeignKeyDef, values: &[Value]) -> Result<Vec<Value>> {
    let mut out = Vec::with_capacity(values.len());
    for (v, &i) in values.iter().zip(&fk.columns) {
        match child.columns.get(i) {
            Some(col) => out.push(coerce(v.clone(), &col.ty, &col.name, 1)?),
            None => out.push(v.clone()),
        }
    }
    Ok(out)
}

impl Exec<'_> {
    /// Parent `def`'s row `old` is being deleted (after its delete mark):
    /// every foreign key referencing `def` (in `Shared::referencing`'s
    /// order) restricts, cascades or sets NULL, as `on_parent_write` says.
    pub fn on_parent_delete(&self, def: &TableDef, old: &[Value], chain: &mut Chain) -> Result<()> {
        self.on_parent_write(def, old, None, chain)
    }

    /// Parent `def`'s row `old` became `new` (its new version is written):
    /// every foreign key referencing `def` whose referenced columns changed
    /// restricts, cascades or sets NULL.
    pub fn on_parent_update(
        &self,
        def: &TableDef,
        old: &[Value],
        new: &[Value],
        chain: &mut Chain,
    ) -> Result<()> {
        self.on_parent_write(def, old, Some(new), chain)
    }

    /// For each foreign key referencing `def`: if `old`'s referenced values
    /// hold no NULL (and, for an update, differ from `new`'s), the child
    /// rows with those values are handled by the key's action
    /// (`walk_child`). Does nothing while `foreign_key_checks` is off.
    fn on_parent_write(
        &self,
        def: &TableDef,
        old: &[Value],
        new: Option<&[Value]>,
        chain: &mut Chain,
    ) -> Result<()> {
        if !self.st.foreign_key_checks {
            return Ok(());
        }
        let referrers = self.shared.referencing(&def.name)?;
        for r in referrers.iter() {
            let Some(child) = self.shared.table_def(&r.child)? else {
                continue;
            };
            let Some(fk) = child.foreign_keys.get(r.fk) else {
                continue;
            };
            let Some(positions) = fk
                .parent_columns
                .iter()
                .map(|c| def.column_index(c))
                .collect::<Option<Vec<usize>>>()
            else {
                continue;
            };
            let pick = |row: &[Value]| -> Vec<Value> {
                positions
                    .iter()
                    .map(|&i| row.get(i).cloned().unwrap_or(Value::Null))
                    .collect()
            };
            let old_key = pick(old);
            if old_key.contains(&Value::Null) {
                continue;
            }
            let (action, new_key) = match new {
                None => (fk.on_delete, None),
                Some(n) => {
                    let k = pick(n);
                    if k == old_key {
                        continue;
                    }
                    (fk.on_update, Some(k))
                }
            };
            self.walk_child(&child, fk, &old_key, action, new_key.as_deref(), chain)?;
        }
        Ok(())
    }

    /// The child rows of `fk` (a key of `child`) whose key is `old_key`,
    /// found by a locking scan of the child's foreign-key index (Shared for
    /// RESTRICT / NO ACTION, Exclusive for CASCADE / SET NULL): the first
    /// one is ERROR 1451 under RESTRICT / NO ACTION, and under an update
    /// cascaded into a table the chain is updating; otherwise each is
    /// deleted (`new_key` None, a delete's CASCADE) or set to `new_key` or
    /// NULLs, one level deeper (ERROR 3008 past `MAX_DEPTH`). A `new_key`
    /// the child's columns cannot hold is 1451 once a child row is found.
    fn walk_child(
        &self,
        child: &TableDef,
        fk: &ForeignKeyDef,
        old_key: &[Value],
        action: RefAction,
        new_key: Option<&[Value]>,
        chain: &mut Chain,
    ) -> Result<()> {
        // A value the child's columns cannot hold has no child row.
        let Ok(lookup) = in_child_types(child, fk, old_key) else {
            return Ok(());
        };
        // An ON UPDATE CASCADE's new key is put in the child's types only
        // once a child row is found (`pending`): a parent with no child
        // row may take a value the child's columns cannot hold.
        let mut pending = None;
        let mut act = match (action, new_key) {
            (RefAction::Cascade, None) => Some(Act::Delete),
            (RefAction::Cascade, Some(k)) => {
                pending = Some(k);
                Some(Act::Set(Vec::new()))
            }
            (RefAction::SetNull, _) => Some(Act::Set(vec![Value::Null; fk.columns.len()])),
            _ => None,
        };
        let mode = if act.is_some() {
            LockMode::Exclusive
        } else {
            LockMode::Shared
        };
        // Creation guarantees the index; without it, every row is looked at.
        let index = child_index(child, &fk.columns);
        let access = match index {
            Some(choice) => index_access(
                choice.map_or(IndexChoice::Primary, IndexChoice::Secondary),
                false,
                &lookup,
                None,
                None,
            ),
            None => Access::Full,
        };
        let table = child.name.to_ascii_lowercase();
        locking_scan(
            self,
            child,
            &access,
            mode,
            LockWaitPolicy::Wait,
            &mut |key, row| {
                if index.is_none()
                    && !fk
                        .columns
                        .iter()
                        .zip(&lookup)
                        .all(|(&i, v)| row.get(i) == Some(v))
                {
                    return Ok(ScanStep::Reject);
                }
                if let Some(k) = pending.take() {
                    // A new key the child row cannot hold: the row is
                    // still referenced (InnoDB refuses the cascade too).
                    let values = in_child_types(child, fk, k)
                        .map_err(|_| parent_violation(&self.name, child, fk))?;
                    act = Some(Act::Set(values));
                }
                let act = match &act {
                    Some(Act::Set(_)) if chain.updating.contains(&table) => None,
                    a => a.as_ref(),
                };
                let Some(act) = act else {
                    return Err(parent_violation(&self.name, child, fk));
                };
                if chain.depth + 1 >= MAX_DEPTH {
                    return Err(Error::sql(
                        3008,
                        format!(
                            "Foreign key cascade delete/update exceeds max depth of {MAX_DEPTH}."
                        ),
                    ));
                }
                chain.depth += 1;
                let r = self.act_on_child(child, fk, key, &row, act, chain);
                chain.depth -= 1;
                r.map(|()| ScanStep::Keep)
            },
        )
    }

    /// Deletes child row `row` (stored under `key`, X-locked by the scan)
    /// and walks its own children, or sets its `fk` columns and then checks
    /// its other foreign keys whose columns it changed (as InnoDB does: an
    /// unchanged key may point at the parent row this statement has just
    /// removed or moved) and walks the children of its changed
    /// referenced columns, with `child` counted as updating.
    fn act_on_child(
        &self,
        child: &TableDef,
        fk: &ForeignKeyDef,
        key: &[u8],
        row: &[Value],
        act: &Act,
        chain: &mut Chain,
    ) -> Result<()> {
        let values = match act {
            Act::Delete => {
                self.delete_one(child, key, row)?;
                return self.on_parent_delete(child, row, chain);
            }
            Act::Set(values) => values,
        };
        let mut new = row.to_vec();
        for (&i, v) in fk.columns.iter().zip(values) {
            if let Some(slot) = new.get_mut(i) {
                *slot = v.clone();
            }
        }
        self.update_one(child, key, row, &new)?;
        self.check_parents_changed(child, &new, row, Some(&fk.name))?;
        chain.updating.push(child.name.to_ascii_lowercase());
        let r = self.on_parent_update(child, row, &new, chain);
        chain.updating.pop();
        r
    }
}

/// An index or primary key an ALTER or DROP INDEX removes: its name and
/// columns, and whether it was unique (a primary key is).
#[derive(Debug, Clone)]
pub struct DroppedKey {
    pub name: String,
    pub columns: Vec<String>,
    pub unique: bool,
}

/// ERROR 1553 if, with `dropped` gone from `new`, a foreign key of `new`
/// has no index leading its columns (`child_index`), or a key of
/// `referrers` (foreign keys of other tables that reference `new`; the keys
/// of `new` itself that reference it count too) has no primary or unique key
/// over its parent columns (`parent_key`). Only a key the dropped index
/// served is reported, by the index's name.
pub fn check_keys_serve(
    new: &TableDef,
    referrers: &[&ForeignKeyDef],
    dropped: &[DroppedKey],
) -> Result<()> {
    if dropped.is_empty() {
        return Ok(());
    }
    let needed = |d: &DroppedKey| {
        Error::sql(
            1553,
            format!(
                "Cannot drop index '{}': needed in a foreign key constraint",
                d.name
            ),
        )
    };
    let same = |a: &[String], b: &[&str]| {
        a.len() == b.len() && a.iter().zip(b).all(|(x, y)| x.eq_ignore_ascii_case(y))
    };
    for fk in &new.foreign_keys {
        if child_index(new, &fk.columns).is_some() {
            continue;
        }
        let cols: Vec<&str> = fk
            .columns
            .iter()
            .filter_map(|&i| new.columns.get(i))
            .map(|c| c.name.as_str())
            .collect();
        if let Some(d) = dropped
            .iter()
            .find(|d| d.columns.len() >= cols.len() && same(&d.columns[..cols.len()], &cols))
        {
            return Err(needed(d));
        }
    }
    let own = new.foreign_keys.iter().filter(|f| f.parent == new.name);
    for fk in referrers.iter().copied().chain(own) {
        let Some(positions) = fk
            .parent_columns
            .iter()
            .map(|c| new.column_index(c))
            .collect::<Option<Vec<usize>>>()
        else {
            continue;
        };
        if parent_key(new, &positions).is_some() {
            continue;
        }
        let cols: Vec<&str> = fk.parent_columns.iter().map(String::as_str).collect();
        if let Some(d) = dropped.iter().find(|d| d.unique && same(&d.columns, &cols)) {
            return Err(needed(d));
        }
    }
    Ok(())
}

/// `name`, a generated foreign key name of table `old` (`{old}_ibfk_{n}`),
/// renamed for table `new`; any other name as it is.
pub fn renamed_fk_name(name: &str, old: &str, new: &str) -> String {
    let prefix = format!("{}_ibfk_", old.to_ascii_lowercase());
    let lower = name.to_ascii_lowercase();
    match lower.strip_prefix(&prefix) {
        Some(n) if !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()) => {
            format!("{new}_ibfk_{n}")
        }
        _ => name.to_string(),
    }
}

/// `def` (already named `new`) was table `old`: its generated foreign key
/// names follow the new name, and a key that references the table itself
/// now names `new`.
pub fn rename_table_in_keys(def: &mut TableDef, old: &str, new: &str) {
    for fk in &mut def.foreign_keys {
        fk.name = renamed_fk_name(&fk.name, old, new);
        if fk.parent.eq_ignore_ascii_case(old) {
            fk.parent = new.to_ascii_lowercase();
        }
    }
}

/// `{table}_ibfk_{n}`, n one more than the highest already used by a
/// generated name in `existing` (1 if none).
pub fn next_generated_name(table: &str, existing: &[ForeignKeyDef]) -> String {
    let prefix = format!("{}_ibfk_", table.to_ascii_lowercase());
    let max = existing
        .iter()
        .filter_map(|f| {
            let lower = f.name.to_ascii_lowercase();
            lower.strip_prefix(&prefix)?.parse::<u64>().ok()
        })
        .max()
        .unwrap_or(0);
    format!("{table}_ibfk_{}", max + 1)
}

/// Where `cols` (column positions) lead an index of `def`: `Some(None)` for
/// the primary key, `Some(Some(i))` for `def.indexes[i]`, `None` for no
/// such index. The primary key is preferred.
pub fn child_index(def: &TableDef, cols: &[usize]) -> Option<Option<usize>> {
    if cols.is_empty() {
        return None;
    }
    if def.primary_key.starts_with(cols) {
        return Some(None);
    }
    def.indexes
        .iter()
        .position(|i| i.columns.starts_with(cols))
        .map(Some)
}

/// Where `cols` are exactly the columns, in order, of the primary key
/// (`Some(None)`) or of a UNIQUE index (`Some(Some(i))`).
pub fn parent_key(def: &TableDef, cols: &[usize]) -> Option<Option<usize>> {
    if cols.is_empty() {
        return None;
    }
    if def.primary_key == cols {
        return Some(None);
    }
    def.indexes
        .iter()
        .position(|i| i.unique && i.columns == cols)
        .map(Some)
}

fn types_match(a: &DataType, b: &DataType) -> bool {
    matches!((a, b), (DataType::Varchar(_), DataType::Varchar(_))) || a == b
}

/// The rules that read the parent: its columns (3734), a key over them
/// (1822) and matching types (3780).
fn check_against_parent(child: &TableDef, fk: &ForeignKeyDef, parent: &TableDef) -> Result<()> {
    let mut positions = Vec::with_capacity(fk.parent_columns.len());
    for c in &fk.parent_columns {
        let i = parent.column_index(c).ok_or_else(|| {
            Error::sql(
                3734,
                format!(
                    "Failed to add the foreign key constraint. Missing column '{c}' for constraint '{}' in the referenced table '{}'",
                    fk.name, fk.parent
                ),
            )
        })?;
        positions.push(i);
    }
    if parent_key(parent, &positions).is_none() {
        return Err(Error::sql(
            1822,
            format!(
                "Failed to add the foreign key constraint. Missing index for constraint '{}' in the referenced table '{}'",
                fk.name, fk.parent
            ),
        ));
    }
    for (&ci, &pi) in fk.columns.iter().zip(&positions) {
        let (Some(c), Some(p)) = (child.columns.get(ci), parent.columns.get(pi)) else {
            continue;
        };
        if !types_match(&c.ty, &p.ty) {
            return Err(Error::sql(
                3780,
                format!(
                    "Referencing column '{}' and referenced column '{}' in foreign key constraint '{}' are incompatible.",
                    c.name, p.name, fk.name
                ),
            ));
        }
    }
    Ok(())
}

/// The creation rules of the spec's table, in the table's order, for `fks`
/// declared on `child` (already otherwise valid). `lookup` resolves a parent
/// by lowercased name; a parent named like `child` is `child` itself
/// (a self-reference; it is not in the catalog yet). With `checks` false, a
/// missing parent skips the rules that need it. `taken_names` says whether
/// a name is used by a foreign key of the database's tables (the keys in
/// `fks` are checked against each other here).
pub fn validate_foreign_keys(
    child: &TableDef,
    fks: &[ForeignKeyDef],
    lookup: &dyn Fn(&str) -> Result<Option<Arc<TableDef>>>,
    checks: bool,
    taken_names: &dyn Fn(&str) -> bool,
) -> Result<()> {
    for (n, fk) in fks.iter().enumerate() {
        let parent = if fk.parent == child.name {
            Some(Arc::new(child.clone()))
        } else {
            lookup(&fk.parent)?
        };
        match parent {
            Some(p) => check_against_parent(child, fk, &p)?,
            None if checks => {
                return Err(Error::sql(
                    1824,
                    format!("Failed to open the referenced table '{}'", fk.parent),
                ));
            }
            None => {}
        }
        let set_null = fk.on_delete == RefAction::SetNull || fk.on_update == RefAction::SetNull;
        if set_null {
            for c in fk.columns.iter().filter_map(|&i| child.columns.get(i)) {
                if !c.nullable {
                    return Err(Error::sql(
                        1830,
                        format!(
                            "Column '{}' cannot be NOT NULL: needed in a foreign key constraint '{}' SET NULL",
                            c.name, fk.name
                        ),
                    ));
                }
            }
        }
        let auto_rule = fk.on_update == RefAction::Cascade || set_null;
        if auto_rule
            && fk
                .columns
                .iter()
                .filter_map(|&i| child.columns.get(i))
                .any(|c| c.auto_increment)
        {
            return Err(crate::session::unsupported(
                "AUTO_INCREMENT column in a foreign key with ON UPDATE CASCADE or SET NULL",
            ));
        }
        if taken_names(&fk.name)
            || fks[..n]
                .iter()
                .any(|f| f.name.eq_ignore_ascii_case(&fk.name))
        {
            return Err(Error::sql(
                1826,
                format!("Duplicate foreign key constraint name '{}'", fk.name),
            ));
        }
    }
    Ok(())
}

/// Validates every dangling foreign key pointing at `parent`: each entry is
/// a child table and the position of the key in its `foreign_keys`. Run
/// when a table takes a name such keys already use (`CREATE TABLE`, and
/// Task 6's renames).
pub fn validate_new_parent(parent: &TableDef, referrers: &[(Arc<TableDef>, usize)]) -> Result<()> {
    for (child, i) in referrers {
        let Some(fk) = child.foreign_keys.get(*i) else {
            continue;
        };
        check_against_parent(child, fk, parent)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use rustql_storage::PageId;

    fn fk(name: &str) -> ForeignKeyDef {
        ForeignKeyDef {
            name: name.to_string(),
            columns: vec![0],
            parent: "p".to_string(),
            parent_columns: vec!["id".to_string()],
            on_delete: RefAction::NoAction,
            on_update: RefAction::NoAction,
        }
    }

    fn child() -> TableDef {
        let col = |n: &str| crate::catalog::Column {
            name: n.to_string(),
            ty: DataType::Int,
            nullable: true,
            default: None,
            auto_increment: false,
            instant: None,
        };
        TableDef {
            name: "c".to_string(),
            columns: vec![col("a"), col("b`x")],
            primary_key: Vec::new(),
            tree_meta: PageId(0),
            next_auto_inc: 1,
            next_row_id: 1,
            indexes: Vec::new(),
            foreign_keys: Vec::new(),
            other_db: None,
        }
    }

    #[test]
    fn clause_text_forms() {
        let c = child();
        assert_eq!(
            clause_text(&fk("f"), &c),
            "CONSTRAINT `f` FOREIGN KEY (`a`) REFERENCES `p` (`id`)"
        );
        let mut f = fk("f");
        f.columns = vec![0, 1];
        f.parent_columns = vec!["x".into(), "y".into()];
        f.on_delete = RefAction::Cascade;
        f.on_update = RefAction::SetNull;
        assert_eq!(
            clause_text(&f, &c),
            "CONSTRAINT `f` FOREIGN KEY (`a`,`b``x`) REFERENCES `p` (`x`,`y`) ON DELETE CASCADE ON UPDATE SET NULL"
        );
        f.on_delete = RefAction::Restrict;
        f.on_update = RefAction::NoAction;
        assert!(clause_text(&f, &c).ends_with("ON DELETE RESTRICT"));
        f.on_delete = RefAction::NoAction;
        f.on_update = RefAction::Restrict;
        assert!(clause_text(&f, &c).ends_with("`x`,`y`) ON UPDATE RESTRICT"));
        f.on_update = RefAction::NoAction;
        assert!(clause_text(&f, &c).ends_with("`x`,`y`)"));
        let mut g = fk("we`ird");
        g.parent = "p`q".into();
        assert_eq!(
            clause_text(&g, &c),
            "CONSTRAINT `we``ird` FOREIGN KEY (`a`) REFERENCES `p``q` (`id`)"
        );
    }

    #[test]
    fn generated_names() {
        assert_eq!(next_generated_name("t", &[]), "t_ibfk_1");
        assert_eq!(next_generated_name("t", &[fk("t_ibfk_7")]), "t_ibfk_8");
        assert_eq!(
            next_generated_name(
                "t",
                &[fk("mine"), fk("t_ibfk_2"), fk("t_ibfk_x"), fk("u_ibfk_9")]
            ),
            "t_ibfk_3"
        );
        assert_eq!(next_generated_name("t", &[fk("mine")]), "t_ibfk_1");
    }

    use crate::database::{Database, QueryResult};
    use crate::test_util::tmp;
    use crate::value::Value;

    fn show(db: &mut Database, table: &str) -> String {
        let mut r = db.execute(&format!("SHOW CREATE TABLE {table}")).unwrap();
        match r.pop() {
            Some(QueryResult::Rows { mut rows, .. }) => match rows.pop().unwrap().pop() {
                Some(Value::Text(s)) => s,
                other => panic!("{other:?}"),
            },
            other => panic!("{other:?}"),
        }
    }

    /// Tables in dependency order, covering every type, defaults, keys and
    /// actions.
    const TABLES: [(&str, &str); 5] = [
        (
            "parent",
            "CREATE TABLE parent (id INT PRIMARY KEY, u INT, v VARCHAR(10), UNIQUE KEY (u, v))",
        ),
        (
            "child",
            "CREATE TABLE child (id INT PRIMARY KEY AUTO_INCREMENT, pid INT, note VARCHAR(20) NOT NULL DEFAULT 'it''s', UNIQUE KEY (note), CONSTRAINT fk_parent FOREIGN KEY (pid) REFERENCES parent (id) ON DELETE CASCADE)",
        ),
        (
            "ty",
            "CREATE TABLE ty (a TINYINT, b BOOLEAN, c INT DEFAULT 0, d BIGINT NOT NULL DEFAULT 0, e DOUBLE DEFAULT 1.5, f VARCHAR(7) DEFAULT 'it''s\\\\', g TEXT, h DATE DEFAULT '2027-01-02', i DATETIME, j VARCHAR(3) NOT NULL DEFAULT '', k VARCHAR(3) DEFAULT NULL)",
        ),
        (
            "hidden",
            "CREATE TABLE hidden (a INT, b VARCHAR(5), KEY `k``q` (b, a), FOREIGN KEY (a, b) REFERENCES parent (u, v) ON UPDATE CASCADE ON DELETE SET NULL, CONSTRAINT `we``ird` FOREIGN KEY (a) REFERENCES parent (id) ON DELETE RESTRICT)",
        ),
        (
            "tree",
            "CREATE TABLE tree (id INT PRIMARY KEY, up INT, FOREIGN KEY (up) REFERENCES tree (id) ON DELETE SET NULL)",
        ),
    ];

    #[test]
    fn show_create_round_trips() {
        let (_g, p) = tmp();
        let mut a = Database::open(&p).unwrap();
        let (_g2, p2) = tmp();
        let mut b = Database::open(&p2).unwrap();
        for (_, sql) in TABLES {
            a.execute(sql).unwrap();
        }
        for (name, _) in TABLES {
            let text = show(&mut a, name);
            b.execute(&text).unwrap();
            assert_eq!(show(&mut b, name), text, "{name}");
        }
    }

    #[test]
    fn foreign_keys_survive_reopen() {
        let (_g, p) = tmp();
        let before;
        {
            let mut db = Database::open(&p).unwrap();
            for (_, sql) in &TABLES[..2] {
                db.execute(sql).unwrap();
            }
            before = show(&mut db, "child");
            assert!(before.contains("ON DELETE CASCADE"), "{before}");
        }
        let mut db = Database::open(&p).unwrap();
        assert_eq!(show(&mut db, "child"), before);
    }

    fn rows(db: &mut Database, sql: &str) -> Vec<Vec<Value>> {
        match db.execute(sql).unwrap().pop() {
            Some(QueryResult::Rows { rows, .. }) => rows,
            other => panic!("{other:?}"),
        }
    }

    fn affected(db: &mut Database, sql: &str) -> u64 {
        match db.execute(sql).unwrap().pop() {
            Some(QueryResult::Affected { rows }) => rows,
            other => panic!("{other:?}"),
        }
    }

    fn err(db: &mut Database, sql: &str) -> String {
        db.execute(sql).unwrap_err().to_string()
    }

    fn count(db: &mut Database, table: &str) -> Value {
        rows(db, &format!("SELECT COUNT(*) FROM {table}"))[0][0].clone()
    }

    #[test]
    fn partial_null_child_untouched_by_parent_delete() {
        let (_g, p) = tmp();
        let mut db = Database::open(&p).unwrap();
        db.execute(
            "CREATE TABLE p (id INT PRIMARY KEY, u INT, v VARCHAR(10), UNIQUE KEY (u, v)); \
             INSERT INTO p VALUES (1, 10, 'a'); \
             CREATE TABLE cas (id INT PRIMARY KEY, a INT, b VARCHAR(10), \
               FOREIGN KEY (a, b) REFERENCES p (u, v) ON DELETE CASCADE); \
             CREATE TABLE res (id INT PRIMARY KEY, a INT, b VARCHAR(10), \
               FOREIGN KEY (a, b) REFERENCES p (u, v)); \
             INSERT INTO cas VALUES (1, 10, NULL), (2, NULL, 'a'); \
             INSERT INTO res VALUES (1, 10, NULL), (2, NULL, 'a')",
        )
        .unwrap();
        assert_eq!(affected(&mut db, "DELETE FROM p"), 1);
        assert_eq!(count(&mut db, "cas"), Value::Int(2));
        assert_eq!(count(&mut db, "res"), Value::Int(2));
    }

    #[test]
    fn same_txn_parent_child_then_delete() {
        let (_g, p) = tmp();
        let mut db = Database::open(&p).unwrap();
        db.execute(
            "CREATE TABLE p (id INT PRIMARY KEY); \
             CREATE TABLE c (id INT PRIMARY KEY, pid INT, CONSTRAINT f FOREIGN KEY (pid) REFERENCES p (id))",
        )
        .unwrap();
        db.execute("SET autocommit = 0").unwrap();
        db.execute("INSERT INTO p VALUES (1)").unwrap();
        db.execute("INSERT INTO c VALUES (1, 1)").unwrap();
        let e = err(&mut db, "DELETE FROM p WHERE id = 1");
        assert!(
            e.starts_with("ERROR 1451: Cannot delete or update a parent row")
                && e.ends_with("`c`, CONSTRAINT `f` FOREIGN KEY (`pid`) REFERENCES `p` (`id`))"),
            "{e}"
        );
        db.execute("COMMIT").unwrap();
        assert_eq!(count(&mut db, "p"), Value::Int(1));
        assert_eq!(count(&mut db, "c"), Value::Int(1));
    }

    #[test]
    fn cascade_after_reopen() {
        let (_g, p) = tmp();
        {
            let mut db = Database::open(&p).unwrap();
            db.execute(
                "CREATE TABLE p (id INT PRIMARY KEY); \
                 CREATE TABLE c (id INT PRIMARY KEY, pid INT, FOREIGN KEY (pid) REFERENCES p (id) ON DELETE CASCADE); \
                 INSERT INTO p VALUES (1), (2); \
                 INSERT INTO c VALUES (1, 1), (2, 2)",
            )
            .unwrap();
        }
        let mut db = Database::open(&p).unwrap();
        assert!(err(&mut db, "INSERT INTO c VALUES (3, 9)").starts_with("ERROR 1452"));
        assert_eq!(affected(&mut db, "DELETE FROM p WHERE id = 1"), 1);
        assert_eq!(rows(&mut db, "SELECT id FROM c"), vec![vec![Value::Int(2)]]);
    }

    #[test]
    fn failed_cascade_changes_nothing() {
        let (_g, p) = tmp();
        let mut db = Database::open(&p).unwrap();
        db.execute(
            "CREATE TABLE p (id INT PRIMARY KEY); \
             INSERT INTO p VALUES (1), (2), (3); \
             CREATE TABLE c1 (id INT PRIMARY KEY, pid INT, FOREIGN KEY (pid) REFERENCES p (id) ON DELETE CASCADE); \
             CREATE TABLE c2 (id INT PRIMARY KEY, c1id INT, FOREIGN KEY (c1id) REFERENCES c1 (id) ON DELETE SET NULL); \
             CREATE TABLE c3 (id INT PRIMARY KEY, pid INT, FOREIGN KEY (pid) REFERENCES p (id)); \
             INSERT INTO c1 VALUES (1, 1), (2, 2), (3, 3); \
             INSERT INTO c2 VALUES (1, 1), (2, 2), (3, 3); \
             INSERT INTO c3 VALUES (1, 3)",
        )
        .unwrap();
        let before: Vec<_> = ["p", "c1", "c2", "c3"]
            .iter()
            .map(|t| rows(&mut db, &format!("SELECT * FROM {t}")))
            .collect();
        assert!(err(&mut db, "DELETE FROM p").starts_with("ERROR 1451"));
        let after: Vec<_> = ["p", "c1", "c2", "c3"]
            .iter()
            .map(|t| rows(&mut db, &format!("SELECT * FROM {t}")))
            .collect();
        assert_eq!(after, before);
    }

    #[test]
    fn cascaded_rows_not_counted() {
        let (_g, p) = tmp();
        let mut db = Database::open(&p).unwrap();
        db.execute(
            "CREATE TABLE p (id INT PRIMARY KEY); \
             INSERT INTO p VALUES (1), (2); \
             CREATE TABLE c (id INT PRIMARY KEY, pid INT, FOREIGN KEY (pid) REFERENCES p (id) ON DELETE CASCADE ON UPDATE CASCADE); \
             INSERT INTO c VALUES (1, 1), (2, 1), (3, 2); \
             CREATE TABLE t (id INT PRIMARY KEY, up INT, FOREIGN KEY (up) REFERENCES t (id) ON DELETE CASCADE); \
             INSERT INTO t VALUES (1, NULL), (2, 1), (3, 2), (4, 1)",
        )
        .unwrap();
        assert_eq!(affected(&mut db, "UPDATE p SET id = 10 WHERE id = 1"), 1);
        assert_eq!(
            rows(&mut db, "SELECT pid FROM c"),
            vec![
                vec![Value::Int(10)],
                vec![Value::Int(10)],
                vec![Value::Int(2)]
            ]
        );
        assert_eq!(affected(&mut db, "DELETE FROM p WHERE id = 10"), 1);
        assert_eq!(count(&mut db, "c"), Value::Int(1));
        // The statement's own rows that a cascade removed first are not
        // counted either.
        assert_eq!(affected(&mut db, "DELETE FROM t"), 1);
        assert_eq!(count(&mut db, "t"), Value::Int(0));
    }
}
