//! The `Database` handle: opens a file, parses SQL and dispatches statements.

use std::path::Path;
use std::sync::Arc;

use rustql_sql::{Statement, parse};
use rustql_storage::{BufferPool, DiskManager};

use crate::catalog::Catalog;
use crate::error::{Error, Result};
use crate::value::Value;

/// Buffer pool size in frames.
const POOL_FRAMES: usize = 1024;

/// Stack size of the worker thread that runs statements (see `Database::execute`).
const STATEMENT_STACK: usize = 64 * 1024 * 1024;

/// The outcome of one statement.
#[derive(Debug, Clone, PartialEq)]
pub enum QueryResult {
    Rows {
        columns: Vec<String>,
        rows: Vec<Vec<Value>>,
    },
    Affected {
        rows: u64,
    },
}

pub struct Database {
    pub(crate) pool: Arc<BufferPool>,
    pub(crate) catalog: Catalog,
    pub(crate) name: String,
}

impl Database {
    /// Opens the database file, creating it (and its catalog) if needed.
    pub fn open(path: &Path) -> Result<Database> {
        let disk = DiskManager::open(path)?;
        let pool = Arc::new(BufferPool::new(disk, POOL_FRAMES));
        let root = pool.root_pointer();
        let catalog = if root == 0 {
            let catalog = Catalog::create(Arc::clone(&pool))?;
            // The header is written immediately, so the catalog's pages must
            // reach disk first: a header pointing at unwritten pages would
            // leave the file unopenable.
            pool.flush_all()?;
            pool.set_root_pointer(catalog.meta_page().0)?;
            catalog
        } else {
            Catalog::open(Arc::clone(&pool), rustql_storage::PageId(root))?
        };
        let name = path
            .file_stem()
            .map(|s| s.to_string_lossy().into_owned())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| "rustql".to_string());
        Ok(Database {
            pool,
            catalog,
            name,
        })
    }

    /// Parses all statements first (a syntax error runs nothing), then runs
    /// them in order, stopping at the first error. Each successful write
    /// statement is flushed to disk before the next one runs, so a crash can
    /// only lose (or tear) the statement in progress.
    ///
    /// Parsing, binding and evaluation recurse over the expression tree, so a
    /// long operator chain needs a deep stack. The work runs on a scoped worker
    /// thread with a 64 MB stack so the caller's stack size (Rust test threads
    /// default to 2 MiB) does not matter. A panic in the worker is resumed on the
    /// caller's thread, as if the work had run there.
    pub fn execute(&mut self, sql: &str) -> Result<Vec<QueryResult>> {
        std::thread::scope(|s| {
            let worker = std::thread::Builder::new()
                .stack_size(STATEMENT_STACK)
                .spawn_scoped(s, || self.execute_here(sql))
                .map_err(|e| {
                    crate::Error::sql(1105, format!("Unknown error: cannot start worker: {e}"))
                })?;
            match worker.join() {
                Ok(r) => r,
                Err(panic) => std::panic::resume_unwind(panic),
            }
        })
    }

    fn execute_here(&mut self, sql: &str) -> Result<Vec<QueryResult>> {
        let statements = parse(sql)?;
        let mut results = Vec::with_capacity(statements.len());
        for stmt in &statements {
            results.push(self.run(stmt)?);
            if is_write(stmt) {
                self.pool.flush_all()?;
            }
        }
        Ok(results)
    }

    fn run(&mut self, stmt: &Statement) -> Result<QueryResult> {
        match stmt {
            Statement::CreateTable(ct) if !ct.indexes.is_empty() => Err(indexes_unsupported()),
            Statement::CreateIndex(_) | Statement::DropIndex { .. } | Statement::ShowIndex(_) => {
                Err(indexes_unsupported())
            }
            Statement::CreateTable(ct) => self.create_table(ct),
            Statement::DropTable { names, if_exists } => self.drop_tables(names, *if_exists),
            Statement::ShowTables => self.show_tables(),
            Statement::Describe(name) => self.describe(name),
            Statement::Insert(ins) => self.insert(ins),
            Statement::Select(sel) => self.select(sel),
            Statement::Explain(sel) => self.explain(sel),
            Statement::Update(upd) => self.update(upd),
            Statement::Delete(del) => self.delete(del),
        }
    }

    /// Flushes everything to disk and syncs the file.
    pub fn close(self) -> Result<()> {
        let Database { pool, catalog, .. } = self;
        drop(catalog);
        match Arc::try_unwrap(pool) {
            Ok(pool) => Ok(pool.close()?),
            Err(pool) => Ok(pool.flush_all()?),
        }
    }

    /// The database name (the file stem), used by `SHOW TABLES`.
    pub fn name(&self) -> &str {
        &self.name
    }
}

/// Temporary until indexes are wired into the engine.
fn indexes_unsupported() -> Error {
    Error::sql(1235, "This version of RustQL doesn't yet support 'indexes'")
}

/// True for statements that can change the file.
fn is_write(stmt: &Statement) -> bool {
    !matches!(
        stmt,
        Statement::Select(_)
            | Statement::Explain(_)
            | Statement::ShowTables
            | Statement::Describe(_)
            | Statement::ShowIndex(_)
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::catalog::{Column, TableDef};
    use crate::error::Error;
    use crate::test_util::tmp;
    use rustql_sql::DataType;
    use rustql_storage::PageId;

    fn t(s: &str) -> Value {
        Value::Text(s.to_string())
    }

    fn rows(mut r: Vec<QueryResult>) -> Vec<Vec<Value>> {
        match r.pop() {
            Some(QueryResult::Rows { rows, .. }) => rows,
            other => panic!("expected rows, got {other:?}"),
        }
    }

    fn err(db: &mut Database, sql: &str) -> String {
        db.execute(sql).unwrap_err().to_string()
    }

    #[test]
    fn tabledef_roundtrip() {
        let col = |name: &str, ty, nullable, default| Column {
            name: name.to_string(),
            ty,
            nullable,
            default,
            auto_increment: false,
        };
        let def = TableDef {
            name: "things".to_string(),
            columns: vec![
                Column {
                    auto_increment: true,
                    ..col("Id", DataType::BigInt, false, None)
                },
                col("n", DataType::Varchar(20), true, Some(t("héllo"))),
                col("x", DataType::Double, true, Some(Value::Double(-2.5))),
                col("d", DataType::Date, true, Some(Value::Date(19000))),
                col("dt", DataType::DateTime, false, Some(Value::DateTime(-5))),
                col("i", DataType::Int, true, Some(Value::Int(i64::MIN))),
                col("b", DataType::Boolean, true, None),
                col("tx", DataType::Text, true, None),
            ],
            primary_key: vec![0, 2],
            tree_meta: PageId(77),
            next_auto_inc: 12,
            next_row_id: 99,
            indexes: Vec::new(),
        };
        let bytes = def.encode();
        assert_eq!(TableDef::decode(&bytes).unwrap(), def);
        assert_eq!(def.column_index("ID"), Some(0));
        assert_eq!(def.column_index("nope"), None);
        // Bad bytes are errors, never panics.
        for cut in 0..bytes.len() {
            assert!(TableDef::decode(&bytes[..cut]).is_err());
        }
        let mut bad = bytes.clone();
        bad[0] = 9;
        assert!(TableDef::decode(&bad).is_err());
        let mut extra = bytes;
        extra.push(0);
        assert!(TableDef::decode(&extra).is_err());
    }

    #[test]
    fn create_show_describe() {
        let (_g, p) = tmp();
        let mut db = Database::open(&p).unwrap();
        let r = db
            .execute(
                "CREATE TABLE users (id INT AUTO_INCREMENT PRIMARY KEY, \
                 name VARCHAR(10) NOT NULL DEFAULT 'x', ok BOOLEAN)",
            )
            .unwrap();
        assert_eq!(r, vec![QueryResult::Affected { rows: 0 }]);

        let r = db.execute("SHOW TABLES").unwrap();
        assert_eq!(
            r,
            vec![QueryResult::Rows {
                columns: vec![format!("Tables_in_{}", db.name())],
                rows: vec![vec![t("users")]],
            }]
        );
        assert!(db.name().starts_with("rustql-engine-test-"));

        let r = db.execute("DESCRIBE users").unwrap();
        assert_eq!(
            r,
            vec![QueryResult::Rows {
                columns: ["Field", "Type", "Null", "Key", "Default", "Extra"]
                    .iter()
                    .map(|s| s.to_string())
                    .collect(),
                rows: vec![
                    vec![
                        t("id"),
                        t("int"),
                        t("NO"),
                        t("PRI"),
                        Value::Null,
                        t("auto_increment")
                    ],
                    vec![t("name"), t("varchar(10)"), t("NO"), t(""), t("x"), t("")],
                    vec![
                        t("ok"),
                        t("tinyint(1)"),
                        t("YES"),
                        t(""),
                        Value::Null,
                        t("")
                    ],
                ],
            }]
        );
        db.close().unwrap();
    }

    #[test]
    fn create_twice_errors_1050() {
        let (_g, p) = tmp();
        let mut db = Database::open(&p).unwrap();
        db.execute("CREATE TABLE a (x INT)").unwrap();
        assert_eq!(
            err(&mut db, "CREATE TABLE a (y INT)"),
            "ERROR 1050: Table 'a' already exists"
        );
    }

    #[test]
    fn if_not_exists_ok() {
        let (_g, p) = tmp();
        let mut db = Database::open(&p).unwrap();
        db.execute("CREATE TABLE a (x INT)").unwrap();
        let r = db.execute("CREATE TABLE IF NOT EXISTS a (y INT)").unwrap();
        assert_eq!(r, vec![QueryResult::Affected { rows: 0 }]);
        // The original definition is untouched.
        assert_eq!(rows(db.execute("DESCRIBE a").unwrap())[0][0], t("x"));
    }

    #[test]
    fn drop_then_recreate_reuses_pages() {
        let (_g, p) = tmp();
        let mut db = Database::open(&p).unwrap();
        db.execute("CREATE TABLE a (x INT PRIMARY KEY)").unwrap();
        let before = db.pool.page_count();
        db.execute("DROP TABLE a").unwrap();
        db.execute("CREATE TABLE a (x INT PRIMARY KEY)").unwrap();
        assert_eq!(db.pool.page_count(), before);
        assert_eq!(rows(db.execute("SHOW TABLES").unwrap()), vec![vec![t("a")]]);
    }

    #[test]
    fn drop_errors_and_if_exists() {
        let (_g, p) = tmp();
        let mut db = Database::open(&p).unwrap();
        assert_eq!(
            err(&mut db, "DROP TABLE nope"),
            "ERROR 1051: Unknown table 'nope'"
        );
        let r = db.execute("DROP TABLE IF EXISTS nope").unwrap();
        assert_eq!(r, vec![QueryResult::Affected { rows: 0 }]);
        db.execute("CREATE TABLE a (x INT)").unwrap();
        // Nothing is dropped when any name is unknown.
        assert!(db.execute("DROP TABLE a, nope").is_err());
        assert_eq!(rows(db.execute("SHOW TABLES").unwrap()).len(), 1);
        db.execute("DROP TABLE IF EXISTS a, nope").unwrap();
        assert!(rows(db.execute("SHOW TABLES").unwrap()).is_empty());
    }

    #[test]
    fn catalog_survives_reopen() {
        let (_g, p) = tmp();
        let mut db = Database::open(&p).unwrap();
        db.execute("CREATE TABLE b (x INT); CREATE TABLE a (y TEXT DEFAULT 'q')")
            .unwrap();
        db.close().unwrap();
        let mut db = Database::open(&p).unwrap();
        assert_eq!(
            rows(db.execute("SHOW TABLES").unwrap()),
            vec![vec![t("a")], vec![t("b")]]
        );
        assert_eq!(rows(db.execute("DESCRIBE a").unwrap())[0][4], t("q"));
        db.close().unwrap();
    }

    #[test]
    fn table_names_case_insensitive() {
        let (_g, p) = tmp();
        let mut db = Database::open(&p).unwrap();
        db.execute("CREATE TABLE Foo (Bar INT)").unwrap();
        let r = rows(db.execute("DESCRIBE foo").unwrap());
        assert_eq!(r[0][0], t("Bar"));
        assert_eq!(
            rows(db.execute("SHOW TABLES").unwrap()),
            vec![vec![t("foo")]]
        );
        assert_eq!(
            err(&mut db, "CREATE TABLE FOO (x INT)"),
            "ERROR 1050: Table 'FOO' already exists"
        );
        db.execute("DROP TABLE FOO").unwrap();
    }

    #[test]
    fn ddl_error_codes() {
        let (_g, p) = tmp();
        let mut db = Database::open(&p).unwrap();
        assert_eq!(
            err(&mut db, "CREATE TABLE t (a INT, A INT)"),
            "ERROR 1060: Duplicate column name 'A'"
        );
        assert_eq!(
            err(
                &mut db,
                "CREATE TABLE t (a INT PRIMARY KEY, PRIMARY KEY (a))"
            ),
            "ERROR 1068: Multiple primary key defined"
        );
        assert_eq!(
            err(
                &mut db,
                "CREATE TABLE t (a INT, b INT, PRIMARY KEY (a), PRIMARY KEY (b))"
            ),
            "ERROR 1068: Multiple primary key defined"
        );
        assert_eq!(
            err(&mut db, "CREATE TABLE t (a INT, PRIMARY KEY (zz))"),
            "ERROR 1072: Key column 'zz' doesn't exist in table"
        );
        let auto = "ERROR 1075: Incorrect table definition; there can be only one auto column and it must be defined as a key";
        assert_eq!(
            err(
                &mut db,
                "CREATE TABLE t (a INT AUTO_INCREMENT PRIMARY KEY, b INT AUTO_INCREMENT)"
            ),
            auto
        );
        assert_eq!(
            err(
                &mut db,
                "CREATE TABLE t (a INT AUTO_INCREMENT, b INT PRIMARY KEY)"
            ),
            auto
        );
        assert_eq!(
            err(
                &mut db,
                "CREATE TABLE t (a DOUBLE AUTO_INCREMENT PRIMARY KEY)"
            ),
            auto
        );
        assert_eq!(
            err(&mut db, "CREATE TABLE t (a VARCHAR(300) PRIMARY KEY)"),
            "ERROR 1071: Specified key was too long; max key length is 1024 bytes"
        );
        assert_eq!(
            err(&mut db, "CREATE TABLE t (a TEXT PRIMARY KEY)"),
            "ERROR 1170: BLOB/TEXT column 'a' used in key specification without a key length"
        );
        assert_eq!(
            err(&mut db, "CREATE TABLE t (a INT DEFAULT 1 + 2)"),
            "ERROR 1067: Invalid default value for 'a'"
        );
        assert_eq!(
            err(&mut db, "CREATE TABLE t (a INT NOT NULL DEFAULT NULL)"),
            "ERROR 1067: Invalid default value for 'a'"
        );
        assert_eq!(
            err(&mut db, "CREATE TABLE t (a INT PRIMARY KEY DEFAULT NULL)"),
            "ERROR 1067: Invalid default value for 'a'"
        );
        assert_eq!(
            err(&mut db, "CREATE TABLE t (a INT DEFAULT 'abc')"),
            "ERROR 1067: Invalid default value for 'a'"
        );
        assert_eq!(
            err(&mut db, "DESCRIBE Missing"),
            "ERROR 1146: Table 'Missing' doesn't exist"
        );
        // Tag + 4n + terminator per VARCHAR column: 511 + 515 = 1026 > 1024.
        assert_eq!(
            err(
                &mut db,
                "CREATE TABLE t (a VARCHAR(127), b VARCHAR(128), PRIMARY KEY (a, b))"
            ),
            "ERROR 1071: Specified key was too long; max key length is 1024 bytes"
        );
        // A single VARCHAR(255) key is 1 + 1020 + 2 = 1023 bytes.
        db.execute("CREATE TABLE ok2 (a VARCHAR(255) PRIMARY KEY)")
            .unwrap();
        db.execute("DROP TABLE ok2").unwrap();
        // A composite key of two VARCHAR(100) (806 bytes) fits under the limit.
        db.execute("CREATE TABLE ok (a VARCHAR(100), b VARCHAR(100), PRIMARY KEY (a, b))")
            .unwrap();
        // Nothing above created a table besides `ok`.
        assert_eq!(
            rows(db.execute("SHOW TABLES").unwrap()),
            vec![vec![t("ok")]]
        );
    }

    #[test]
    fn identifier_and_definition_limits() {
        let (_g, p) = tmp();
        let mut db = Database::open(&p).unwrap();
        let long = "t".repeat(65);
        assert_eq!(
            err(&mut db, &format!("CREATE TABLE {long} (a INT)")),
            format!("ERROR 1059: Identifier name '{long}' is too long")
        );
        assert_eq!(
            err(&mut db, &format!("CREATE TABLE t (a INT, `{long}` INT)")),
            format!("ERROR 1059: Identifier name '{long}' is too long")
        );
        // 64 characters is the limit, counted in characters, not bytes.
        let max = "é".repeat(64);
        db.execute(&format!("CREATE TABLE `{max}` (`{max}` INT)"))
            .unwrap();
        assert_eq!(
            rows(db.execute("SHOW TABLES").unwrap()),
            vec![vec![t(&max)]]
        );
        db.execute(&format!("DROP TABLE `{max}`")).unwrap();

        // 60 columns with 64-character names: over 4000 bytes of definition.
        let cols: Vec<String> = (0..60).map(|i| format!("c{i:063} INT")).collect();
        let before = db.pool.page_count();
        assert_eq!(
            err(&mut db, &format!("CREATE TABLE wide ({})", cols.join(", "))),
            "ERROR 1118: Row size too large. The maximum row size for the used table type is 4000 bytes"
        );
        assert!(rows(db.execute("SHOW TABLES").unwrap()).is_empty());
        // The failed table's tree was freed, so a new table reuses its pages.
        db.execute("CREATE TABLE small (a INT)").unwrap();
        assert_eq!(db.pool.page_count(), before);
    }

    #[test]
    fn defaults_and_key_nullability() {
        let (_g, p) = tmp();
        let mut db = Database::open(&p).unwrap();
        db.execute(
            "CREATE TABLE t (a INT DEFAULT -5, b DOUBLE DEFAULT +1.5, c DATE DEFAULT '2024-02-29', \
             d INT DEFAULT NULL, e BOOLEAN DEFAULT TRUE, f INT, PRIMARY KEY (f))",
        )
        .unwrap();
        let r = rows(db.execute("DESCRIBE t").unwrap());
        assert_eq!(r[0][4], t("-5"));
        assert_eq!(r[1][4], t("1.5"));
        assert_eq!(r[2][4], t("2024-02-29"));
        assert_eq!(r[3][4], Value::Null);
        assert_eq!(r[4][4], t("1"));
        assert_eq!(r[5][2], t("NO"));
        assert_eq!(r[5][3], t("PRI"));
    }

    /// `mem::forget` skips `close` and every `Drop` flush, like a killed process.
    #[test]
    fn survives_kill_without_close() {
        let (_g, p) = tmp();
        // A fresh file whose catalog was never flushed by `close`.
        std::mem::forget(Database::open(&p).unwrap());
        let mut db = Database::open(&p).unwrap();
        assert!(rows(db.execute("SHOW TABLES").unwrap()).is_empty());

        db.execute("CREATE TABLE t (id INT PRIMARY KEY, v TEXT)")
            .unwrap();
        db.execute("INSERT INTO t VALUES (1, 'a'), (2, 'b')")
            .unwrap();
        std::mem::forget(db);
        let mut db = Database::open(&p).unwrap();
        assert_eq!(
            rows(db.execute("SELECT * FROM t").unwrap()),
            vec![vec![Value::Int(1), t("a")], vec![Value::Int(2), t("b")]]
        );

        db.execute("UPDATE t SET v = 'z' WHERE id = 2; DELETE FROM t WHERE id = 1")
            .unwrap();
        std::mem::forget(db);
        let mut db = Database::open(&p).unwrap();
        assert_eq!(
            rows(db.execute("SELECT * FROM t").unwrap()),
            vec![vec![Value::Int(2), t("z")]]
        );

        db.execute("DROP TABLE t").unwrap();
        std::mem::forget(db);
        let mut db = Database::open(&p).unwrap();
        assert!(rows(db.execute("SHOW TABLES").unwrap()).is_empty());
        db.execute("CREATE TABLE t (id INT PRIMARY KEY)").unwrap();
        db.close().unwrap();
    }

    #[test]
    fn syntax_error_runs_nothing() {
        let (_g, p) = tmp();
        let mut db = Database::open(&p).unwrap();
        assert!(matches!(
            db.execute("CREATE TABLE a (x INT); CREATE TABL b")
                .unwrap_err(),
            Error::Parse(_)
        ));
        assert!(rows(db.execute("SHOW TABLES").unwrap()).is_empty());
    }
}
