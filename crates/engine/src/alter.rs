//! ALTER TABLE and RENAME TABLE. Planning (`plan_alter`) applies the items
//! of one statement, in order, to a working copy of the table's definition,
//! checks the result against every CREATE TABLE rule, and picks the
//! algorithm (INSTANT < INPLACE < COPY); `Exec::alter_table` then runs the
//! plan, and `Exec::rename_tables` renames tables.

use std::ops::Bound;
use std::sync::Arc;

use rustql_sql::{
    AlterAlgorithm, AlterItem, AlterLock, ColumnDef, ColumnPosition, DataType, RefAction,
};
use rustql_storage::{BTree, PageId, ReadMode, TryInsert};

use crate::catalog::{Column, ForeignKeyDef, IndexDef, TableDef};
use crate::database::QueryResult;
use crate::ddl::{
    auto_child_index, check_def_size, check_identifier, column_default, column_from_def,
    resolve_foreign_key, validate_table,
};
use crate::dml::{duplicate, encode_checked, pk_key};
use crate::encoding::{RowShape, decode_row, row_id_key};
use crate::error::{Error, Result};
use crate::foreign::{
    DroppedKey, check_keys_serve, rename_table_in_keys, renamed_fk_name, validate_foreign_keys,
    validate_new_parent,
};
use crate::index::validate_index;
use crate::session::Exec;
use crate::stats::StatsChange;
use crate::types::coerce;
use crate::value::Value;

/// How an `ALTER TABLE` runs, cheapest first.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum Algorithm {
    /// Changes only the catalog entry.
    Instant,
    /// Changes the catalog entry, and builds or drops index trees.
    Inplace,
    /// Rebuilds the table and every index into new trees.
    Copy,
}

impl Algorithm {
    fn name(self) -> &'static str {
        match self {
            Algorithm::Instant => "INSTANT",
            Algorithm::Inplace => "INPLACE",
            Algorithm::Copy => "COPY",
        }
    }

    /// The algorithm an `ALGORITHM=` clause asks for; `None` for `DEFAULT`.
    fn requested(a: AlterAlgorithm) -> Option<Algorithm> {
        match a {
            AlterAlgorithm::Default => None,
            AlterAlgorithm::Instant => Some(Algorithm::Instant),
            AlterAlgorithm::Inplace => Some(Algorithm::Inplace),
            AlterAlgorithm::Copy => Some(Algorithm::Copy),
        }
    }
}

/// Where a column of the new definition gets its values from in a COPY.
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum ColumnSource {
    /// Column `i` of the old definition (converted to the new type).
    Old(usize),
    /// A column this statement adds (see `added_value`).
    Added,
}

/// What an `ALTER TABLE` does, decided before it touches anything.
#[derive(Debug)]
pub(crate) struct AlterPlan {
    /// The new definition, named by its new name. Indexes to build have
    /// tree_meta `PageId(0)`: for COPY, every index.
    pub def: TableDef,
    pub algorithm: Algorithm,
    /// One per column of `def`, for COPY.
    pub sources: Vec<ColumnSource>,
    /// Positions in `def.indexes` to build (INPLACE; empty for COPY, which
    /// rebuilds them all).
    pub build_indexes: Vec<usize>,
    /// Old index trees to free at commit (INPLACE; empty for COPY, which
    /// frees every old tree).
    pub drop_trees: Vec<PageId>,
    /// `RENAME TO`, lowercased; `None` when the name does not change.
    pub new_name: Option<String>,
    /// The last `AUTO_INCREMENT = n`.
    pub auto_increment: Option<u64>,
    /// Applied after commit, in order.
    pub stats: Vec<StatsChange>,
    /// Other tables whose foreign keys reference this one and change with it
    /// (a renamed table or column), rewritten.
    pub children: Vec<TableDef>,
    /// Positions in `def.foreign_keys` that `validate_foreign_keys` checks:
    /// the keys this statement adds, and those whose columns changed type.
    pub validate: Vec<usize>,
    /// Positions in `def.foreign_keys` this statement adds.
    pub added: Vec<usize>,
}

/// What the planner needs to know besides the table: the database, whether
/// `foreign_key_checks` is on, and the foreign keys of other tables that
/// reference it.
pub(crate) struct AlterCtx<'a> {
    pub db: &'a str,
    pub checks: bool,
    pub children: &'a [(Arc<TableDef>, usize)],
}

/// The value rows that exist when column `col` is added get in it: its
/// `DEFAULT`, else NULL if nullable, else its type's implicit value.
/// `DATE`/`DATETIME` has none: ERROR 1292 on a table holding rows, NULL on
/// an empty one.
pub(crate) fn added_value(col: &Column, table_is_empty: bool) -> Result<Value> {
    if let Some(d) = &col.default {
        return Ok(d.clone());
    }
    if col.nullable {
        return Ok(Value::Null);
    }
    Ok(match col.ty {
        DataType::TinyInt | DataType::Boolean | DataType::Int | DataType::BigInt => Value::Int(0),
        DataType::Double => Value::Double(0.0),
        DataType::Varchar(_) | DataType::Text => Value::Text(String::new()),
        DataType::Date | DataType::DateTime if table_is_empty => Value::Null,
        DataType::Date => return Err(no_zero_date("date", "0000-00-00", &col.name)),
        DataType::DateTime => {
            return Err(no_zero_date("datetime", "0000-00-00 00:00:00", &col.name));
        }
    })
}

fn no_zero_date(kind: &str, zero: &str, column: &str) -> Error {
    Error::sql(
        1292,
        format!("Incorrect {kind} value: '{zero}' for column '{column}' at row 1"),
    )
}

fn lock_refused(lock: &str) -> Error {
    Error::sql(
        1846,
        format!(
            "LOCK={lock} is not supported. Reason: RustQL runs ALTER TABLE with an exclusive \
             lock. Try LOCK=EXCLUSIVE."
        ),
    )
}

fn cant_drop(name: &str) -> Error {
    Error::sql(
        1091,
        format!("Can't DROP '{name}'; check that column/key exists"),
    )
}

fn duplicate_column(name: &str) -> Error {
    Error::sql(1060, format!("Duplicate column name '{name}'"))
}

/// Whether changing a column's type from `from` to `to` keeps every stored
/// value and its encoding: widening a VARCHAR, or VARCHAR to TEXT.
fn widens(from: &DataType, to: &DataType) -> bool {
    match (from, to) {
        (DataType::Varchar(n), DataType::Varchar(m)) => m >= n,
        (DataType::Varchar(_), DataType::Text) => true,
        _ => false,
    }
}

/// The algorithm changing column `cur` into `new` needs, judged by effect:
/// a new name or default alone is INSTANT; widening the type or allowing
/// NULL is INPLACE; anything else (other type changes, NOT NULL, a move,
/// AUTO_INCREMENT, a primary-key column's type) is COPY.
fn column_change(cur: &Column, new: &Column, in_primary_key: bool, moved: bool) -> Algorithm {
    if moved || cur.auto_increment != new.auto_increment {
        return Algorithm::Copy;
    }
    let mut needed = Algorithm::Instant;
    if cur.ty != new.ty {
        if in_primary_key || !widens(&cur.ty, &new.ty) {
            return Algorithm::Copy;
        }
        needed = Algorithm::Inplace;
    }
    if cur.nullable != new.nullable {
        if !new.nullable {
            return Algorithm::Copy;
        }
        needed = Algorithm::Inplace;
    }
    needed
}

/// An index of the working definition, its columns by name (positions are
/// worked out once the column list is final).
struct WorkIndex {
    name: String,
    unique: bool,
    columns: Vec<String>,
    /// `PageId(0)` for an index this statement adds.
    tree_meta: PageId,
}

/// A foreign key of the working definition, its columns by name (as
/// `WorkIndex`).
struct WorkFk {
    name: String,
    columns: Vec<String>,
    parent: String,
    parent_columns: Vec<String>,
    on_delete: RefAction,
    on_update: RefAction,
    /// Added by this statement.
    added: bool,
}

/// The working copy the items apply to, in order.
struct Work<'a> {
    ctx: &'a AlterCtx<'a>,
    old: &'a TableDef,
    table_is_empty: bool,
    /// The table's name so far (lowercased).
    name: String,
    columns: Vec<Column>,
    sources: Vec<ColumnSource>,
    primary_key: Vec<String>,
    indexes: Vec<WorkIndex>,
    fks: Vec<WorkFk>,
    /// The indexes and primary key this statement drops.
    dropped: Vec<DroppedKey>,
    /// The column renames, in order.
    renames: Vec<(String, String)>,
    algorithm: Algorithm,
    requested: AlterAlgorithm,
    auto_increment: Option<u64>,
    stats: Vec<StatsChange>,
    indexes_changed: bool,
}

impl Work<'_> {
    fn need(&mut self, a: Algorithm) {
        self.algorithm = self.algorithm.max(a);
    }

    /// The position of column `name`, or ERROR 1054.
    fn find(&self, name: &str) -> Result<usize> {
        self.columns
            .iter()
            .position(|c| c.name.eq_ignore_ascii_case(name))
            .ok_or_else(|| {
                Error::sql(
                    1054,
                    format!("Unknown column '{name}' in '{}'", self.old.name),
                )
            })
    }

    /// ERROR 1060 if a column other than the one at `except` is called
    /// `name`; ERROR 1059 if `name` is too long.
    fn check_column_name(&self, name: &str, except: Option<usize>) -> Result<()> {
        check_identifier(name)?;
        let taken = self
            .columns
            .iter()
            .enumerate()
            .any(|(i, c)| Some(i) != except && c.name.eq_ignore_ascii_case(name));
        if taken {
            return Err(duplicate_column(name));
        }
        Ok(())
    }

    /// Where `position` puts a column, in the list as it is without it;
    /// `otherwise` when no position is given.
    fn target(&self, position: Option<&ColumnPosition>, otherwise: usize) -> Result<usize> {
        match position {
            None => Ok(otherwise),
            Some(ColumnPosition::First) => Ok(0),
            Some(ColumnPosition::After(c)) => Ok(self.find(c)? + 1),
        }
    }

    fn in_primary_key(&self, column: &str) -> bool {
        self.primary_key
            .iter()
            .any(|k| k.eq_ignore_ascii_case(column))
    }

    /// ERROR 1068 if the table already has a primary key.
    fn check_no_primary_key(&self) -> Result<()> {
        if !self.primary_key.is_empty() {
            return Err(Error::sql(1068, "Multiple primary key defined"));
        }
        Ok(())
    }

    /// Renames column `from` to `to` in the keys, and in the foreign keys
    /// (the child columns, and the parent columns of a key that references
    /// this table).
    fn rename_refs(&mut self, from: &str, to: &str) {
        let keys = self
            .indexes
            .iter_mut()
            .map(|i| &mut i.columns)
            .chain(std::iter::once(&mut self.primary_key))
            .chain(self.fks.iter_mut().map(|f| &mut f.columns));
        for key in keys {
            for c in key.iter_mut().filter(|c| c.eq_ignore_ascii_case(from)) {
                *c = to.to_string();
            }
        }
        for fk in self.fks.iter_mut().filter(|f| f.parent == self.name) {
            for c in fk
                .parent_columns
                .iter_mut()
                .filter(|c| c.eq_ignore_ascii_case(from))
            {
                *c = to.to_string();
            }
        }
        self.renames.push((from.to_string(), to.to_string()));
    }

    /// ERROR 1828 if a foreign key of this table uses column `name`, 1829 if
    /// a key (of this or another table) references it.
    fn check_column_unused_by_keys(&self, name: &str) -> Result<()> {
        if let Some(fk) = self
            .fks
            .iter()
            .find(|f| f.columns.iter().any(|c| c.eq_ignore_ascii_case(name)))
        {
            return Err(Error::sql(
                1828,
                format!(
                    "Cannot drop column '{name}': needed in a foreign key constraint '{}'",
                    fk.name
                ),
            ));
        }
        let referenced = |fk: &str, child: &str| {
            Error::sql(
                1829,
                format!(
                    "Cannot drop column '{name}': needed in a foreign key constraint '{fk}' of table '{child}'"
                ),
            )
        };
        if let Some(fk) = self.fks.iter().find(|f| {
            f.parent == self.name
                && f.parent_columns
                    .iter()
                    .any(|c| c.eq_ignore_ascii_case(name))
        }) {
            return Err(referenced(&fk.name, &self.name));
        }
        // Other tables name the column as it was before this statement.
        let mut original = name.to_string();
        for (from, to) in self.renames.iter().rev() {
            if original.eq_ignore_ascii_case(to) {
                original.clone_from(from);
            }
        }
        for (child, i) in self.ctx.children {
            if let Some(fk) = child.foreign_keys.get(*i)
                && fk
                    .parent_columns
                    .iter()
                    .any(|c| c.eq_ignore_ascii_case(&original))
            {
                return Err(referenced(&fk.name, &child.name));
            }
        }
        Ok(())
    }

    /// `DROP FOREIGN KEY name`: its index stays. ERROR 1091 if there is no
    /// such key.
    fn drop_foreign_key(&mut self, name: &str) -> Result<()> {
        let pos = self
            .fks
            .iter()
            .position(|f| f.name.eq_ignore_ascii_case(name))
            .ok_or_else(|| cant_drop(name))?;
        self.fks.remove(pos);
        self.need(Algorithm::Inplace);
        Ok(())
    }

    /// Notes that index `idx` (of the working definition) is being dropped.
    fn note_dropped(&mut self, name: &str, columns: Vec<String>, unique: bool) {
        self.dropped.push(DroppedKey {
            name: name.to_string(),
            columns,
            unique,
        });
    }

    /// `ADD FOREIGN KEY`: resolved as CREATE TABLE resolves it
    /// (`resolve_foreign_key`), with the automatic child index
    /// (`auto_child_index`); the rules that read the parent run after every
    /// item (`Exec::alter_table`). COPY with checks on, so that every row is
    /// checked; INPLACE with them off.
    fn add_foreign_key(&mut self, clause: &rustql_sql::ForeignKeyClause) -> Result<()> {
        let def = self.def();
        let fk = resolve_foreign_key(clause, self.ctx.db, &def, &def.foreign_keys)?;
        let names = |cols: &[usize]| -> Vec<String> {
            cols.iter().map(|&i| def.columns[i].name.clone()).collect()
        };
        if let Some(idx) = auto_child_index(&def, &fk, clause)? {
            self.indexes.push(WorkIndex {
                name: idx.name,
                unique: false,
                columns: names(&idx.columns),
                tree_meta: PageId(0),
            });
            self.indexes_changed = true;
        }
        self.fks.push(WorkFk {
            name: fk.name.clone(),
            columns: names(&fk.columns),
            parent: fk.parent,
            parent_columns: fk.parent_columns,
            on_delete: fk.on_delete,
            on_update: fk.on_update,
            added: true,
        });
        self.need(if self.ctx.checks {
            Algorithm::Copy
        } else {
            Algorithm::Inplace
        });
        Ok(())
    }

    /// Removes column `name` from every key; an index left without columns
    /// goes, and an empty primary key means a hidden row id.
    fn drop_refs(&mut self, name: &str) {
        self.primary_key.retain(|c| !c.eq_ignore_ascii_case(name));
        for idx in &mut self.indexes {
            idx.columns.retain(|c| !c.eq_ignore_ascii_case(name));
        }
        self.indexes.retain(|i| !i.columns.is_empty());
    }

    /// The working definition, key positions resolved from names.
    fn def(&self) -> TableDef {
        let positions = |names: &[String]| -> Vec<usize> {
            let found: Vec<usize> = names
                .iter()
                .filter_map(|n| self.columns.iter().position(|c| c.name == *n))
                .collect();
            debug_assert_eq!(
                found.len(),
                names.len(),
                "unresolved key column in {names:?}"
            );
            found
        };
        TableDef {
            name: self.name.clone(),
            columns: self.columns.clone(),
            primary_key: positions(&self.primary_key),
            tree_meta: self.old.tree_meta,
            next_auto_inc: self.old.next_auto_inc,
            next_row_id: self.old.next_row_id,
            indexes: self
                .indexes
                .iter()
                .map(|i| IndexDef {
                    name: i.name.clone(),
                    unique: i.unique,
                    columns: positions(&i.columns),
                    tree_meta: i.tree_meta,
                })
                .collect(),
            foreign_keys: self
                .fks
                .iter()
                .map(|f| ForeignKeyDef {
                    name: f.name.clone(),
                    columns: positions(&f.columns),
                    parent: f.parent.clone(),
                    parent_columns: f.parent_columns.clone(),
                    on_delete: f.on_delete,
                    on_update: f.on_update,
                })
                .collect(),
            other_db: self.old.other_db.clone(),
        }
    }

    fn apply(&mut self, item: &AlterItem) -> Result<()> {
        match item {
            AlterItem::AddColumn { def, position } => self.add_column(def, position.as_ref()),
            AlterItem::DropColumn(name) => {
                let i = self.find(name)?;
                self.check_column_unused_by_keys(&self.columns[i].name)?;
                let col = self.columns.remove(i);
                self.sources.remove(i);
                self.drop_refs(&col.name);
                self.stats.push(StatsChange::DropHistogram {
                    table: self.name.clone(),
                    column: col.name,
                });
                self.need(Algorithm::Copy);
                Ok(())
            }
            AlterItem::ModifyColumn { def, position } => {
                self.change_column(&def.name, def, position.as_ref())
            }
            AlterItem::ChangeColumn { old, def, position } => {
                self.change_column(old, def, position.as_ref())
            }
            AlterItem::RenameColumn { from, to } => {
                let i = self.find(from)?;
                self.check_column_name(to, Some(i))?;
                let from = std::mem::replace(&mut self.columns[i].name, to.clone());
                self.rename_refs(&from, to);
                self.stats.push(StatsChange::RenameColumn {
                    table: self.name.clone(),
                    from,
                    to: to.clone(),
                });
                self.need(Algorithm::Instant);
                Ok(())
            }
            AlterItem::SetDefault { column, default } => {
                let i = self.find(column)?;
                let col = &mut self.columns[i];
                col.default = column_default(default, &col.ty, &col.name, col.nullable)?;
                self.need(Algorithm::Instant);
                Ok(())
            }
            AlterItem::DropDefault(column) => {
                let i = self.find(column)?;
                self.columns[i].default = None;
                self.need(Algorithm::Instant);
                Ok(())
            }
            AlterItem::AddIndex {
                name,
                unique,
                columns,
            } => {
                let def = self.def();
                let (name, positions) = validate_index(&def, name.as_deref(), columns)?;
                self.indexes.push(WorkIndex {
                    name,
                    unique: *unique,
                    columns: positions
                        .iter()
                        .map(|&i| self.columns[i].name.clone())
                        .collect(),
                    tree_meta: PageId(0),
                });
                self.indexes_changed = true;
                self.need(Algorithm::Inplace);
                Ok(())
            }
            AlterItem::AddPrimaryKey(columns) => {
                self.check_no_primary_key()?;
                let mut key: Vec<String> = Vec::with_capacity(columns.len());
                for c in columns {
                    let i = self
                        .columns
                        .iter()
                        .position(|x| x.name.eq_ignore_ascii_case(c))
                        .ok_or_else(|| {
                            Error::sql(1072, format!("Key column '{c}' doesn't exist in table"))
                        })?;
                    let col = &mut self.columns[i];
                    if key.contains(&col.name) {
                        return Err(duplicate_column(c));
                    }
                    // Primary-key columns are NOT NULL.
                    col.nullable = false;
                    key.push(col.name.clone());
                }
                self.primary_key = key;
                self.need(Algorithm::Copy);
                Ok(())
            }
            AlterItem::DropIndex(name) => {
                let pos = self
                    .indexes
                    .iter()
                    .position(|i| i.name.eq_ignore_ascii_case(name))
                    .ok_or_else(|| cant_drop(name))?;
                let idx = self.indexes.remove(pos);
                self.note_dropped(&idx.name, idx.columns, idx.unique);
                self.indexes_changed = true;
                self.need(Algorithm::Inplace);
                Ok(())
            }
            AlterItem::DropPrimaryKey => {
                if self.primary_key.is_empty() {
                    return Err(cant_drop("PRIMARY"));
                }
                let columns = std::mem::take(&mut self.primary_key);
                self.note_dropped("PRIMARY", columns, true);
                self.need(Algorithm::Copy);
                Ok(())
            }
            AlterItem::RenameIndex { from, to } => {
                let find = |n: &str| {
                    self.indexes
                        .iter()
                        .position(|i| i.name.eq_ignore_ascii_case(n))
                };
                let pos = find(from).ok_or_else(|| {
                    Error::sql(
                        1176,
                        format!("Key '{from}' doesn't exist in table '{}'", self.old.name),
                    )
                })?;
                if find(to).is_some_and(|j| j != pos) {
                    return Err(Error::sql(1061, format!("Duplicate key name '{to}'")));
                }
                let from = std::mem::replace(&mut self.indexes[pos].name, to.clone());
                self.stats.push(StatsChange::RenameIndex {
                    table: self.name.clone(),
                    from,
                    to: to.clone(),
                });
                self.need(Algorithm::Instant);
                Ok(())
            }
            AlterItem::AddForeignKey(clause) => self.add_foreign_key(clause),
            // Dropped before any other item (`plan_alter`).
            AlterItem::DropForeignKey(_) => Ok(()),
            AlterItem::RenameTable(to) => {
                check_identifier(&to.name)?;
                let to = to.name.to_ascii_lowercase();
                if to != self.name {
                    for fk in &mut self.fks {
                        fk.name = renamed_fk_name(&fk.name, &self.name, &to);
                        if fk.parent == self.name {
                            fk.parent.clone_from(&to);
                        }
                    }
                    self.stats.push(StatsChange::RenameTable {
                        from: std::mem::replace(&mut self.name, to.clone()),
                        to,
                    });
                }
                self.need(Algorithm::Instant);
                Ok(())
            }
            AlterItem::AutoIncrement(n) => {
                self.auto_increment = Some(*n);
                self.need(Algorithm::Inplace);
                Ok(())
            }
            AlterItem::Algorithm(a) => {
                self.requested = *a;
                Ok(())
            }
            AlterItem::Lock(AlterLock::None) => Err(lock_refused("NONE")),
            AlterItem::Lock(AlterLock::Shared) => Err(lock_refused("SHARED")),
            AlterItem::Lock(AlterLock::Default | AlterLock::Exclusive) => Ok(()),
        }
    }

    /// `ADD COLUMN`: INSTANT as the new last column, unless it is
    /// AUTO_INCREMENT or a new primary key; COPY otherwise.
    fn add_column(&mut self, def: &ColumnDef, position: Option<&ColumnPosition>) -> Result<()> {
        self.check_column_name(&def.name, None)?;
        if def.primary_key {
            self.check_no_primary_key()?;
        }
        let mut col = column_from_def(def, def.primary_key)?;
        col.instant = Some(added_value(&col, self.table_is_empty)?);
        let at = self.target(position, self.columns.len())?;
        let instant = at == self.columns.len() && !col.auto_increment && !def.primary_key;
        if def.primary_key {
            self.primary_key = vec![col.name.clone()];
        }
        self.columns.insert(at, col);
        self.sources.insert(at, ColumnSource::Added);
        self.need(if instant {
            Algorithm::Instant
        } else {
            Algorithm::Copy
        });
        Ok(())
    }

    /// `MODIFY` (`old` is the new definition's own name) and `CHANGE`.
    fn change_column(
        &mut self,
        old: &str,
        def: &ColumnDef,
        position: Option<&ColumnPosition>,
    ) -> Result<()> {
        let i = self.find(old)?;
        self.check_column_name(&def.name, Some(i))?;
        if def.primary_key {
            self.check_no_primary_key()?;
        }
        let was_key = self.in_primary_key(&self.columns[i].name);
        let mut col = column_from_def(def, was_key || def.primary_key)?;
        let cur = self.columns.remove(i);
        let source = self.sources.remove(i);
        let at = self.target(position, i)?;
        // What short rows read stays as it was.
        col.instant = cur.instant.clone();
        let mut needed = column_change(&cur, &col, was_key, at != i);
        if cur.name != col.name {
            self.rename_refs(&cur.name, &col.name);
            self.stats.push(StatsChange::RenameColumn {
                table: self.name.clone(),
                from: cur.name.clone(),
                to: col.name.clone(),
            });
        }
        if cur.ty != col.ty {
            self.stats.push(StatsChange::DropHistogram {
                table: self.name.clone(),
                column: col.name.clone(),
            });
        }
        if def.primary_key {
            self.primary_key = vec![col.name.clone()];
            needed = Algorithm::Copy;
        }
        self.columns.insert(at, col);
        self.sources.insert(at, source);
        self.need(needed);
        Ok(())
    }
}

/// What `Work::plan_foreign_keys` decides.
struct KeyPlan {
    children: Vec<TableDef>,
    validate: Vec<usize>,
    added: Vec<usize>,
}

impl Work<'_> {
    /// The foreign key rules of the finished working definition `def`:
    /// ERROR 1553 for a dropped index a key still needs, the keys of other
    /// tables that reference this one rewritten for a rename (and checked
    /// again if a column they use changed type, 3780), and which of this
    /// table's own keys to validate (`validate_foreign_keys`): those added,
    /// and those with a column whose type or nullability changed.
    fn plan_foreign_keys(&self, def: &TableDef) -> Result<KeyPlan> {
        let mut children: Vec<TableDef> = Vec::new();
        let mut keys: Vec<(usize, usize)> = Vec::new();
        for (c, i) in self.ctx.children {
            let at = match children.iter().position(|x| x.name == c.name) {
                Some(p) => p,
                None => {
                    children.push((**c).clone());
                    children.len() - 1
                }
            };
            if let Some(fk) = children[at].foreign_keys.get_mut(*i) {
                for col in &mut fk.parent_columns {
                    for (from, to) in &self.renames {
                        if col.eq_ignore_ascii_case(from) {
                            col.clone_from(to);
                        }
                    }
                }
                fk.parent.clone_from(&self.name);
                keys.push((at, *i));
            }
        }
        let refs: Vec<&ForeignKeyDef> = keys
            .iter()
            .map(|&(at, i)| &children[at].foreign_keys[i])
            .collect();
        check_keys_serve(def, &refs, &self.dropped)?;

        // Columns of the new definition whose type or nullability differ
        // from the one they come from.
        let changed: Vec<bool> = def
            .columns
            .iter()
            .zip(&self.sources)
            .map(|(c, s)| match s {
                ColumnSource::Old(j) => {
                    let o = &self.old.columns[*j];
                    o.ty != c.ty || o.nullable != c.nullable || o.auto_increment != c.auto_increment
                }
                ColumnSource::Added => false,
            })
            .collect();
        let changed_names: Vec<&str> = def
            .columns
            .iter()
            .zip(&changed)
            .filter(|&(_, &c)| c)
            .map(|(c, _)| c.name.as_str())
            .collect();
        let uses = |names: &[String]| {
            names
                .iter()
                .any(|n| changed_names.iter().any(|c| c.eq_ignore_ascii_case(n)))
        };
        if !changed_names.is_empty() {
            let touched: Vec<(Arc<TableDef>, usize)> = keys
                .iter()
                .filter(|&&(at, i)| uses(&children[at].foreign_keys[i].parent_columns))
                .map(|&(at, i)| (Arc::new(children[at].clone()), i))
                .collect();
            validate_new_parent(def, &touched)?;
        }
        let mut validate = Vec::new();
        let mut added = Vec::new();
        for (i, f) in self.fks.iter().enumerate() {
            if f.added {
                added.push(i);
            }
            let child_changed = def.foreign_keys[i].columns.iter().any(|&p| changed[p]);
            let parent_changed = f.parent == self.name && uses(&f.parent_columns);
            if f.added || child_changed || parent_changed {
                validate.push(i);
            }
        }
        // Only the tables whose keys really changed are written.
        let originals = self.ctx.children;
        children.retain(|c| {
            originals
                .iter()
                .find(|(o, _)| o.name == c.name)
                .is_some_and(|(o, _)| **o != *c)
        });
        Ok(KeyPlan {
            children,
            validate,
            added,
        })
    }
}

impl<'a> Work<'a> {
    /// The working copy of `old`, before any item.
    fn new(old: &'a TableDef, table_is_empty: bool, ctx: &'a AlterCtx<'a>) -> Work<'a> {
        Work {
            ctx,
            old,
            table_is_empty,
            name: old.name.clone(),
            columns: old.columns.clone(),
            sources: (0..old.columns.len()).map(ColumnSource::Old).collect(),
            primary_key: old
                .primary_key
                .iter()
                .map(|&i| old.columns[i].name.clone())
                .collect(),
            indexes: old
                .indexes
                .iter()
                .map(|i| WorkIndex {
                    name: i.name.clone(),
                    unique: i.unique,
                    columns: i
                        .columns
                        .iter()
                        .map(|&c| old.columns[c].name.clone())
                        .collect(),
                    tree_meta: i.tree_meta,
                })
                .collect(),
            fks: old
                .foreign_keys
                .iter()
                .map(|f| WorkFk {
                    name: f.name.clone(),
                    columns: f
                        .columns
                        .iter()
                        .map(|&c| old.columns[c].name.clone())
                        .collect(),
                    parent: f.parent.clone(),
                    parent_columns: f.parent_columns.clone(),
                    on_delete: f.on_delete,
                    on_update: f.on_update,
                    added: false,
                })
                .collect(),
            dropped: Vec::new(),
            renames: Vec::new(),
            algorithm: Algorithm::Instant,
            requested: AlterAlgorithm::Default,
            auto_increment: None,
            stats: Vec::new(),
            indexes_changed: false,
        }
    }
}

/// Plans `ALTER TABLE` of `old` with `items`: applies them in order (later
/// items see earlier ones), checks the result against every `CREATE TABLE`
/// rule, and picks the cheapest algorithm every item allows, raised to the
/// one `ALGORITHM=` asks for (ERROR 1846 if that is cheaper).
/// `table_is_empty` decides whether a `NOT NULL DATE` can be added without
/// a default. `DROP FOREIGN KEY` items apply first, so that a statement may
/// drop a key and the column or index it used, or add a key of the same
/// name.
pub(crate) fn plan_alter(
    old: &TableDef,
    items: &[AlterItem],
    table_is_empty: bool,
    ctx: &AlterCtx<'_>,
) -> Result<AlterPlan> {
    let mut w = Work::new(old, table_is_empty, ctx);
    for item in items {
        if let AlterItem::DropForeignKey(name) = item {
            w.drop_foreign_key(name)?;
        }
    }
    for item in items {
        w.apply(item)?;
    }
    if w.columns.is_empty() {
        return Err(Error::sql(
            1090,
            "You can't delete all columns with ALTER TABLE; use DROP TABLE instead",
        ));
    }
    let asked = Algorithm::requested(w.requested);
    let algorithm = asked.map_or(w.algorithm, |a| a.max(w.algorithm));
    let mut def = w.def();
    let keys = w.plan_foreign_keys(&def)?;
    if algorithm == Algorithm::Copy {
        // The rebuild writes full rows into new trees. (Cleared before the
        // checks: a COPY may have moved instant columns.)
        for c in &mut def.columns {
            c.instant = None;
        }
        for idx in &mut def.indexes {
            idx.tree_meta = PageId(0);
        }
    }
    validate_table(&def)?;
    if let Some(asked) = asked.filter(|&a| a < w.algorithm) {
        return Err(Error::sql(
            1846,
            format!(
                "ALGORITHM={} is not supported for this operation. Try ALGORITHM={}.",
                asked.name(),
                w.algorithm.name()
            ),
        ));
    }

    let (build_indexes, drop_trees) = if algorithm == Algorithm::Copy {
        (Vec::new(), Vec::new())
    } else {
        let build = (0..def.indexes.len())
            .filter(|&i| def.indexes[i].tree_meta == PageId(0))
            .collect();
        let drop = old
            .indexes
            .iter()
            .map(|i| i.tree_meta)
            .filter(|t| !def.indexes.iter().any(|i| i.tree_meta == *t))
            .collect();
        (build, drop)
    };
    debug_assert!(def.instant_is_suffix(), "planned instant columns");

    let mut stats = w.stats;
    if algorithm == Algorithm::Copy || w.indexes_changed {
        stats.push(StatsChange::Refresh {
            table: w.name.clone(),
        });
    }
    Ok(AlterPlan {
        def,
        algorithm,
        sources: w.sources,
        build_indexes,
        drop_trees,
        new_name: (w.name != old.name).then_some(w.name),
        auto_increment: w.auto_increment,
        stats,
        children: keys.children,
        validate: keys.validate,
        added: keys.added,
    })
}

impl Exec<'_> {
    /// `ALTER TABLE table items`: plans the statement (`plan_alter`), then
    /// runs it in the DDL transaction: a COPY plan rebuilds the table into
    /// new trees (`copy_rebuild`); an INSTANT or INPLACE one builds the new
    /// index trees and queues the dropped ones to be freed at commit. Then
    /// it moves the AUTO_INCREMENT counter for `AUTO_INCREMENT = n`, and
    /// stores the new definition (under the new name for `RENAME TO`, ERROR
    /// 1050 if that is taken). Its statistics changes wait for the commit
    /// (`stats_at_commit`). Reports the rows copied (0 unless COPY).
    pub(crate) fn alter_table(&mut self, table: &str, items: &[AlterItem]) -> Result<QueryResult> {
        let old = self.lookup(table)?;
        let table_is_empty = self.is_empty(&old)?;
        let children = self.child_keys(&old.name)?;
        let ctx = AlterCtx {
            db: &self.name,
            checks: self.st.foreign_key_checks,
            children: &children,
        };
        let mut plan = plan_alter(&old, items, table_is_empty, &ctx)?;
        if let Some(new) = &plan.new_name
            && self.catalog().get(new)?.is_some()
        {
            return Err(table_exists(new));
        }
        self.validate_plan_keys(&old, &plan)?;
        let rows = if plan.algorithm == Algorithm::Copy {
            self.copy_rebuild(&old, &mut plan)?
        } else {
            0
        };

        // On failure, the statement's rollback undoes the trees' creation.
        for &i in &plan.build_indexes {
            let mut tree = BTree::create(Arc::clone(&self.pool), self.st.txn.as_ref())?;
            plan.def.indexes[i].tree_meta = tree.meta_page();
            let idx = plan.def.indexes[i].clone();
            self.fill_index(&plan.def, &idx, &mut tree)?;
        }
        // Freed only once the commit is durable.
        for &meta in &plan.drop_trees {
            self.drop_tree_at_commit(meta);
        }
        let auto_column = plan.def.columns.iter().position(|c| c.auto_increment);
        let next_auto_inc = match (plan.auto_increment, auto_column) {
            (Some(n), Some(col)) => {
                let next = n.max(self.largest(&plan.def, col)?.saturating_add(1));
                plan.def.next_auto_inc = next;
                Some(next)
            }
            // Ignored without an AUTO_INCREMENT column, as in MySQL.
            _ => None,
        };

        if plan.new_name.is_some() {
            self.catalog().remove(self.st.txn.as_ref(), &old.name)?;
        }
        self.catalog().put(self.st.txn.as_ref(), &plan.def)?;
        self.forget_def(&old.name);
        self.forget_def(&plan.def.name);
        for child in &plan.children {
            self.catalog().put(self.st.txn.as_ref(), child)?;
            self.forget_def(&child.name);
        }
        if self.st.foreign_key_checks {
            self.check_existing_rows(&plan.def, &plan.added)?;
        }
        // The counter follows the stored entry, which the DDL transaction
        // holds until its commit: past this point only a failed commit can
        // undo it, and that breaks the database.
        if let Some(next) = next_auto_inc {
            self.with_counters(&plan.def, |c| c.auto_inc = next);
        }
        self.st.stats_at_commit.extend(plan.stats);
        Ok(QueryResult::Affected { rows })
    }

    /// The foreign key rules that read other tables, for the keys of
    /// `plan.validate` (`validate_foreign_keys`), and for a rename, the
    /// dangling keys that name the table's new name (`check_dangling`).
    fn validate_plan_keys(&self, old: &TableDef, plan: &AlterPlan) -> Result<()> {
        if !plan.validate.is_empty() {
            let fks: Vec<ForeignKeyDef> = plan
                .validate
                .iter()
                .filter_map(|&i| plan.def.foreign_keys.get(i).cloned())
                .collect();
            let mut taken = self.foreign_key_names_elsewhere(&old.name)?;
            taken.extend(
                plan.def
                    .foreign_keys
                    .iter()
                    .enumerate()
                    .filter(|(i, _)| !plan.validate.contains(i))
                    .map(|(_, f)| f.name.to_ascii_lowercase()),
            );
            validate_foreign_keys(
                &plan.def,
                &fks,
                &|p| self.table_def(p),
                self.st.foreign_key_checks,
                &|n| taken.contains(&n.to_ascii_lowercase()),
            )?;
        }
        if plan.new_name.is_some() {
            self.check_fk_names_free(&plan.def, &old.name)?;
        }
        if plan.new_name.is_some() && self.st.foreign_key_checks {
            self.check_dangling(&plan.def, &old.name)?;
        }
        Ok(())
    }

    /// ERROR 1826 if a foreign key of `def`, a renamed table (it was
    /// `old`), has a name that a key of another table has.
    fn check_fk_names_free(&self, def: &TableDef, old: &str) -> Result<()> {
        let taken = self.foreign_key_names_elsewhere(old)?;
        match def
            .foreign_keys
            .iter()
            .find(|f| taken.contains(&f.name.to_ascii_lowercase()))
        {
            Some(f) => Err(Error::sql(
                1826,
                format!("Duplicate foreign key constraint name '{}'", f.name),
            )),
            None => Ok(()),
        }
    }

    /// `RENAME TABLE a TO b, ...`: renames each pair in order, in the one
    /// DDL transaction, so a chain through a temporary name works. A missing
    /// source is ERROR 1146 and a taken target 1050; either undoes every
    /// pair (the statement's rollback). Moving the statistics waits for the
    /// commit.
    pub(crate) fn rename_tables(&mut self, pairs: &[(String, String)]) -> Result<QueryResult> {
        for (from, to) in pairs {
            check_identifier(to)?;
            let Some(mut def) = self.catalog().get(from)? else {
                return Err(crate::names::no_such_table(&self.name, from));
            };
            if self.catalog().get(to)?.is_some() {
                return Err(table_exists(to));
            }
            let old_name = std::mem::replace(&mut def.name, to.to_ascii_lowercase());
            let new_name = def.name.clone();
            rename_table_in_keys(&mut def, &old_name, &new_name);
            self.check_fk_names_free(&def, &old_name)?;
            check_def_size(&def)?;
            if self.st.foreign_key_checks {
                self.check_dangling(&def, &old_name)?;
            }
            // The keys of other tables that reference it follow the name.
            let mut moved: Vec<TableDef> = Vec::new();
            for (child, i) in self.child_keys(&old_name)? {
                let at = match moved.iter().position(|m| m.name == child.name) {
                    Some(p) => p,
                    None => {
                        moved.push((*child).clone());
                        moved.len() - 1
                    }
                };
                if let Some(fk) = moved[at].foreign_keys.get_mut(i) {
                    fk.parent.clone_from(&def.name);
                }
            }
            self.catalog().remove(self.st.txn.as_ref(), from)?;
            self.catalog().put(self.st.txn.as_ref(), &def)?;
            for child in &moved {
                self.catalog().put(self.st.txn.as_ref(), child)?;
                self.forget_def(&child.name);
            }
            self.forget_def(from);
            self.forget_def(to);
            self.st.stats_at_commit.push(StatsChange::RenameTable {
                from: from.to_ascii_lowercase(),
                to: def.name,
            });
        }
        Ok(QueryResult::Affected { rows: 0 })
    }

    /// The COPY rebuild of `old` into `plan.def`, in the DDL transaction
    /// (whose rollback undoes every step): every row of the old clustered
    /// tree (latest versions, in key order, numbered from 1 for errors) is
    /// mapped to the new column list (`new_row`) and inserted into a new
    /// clustered tree under its new key (a new primary key's duplicate is
    /// ERROR 1062; an empty one numbers hidden row ids from 1), then every
    /// index is built into a new tree (`fill_index`, 1062 for UNIQUE). The
    /// table's counters move to the new tree in `plan.def`; the old trees
    /// are freed once the commit is durable. Returns the rows copied.
    fn copy_rebuild(&mut self, old: &TableDef, plan: &mut AlterPlan) -> Result<u64> {
        let def = &mut plan.def;
        let mut table = BTree::create(Arc::clone(&self.pool), self.st.txn.as_ref())?;
        def.tree_meta = table.meta_page();
        // A column that becomes AUTO_INCREMENT numbers the rows as INSERT
        // would, from a counter of its own.
        let auto = def
            .columns
            .iter()
            .position(|c| c.auto_increment)
            .filter(|&a| match plan.sources[a] {
                ColumnSource::Old(i) => !old.columns[i].auto_increment,
                ColumnSource::Added => true,
            });
        let mut next_auto = 1u64;
        let mut next_row_id = 1u64;
        let shape = RowShape::of(old);
        let mut count = 0usize;
        for entry in self
            .tree(old)?
            .rows(Bound::Unbounded, Bound::Unbounded, ReadMode::Latest)?
        {
            let (_, bytes) = entry?;
            count += 1;
            let old_row = decode_row(&bytes, &shape)?;
            let row = new_row(def, &plan.sources, old_row, auto, &mut next_auto, count)?;
            let key = if def.primary_key.is_empty() {
                next_row_id += 1;
                row_id_key(next_row_id - 1)
            } else {
                pk_key(def, &row)
            };
            let bytes = encode_checked(&key, &row)?;
            // The schema lock keeps every other transaction out: a record
            // already there is one this rebuild wrote.
            match table.try_insert_version(self.txn()?, &key, &bytes)? {
                TryInsert::Inserted => {}
                TryInsert::Exists(_) => return Err(duplicate(def, &row)),
                TryInsert::GapLocked(_) => {
                    return Err(Error::sql(
                        1105,
                        "Unknown error: ALTER TABLE met a gap lock",
                    ));
                }
            }
        }
        for i in 0..def.indexes.len() {
            let mut tree = BTree::create(Arc::clone(&self.pool), self.st.txn.as_ref())?;
            def.indexes[i].tree_meta = tree.meta_page();
            let idx = def.indexes[i].clone();
            self.fill_index(def, &idx, &mut tree)?;
        }

        // Counters are keyed by tree: the new tree's start from the stored
        // entry (`with_counters` loads them from it). If the ALTER rolls
        // back, the old tree's are loaded again from its entry, as after a
        // failed DROP TABLE.
        let live = self.with_counters(old, |c| *c);
        def.next_auto_inc = live.auto_inc.max(next_auto);
        def.next_row_id = next_row_id;
        self.forget_counters(old.tree_meta);
        self.drop_tree_at_commit(old.tree_meta);
        for idx in &old.indexes {
            self.drop_tree_at_commit(idx.tree_meta);
        }
        Ok(count as u64)
    }

    /// Whether `def`'s table holds no row. Reads the latest versions: DDL
    /// runs after a full purge, with no other transaction open, so they are
    /// every row there is.
    fn is_empty(&self, def: &TableDef) -> Result<bool> {
        let tree = self.tree(def)?;
        let mut rows = tree.rows(Bound::Unbounded, Bound::Unbounded, ReadMode::Latest)?;
        Ok(rows.next().transpose()?.is_none())
    }

    /// The largest positive value in column `col` of `def`'s table, or 0.
    fn largest(&self, def: &TableDef, col: usize) -> Result<u64> {
        let shape = RowShape::of(def);
        let mut max = 0u64;
        for entry in self
            .tree(def)?
            .rows(Bound::Unbounded, Bound::Unbounded, ReadMode::Latest)?
        {
            let (_, bytes) = entry?;
            if let Some(Value::Int(v)) = decode_row(&bytes, &shape)?.get(col) {
                max = max.max(u64::try_from(*v).unwrap_or(0));
            }
        }
        Ok(max)
    }
}

/// Row `row` (counted from 1) of a COPY, `old_row` of the old table, mapped
/// to `def`'s columns by `sources`: a kept column converted to its new type
/// (`coerce`), an added one its `added_value`. Column `auto`, one that
/// becomes AUTO_INCREMENT, takes `next_auto` for 0 or NULL (and moves it
/// on), and moves it past a positive value. A NULL left in a NOT NULL
/// column is ERROR 1138.
fn new_row(
    def: &TableDef,
    sources: &[ColumnSource],
    mut old_row: Vec<Value>,
    auto: Option<usize>,
    next_auto: &mut u64,
    row: usize,
) -> Result<Vec<Value>> {
    let mut out = Vec::with_capacity(def.columns.len());
    for (i, (col, source)) in def.columns.iter().zip(sources).enumerate() {
        let mut v = match *source {
            ColumnSource::Old(j) => {
                let v = old_row
                    .get_mut(j)
                    .map_or(Value::Null, |v| std::mem::replace(v, Value::Null));
                coerce(v, &col.ty, &col.name, row)?
            }
            ColumnSource::Added => added_value(col, false)?,
        };
        if auto == Some(i) {
            match v {
                Value::Null | Value::Int(0) => {
                    // Past the column's range, `coerce` gives ERROR 1264.
                    let n = i64::try_from(*next_auto).unwrap_or(i64::MAX);
                    v = coerce(Value::Int(n), &col.ty, &col.name, row)?;
                    *next_auto += 1;
                }
                Value::Int(n) if n > 0 => *next_auto = (*next_auto).max(n as u64 + 1),
                _ => {}
            }
        }
        if v == Value::Null && !col.nullable {
            return Err(Error::sql(1138, "Invalid use of NULL value"));
        }
        out.push(v);
    }
    Ok(out)
}

/// ERROR 1050 for a table name that is taken.
fn table_exists(name: &str) -> Error {
    Error::sql(1050, format!("Table '{name}' already exists"))
}

#[cfg(test)]
mod work_tests {
    use super::*;
    use crate::catalog::TableDef;

    #[test]
    #[cfg(debug_assertions)]
    #[should_panic(expected = "unresolved key column")]
    fn def_refuses_unresolved_key_column() {
        let old = TableDef {
            name: "t".to_string(),
            columns: vec![Column {
                name: "a".to_string(),
                ty: rustql_sql::DataType::Int,
                nullable: false,
                default: None,
                auto_increment: false,
                instant: None,
            }],
            primary_key: vec![0],
            tree_meta: PageId(10),
            next_auto_inc: 1,
            next_row_id: 1,
            indexes: Vec::new(),
            foreign_keys: Vec::new(),
            other_db: None,
        };
        let ctx = AlterCtx {
            db: "test",
            checks: true,
            children: &[],
        };
        let mut w = Work::new(&old, true, &ctx);
        w.primary_key = vec!["a".to_string(), "gone".to_string()];
        w.def();
    }
}
