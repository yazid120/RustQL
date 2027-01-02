//! DDL statements: CREATE TABLE, DROP TABLE, SHOW TABLES and DESCRIBE;
//! also ANALYZE TABLE.

use std::ops::Bound;
use std::sync::Arc;

use rustql_sql::{
    ColumnDef, CreateIndex, CreateTable, DataType, Expr, ForeignKeyClause, HistogramOp, Literal,
    RefAction, UnaryOp,
};
use rustql_storage::{BTree, PageId, ReadMode};

use crate::catalog::{Column, ForeignKeyDef, IndexDef, TableDef};
use crate::database::{QueryResult, Shared};
use crate::dml::row_too_large;
use crate::encoding::{RowShape, decode_row};
use crate::error::{Error, Result};
use crate::foreign::{
    DroppedKey, check_keys_serve, child_index, clause_text, next_generated_name, quote_ident,
    quote_list, validate_foreign_keys, validate_new_parent,
};
use crate::index::{
    entry_key, has_null, index_values, unique_conflict, unique_violation, validate_index,
};
use crate::session::Exec;
use crate::stats::histogram::{DEFAULT_BUCKETS, Histogram, MAX_BUCKETS};
use crate::stats::{TableStats, analyze};
use crate::types::{coerce, type_name};
use crate::value::Value;

/// The B+tree's key size limit.
pub(crate) const MAX_KEY: u64 = 1024;
/// Column count limit (the catalog stores counts as u16).
const MAX_COLUMNS: usize = 4096;
/// Longest table or column name, in characters.
const MAX_IDENTIFIER: usize = 64;
/// The B+tree's limit on key length plus value length (a catalog entry);
/// mirrors `MAX_ENTRY` in rustql_storage btree/node.rs.
const MAX_CATALOG_ENTRY: usize = 4000;

fn invalid_default(column: &str) -> Error {
    Error::sql(1067, format!("Invalid default value for '{column}'"))
}

/// ERROR 1059 if `name` is longer than MySQL allows.
pub(crate) fn check_identifier(name: &str) -> Result<()> {
    if name.chars().count() > MAX_IDENTIFIER {
        return Err(Error::sql(
            1059,
            format!("Identifier name '{name}' is too long"),
        ));
    }
    Ok(())
}

fn is_integer(ty: &DataType) -> bool {
    matches!(ty, DataType::TinyInt | DataType::Int | DataType::BigInt)
}

fn literal_value(l: &Literal) -> Value {
    match l {
        Literal::Null => Value::Null,
        Literal::Int(i) => Value::Int(*i),
        Literal::Double(d) => Value::Double(*d),
        Literal::Str(s) => Value::Text(s.clone()),
        Literal::Bool(b) => Value::Int(i64::from(*b)),
    }
}

/// Accepts a literal, or unary minus/plus applied to a numeric literal.
fn default_value(expr: &Expr) -> Option<Value> {
    match expr {
        Expr::Literal(l) => Some(literal_value(l)),
        Expr::Unary { op, expr } => {
            let Expr::Literal(l) = expr.as_ref() else {
                return None;
            };
            match (op, l) {
                (UnaryOp::Plus, Literal::Int(i)) => Some(Value::Int(*i)),
                (UnaryOp::Plus, Literal::Double(d)) => Some(Value::Double(*d)),
                (UnaryOp::Neg, Literal::Int(i)) => i.checked_neg().map(Value::Int),
                (UnaryOp::Neg, Literal::Double(d)) => Some(Value::Double(-*d)),
                _ => None,
            }
        }
        _ => None,
    }
}

/// Worst-case encoded key length of one primary-key column, tag byte included.
pub(crate) fn key_size(ty: &DataType) -> u64 {
    match ty {
        DataType::Varchar(n) => 1 + 4 * u64::from(*n) + 2,
        _ => 9,
    }
}

/// ERROR 1118 if the encoded definition would not fit in one catalog entry.
pub(crate) fn check_def_size(def: &TableDef) -> Result<()> {
    if def.name.len() + def.encode().len() > MAX_CATALOG_ENTRY {
        return Err(row_too_large());
    }
    Ok(())
}

/// Column `c` without its default: type, nullability (a primary-key column
/// is never nullable) and AUTO_INCREMENT.
fn column_shape(c: &ColumnDef, in_primary_key: bool) -> Column {
    Column {
        name: c.name.clone(),
        ty: c.ty.clone(),
        nullable: !c.not_null && !in_primary_key,
        default: None,
        auto_increment: c.auto_increment,
        instant: None,
    }
}

/// The stored default of a column of type `ty` declared `DEFAULT expr`:
/// `None` for `DEFAULT NULL` on a nullable column; ERROR 1067 for anything
/// but a (signed) literal, for NULL on a NOT NULL column, or for a value
/// the type cannot hold.
pub(crate) fn column_default(
    expr: &Expr,
    ty: &DataType,
    name: &str,
    nullable: bool,
) -> Result<Option<Value>> {
    let v = default_value(expr).ok_or_else(|| invalid_default(name))?;
    if v == Value::Null {
        if !nullable {
            return Err(invalid_default(name));
        }
        return Ok(None);
    }
    Ok(Some(
        coerce(v, ty, name, 1).map_err(|_| invalid_default(name))?,
    ))
}

/// The catalog column for definition `c`, its default coerced to its type
/// (ERROR 1067 if it can't be). `in_primary_key` makes it NOT NULL.
pub(crate) fn column_from_def(c: &ColumnDef, in_primary_key: bool) -> Result<Column> {
    let mut col = column_shape(c, in_primary_key);
    if let Some(expr) = &c.default {
        col.default = column_default(expr, &c.ty, &c.name, col.nullable)?;
    }
    Ok(col)
}

/// The primary-key size limits (1170 for TEXT, 1071 for length) and the
/// AUTO_INCREMENT rule (1075: at most one, an integer, in the primary key).
fn validate_keys(def: &TableDef) -> Result<()> {
    let mut total = 0u64;
    for &i in &def.primary_key {
        if let Some(c) = def.columns.get(i) {
            if c.ty == DataType::Text {
                return Err(Error::sql(
                    1170,
                    format!(
                        "BLOB/TEXT column '{}' used in key specification without a key length",
                        c.name
                    ),
                ));
            }
            total += key_size(&c.ty);
        }
    }
    if total > MAX_KEY {
        return Err(Error::sql(
            1071,
            format!("Specified key was too long; max key length is {MAX_KEY} bytes"),
        ));
    }

    let autos: Vec<usize> = def
        .columns
        .iter()
        .enumerate()
        .filter(|(_, c)| c.auto_increment)
        .map(|(i, _)| i)
        .collect();
    let bad_auto = || {
        Error::sql(
            1075,
            "Incorrect table definition; there can be only one auto column and it must be defined as a key",
        )
    };
    if autos.len() > 1 {
        return Err(bad_auto());
    }
    if let Some(&i) = autos.first() {
        let integer = def.columns.get(i).is_some_and(|c| is_integer(&c.ty));
        if !integer || !def.primary_key.contains(&i) {
            return Err(bad_auto());
        }
    }
    Ok(())
}

/// The column-list rules: at most `MAX_COLUMNS` columns (1117), and no
/// name twice, ASCII case-insensitively (1060, naming the second one).
fn check_columns<'a>(names: impl ExactSizeIterator<Item = &'a str>) -> Result<()> {
    if names.len() > MAX_COLUMNS {
        return Err(Error::sql(1117, "Too many columns"));
    }
    let mut seen: Vec<String> = Vec::new();
    for name in names {
        let lower = name.to_ascii_lowercase();
        if seen.contains(&lower) {
            return Err(Error::sql(1060, format!("Duplicate column name '{name}'")));
        }
        seen.push(lower);
    }
    Ok(())
}

/// Every rule `CREATE TABLE` enforces on a finished definition: column
/// count (1117), duplicate column names (1060), the key and AUTO_INCREMENT
/// rules of `validate_keys`, each index against the ones before it
/// (`validate_index`: 1061, 1072, 1170, 1071, ...), and the catalog entry
/// size. (A second primary key, 1068, can't be expressed in a `TableDef`:
/// whoever merges keys reports it.)
pub(crate) fn validate_table(def: &TableDef) -> Result<()> {
    check_columns(def.columns.iter().map(|c| c.name.as_str()))?;
    validate_keys(def)?;
    let mut prefix = TableDef {
        indexes: Vec::with_capacity(def.indexes.len()),
        ..def.clone()
    };
    for idx in &def.indexes {
        let names: Vec<String> = idx
            .columns
            .iter()
            .filter_map(|&i| def.columns.get(i).map(|c| c.name.clone()))
            .collect();
        validate_index(&prefix, Some(&idx.name), &names)?;
        prefix.indexes.push(idx.clone());
    }
    check_def_size(def)
}

/// Resolves one foreign key clause of table `def` (in database `db`) into a
/// `ForeignKeyDef`: the refused features (1235), the generated name (after
/// the keys in `existing`), the column counts (1239), and the child columns
/// (1072, 1060). Shared by CREATE TABLE and ALTER TABLE ... ADD FOREIGN KEY.
pub(crate) fn resolve_foreign_key(
    clause: &ForeignKeyClause,
    db: &str,
    def: &TableDef,
    existing: &[ForeignKeyDef],
) -> Result<ForeignKeyDef> {
    let unsupported = crate::session::unsupported;
    if clause.on_delete == RefAction::SetDefault || clause.on_update == RefAction::SetDefault {
        return Err(unsupported("SET DEFAULT"));
    }
    if clause.has_match {
        return Err(unsupported("MATCH"));
    }
    let parent = match crate::names::target(&clause.parent, Some(db))? {
        crate::names::Target::Local(t) => t.to_ascii_lowercase(),
        crate::names::Target::Other { .. } => {
            return Err(unsupported("foreign keys to another database"));
        }
    };
    let name = match &clause.name {
        Some(n) => n.clone(),
        None => next_generated_name(&def.name, existing),
    };
    if clause.columns.len() != clause.parent_columns.len() {
        return Err(Error::sql(
            1239,
            format!(
                "Incorrect foreign key definition for '{name}': Key reference and table reference don't match"
            ),
        ));
    }
    let mut columns = Vec::with_capacity(clause.columns.len());
    for c in &clause.columns {
        let i = def
            .column_index(c)
            .ok_or_else(|| Error::sql(1072, format!("Key column '{c}' doesn't exist in table")))?;
        if columns.contains(&i) {
            return Err(Error::sql(1060, format!("Duplicate column name '{c}'")));
        }
        columns.push(i);
    }
    Ok(ForeignKeyDef {
        name,
        columns,
        parent,
        parent_columns: clause.parent_columns.clone(),
        on_delete: clause.on_delete,
        on_update: clause.on_update,
    })
}

/// The automatic index `fk` needs on `def` when no index leads its columns
/// (`child_index`): named by the clause's index name, else its constraint
/// name, else as any unnamed index.
pub(crate) fn auto_child_index(
    def: &TableDef,
    fk: &ForeignKeyDef,
    clause: &ForeignKeyClause,
) -> Result<Option<IndexDef>> {
    if child_index(def, &fk.columns).is_some() {
        return Ok(None);
    }
    let names: Vec<String> = fk
        .columns
        .iter()
        .filter_map(|&i| def.columns.get(i).map(|c| c.name.clone()))
        .collect();
    let wanted = clause.index_name.as_deref().or(clause.name.as_deref());
    let (name, columns) = validate_index(def, wanted, &names)?;
    Ok(Some(IndexDef {
        name,
        unique: false,
        columns,
        tree_meta: PageId(0),
    }))
}

impl Shared {
    /// Table `name`'s definition (cached: see `table_def`), or ERROR 1146.
    /// The caller must hold the schema lock, shared or exclusive.
    pub(crate) fn lookup(&self, name: &str) -> Result<Arc<TableDef>> {
        self.table_def(name)?
            .ok_or_else(|| crate::names::no_such_table(&self.name, name))
    }
}

impl Exec<'_> {
    pub(crate) fn create_table(&mut self, ct: &CreateTable) -> Result<QueryResult> {
        let table = crate::names::local(&ct.name, &self.name)?;
        check_identifier(table)?;
        for c in &ct.columns {
            check_identifier(&c.name)?;
        }
        check_columns(ct.columns.iter().map(|c| c.name.as_str()))?;
        let index_of = |name: &str| {
            ct.columns
                .iter()
                .position(|c| c.name.eq_ignore_ascii_case(name))
        };

        // Merge column-level and table-level primary keys.
        let column_level: Vec<usize> = ct
            .columns
            .iter()
            .enumerate()
            .filter(|(_, c)| c.primary_key)
            .map(|(i, _)| i)
            .collect();
        if column_level.len() + ct.primary_keys.len() > 1 {
            return Err(Error::sql(1068, "Multiple primary key defined"));
        }
        let mut primary_key = Vec::new();
        if let Some(names) = ct.primary_keys.first() {
            for name in names {
                let i = index_of(name).ok_or_else(|| {
                    Error::sql(1072, format!("Key column '{name}' doesn't exist in table"))
                })?;
                if primary_key.contains(&i) {
                    return Err(Error::sql(1060, format!("Duplicate column name '{name}'")));
                }
                primary_key.push(i);
            }
        } else {
            primary_key = column_level;
        }

        // Key and AUTO_INCREMENT rules, on the columns' types (their
        // defaults are checked next, as before).
        let mut def = TableDef {
            name: table.to_ascii_lowercase(),
            columns: ct
                .columns
                .iter()
                .enumerate()
                .map(|(i, c)| column_shape(c, primary_key.contains(&i)))
                .collect(),
            primary_key,
            tree_meta: PageId(0),
            next_auto_inc: 1,
            next_row_id: 1,
            indexes: Vec::new(),
            foreign_keys: Vec::new(),
            other_db: None,
        };
        validate_keys(&def)?;

        // Columns and defaults.
        for (i, c) in ct.columns.iter().enumerate() {
            def.columns[i] = column_from_def(c, def.primary_key.contains(&i))?;
        }

        if self.catalog().get(table)?.is_some() {
            if ct.if_not_exists {
                return Ok(QueryResult::Affected { rows: 0 });
            }
            return Err(Error::sql(1050, format!("Table '{table}' already exists")));
        }

        // Validate every index clause, in source order, before any tree exists.
        for clause in &ct.indexes {
            let (name, columns) = validate_index(&def, clause.name.as_deref(), &clause.columns)?;
            def.indexes.push(IndexDef {
                name,
                unique: clause.unique,
                columns,
                tree_meta: PageId(0),
            });
        }
        self.add_foreign_keys(&mut def, ct)?;
        check_def_size(&def)?;

        self.create_trees(&mut def)?;
        Ok(QueryResult::Affected { rows: 0 })
    }

    /// Resolves `ct`'s foreign key clauses against `def` (`resolve_foreign_key`),
    /// applies the creation rules (`validate_foreign_keys`), adds the
    /// automatic child indexes (`auto_child_index`), and, with checks on,
    /// validates the dangling foreign keys of other tables that name the
    /// new table.
    fn add_foreign_keys(&self, def: &mut TableDef, ct: &CreateTable) -> Result<()> {
        if ct.foreign_keys.is_empty() && !self.st.foreign_key_checks {
            return Ok(());
        }
        let mut fks: Vec<ForeignKeyDef> = Vec::with_capacity(ct.foreign_keys.len());
        for clause in &ct.foreign_keys {
            let fk = resolve_foreign_key(clause, &self.name, def, &fks)?;
            fks.push(fk);
        }

        let taken = self.foreign_key_names_elsewhere(&def.name)?;
        validate_foreign_keys(
            def,
            &fks,
            &|p| self.table_def(p),
            self.st.foreign_key_checks,
            &|n| taken.contains(&n.to_ascii_lowercase()),
        )?;

        // The child index: an existing one, else an automatic one.
        for (fk, clause) in fks.iter().zip(&ct.foreign_keys) {
            if let Some(idx) = auto_child_index(def, fk, clause)? {
                def.indexes.push(idx);
            }
        }
        def.foreign_keys = fks;

        if self.st.foreign_key_checks {
            self.check_dangling(def, &def.name)?;
        }
        Ok(())
    }

    /// The lowercased names of the foreign keys of every table but `except`
    /// (the names a key of `except` may not take).
    pub(crate) fn foreign_key_names_elsewhere(&self, except: &str) -> Result<Vec<String>> {
        Ok(self
            .catalog()
            .tables()?
            .iter()
            .filter(|t| !t.name.eq_ignore_ascii_case(except))
            .flat_map(|t| t.foreign_keys.iter().map(|f| f.name.to_ascii_lowercase()))
            .collect())
    }

    /// Validates the dangling foreign keys of the tables that name `def`'s
    /// table (`validate_new_parent`), as it takes that name; the keys of the
    /// table called `skip` (the table's own old name) are not looked at.
    pub(crate) fn check_dangling(&self, def: &TableDef, skip: &str) -> Result<()> {
        let mut dangling = Vec::new();
        for r in self.referencing(&def.name)?.iter() {
            if r.child != def.name && !r.child.eq_ignore_ascii_case(skip) {
                dangling.push((self.lookup(&r.child)?, r.fk));
            }
        }
        validate_new_parent(def, &dangling)
    }

    /// The foreign keys of other tables that reference table `name`, as
    /// (child definition, position of the key).
    pub(crate) fn child_keys(&self, name: &str) -> Result<Vec<(Arc<TableDef>, usize)>> {
        let name = name.to_ascii_lowercase();
        let mut out = Vec::new();
        for r in self.referencing(&name)?.iter() {
            if r.child != name {
                out.push((self.lookup(&r.child)?, r.fk));
            }
        }
        Ok(out)
    }

    /// ERROR 3730 if a table in `names` is referenced by a foreign key of a
    /// table that is neither in `names` nor the table itself.
    fn check_not_referenced(&self, names: &[String]) -> Result<()> {
        let lower: Vec<String> = names.iter().map(|n| n.to_ascii_lowercase()).collect();
        for name in &lower {
            if self.catalog().get(name)?.is_none() {
                continue;
            }
            for r in self.referencing(name)?.iter() {
                if r.child == *name || lower.contains(&r.child) {
                    continue;
                }
                let child = self.lookup(&r.child)?;
                let fk = child.foreign_keys.get(r.fk).map_or("", |f| f.name.as_str());
                return Err(Error::sql(
                    3730,
                    format!(
                        "Cannot drop table '{name}' referenced by a foreign key constraint '{fk}' on table '{}'.",
                        child.name
                    ),
                ));
            }
        }
        Ok(())
    }

    /// Creates the table tree and one tree per index, then stores `def`.
    /// Runs in the statement's transaction: on failure, its rollback undoes
    /// the trees' creation and frees them.
    fn create_trees(&mut self, def: &mut TableDef) -> Result<()> {
        def.tree_meta = BTree::create(Arc::clone(&self.pool), self.st.txn.as_ref())?.meta_page();
        for idx in &mut def.indexes {
            idx.tree_meta =
                BTree::create(Arc::clone(&self.pool), self.st.txn.as_ref())?.meta_page();
        }
        let r = self.catalog().put(self.st.txn.as_ref(), def);
        self.forget_def(&def.name);
        // Statistics left by a dropped table of this name (a crash right
        // after the DROP's commit keeps them) are not this table's.
        self.forget_stats(&def.name);
        match r {
            Err(Error::Storage(rustql_storage::Error::EntryTooLarge { .. })) => {
                Err(row_too_large())
            }
            other => other,
        }
    }

    pub(crate) fn create_index(&mut self, ci: &CreateIndex) -> Result<QueryResult> {
        let mut def = (*self.lookup(crate::names::local(&ci.table, &self.name)?)?).clone();
        let (name, columns) = validate_index(&def, Some(&ci.name), &ci.columns)?;
        let mut idx = IndexDef {
            name,
            unique: ci.unique,
            columns,
            tree_meta: PageId(0),
        };
        def.indexes.push(idx.clone());
        check_def_size(&def)?;
        def.indexes.pop();

        // On failure, the statement's rollback undoes the tree's creation.
        let mut tree = BTree::create(Arc::clone(&self.pool), self.st.txn.as_ref())?;
        idx.tree_meta = tree.meta_page();
        self.fill_index(&def, &idx, &mut tree)?;
        def.indexes.push(idx);
        self.catalog().put(self.st.txn.as_ref(), &def)?;
        self.forget_def(&def.name);
        #[cfg(test)]
        if self
            .fail_after_index_put
            .swap(false, std::sync::atomic::Ordering::SeqCst)
        {
            self.lookup(&def.name)?;
            return Err(Error::sql(
                1105,
                "Unknown error: test failure after the catalog write",
            ));
        }
        Ok(QueryResult::Affected { rows: 0 })
    }

    /// Writes one entry per existing row into the new index tree; a UNIQUE
    /// index fails with 1062 on the second row sharing non-NULL values.
    /// Reads the latest versions: DDL runs after a full purge with no other
    /// transaction open, so they are every row there is, and no
    /// delete-marked record is left.
    pub(crate) fn fill_index(
        &self,
        def: &TableDef,
        idx: &IndexDef,
        tree: &mut BTree,
    ) -> Result<()> {
        let table = self.tree(def)?;
        let shape = RowShape::of(def);
        for entry in table.rows(Bound::Unbounded, Bound::Unbounded, ReadMode::Latest)? {
            let (ck, bytes) = entry?;
            let row = decode_row(&bytes, &shape)?;
            let values = index_values(idx, &row);
            if idx.unique
                && !has_null(&values)
                && unique_conflict(self, def, idx, &values, &|_| false)?
            {
                return Err(unique_violation(idx, &row));
            }
            tree.insert(self.st.txn.as_ref(), &entry_key(idx, &row, &ck), &ck)?;
        }
        Ok(())
    }

    pub(crate) fn drop_index(&mut self, name: &str, table: &str) -> Result<QueryResult> {
        let mut def = (*self.lookup(table)?).clone();
        let pos = def
            .indexes
            .iter()
            .position(|i| i.name.eq_ignore_ascii_case(name));
        let Some(pos) = pos.filter(|_| !name.eq_ignore_ascii_case("PRIMARY")) else {
            return Err(Error::sql(
                1091,
                format!("Can't DROP '{name}'; check that column/key exists"),
            ));
        };
        let idx = def.indexes.remove(pos);
        let children = self.child_keys(&def.name)?;
        let refs: Vec<&ForeignKeyDef> = children
            .iter()
            .filter_map(|(c, i)| c.foreign_keys.get(*i))
            .collect();
        let dropped = DroppedKey {
            name: idx.name.clone(),
            columns: idx
                .columns
                .iter()
                .filter_map(|&i| def.columns.get(i).map(|c| c.name.clone()))
                .collect(),
            unique: idx.unique,
        };
        check_keys_serve(&def, &refs, &[dropped])?;
        // The catalog change is undoable; the tree's pages are freed only
        // once the transaction's commit is durable.
        self.catalog().put(self.st.txn.as_ref(), &def)?;
        self.forget_def(&def.name);
        self.drop_tree_at_commit(idx.tree_meta);
        Ok(QueryResult::Affected { rows: 0 })
    }

    pub(crate) fn show_index(&self, table: &str) -> Result<QueryResult> {
        let def = self.lookup(table)?;
        let text = |s: &str| Value::Text(s.to_string());
        let mut rows = Vec::new();
        let mut push = |non_unique: i64, key: &str, cols: &[usize]| {
            for (seq, &c) in cols.iter().enumerate() {
                let Some(col) = def.columns.get(c) else {
                    continue;
                };
                rows.push(vec![
                    text(&def.name),
                    Value::Int(non_unique),
                    text(key),
                    Value::Int(seq as i64 + 1),
                    text(&col.name),
                    text(if col.nullable { "YES" } else { "" }),
                    text("BTREE"),
                ]);
            }
        };
        push(0, "PRIMARY", &def.primary_key);
        for idx in &def.indexes {
            push(i64::from(!idx.unique), &idx.name, &idx.columns);
        }
        let columns = [
            "Table",
            "Non_unique",
            "Key_name",
            "Seq_in_index",
            "Column_name",
            "Null",
            "Index_type",
        ]
        .iter()
        .map(|s| s.to_string())
        .collect();
        Ok(QueryResult::Rows { columns, rows })
    }

    pub(crate) fn drop_tables(&mut self, names: &[String], if_exists: bool) -> Result<QueryResult> {
        if !if_exists {
            for name in names {
                if self.catalog().get(name)?.is_none() {
                    return Err(Error::sql(1051, format!("Unknown table '{name}'")));
                }
            }
        }
        if self.st.foreign_key_checks {
            self.check_not_referenced(names)?;
        }
        for name in names {
            let Some(def) = self.catalog().get(name)? else {
                continue;
            };
            // The catalog delete is undoable; the trees' pages are freed only
            // once the transaction's commit is durable (a crash in between
            // leaks them).
            self.catalog().remove(self.st.txn.as_ref(), name)?;
            self.forget_def(name);
            // If the DROP rolls back, the counters are loaded again from
            // the catalog (values handed out since their last persist may
            // then be handed out again: no row holds them).
            self.forget_counters(def.tree_meta);
            // Its statistics go once the DROP commits.
            self.st.forget_at_commit.push(def.name.clone());
            self.drop_tree_at_commit(def.tree_meta);
            for idx in &def.indexes {
                self.drop_tree_at_commit(idx.tree_meta);
            }
        }
        Ok(QueryResult::Affected { rows: 0 })
    }

    /// `ANALYZE TABLE t[, ...]`: recomputes and stores each table's
    /// statistics; one result row per table (`OK`), or two for a missing
    /// one (the error, then `Operation failed`), as MySQL reports them. Runs
    /// outside any transaction, under the schema lock shared.
    pub(crate) fn analyze_tables(&mut self, tables: &[String]) -> Result<QueryResult> {
        let text = |s: &str| Value::Text(s.to_string());
        let mut rows = Vec::new();
        for t in tables {
            let full = format!("{}.{t}", self.name);
            let row =
                |kind: &str, msg: &str| vec![text(&full), text("analyze"), text(kind), text(msg)];
            match self.table_def(t)? {
                Some(def) => {
                    // The histograms are kept: they only change on request.
                    let stats = analyze(self.shared, &def)?;
                    self.save_analyzed(&def.name, stats)?;
                    rows.push(row("status", "OK"));
                }
                None => {
                    rows.push(row("Error", &format!("Table '{full}' doesn't exist")));
                    rows.push(row("status", "Operation failed"));
                }
            }
        }
        let columns = ["Table", "Op", "Msg_type", "Msg_text"]
            .iter()
            .map(|s| s.to_string())
            .collect();
        Ok(QueryResult::Rows { columns, rows })
    }

    /// `ANALYZE TABLE t UPDATE HISTOGRAM ON c[, ...] [WITH n BUCKETS]` and
    /// `DROP HISTOGRAM ON c[, ...]`: one result row per column, in order,
    /// each column's problem (an unknown column, one a unique index covers,
    /// bad bucket count) reported on its own row without stopping the
    /// others. The columns are read in full through a consistent read of a
    /// transaction of its own; the table's other statistics are kept, or
    /// made by an `analyze` if it has none.
    pub(crate) fn analyze_histogram(
        &mut self,
        tables: &[String],
        op: &HistogramOp,
    ) -> Result<QueryResult> {
        let text = |s: &str| Value::Text(s.to_string());
        let mut rows = Vec::new();
        for t in tables {
            let full = format!("{}.{t}", self.name);
            let row =
                |kind: &str, msg: &str| vec![text(&full), text("histogram"), text(kind), text(msg)];
            let Some(def) = self.table_def(t)? else {
                rows.push(vec![
                    text(&full),
                    text("histogram"),
                    text("Error"),
                    text(&format!("Table '{full}' doesn't exist")),
                ]);
                rows.push(row("status", "Operation failed"));
                continue;
            };
            let (columns, buckets) = match op {
                HistogramOp::Update { columns, buckets } => (columns, *buckets),
                HistogramOp::Drop { columns } => (columns, None),
            };
            let update = matches!(op, HistogramOp::Update { .. });
            let buckets = match buckets {
                None => Ok(DEFAULT_BUCKETS),
                Some(n) => usize::try_from(n)
                    .ok()
                    .filter(|n| (1..=MAX_BUCKETS).contains(n))
                    .ok_or(()),
            };
            // The column's position, or the row that refuses it.
            let mut targets: Vec<Option<usize>> = Vec::new();
            for c in columns {
                let found = def
                    .columns
                    .iter()
                    .position(|x| x.name.eq_ignore_ascii_case(c));
                let refusal = match found {
                    None => Some(format!("The column '{c}' does not exist.")),
                    Some(_) if update && buckets.is_err() => {
                        Some("The number of buckets must be between 1 and 1024.".to_string())
                    }
                    Some(i)
                        if update
                            && (def.primary_key == [i]
                                || def.indexes.iter().any(|x| x.unique && x.columns == [i])) =>
                    {
                        Some(format!(
                            "The column '{c}' is covered by a single-part unique index."
                        ))
                    }
                    Some(_) => None,
                };
                match refusal {
                    Some(msg) => {
                        rows.push(row("Error", &msg));
                        targets.push(None);
                    }
                    None => {
                        rows.push(row(
                            "status",
                            &format!(
                                "Histogram statistics {} for column '{c}'.",
                                if update { "created" } else { "removed" }
                            ),
                        ));
                        targets.push(found);
                    }
                }
            }
            let chosen: Vec<usize> = targets.into_iter().flatten().collect();
            if chosen.is_empty() {
                continue;
            }
            // The statistics are changed under the statistics mutex, from
            // what is stored then: a background recalculation saving
            // meanwhile is neither lost nor undone.
            if !update {
                self.update_stats(&def.name, |current| {
                    let mut stats = current?.clone();
                    let before = stats.histograms.len();
                    stats.histograms.retain(|(n, _)| {
                        !chosen
                            .iter()
                            .any(|&i| def.columns[i].name.eq_ignore_ascii_case(n))
                    });
                    (stats.histograms.len() != before).then_some(stats)
                })?;
                continue;
            }
            // A table without statistics gets them too. (They can't be
            // forgotten meanwhile: that takes the schema lock exclusive.)
            let fresh = match self.table_stats(&def.name) {
                Some(_) => None,
                None => Some(analyze(self.shared, &def)?),
            };
            let analyzed = fresh.is_some();
            let buckets = buckets.unwrap_or(DEFAULT_BUCKETS);
            let built = self.read_histograms(&def, &chosen, buckets)?;
            self.update_stats(&def.name, |current| {
                let mut stats = current.cloned().or(fresh)?;
                for (i, h) in chosen.into_iter().zip(built) {
                    set_histogram(&mut stats, &def.columns[i].name, h);
                }
                Some(stats)
            })?;
            if analyzed {
                self.recalc.reset(&def.name.to_ascii_lowercase());
            }
        }
        let columns = ["Table", "Op", "Msg_type", "Msg_text"]
            .iter()
            .map(|s| s.to_string())
            .collect();
        Ok(QueryResult::Rows { columns, rows })
    }

    /// The histograms of columns `chosen` (positions in `def`), from a full
    /// consistent read of the table.
    fn read_histograms(
        &mut self,
        def: &TableDef,
        chosen: &[usize],
        buckets: usize,
    ) -> Result<Vec<Histogram>> {
        let mut columns: Vec<Vec<Value>> = vec![Vec::new(); chosen.len()];
        self.in_own_txn(|x| {
            let table = x.tree(def)?;
            let shape = RowShape::of(def);
            let mode = x.read_mode();
            for entry in table.rows(Bound::Unbounded, Bound::Unbounded, mode)? {
                let (_, bytes) = entry?;
                let mut row = decode_row(&bytes, &shape)?;
                for (out, &i) in columns.iter_mut().zip(chosen) {
                    out.push(std::mem::replace(&mut row[i], Value::Null));
                }
            }
            Ok(QueryResult::Affected { rows: 0 })
        })?;
        Ok(columns
            .into_iter()
            .map(|values| Histogram::build(values, buckets))
            .collect())
    }

    pub(crate) fn show_tables(&self) -> Result<QueryResult> {
        let rows = self
            .catalog()
            .list()?
            .into_iter()
            .map(|n| vec![Value::Text(n)])
            .collect();
        Ok(QueryResult::Rows {
            columns: vec![format!("Tables_in_{}", self.name)],
            rows,
        })
    }

    /// `SHOW CREATE TABLE`: one row, the table's name and a `CREATE TABLE`
    /// statement that recreates it (see the spec for the layout).
    pub(crate) fn show_create_table(&self, def: &TableDef) -> Result<QueryResult> {
        let key_list = |cols: &[usize]| {
            quote_list(
                cols.iter()
                    .filter_map(|&i| def.columns.get(i))
                    .map(|c| c.name.as_str()),
            )
        };
        let mut lines: Vec<String> = Vec::new();
        for c in &def.columns {
            let mut s = format!("{} {}", quote_ident(&c.name), type_name(&c.ty));
            if !c.nullable {
                s.push_str(" NOT NULL");
            }
            match &c.default {
                Some(v) => {
                    let text = v.to_string().replace('\\', "\\\\").replace('\'', "''");
                    s.push_str(&format!(" DEFAULT '{text}'"));
                }
                None if c.nullable => s.push_str(" DEFAULT NULL"),
                None => {}
            }
            if c.auto_increment {
                s.push_str(" AUTO_INCREMENT");
            }
            lines.push(s);
        }
        if !def.primary_key.is_empty() {
            lines.push(format!("PRIMARY KEY ({})", key_list(&def.primary_key)));
        }
        for idx in &def.indexes {
            lines.push(format!(
                "{} {} ({})",
                if idx.unique { "UNIQUE KEY" } else { "KEY" },
                quote_ident(&idx.name),
                key_list(&idx.columns)
            ));
        }
        for fk in &def.foreign_keys {
            lines.push(clause_text(fk, def));
        }
        let body: Vec<String> = lines.iter().map(|l| format!("  {l}")).collect();
        let text = format!(
            "CREATE TABLE {} (\n{}\n)",
            quote_ident(&def.name),
            body.join(",\n")
        );
        Ok(QueryResult::Rows {
            columns: vec!["Table".to_string(), "Create Table".to_string()],
            rows: vec![vec![Value::Text(def.name.clone()), Value::Text(text)]],
        })
    }

    pub(crate) fn describe(&self, name: &str) -> Result<QueryResult> {
        let def = self.lookup(name)?;
        let text = |s: &str| Value::Text(s.to_string());
        let rows = def
            .columns
            .iter()
            .enumerate()
            .map(|(i, c)| {
                vec![
                    text(&c.name),
                    Value::Text(type_name(&c.ty)),
                    text(if c.nullable { "YES" } else { "NO" }),
                    text(if def.primary_key.contains(&i) {
                        "PRI"
                    } else if def.indexes.iter().any(|x| x.unique && x.columns == [i]) {
                        "UNI"
                    } else if def.indexes.iter().any(|x| x.columns.first() == Some(&i)) {
                        "MUL"
                    } else {
                        ""
                    }),
                    match &c.default {
                        Some(v) => Value::Text(v.to_string()),
                        None => Value::Null,
                    },
                    text(if c.auto_increment {
                        "auto_increment"
                    } else {
                        ""
                    }),
                ]
            })
            .collect();
        let columns = ["Field", "Type", "Null", "Key", "Default", "Extra"]
            .iter()
            .map(|s| s.to_string())
            .collect();
        Ok(QueryResult::Rows { columns, rows })
    }
}

/// Sets the histogram of `column` in `stats`: replaces its current one in
/// place, else appends it.
fn set_histogram(stats: &mut TableStats, column: &str, h: Histogram) {
    match stats.histograms.iter_mut().find(|(n, _)| n == column) {
        Some(slot) => slot.1 = h,
        None => stats.histograms.push((column.to_string(), h)),
    }
}
