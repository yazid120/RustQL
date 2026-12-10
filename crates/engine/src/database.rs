//! The `Database` handle: opens a file, parses SQL and dispatches statements.

use std::path::Path;
use std::sync::Arc;

use rustql_sql::{Statement, parse};
use rustql_storage::{BufferPool, DiskManager, OsFile, Wal, log_path};

use crate::catalog::Catalog;
use crate::error::Result;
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
        let wal = Arc::new(Wal::open(Box::new(OsFile::open(log_path(path))?))?);
        let pool = Arc::new(BufferPool::new(disk, wal, POOL_FRAMES));
        let root = pool.root_pointer();
        let catalog = if root == 0 {
            let catalog = Catalog::create(Arc::clone(&pool))?;
            // The catalog's pages reach disk before the root pointer names
            // them. The root pointer itself is a logged header change that
            // reaches disk with the next flush (the next write statement or
            // close): a crash before that leaks the catalog's pages and the
            // next open creates a new one. Recovery (Task 5) closes the gap.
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
            Statement::CreateTable(ct) => self.create_table(ct),
            Statement::CreateIndex(ci) => self.create_index(ci),
            Statement::DropIndex { name, table } => self.drop_index(name, table),
            Statement::ShowIndex(table) => self.show_index(table),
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

    fn index_names(db: &Database, table: &str) -> Vec<String> {
        db.lookup(table)
            .unwrap()
            .indexes
            .iter()
            .map(|i| i.name.clone())
            .collect()
    }

    #[test]
    fn auto_names() {
        let (_g, p) = tmp();
        let mut db = Database::open(&p).unwrap();
        db.execute("CREATE TABLE t (a INT UNIQUE, b INT, KEY (a), INDEX (a))")
            .unwrap();
        assert_eq!(index_names(&db, "t"), ["a", "a_2", "a_3"]);
        // Names compare case-insensitively; the definition's spelling is kept.
        db.execute("CREATE TABLE u (B INT, INDEX (b), KEY (B))")
            .unwrap();
        assert_eq!(index_names(&db, "u"), ["B", "B_2"]);
        db.execute("CREATE TABLE x (`primary` INT, KEY (`primary`))")
            .unwrap();
        assert_eq!(index_names(&db, "x"), ["primary_2"]);
        crate::index::check_indexes(&db, "t").unwrap();
    }

    #[test]
    fn index_errors() {
        let (_g, p) = tmp();
        let mut db = Database::open(&p).unwrap();
        db.execute("CREATE TABLE t (a INT, b INT, tx TEXT, INDEX named (a))")
            .unwrap();
        let cases = [
            (
                "CREATE INDEX named ON t (b)",
                "ERROR 1061: Duplicate key name 'named'",
            ),
            (
                "CREATE INDEX NAMED ON t (b)",
                "ERROR 1061: Duplicate key name 'NAMED'",
            ),
            (
                "CREATE INDEX `PRIMARY` ON t (b)",
                "ERROR 1280: Incorrect index name 'PRIMARY'",
            ),
            (
                "CREATE INDEX x ON t (zz)",
                "ERROR 1072: Key column 'zz' doesn't exist in table",
            ),
            (
                "CREATE INDEX x ON t (a, A)",
                "ERROR 1060: Duplicate column name 'A'",
            ),
            (
                "CREATE INDEX x ON t (tx)",
                "ERROR 1170: BLOB/TEXT column 'tx' used in key specification without a key length",
            ),
            (
                "CREATE INDEX x ON nope (a)",
                "ERROR 1146: Table 'nope' doesn't exist",
            ),
            (
                "DROP INDEX nope ON t",
                "ERROR 1091: Can't DROP 'nope'; check that column/key exists",
            ),
            (
                "DROP INDEX `PRIMARY` ON t",
                "ERROR 1091: Can't DROP 'PRIMARY'; check that column/key exists",
            ),
            (
                "DROP INDEX named ON nope",
                "ERROR 1146: Table 'nope' doesn't exist",
            ),
            (
                "CREATE TABLE d (a INT, INDEX i (a), KEY I (a))",
                "ERROR 1061: Duplicate key name 'I'",
            ),
            ("CREATE TABLE d (a INT, INDEX (zz))", "ERROR 1072"),
        ];
        for (sql, want) in cases {
            let e = err(&mut db, sql);
            assert!(e.starts_with(want), "{sql}: got {e}");
        }
        // A failed CREATE TABLE leaves nothing behind.
        assert_eq!(rows(db.execute("SHOW TABLES").unwrap()), vec![vec![t("t")]]);

        // 1070: more than 16 columns.
        let cols: Vec<String> = (0..17).map(|i| format!("c{i} INT")).collect();
        let names: Vec<String> = (0..17).map(|i| format!("c{i}")).collect();
        db.execute(&format!("CREATE TABLE wide ({})", cols.join(", ")))
            .unwrap();
        let e = err(
            &mut db,
            &format!("CREATE INDEX w ON wide ({})", names.join(", ")),
        );
        assert_eq!(
            e,
            "ERROR 1070: Too many key parts specified; max 16 parts allowed"
        );
        db.execute(&format!(
            "CREATE INDEX w ON wide ({})",
            names[..16].join(", ")
        ))
        .unwrap();

        // 1071: index columns plus the clustered key exceed 1024 bytes.
        db.execute("CREATE TABLE big (p VARCHAR(255) PRIMARY KEY, a VARCHAR(255))")
            .unwrap();
        let e = err(&mut db, "CREATE INDEX i ON big (a)");
        assert_eq!(
            e,
            "ERROR 1071: Specified key was too long; max key length is 1024 bytes"
        );
        let e = err(
            &mut db,
            "CREATE TABLE big2 (p VARCHAR(255) PRIMARY KEY, a VARCHAR(255), KEY (a))",
        );
        assert!(e.starts_with("ERROR 1071"), "{e}");
        // A hidden row id costs 7 bytes: 1015 + 7 fits.
        db.execute("CREATE TABLE ok (a VARCHAR(253), KEY (a))")
            .unwrap();

        // 1069: at most 64 indexes.
        db.execute("CREATE TABLE many (a INT)").unwrap();
        for i in 0..64 {
            db.execute(&format!("CREATE INDEX i{i} ON many (a)"))
                .unwrap();
        }
        assert_eq!(
            err(&mut db, "CREATE INDEX i64 ON many (a)"),
            "ERROR 1069: Too many keys specified; max 64 keys allowed"
        );
        db.execute("DROP INDEX i0 ON many").unwrap();
        db.execute("CREATE INDEX i64 ON many (a)").unwrap();
    }

    #[test]
    fn oversized_definition_is_1118_and_changes_nothing() {
        let (_g, p) = tmp();
        let mut db = Database::open(&p).unwrap();
        db.execute("CREATE TABLE t (a INT)").unwrap();
        let mut failed = None;
        for i in 0..64 {
            let before = db.pool.page_count();
            let name = format!("{}{i:02}", "n".repeat(60));
            if let Err(e) = db.execute(&format!("CREATE INDEX {name} ON t (a)")) {
                failed = Some((i, e.to_string(), before));
                break;
            }
        }
        let (i, e, before) = failed.expect("definition should outgrow the catalog entry");
        assert!(e.starts_with("ERROR 1118"), "{e}");
        assert_eq!(index_names(&db, "t").len(), i);
        // The failed statement allocated nothing.
        assert_eq!(db.pool.page_count(), before);
        crate::index::check_indexes(&db, "t").unwrap();
    }

    #[test]
    fn create_unique_index_on_duplicates_changes_nothing() {
        let (_g, p) = tmp();
        let mut db = Database::open(&p).unwrap();
        db.execute(
            "CREATE TABLE t (id INT PRIMARY KEY, a INT, b VARCHAR(5)); \
             INSERT INTO t VALUES (1, 1, 'x'), (2, 2, 'y'), (3, 1, 'x'), (4, NULL, 'z'), (5, NULL, 'z')",
        )
        .unwrap();
        let before = rows(db.execute("SHOW INDEX FROM t").unwrap());
        let def_before = db.lookup("t").unwrap();
        assert_eq!(
            err(&mut db, "CREATE UNIQUE INDEX ua ON t (a)"),
            "ERROR 1062: Duplicate entry '1' for key 'ua'"
        );
        assert_eq!(
            err(&mut db, "CREATE UNIQUE INDEX uab ON t (a, b)"),
            "ERROR 1062: Duplicate entry '1-x' for key 'uab'"
        );
        assert_eq!(rows(db.execute("SHOW INDEX FROM t").unwrap()), before);
        assert_eq!(db.lookup("t").unwrap(), def_before);
        crate::index::check_indexes(&db, "t").unwrap();
        // NULLs never collide, and a plain index is fine with repeats.
        db.execute("CREATE UNIQUE INDEX ub ON t (a, id)").unwrap();
        db.execute("CREATE INDEX ia ON t (a)").unwrap();
        crate::index::check_indexes(&db, "t").unwrap();
        let shown = rows(db.execute("SHOW INDEX FROM t").unwrap());
        assert_eq!(shown.len(), 1 + 2 + 1);
    }

    #[test]
    fn drop_index_frees_and_forgets() {
        let (_g, p) = tmp();
        let mut db = Database::open(&p).unwrap();
        db.execute("CREATE TABLE t (a INT, b INT)").unwrap();
        for i in 0..300 {
            db.execute(&format!("INSERT INTO t VALUES ({i}, {})", i % 7))
                .unwrap();
        }
        db.execute("CREATE INDEX ia ON t (a); CREATE INDEX ib ON t (b)")
            .unwrap();
        crate::index::check_indexes(&db, "t").unwrap();
        let grown = db.pool.page_count();
        db.execute("DROP INDEX ia ON t").unwrap();
        assert_eq!(index_names(&db, "t"), ["ib"]);
        assert_eq!(rows(db.execute("SHOW INDEX FROM t").unwrap()).len(), 1);
        // The freed pages are reused: re-creating does not grow the file.
        db.execute("CREATE INDEX ia ON t (a)").unwrap();
        assert_eq!(db.pool.page_count(), grown);
        assert_eq!(index_names(&db, "t"), ["ib", "ia"]);
        crate::index::check_indexes(&db, "t").unwrap();
        // DROP TABLE frees the index trees too.
        db.execute("DROP TABLE t").unwrap();
        db.execute("CREATE TABLE t (a INT, b INT)").unwrap();
        for i in 0..300 {
            db.execute(&format!("INSERT INTO t VALUES ({i}, {})", i % 7))
                .unwrap();
        }
        db.execute("CREATE INDEX ia ON t (a); CREATE INDEX ib ON t (b)")
            .unwrap();
        assert_eq!(db.pool.page_count(), grown);
        db.close().unwrap();
    }

    #[test]
    fn describe_and_show_index_shapes() {
        let (_g, p) = tmp();
        let mut db = Database::open(&p).unwrap();
        db.execute(
            "CREATE TABLE t (id INT PRIMARY KEY, u INT, m INT, n INT NOT NULL, w INT, \
             UNIQUE (u), KEY (m, n), UNIQUE (n, w))",
        )
        .unwrap();
        let keys: Vec<Value> = rows(db.execute("DESCRIBE t").unwrap())
            .into_iter()
            .map(|r| r[3].clone())
            .collect();
        assert_eq!(keys, [t("PRI"), t("UNI"), t("MUL"), t("MUL"), t("")]);
        let r = rows(db.execute("SHOW INDEX FROM t").unwrap());
        let got: Vec<String> = r
            .iter()
            .map(|r| {
                r.iter()
                    .map(|v| v.to_string())
                    .collect::<Vec<_>>()
                    .join("|")
            })
            .collect();
        assert_eq!(
            got,
            [
                "t|0|PRIMARY|1|id||BTREE",
                "t|0|u|1|u|YES|BTREE",
                "t|1|m|1|m|YES|BTREE",
                "t|1|m|2|n||BTREE",
                "t|0|n|1|n||BTREE",
                "t|0|n|2|w|YES|BTREE",
            ]
        );
    }
}
