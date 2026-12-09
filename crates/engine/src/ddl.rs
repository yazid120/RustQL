//! DDL statements: CREATE TABLE, DROP TABLE, SHOW TABLES and DESCRIBE.

use rustql_sql::{CreateTable, DataType, Expr, Literal, UnaryOp};
use rustql_storage::BTree;

use crate::catalog::{Column, TableDef};
use crate::database::{Database, QueryResult};
use crate::dml::row_too_large;
use crate::error::{Error, Result};
use crate::types::{coerce, type_name};
use crate::value::Value;

/// The B+tree's key size limit.
const MAX_KEY: u64 = 1024;
/// Column count limit (the catalog stores counts as u16).
const MAX_COLUMNS: usize = 4096;
/// Longest table or column name, in characters.
const MAX_IDENTIFIER: usize = 64;

fn invalid_default(column: &str) -> Error {
    Error::sql(1067, format!("Invalid default value for '{column}'"))
}

pub(crate) fn no_such_table(name: &str) -> Error {
    Error::sql(1146, format!("Table '{name}' doesn't exist"))
}

/// ERROR 1059 if `name` is longer than MySQL allows.
fn check_identifier(name: &str) -> Result<()> {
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
fn key_size(ty: &DataType) -> u64 {
    match ty {
        DataType::Varchar(n) => 1 + 4 * u64::from(*n) + 2,
        _ => 9,
    }
}

impl Database {
    pub(crate) fn lookup(&self, name: &str) -> Result<TableDef> {
        self.catalog.get(name)?.ok_or_else(|| no_such_table(name))
    }

    pub(crate) fn create_table(&mut self, ct: &CreateTable) -> Result<QueryResult> {
        check_identifier(&ct.name)?;
        for c in &ct.columns {
            check_identifier(&c.name)?;
        }
        if ct.columns.len() > MAX_COLUMNS {
            return Err(Error::sql(1117, "Too many columns"));
        }
        let mut seen: Vec<String> = Vec::new();
        for c in &ct.columns {
            let lower = c.name.to_ascii_lowercase();
            if seen.contains(&lower) {
                return Err(Error::sql(
                    1060,
                    format!("Duplicate column name '{}'", c.name),
                ));
            }
            seen.push(lower);
        }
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

        // Primary-key size limits.
        let mut total = 0u64;
        for &i in &primary_key {
            if let Some(c) = ct.columns.get(i) {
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

        // AUTO_INCREMENT rules.
        let autos: Vec<usize> = ct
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
            let integer = ct.columns.get(i).is_some_and(|c| is_integer(&c.ty));
            if !integer || !primary_key.contains(&i) {
                return Err(bad_auto());
            }
        }

        // Columns and defaults.
        let mut columns = Vec::with_capacity(ct.columns.len());
        for (i, c) in ct.columns.iter().enumerate() {
            let nullable = !c.not_null && !primary_key.contains(&i);
            let default = match &c.default {
                None => None,
                Some(expr) => {
                    let v = default_value(expr).ok_or_else(|| invalid_default(&c.name))?;
                    if v == Value::Null {
                        if !nullable {
                            return Err(invalid_default(&c.name));
                        }
                        None
                    } else {
                        let v =
                            coerce(v, &c.ty, &c.name, 1).map_err(|_| invalid_default(&c.name))?;
                        Some(v)
                    }
                }
            };
            columns.push(Column {
                name: c.name.clone(),
                ty: c.ty.clone(),
                nullable,
                default,
                auto_increment: c.auto_increment,
            });
        }

        if self.catalog.get(&ct.name)?.is_some() {
            if ct.if_not_exists {
                return Ok(QueryResult::Affected { rows: 0 });
            }
            return Err(Error::sql(
                1050,
                format!("Table '{}' already exists", ct.name),
            ));
        }

        let tree = BTree::create(std::sync::Arc::clone(&self.pool))?;
        let def = TableDef {
            name: ct.name.to_ascii_lowercase(),
            columns,
            primary_key,
            tree_meta: tree.meta_page(),
            next_auto_inc: 1,
            next_row_id: 1,
            indexes: Vec::new(),
        };
        if let Err(e) = self.catalog.put(&def) {
            let _ = tree.destroy();
            // The definition does not fit in one catalog entry.
            if let Error::Storage(rustql_storage::Error::EntryTooLarge { .. }) = e {
                return Err(row_too_large());
            }
            return Err(e);
        }
        Ok(QueryResult::Affected { rows: 0 })
    }

    pub(crate) fn drop_tables(&mut self, names: &[String], if_exists: bool) -> Result<QueryResult> {
        if !if_exists {
            for name in names {
                if self.catalog.get(name)?.is_none() {
                    return Err(Error::sql(1051, format!("Unknown table '{name}'")));
                }
            }
        }
        for name in names {
            let Some(def) = self.catalog.get(name)? else {
                continue;
            };
            let tree = BTree::open(std::sync::Arc::clone(&self.pool), def.tree_meta)?;
            // `destroy` writes free-list links to disk at once, so the catalog
            // entry is removed and flushed first: a crash in between then leaks
            // the table's pages instead of leaving them with two owners.
            self.catalog.remove(name)?;
            self.pool.flush_all()?;
            tree.destroy()?;
        }
        Ok(QueryResult::Affected { rows: 0 })
    }

    pub(crate) fn show_tables(&self) -> Result<QueryResult> {
        let rows = self
            .catalog
            .list()?
            .into_iter()
            .map(|n| vec![Value::Text(n)])
            .collect();
        Ok(QueryResult::Rows {
            columns: vec![format!("Tables_in_{}", self.name)],
            rows,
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
