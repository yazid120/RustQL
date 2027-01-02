//! Foreign keys: the rules checked when one is created, generated names,
//! the index lookups they need, and the clause text that error messages and
//! `SHOW CREATE TABLE` share.

use std::sync::Arc;

use rustql_sql::{DataType, LockWaitPolicy, RefAction};
use rustql_storage::LockMode;

use crate::catalog::{ForeignKeyDef, TableDef};
use crate::error::{Error, Result};
use crate::locking_scan::{ScanStep, locking_scan};
use crate::query::access::index_access;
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
#[allow(dead_code)] // first used by the write checks (later task)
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
    /// column whose value differs from `old`'s.
    pub fn check_parents_changed(
        &self,
        child: &TableDef,
        new: &[Value],
        old: &[Value],
    ) -> Result<()> {
        for fk in &child.foreign_keys {
            if fk.columns.iter().any(|&i| new.get(i) != old.get(i)) {
                self.check_parent(child, fk, new)?;
            }
        }
        Ok(())
    }

    fn check_parent(&self, child: &TableDef, fk: &ForeignKeyDef, row: &[Value]) -> Result<()> {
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
}
