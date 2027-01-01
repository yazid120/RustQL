//! ALTER TABLE and RENAME TABLE. Planning (`plan_alter`) applies the items
//! of one statement, in order, to a working copy of the table's definition,
//! checks the result against every CREATE TABLE rule, and picks the
//! algorithm (INSTANT < INPLACE < COPY); `Exec::alter_table` then runs the
//! plan, and `Exec::rename_tables` renames tables.

use std::ops::Bound;
use std::sync::Arc;

use rustql_sql::{AlterAlgorithm, AlterItem, AlterLock, ColumnDef, ColumnPosition, DataType};
use rustql_storage::{BTree, PageId, ReadMode};

use crate::catalog::{Column, IndexDef, TableDef};
use crate::database::QueryResult;
use crate::ddl::{
    check_def_size, check_identifier, column_default, column_from_def, validate_table,
};
use crate::encoding::{RowShape, decode_row};
use crate::error::{Error, Result};
use crate::index::validate_index;
use crate::session::{Exec, unsupported};
use crate::stats::StatsChange;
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

/// The working copy the items apply to, in order.
struct Work<'a> {
    old: &'a TableDef,
    table_is_empty: bool,
    /// The table's name so far (lowercased).
    name: String,
    columns: Vec<Column>,
    sources: Vec<ColumnSource>,
    primary_key: Vec<String>,
    indexes: Vec<WorkIndex>,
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

    /// Renames column `from` to `to` in the keys.
    fn rename_refs(&mut self, from: &str, to: &str) {
        let keys = self
            .indexes
            .iter_mut()
            .map(|i| &mut i.columns)
            .chain(std::iter::once(&mut self.primary_key));
        for key in keys {
            for c in key.iter_mut().filter(|c| c.eq_ignore_ascii_case(from)) {
                *c = to.to_string();
            }
        }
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
            names
                .iter()
                .filter_map(|n| self.columns.iter().position(|c| c.name == *n))
                .collect()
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
            other_db: self.old.other_db.clone(),
        }
    }

    fn apply(&mut self, item: &AlterItem) -> Result<()> {
        match item {
            AlterItem::AddColumn { def, position } => self.add_column(def, position.as_ref()),
            AlterItem::DropColumn(name) => {
                let i = self.find(name)?;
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
                self.indexes.remove(pos);
                self.indexes_changed = true;
                self.need(Algorithm::Inplace);
                Ok(())
            }
            AlterItem::DropPrimaryKey => {
                if self.primary_key.is_empty() {
                    return Err(cant_drop("PRIMARY"));
                }
                self.primary_key.clear();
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
            AlterItem::RenameTable(to) => {
                check_identifier(&to.name)?;
                let to = to.name.to_ascii_lowercase();
                if to != self.name {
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

/// Plans `ALTER TABLE` of `old` with `items`: applies them in order (later
/// items see earlier ones), checks the result against every `CREATE TABLE`
/// rule, and picks the cheapest algorithm every item allows, raised to the
/// one `ALGORITHM=` asks for (ERROR 1846 if that is cheaper).
/// `table_is_empty` decides whether a `NOT NULL DATE` can be added without
/// a default.
pub(crate) fn plan_alter(
    old: &TableDef,
    items: &[AlterItem],
    table_is_empty: bool,
) -> Result<AlterPlan> {
    let mut w = Work {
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
        algorithm: Algorithm::Instant,
        requested: AlterAlgorithm::Default,
        auto_increment: None,
        stats: Vec::new(),
        indexes_changed: false,
    };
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
    })
}

impl Exec<'_> {
    /// `ALTER TABLE table items`: plans the statement (`plan_alter`), then
    /// runs an INSTANT or INPLACE plan in the DDL transaction: builds the
    /// new index trees, queues the dropped ones to be freed at commit, moves
    /// the AUTO_INCREMENT counter, and stores the new definition (under the
    /// new name for `RENAME TO`, ERROR 1050 if that is taken). Its
    /// statistics changes wait for the commit (`stats_at_commit`).
    pub(crate) fn alter_table(&mut self, table: &str, items: &[AlterItem]) -> Result<QueryResult> {
        let old = self.lookup(table)?;
        let table_is_empty = self.is_empty(&old)?;
        let mut plan = plan_alter(&old, items, table_is_empty)?;
        if plan.algorithm == Algorithm::Copy {
            return Err(unsupported("ALTER TABLE ... COPY"));
        }
        if let Some(new) = &plan.new_name
            && self.catalog().get(new)?.is_some()
        {
            return Err(table_exists(new));
        }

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
        // The counter follows the stored entry, which the DDL transaction
        // holds until its commit: past this point only a failed commit can
        // undo it, and that breaks the database.
        if let Some(next) = next_auto_inc {
            self.with_counters(&plan.def, |c| c.auto_inc = next);
        }
        self.st.stats_at_commit.extend(plan.stats);
        Ok(QueryResult::Affected { rows: 0 })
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
            def.name = to.to_ascii_lowercase();
            check_def_size(&def)?;
            self.catalog().remove(self.st.txn.as_ref(), from)?;
            self.catalog().put(self.st.txn.as_ref(), &def)?;
            self.forget_def(from);
            self.forget_def(to);
            self.st.stats_at_commit.push(StatsChange::RenameTable {
                from: from.to_ascii_lowercase(),
                to: def.name,
            });
        }
        Ok(QueryResult::Affected { rows: 0 })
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

/// ERROR 1050 for a table name that is taken.
fn table_exists(name: &str) -> Error {
    Error::sql(1050, format!("Table '{name}' already exists"))
}

#[cfg(test)]
mod tests {
    use rustql_sql::{AlterItem, DataType, Statement, parse};
    use rustql_storage::PageId;

    use super::*;
    use crate::catalog::{IndexDef, TableDef};
    use crate::ddl::column_from_def;
    use crate::error::Error;
    use crate::index::validate_index;
    use crate::stats::StatsChange;
    use crate::value::Value;

    /// The definition `CREATE TABLE` would store for `sql`, with tree ids
    /// 10 for the table and 100, 101, ... for its indexes.
    fn table(sql: &str) -> TableDef {
        let Statement::CreateTable(ct) = parse(sql).unwrap().remove(0) else {
            panic!("not a CREATE TABLE: {sql}");
        };
        let primary_key: Vec<usize> = match ct.primary_keys.first() {
            Some(names) => names
                .iter()
                .map(|n| {
                    ct.columns
                        .iter()
                        .position(|c| c.name.eq_ignore_ascii_case(n))
                        .unwrap()
                })
                .collect(),
            None => (0..ct.columns.len())
                .filter(|&i| ct.columns[i].primary_key)
                .collect(),
        };
        let mut def = TableDef {
            name: ct.name.name.to_ascii_lowercase(),
            columns: ct
                .columns
                .iter()
                .enumerate()
                .map(|(i, c)| column_from_def(c, primary_key.contains(&i)).unwrap())
                .collect(),
            primary_key,
            tree_meta: PageId(10),
            next_auto_inc: 1,
            next_row_id: 1,
            indexes: Vec::new(),
            other_db: None,
        };
        for (k, clause) in ct.indexes.iter().enumerate() {
            let (name, columns) =
                validate_index(&def, clause.name.as_deref(), &clause.columns).unwrap();
            def.indexes.push(IndexDef {
                name,
                unique: clause.unique,
                columns,
                tree_meta: PageId(100 + k as u64),
            });
        }
        def
    }

    fn items(sql: &str) -> Vec<AlterItem> {
        match parse(&format!("ALTER TABLE t {sql}")).unwrap().remove(0) {
            Statement::AlterTable { items, .. } => items,
            other => panic!("not an ALTER TABLE: {other:?}"),
        }
    }

    /// Plans `ALTER TABLE t <sql>` on `def`, a table holding rows.
    fn alter(def: &TableDef, sql: &str) -> Result<AlterPlan> {
        plan_alter(def, &items(sql), false)
    }

    fn alter_empty(def: &TableDef, sql: &str) -> Result<AlterPlan> {
        plan_alter(def, &items(sql), true)
    }

    fn algorithm(def: &TableDef, sql: &str) -> Algorithm {
        match alter(def, sql) {
            Ok(p) => p.algorithm,
            Err(e) => panic!("ALTER TABLE t {sql}: {e}"),
        }
    }

    fn err(r: Result<AlterPlan>) -> (u16, String) {
        match r {
            Ok(p) => panic!("expected an error, got {p:?}"),
            Err(Error::Sql { code, message }) => (code, message),
            Err(e) => panic!("unexpected error {e}"),
        }
    }

    fn names(def: &TableDef) -> Vec<&str> {
        def.columns.iter().map(|c| c.name.as_str()).collect()
    }

    fn base() -> TableDef {
        table(
            "CREATE TABLE t (id INT PRIMARY KEY, a INT, b INT, v VARCHAR(10), \
             n INT NOT NULL, d INT DEFAULT 1, KEY kb (b), UNIQUE KEY ua (a))",
        )
    }

    #[test]
    fn algorithm_table() {
        use Algorithm::*;
        let t = base();
        let cases: &[(&str, Algorithm)] = &[
            // ADD COLUMN as the last column, and otherwise.
            ("ADD COLUMN c INT", Instant),
            ("ADD COLUMN c INT NOT NULL", Instant),
            ("ADD COLUMN c INT AFTER d", Instant),
            ("ADD COLUMN c INT FIRST", Copy),
            ("ADD COLUMN c INT AFTER a", Copy),
            ("ADD COLUMN (c INT, e INT)", Instant),
            // DROP COLUMN.
            ("DROP COLUMN b", Copy),
            // RENAME COLUMN, and CHANGE that only renames.
            ("RENAME COLUMN b TO bb", Instant),
            ("CHANGE b bb INT", Instant),
            // Defaults.
            ("ALTER COLUMN b SET DEFAULT 7", Instant),
            ("ALTER COLUMN d DROP DEFAULT", Instant),
            ("MODIFY b INT DEFAULT 4", Instant),
            ("CHANGE b b INT DEFAULT 4", Instant),
            // Widening VARCHAR, and VARCHAR to TEXT.
            ("MODIFY v VARCHAR(20)", Inplace),
            ("MODIFY v TEXT", Inplace),
            ("CHANGE v w VARCHAR(20)", Inplace),
            // NOT NULL to NULL.
            ("MODIFY n INT NULL", Inplace),
            // Any other MODIFY/CHANGE.
            ("MODIFY v VARCHAR(5)", Copy),
            ("MODIFY b BIGINT", Copy),
            ("MODIFY b INT NOT NULL", Copy),
            ("MODIFY b INT FIRST", Copy),
            ("MODIFY b INT AFTER v", Copy),
            ("MODIFY d INT AFTER a", Copy),
            ("MODIFY b INT AFTER a", Instant),
            ("MODIFY id INT AUTO_INCREMENT", Copy),
            // Same as the current column.
            ("MODIFY b INT", Instant),
            ("MODIFY n INT NOT NULL", Instant),
            ("MODIFY d INT DEFAULT 1", Instant),
            // Indexes.
            ("ADD INDEX (v)", Inplace),
            ("ADD UNIQUE (v)", Inplace),
            ("DROP INDEX kb", Inplace),
            ("RENAME INDEX kb TO kb2", Instant),
            // Primary key.
            ("DROP PRIMARY KEY", Copy),
            ("MODIFY id BIGINT", Copy),
            ("RENAME TO u", Instant),
            ("AUTO_INCREMENT = 5", Inplace),
            ("ADD COLUMN c INT, ADD INDEX (c)", Inplace),
        ];
        for &(sql, want) in cases {
            assert_eq!(algorithm(&t, sql), want, "ALTER TABLE t {sql}");
        }
        let heap = table("CREATE TABLE t (a INT, b INT)");
        assert_eq!(algorithm(&heap, "ADD PRIMARY KEY (a)"), Copy);
        assert_eq!(
            algorithm(&heap, "ADD COLUMN c INT AUTO_INCREMENT PRIMARY KEY"),
            Copy
        );
        let keyed = table("CREATE TABLE t (k VARCHAR(10) PRIMARY KEY, a INT)");
        assert_eq!(algorithm(&keyed, "MODIFY k VARCHAR(20)"), Copy);
    }

    #[test]
    fn requested_algorithm_checks() {
        let t = base();
        assert_eq!(
            err(alter(&t, "ALGORITHM=INSTANT, DROP COLUMN b")),
            (
                1846,
                "ALGORITHM=INSTANT is not supported for this operation. Try ALGORITHM=COPY."
                    .to_string()
            )
        );
        assert_eq!(
            err(alter(&t, "ALGORITHM=INSTANT, ADD INDEX (v)")).1,
            "ALGORITHM=INSTANT is not supported for this operation. Try ALGORITHM=INPLACE."
        );
        assert_eq!(
            err(alter(&t, "MODIFY b BIGINT, ALGORITHM=INPLACE")).1,
            "ALGORITHM=INPLACE is not supported for this operation. Try ALGORITHM=COPY."
        );
        assert_eq!(algorithm(&t, "ALGORITHM=COPY"), Algorithm::Copy);
        assert_eq!(
            algorithm(&t, "ALGORITHM=INPLACE, RENAME COLUMN a TO b2"),
            Algorithm::Inplace
        );
        assert_eq!(
            algorithm(&t, "ALGORITHM=DEFAULT, RENAME COLUMN a TO b2"),
            Algorithm::Instant
        );
        assert_eq!(
            algorithm(&t, "ALGORITHM=INSTANT, ADD COLUMN c INT"),
            Algorithm::Instant
        );
    }

    #[test]
    fn lock_checks() {
        let t = base();
        let text = |l: &str| {
            format!(
                "LOCK={l} is not supported. Reason: RustQL runs ALTER TABLE with an exclusive \
                 lock. Try LOCK=EXCLUSIVE."
            )
        };
        assert_eq!(err(alter(&t, "LOCK=NONE")), (1846, text("NONE")));
        assert_eq!(
            err(alter(&t, "ADD c INT, LOCK=SHARED")),
            (1846, text("SHARED"))
        );
        assert_eq!(algorithm(&t, "LOCK=EXCLUSIVE"), Algorithm::Instant);
        assert_eq!(algorithm(&t, "LOCK=DEFAULT"), Algorithm::Instant);
    }

    #[test]
    fn items_see_earlier_items() {
        let t = table("CREATE TABLE t (a INT, x INT)");
        let p = alter(&t, "ADD COLUMN c INT, ADD INDEX (c)").unwrap();
        assert_eq!(p.def.indexes.len(), 1);
        assert_eq!(p.def.indexes[0].name, "c");
        assert_eq!(p.def.indexes[0].columns, vec![2]);
        assert_eq!(p.def.indexes[0].tree_meta, PageId(0));
        assert_eq!(p.build_indexes, vec![0]);

        let p = alter(&t, "RENAME COLUMN a TO b, MODIFY b BIGINT").unwrap();
        assert_eq!(names(&p.def), ["b", "x"]);
        assert_eq!(p.def.columns[0].ty, DataType::BigInt);

        assert_eq!(
            err(alter(&t, "MODIFY b BIGINT, RENAME COLUMN a TO b")),
            (1054, "Unknown column 'b' in 't'".to_string())
        );
        // A column may be dropped and added again.
        let p = alter(&t, "DROP COLUMN x, ADD COLUMN x VARCHAR(3)").unwrap();
        assert_eq!(names(&p.def), ["a", "x"]);
        assert_eq!(p.sources, [ColumnSource::Old(0), ColumnSource::Added]);
    }

    #[test]
    fn positions() {
        let t = table("CREATE TABLE t (a INT, b INT, KEY kb (b))");
        let p = alter(&t, "ADD x INT FIRST").unwrap();
        assert_eq!(names(&p.def), ["x", "a", "b"]);
        assert_eq!(
            p.sources,
            [
                ColumnSource::Added,
                ColumnSource::Old(0),
                ColumnSource::Old(1)
            ]
        );
        // Index positions follow the columns.
        assert_eq!(p.def.indexes[0].columns, vec![2]);

        let p = alter(&t, "ADD x INT AFTER a").unwrap();
        assert_eq!(names(&p.def), ["a", "x", "b"]);
        assert_eq!(
            p.sources,
            [
                ColumnSource::Old(0),
                ColumnSource::Added,
                ColumnSource::Old(1)
            ]
        );

        let p = alter(&t, "MODIFY b INT FIRST").unwrap();
        assert_eq!(names(&p.def), ["b", "a"]);
        assert_eq!(p.sources, [ColumnSource::Old(1), ColumnSource::Old(0)]);
        assert_eq!(p.def.indexes[0].columns, vec![0]);

        assert_eq!(
            err(alter(&t, "ADD x INT AFTER nope")),
            (1054, "Unknown column 'nope' in 't'".to_string())
        );
    }

    #[test]
    fn instant_defaults() {
        let t = table("CREATE TABLE t (a INT)");
        let instant = |sql: &str, empty: bool| {
            let p = if empty {
                alter_empty(&t, sql)
            } else {
                alter(&t, sql)
            }
            .unwrap();
            assert_eq!(p.algorithm, Algorithm::Instant, "{sql}");
            p.def.columns[1].instant.clone()
        };
        for empty in [false, true] {
            assert_eq!(instant("ADD c INT", empty), Some(Value::Null));
            assert_eq!(instant("ADD c INT DEFAULT 3", empty), Some(Value::Int(3)));
            assert_eq!(
                instant("ADD c INT NOT NULL DEFAULT 3", empty),
                Some(Value::Int(3))
            );
            assert_eq!(instant("ADD c INT NOT NULL", empty), Some(Value::Int(0)));
            assert_eq!(
                instant("ADD c DOUBLE NOT NULL", empty),
                Some(Value::Double(0.0))
            );
            assert_eq!(
                instant("ADD c VARCHAR(5) NOT NULL", empty),
                Some(Value::Text(String::new()))
            );
            assert_eq!(instant("ADD c DATE", empty), Some(Value::Null));
        }
        assert_eq!(instant("ADD c DATE NOT NULL", true), Some(Value::Null));
        assert_eq!(instant("ADD c DATETIME NOT NULL", true), Some(Value::Null));
        assert_eq!(
            err(alter(&t, "ADD c DATE NOT NULL")),
            (
                1292,
                "Incorrect date value: '0000-00-00' for column 'c' at row 1".to_string()
            )
        );
        assert_eq!(
            err(alter(&t, "ADD c DATETIME NOT NULL")),
            (
                1292,
                "Incorrect datetime value: '0000-00-00 00:00:00' for column 'c' at row 1"
                    .to_string()
            )
        );
        // The original column stays regular; two adds stack up.
        let p = alter(&t, "ADD c INT, ADD e INT DEFAULT 2").unwrap();
        assert_eq!(p.def.columns[0].instant, None);
        assert_eq!(p.def.columns[2].instant, Some(Value::Int(2)));
        // An INPLACE plan keeps them, a COPY plan clears every one.
        let p = alter(&t, "ADD c INT, ADD INDEX (c)").unwrap();
        assert_eq!(p.def.columns[1].instant, Some(Value::Null));
        let mut short = p.def.clone();
        short.indexes.clear();
        let p = alter(&short, "ADD e INT").unwrap();
        assert_eq!(p.def.columns[1].instant, Some(Value::Null));
        assert_eq!(p.def.columns[2].instant, Some(Value::Null));
        let p = alter(&short, "ADD e INT FIRST").unwrap();
        assert_eq!(p.algorithm, Algorithm::Copy);
        assert!(p.def.columns.iter().all(|c| c.instant.is_none()));
        let p = alter(&short, "ALGORITHM=COPY").unwrap();
        assert!(p.def.columns.iter().all(|c| c.instant.is_none()));
        // Moving an instant column (old or just added) ahead of a regular one.
        for sql in ["MODIFY c INT FIRST", "ADD e INT, MODIFY e INT AFTER a"] {
            let p = alter(&short, sql).unwrap();
            assert_eq!(p.algorithm, Algorithm::Copy, "{sql}");
            assert!(p.def.columns.iter().all(|c| c.instant.is_none()), "{sql}");
        }
        // A widening MODIFY of an instant column keeps what short rows read.
        let p = alter(&short, "MODIFY c BIGINT NULL, ALGORITHM=COPY").unwrap();
        assert_eq!(p.def.columns[1].ty, DataType::BigInt);
        let wide = table("CREATE TABLE t (a INT)");
        let wide = alter(&wide, "ADD s VARCHAR(3) DEFAULT 'x'").unwrap().def;
        let p = alter(&wide, "MODIFY s VARCHAR(9) DEFAULT 'y'").unwrap();
        assert_eq!(p.algorithm, Algorithm::Inplace);
        assert_eq!(p.def.columns[1].instant, Some(Value::Text("x".into())));
        assert_eq!(p.def.columns[1].default, Some(Value::Text("y".into())));
    }

    #[test]
    fn drop_column_fixes_indexes() {
        let t = table("CREATE TABLE t (a INT, b INT, c INT, KEY kab (a, b), KEY kb (b))");
        let p = alter(&t, "DROP COLUMN b").unwrap();
        assert_eq!(names(&p.def), ["a", "c"]);
        assert_eq!(p.def.indexes.len(), 1);
        assert_eq!(p.def.indexes[0].name, "kab");
        assert_eq!(p.def.indexes[0].columns, vec![0]);

        let t = table("CREATE TABLE t (a INT, b INT, c INT, KEY kc (c), PRIMARY KEY (a, b))");
        let p = alter(&t, "DROP COLUMN a").unwrap();
        assert_eq!(p.def.primary_key, vec![0]);
        assert_eq!(p.def.indexes[0].columns, vec![1]);
        let p = alter(&t, "DROP COLUMN a, DROP COLUMN b").unwrap();
        assert!(p.def.primary_key.is_empty());
        assert_eq!(names(&p.def), ["c"]);
        assert_eq!(p.def.indexes[0].columns, vec![0]);

        assert_eq!(
            err(alter(&t, "DROP COLUMN a, DROP COLUMN b, DROP COLUMN c")),
            (
                1090,
                "You can't delete all columns with ALTER TABLE; use DROP TABLE instead".to_string()
            )
        );
        assert_eq!(err(alter(&t, "DROP COLUMN nope")).0, 1054);
    }

    #[test]
    fn checks() {
        let t = base();
        assert_eq!(
            err(alter(&t, "ADD COLUMN b INT")),
            (1060, "Duplicate column name 'b'".to_string())
        );
        assert_eq!(err(alter(&t, "RENAME COLUMN a TO B")).0, 1060);
        assert_eq!(err(alter(&t, "CHANGE a b INT")).0, 1060);
        assert_eq!(
            err(alter(&t, "ADD INDEX kb (v)")),
            (1061, "Duplicate key name 'kb'".to_string())
        );
        assert_eq!(err(alter(&t, "RENAME INDEX kb TO ua")).0, 1061);
        assert_eq!(
            err(alter(&t, "ADD PRIMARY KEY (a)")),
            (1068, "Multiple primary key defined".to_string())
        );
        assert_eq!(err(alter(&t, "ADD c INT PRIMARY KEY")).0, 1068);
        assert_eq!(err(alter(&t, "ADD INDEX (nope)")).0, 1072);
        assert_eq!(err(alter(&t, "MODIFY v TEXT, ADD INDEX (v)")).0, 1170);
        assert_eq!(err(alter(&t, "ADD INDEX (v), MODIFY v TEXT")).0, 1170);

        let auto = table("CREATE TABLE t (id INT AUTO_INCREMENT PRIMARY KEY, a INT)");
        assert_eq!(err(alter(&auto, "DROP PRIMARY KEY")).0, 1075);
        assert_eq!(err(alter(&auto, "MODIFY a INT AUTO_INCREMENT")).0, 1075);
        assert_eq!(
            err(alter(&auto, "MODIFY id VARCHAR(5) AUTO_INCREMENT")).0,
            1075
        );

        assert_eq!(
            err(alter(&t, "DROP INDEX nope")),
            (
                1091,
                "Can't DROP 'nope'; check that column/key exists".to_string()
            )
        );
        let heap = table("CREATE TABLE t (a INT)");
        assert_eq!(
            err(alter(&heap, "DROP PRIMARY KEY")),
            (
                1091,
                "Can't DROP 'PRIMARY'; check that column/key exists".to_string()
            )
        );
        assert_eq!(
            err(alter(&t, "RENAME INDEX nope TO x")),
            (1176, "Key 'nope' doesn't exist in table 't'".to_string())
        );
        assert_eq!(
            err(alter(&t, "ALTER COLUMN n SET DEFAULT NULL")),
            (1067, "Invalid default value for 'n'".to_string())
        );
        assert_eq!(err(alter(&t, "ALTER COLUMN b SET DEFAULT 'x'")).0, 1067);
        assert_eq!(err(alter(&t, "ADD c INT NOT NULL DEFAULT NULL")).0, 1067);
        assert_eq!(err(alter(&t, "ALTER COLUMN nope DROP DEFAULT")).0, 1054);
        assert_eq!(err(alter(&t, "MODIFY nope INT")).0, 1054);
        assert_eq!(err(alter(&t, "CHANGE nope x INT")).0, 1054);
        assert_eq!(err(alter(&t, "RENAME COLUMN nope TO x")).0, 1054);
    }

    #[test]
    fn plan_fields() {
        let t = base();
        let p = alter(&t, "DROP INDEX kb, ADD INDEX kv (v)").unwrap();
        assert_eq!(p.algorithm, Algorithm::Inplace);
        assert_eq!(p.drop_trees, vec![PageId(100)]);
        assert_eq!(p.build_indexes, vec![1]);
        assert_eq!(p.def.indexes[0].tree_meta, PageId(101));

        let p = alter(&t, "RENAME TO U").unwrap();
        assert_eq!(p.new_name.as_deref(), Some("u"));
        assert_eq!(p.def.name, "u");
        assert_eq!(alter(&t, "RENAME TO t").unwrap().new_name, None);
        assert_eq!(
            alter(&t, "AUTO_INCREMENT = 5").unwrap().auto_increment,
            Some(5)
        );

        let p = alter(&t, "DROP PRIMARY KEY, ADD PRIMARY KEY (b)").unwrap();
        assert_eq!(p.def.primary_key, vec![2]);
        assert!(!p.def.columns[2].nullable);
        assert_eq!(p.algorithm, Algorithm::Copy);
        // COPY rebuilds every index.
        assert!(p.def.indexes.iter().all(|i| i.tree_meta == PageId(0)));
        assert!(p.build_indexes.is_empty() && p.drop_trees.is_empty());
    }

    #[test]
    fn stats_changes() {
        let t = base();
        let s = |x: &str| x.to_string();
        let p = alter(&t, "RENAME COLUMN b TO bb, RENAME INDEX kb TO kbb").unwrap();
        assert_eq!(
            p.stats,
            vec![
                StatsChange::RenameColumn {
                    table: s("t"),
                    from: s("b"),
                    to: s("bb")
                },
                StatsChange::RenameIndex {
                    table: s("t"),
                    from: s("kb"),
                    to: s("kbb")
                },
            ]
        );
        let p = alter(&t, "DROP COLUMN b").unwrap();
        assert_eq!(
            p.stats,
            vec![
                StatsChange::DropHistogram {
                    table: s("t"),
                    column: s("b")
                },
                StatsChange::Refresh { table: s("t") },
            ]
        );
        let p = alter(&t, "ALGORITHM=COPY").unwrap();
        assert_eq!(p.stats, vec![StatsChange::Refresh { table: s("t") }]);
        let p = alter(&t, "RENAME TO u, CHANGE b c BIGINT").unwrap();
        assert_eq!(
            p.stats,
            vec![
                StatsChange::RenameTable {
                    from: s("t"),
                    to: s("u")
                },
                StatsChange::RenameColumn {
                    table: s("u"),
                    from: s("b"),
                    to: s("c")
                },
                StatsChange::DropHistogram {
                    table: s("u"),
                    column: s("c")
                },
                StatsChange::Refresh { table: s("u") },
            ]
        );
        let p = alter(&t, "ADD INDEX (v)").unwrap();
        assert_eq!(p.stats, vec![StatsChange::Refresh { table: s("t") }]);
        let p = alter(&t, "MODIFY v VARCHAR(20)").unwrap();
        assert_eq!(
            p.stats,
            vec![StatsChange::DropHistogram {
                table: s("t"),
                column: s("v")
            }]
        );
        assert!(alter(&t, "ADD c INT").unwrap().stats.is_empty());
    }
}

#[cfg(test)]
mod exec_tests {
    use crate::Value;
    use crate::database::Database;
    use crate::test_util::{err, query, run, tmp};

    fn ints(v: &[i64]) -> Vec<Vec<Value>> {
        v.iter().map(|&i| vec![Value::Int(i)]).collect()
    }

    /// The text of the first EXPLAIN line.
    fn explain(s: &mut crate::Session<'_>, sql: &str) -> String {
        match query(s, &format!("EXPLAIN {sql}")).remove(0).remove(0) {
            Value::Text(t) => t,
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn alter_commits_open_transaction() {
        let (_g, p) = tmp();
        let db = Database::open(&p).unwrap();
        let mut s = db.session();
        run(&mut s, "CREATE TABLE t (id INT PRIMARY KEY)");
        run(&mut s, "BEGIN");
        run(&mut s, "INSERT INTO t VALUES (1)");
        run(&mut s, "ALTER TABLE t ADD c INT");
        run(&mut s, "ROLLBACK");
        assert_eq!(query(&mut s, "SELECT COUNT(*) FROM t"), ints(&[1]));
        assert_eq!(
            query(&mut s, "SELECT id, c FROM t"),
            vec![vec![Value::Int(1), Value::Null]]
        );
    }

    #[test]
    fn rename_seen_by_other_session() {
        let (_g, p) = tmp();
        let db = Database::open(&p).unwrap();
        let mut a = db.session();
        let mut b = db.session();
        run(&mut a, "CREATE TABLE t (id INT PRIMARY KEY)");
        run(&mut a, "INSERT INTO t VALUES (1), (2)");
        assert_eq!(query(&mut b, "SELECT * FROM t"), ints(&[1, 2]));
        run(&mut a, "RENAME TABLE t TO u");
        assert_eq!(
            err(&mut b, "SELECT * FROM t"),
            format!("ERROR 1146: Table '{}.t' doesn't exist", db.name())
        );
        assert_eq!(query(&mut b, "SELECT * FROM u"), ints(&[1, 2]));
        // The same through ALTER TABLE ... RENAME TO.
        run(&mut a, "ALTER TABLE u RENAME TO v");
        assert!(err(&mut b, "SELECT * FROM u").starts_with("ERROR 1146"));
        assert_eq!(query(&mut b, "SELECT * FROM v"), ints(&[1, 2]));
    }

    #[test]
    fn stats_follow_rename() {
        let (_g, p) = tmp();
        let db = Database::open(&p).unwrap();
        let mut s = db.session();
        run(&mut s, "CREATE TABLE t (id INT PRIMARY KEY, a INT)");
        run(&mut s, "INSERT INTO t VALUES (1, 1), (2, 2), (3, 3)");
        run(&mut s, "ANALYZE TABLE t");
        let before = explain(&mut s, "SELECT * FROM t");
        assert!(before.contains("rows=3"), "{before}");
        run(&mut s, "RENAME TABLE t TO u");
        assert!(db.shared.table_stats("t").is_none());
        assert_eq!(db.shared.table_stats("u").map(|st| st.rows), Some(3));
        assert_eq!(
            explain(&mut s, "SELECT * FROM u"),
            before.replace(" t", " u")
        );
        run(&mut s, "ALTER TABLE u RENAME TO w");
        assert!(db.shared.table_stats("u").is_none());
        assert_eq!(db.shared.table_stats("w").map(|st| st.rows), Some(3));
    }

    #[test]
    fn failed_rename_keeps_stats() {
        let (_g, p) = tmp();
        let db = Database::open(&p).unwrap();
        let mut s = db.session();
        run(&mut s, "CREATE TABLE t (id INT PRIMARY KEY)");
        run(&mut s, "INSERT INTO t VALUES (1), (2)");
        run(&mut s, "ANALYZE TABLE t");
        let stats = db.shared.table_stats("t").expect("analyzed");
        assert!(err(&mut s, "RENAME TABLE t TO u, x TO y").starts_with("ERROR 1146"));
        assert_eq!(db.shared.table_stats("t"), Some(stats));
        assert!(db.shared.table_stats("u").is_none());
        assert_eq!(query(&mut s, "SELECT COUNT(*) FROM t"), ints(&[2]));
        assert!(err(&mut s, "SELECT * FROM u").starts_with("ERROR 1146"));
    }

    #[test]
    fn stats_follow_column_and_index_changes() {
        let (_g, p) = tmp();
        let db = Database::open(&p).unwrap();
        let mut s = db.session();
        run(
            &mut s,
            "CREATE TABLE t (id INT PRIMARY KEY, b INT, v VARCHAR(5), KEY kb (b))",
        );
        run(
            &mut s,
            "INSERT INTO t VALUES (1, 1, 'a'), (2, 2, 'b'), (3, 3, 'a')",
        );
        run(&mut s, "ANALYZE TABLE t UPDATE HISTOGRAM ON b, v");
        run(
            &mut s,
            "ALTER TABLE t RENAME COLUMN b TO bb, RENAME INDEX kb TO kb2, MODIFY v VARCHAR(9)",
        );
        let st = db.shared.table_stats("t").expect("statistics");
        let hist: Vec<&str> = st.histograms.iter().map(|(c, _)| c.as_str()).collect();
        assert_eq!(hist, ["bb"]);
        let idx: Vec<&str> = st.indexes.iter().map(|i| i.name.as_str()).collect();
        assert_eq!(idx, ["PRIMARY", "kb2"]);
        // Adding an index refreshes them: the new index gets its own.
        run(&mut s, "ALTER TABLE t ADD INDEX kv (v)");
        let st = db.shared.table_stats("t").expect("statistics");
        let idx: Vec<&str> = st.indexes.iter().map(|i| i.name.as_str()).collect();
        assert_eq!(idx, ["PRIMARY", "kb2", "kv"]);
        assert_eq!(st.histograms.len(), 1);
        // A failing ALTER changes none.
        assert!(
            err(
                &mut s,
                "ALTER TABLE t RENAME INDEX kv TO kw, RENAME COLUMN bb TO b3, ADD UNIQUE (v)"
            )
            .starts_with("ERROR 1062")
        );
        let after = db.shared.table_stats("t").expect("statistics");
        assert_eq!(after, st);
    }

    #[test]
    fn auto_increment_moves_the_counter() {
        let (_g, p) = tmp();
        let db = Database::open(&p).unwrap();
        let mut s = db.session();
        run(
            &mut s,
            "CREATE TABLE t (id INT AUTO_INCREMENT PRIMARY KEY, v INT)",
        );
        run(&mut s, "INSERT INTO t (v) VALUES (1), (2), (3)");
        run(&mut s, "DELETE FROM t WHERE id = 3");
        // Lowered to the largest value + 1, as in MySQL.
        run(&mut s, "ALTER TABLE t AUTO_INCREMENT = 1");
        run(&mut s, "INSERT INTO t (v) VALUES (4)");
        assert_eq!(query(&mut s, "SELECT id FROM t WHERE v = 4"), ints(&[3]));
        run(&mut s, "ALTER TABLE t AUTO_INCREMENT = 50");
        drop(s);
        // Stored: a reopen keeps it.
        db.close().unwrap();
        let db = Database::open(&p).unwrap();
        let mut s = db.session();
        run(&mut s, "INSERT INTO t (v) VALUES (5)");
        assert_eq!(query(&mut s, "SELECT id FROM t WHERE v = 5"), ints(&[50]));
    }
}
