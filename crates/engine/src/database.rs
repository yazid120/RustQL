//! The `Database` handle: opens a file, parses SQL and dispatches statements.

use std::path::Path;
use std::sync::Arc;

use rustql_sql::{Statement, parse};
use rustql_storage::{BufferPool, FileIo, StorageOptions, Txn};

use crate::catalog::Catalog;
use crate::error::{Error, Result};
use crate::value::Value;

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

/// An open database. Statements run in transactions (see `execute`); the
/// log makes each commit durable. Call `close` for a clean shutdown;
/// dropping a `Database` without it only rolls back an open transaction
/// (the next open recovers from the log).
///
/// A failed commit, rollback or statement rollback (or any error reporting
/// the log poisoned) leaves the database *broken*: what is on disk and in
/// memory may disagree, and a transaction may be left half undone. Every
/// later `execute` then fails with ERROR 1105 (see `broken_error`), `close`
/// only releases the files, and the next open recovers from the log.
pub struct Database {
    pub(crate) pool: Arc<BufferPool>,
    pub(crate) catalog: Catalog,
    pub(crate) name: String,
    /// The open transaction, if any (see `run_in_txn`).
    pub(crate) txn: Option<Txn>,
    /// `SET autocommit`: when off, the first statement opens a transaction
    /// that stays open until `COMMIT` or `ROLLBACK`.
    autocommit: bool,
    /// Set by a failed commit, rollback or statement rollback, or by an
    /// error reporting the log poisoned; cleared only by reopening.
    broken: bool,
}

/// The error every statement gets once the database is broken.
fn broken_error() -> Error {
    Error::sql(
        1105,
        "Unknown error: database must be reopened after a failed commit or rollback",
    )
}

/// How the statement loop wraps a statement in a transaction.
enum Kind {
    /// `BEGIN`, `COMMIT`, `ROLLBACK`, `SET autocommit`.
    Control,
    /// CREATE / DROP of a table or an index: commits any open transaction,
    /// then runs in its own.
    Ddl,
    /// SELECT, SHOW, DESCRIBE, EXPLAIN: never start a transaction.
    Read,
    /// INSERT, UPDATE, DELETE.
    Write,
}

fn kind(stmt: &Statement) -> Kind {
    match stmt {
        Statement::Begin
        | Statement::Commit
        | Statement::Rollback
        | Statement::SetAutocommit(_) => Kind::Control,
        Statement::CreateTable(_)
        | Statement::DropTable { .. }
        | Statement::CreateIndex(_)
        | Statement::DropIndex { .. } => Kind::Ddl,
        Statement::Select(_)
        | Statement::Explain(_)
        | Statement::ShowTables
        | Statement::Describe(_)
        | Statement::ShowIndex(_) => Kind::Read,
        Statement::Insert(_) | Statement::Update(_) | Statement::Delete(_) => Kind::Write,
    }
}

impl Database {
    /// Opens the database file with the default storage options (the log
    /// synced at each commit); see `open_with`.
    pub fn open(path: &Path) -> Result<Database> {
        Database::open_with(path, StorageOptions::default())
    }

    /// Opens the database file and its log (`<path>.wal`), creating them
    /// (and the catalog) if needed, and recovering from a crash.
    pub fn open_with(path: &Path, opts: StorageOptions) -> Result<Database> {
        let pool = BufferPool::open(path, opts)?;
        let name = path
            .file_stem()
            .map(|s| s.to_string_lossy().into_owned())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| "rustql".to_string());
        Database::with_pool(pool, name)
    }

    /// Opens a database over the data file `data` and the log file `log`
    /// (e.g. `SimDisk` files, for crash tests). Its name is `rustql`.
    pub fn open_on(
        data: Box<dyn FileIo>,
        log: Box<dyn FileIo>,
        opts: StorageOptions,
    ) -> Result<Database> {
        let pool = BufferPool::open_with(data, log, opts)?;
        Database::with_pool(pool, "rustql".to_string())
    }

    fn with_pool(pool: Arc<BufferPool>, name: String) -> Result<Database> {
        let root = pool.root_pointer();
        let catalog = if root == 0 {
            // Outside a transaction: these mtrs are redo-only and the log
            // keeps them in order, so recovery never sees the root pointer
            // without the catalog it names. (In a transaction, a crash before
            // the commit would undo the catalog's creation but redo the root
            // pointer.) The checkpoint makes the new catalog durable at once.
            let catalog = Catalog::create(Arc::clone(&pool))?;
            pool.set_root_pointer(catalog.meta_page().0)?;
            pool.checkpoint()?;
            catalog
        } else {
            Catalog::open(Arc::clone(&pool), rustql_storage::PageId(root))?
        };
        Ok(Database {
            pool,
            catalog,
            name,
            txn: None,
            autocommit: true,
            broken: false,
        })
    }

    /// Parses all statements first (a syntax error runs nothing), then runs
    /// them in order, stopping at the first error. Each statement runs in a
    /// transaction (see `run_in_txn`), so a failed statement changes nothing.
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
                    Error::sql(1105, format!("Unknown error: cannot start worker: {e}"))
                })?;
            match worker.join() {
                Ok(r) => r,
                Err(panic) => std::panic::resume_unwind(panic),
            }
        })
    }

    fn execute_here(&mut self, sql: &str) -> Result<Vec<QueryResult>> {
        if self.broken {
            return Err(broken_error());
        }
        let statements = parse(sql)?;
        let mut results = Vec::with_capacity(statements.len());
        for stmt in &statements {
            match self.run_in_txn(stmt) {
                Ok(r) => results.push(r),
                Err(e) => {
                    if matches!(e, Error::Storage(rustql_storage::Error::WalPoisoned)) {
                        self.broken = true;
                    }
                    return Err(e);
                }
            }
        }
        Ok(results)
    }

    /// Passes a commit or rollback result through, marking the database
    /// broken if it failed: the transaction may still be active, half
    /// undone, or committed without its trees freed.
    fn ended<T>(&mut self, r: rustql_storage::Result<T>) -> Result<T> {
        if r.is_err() {
            self.broken = true;
        }
        Ok(r?)
    }

    /// Runs one statement under the transaction rules:
    /// - `BEGIN` commits an open transaction, then starts one. `COMMIT` and
    ///   `ROLLBACK` end the open transaction, or do nothing without one.
    ///   `SET autocommit = 1` commits an open transaction.
    /// - DDL commits an open transaction, then runs in its own: committed
    ///   on success, rolled back on error.
    /// - Inside a transaction, any other statement takes a savepoint first
    ///   and rolls back to it on error, keeping the transaction open.
    /// - With no transaction, a read runs outside any transaction. A write
    ///   runs in its own transaction (committed on success, rolled back on
    ///   error) under autocommit; without autocommit it opens a transaction
    ///   that stays open, and an error rolls back only the statement.
    ///
    /// The open transaction is `self.txn`; every write passes it to the
    /// storage layer. If the commit fails, or the rollback after an error
    /// fails, the database becomes broken (see `Database`): the statement's
    /// own error is returned (the commit's, for a failed commit), and every
    /// later statement fails with ERROR 1105 until the database is
    /// reopened.
    fn run_in_txn(&mut self, stmt: &Statement) -> Result<QueryResult> {
        match kind(stmt) {
            Kind::Control => {
                match stmt {
                    Statement::Begin => {
                        self.commit_open()?;
                        self.txn = Some(self.pool.begin());
                    }
                    Statement::Commit => self.commit_open()?,
                    Statement::Rollback => {
                        if let Some(txn) = self.txn.take() {
                            let r = txn.rollback();
                            self.ended(r)?;
                        }
                    }
                    Statement::SetAutocommit(on) => {
                        if *on {
                            self.commit_open()?;
                        }
                        self.autocommit = *on;
                    }
                    _ => {}
                }
                Ok(QueryResult::Affected { rows: 0 })
            }
            Kind::Ddl => {
                self.commit_open()?;
                self.in_own_txn(stmt)
            }
            Kind::Read if self.txn.is_none() => self.run(stmt),
            Kind::Write if self.txn.is_none() && self.autocommit => self.in_own_txn(stmt),
            Kind::Read | Kind::Write => {
                let sp = self
                    .txn
                    .get_or_insert_with(|| self.pool.begin())
                    .savepoint();
                let r = self.run(stmt);
                if r.is_err()
                    && let Some(txn) = &self.txn
                {
                    let undone = txn.rollback_to(sp);
                    let _ = self.ended(undone);
                }
                r
            }
        }
    }

    /// Commits the open transaction, if any.
    fn commit_open(&mut self) -> Result<()> {
        if let Some(txn) = self.txn.take() {
            let r = txn.commit();
            self.ended(r)?;
        }
        Ok(())
    }

    /// Runs `stmt` in a transaction of its own (none may be open): commits
    /// on success, rolls back on error.
    fn in_own_txn(&mut self, stmt: &Statement) -> Result<QueryResult> {
        debug_assert!(self.txn.is_none(), "a transaction is already open");
        self.txn = Some(self.pool.begin());
        let r = self.run(stmt);
        let txn = self.txn.take().expect("the statement's transaction");
        match r {
            Ok(r) => {
                let committed = txn.commit();
                self.ended(committed)?;
                Ok(r)
            }
            Err(e) => {
                let undone = txn.rollback();
                let _ = self.ended(undone);
                Err(e)
            }
        }
    }

    /// Queues a tree to be destroyed when the open transaction commits.
    pub(crate) fn drop_tree_at_commit(&self, meta: rustql_storage::PageId) {
        debug_assert!(
            self.txn.is_some(),
            "drop_tree_at_commit outside a transaction"
        );
        if let Some(txn) = &self.txn {
            txn.drop_tree_at_commit(meta);
        }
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
            // Handled by `run_in_txn`.
            Statement::Begin
            | Statement::Commit
            | Statement::Rollback
            | Statement::SetAutocommit(_) => Ok(QueryResult::Affected { rows: 0 }),
        }
    }

    /// Whether a transaction is open (after `BEGIN`, or after a write with
    /// autocommit off).
    pub fn in_transaction(&self) -> bool {
        self.txn.is_some()
    }

    /// Closes the database cleanly, as a MySQL disconnect does: rolls back
    /// an open transaction, then checkpoints (everything on disk, log
    /// emptied) and syncs. A broken database is only released (`Ok`): the
    /// next open recovers from the log.
    pub fn close(mut self) -> Result<()> {
        if self.broken {
            return Ok(());
        }
        if let Some(txn) = self.txn.take() {
            let r = txn.rollback();
            self.ended(r)?;
        }
        let pool = Arc::clone(&self.pool);
        // Drops the catalog's and `self`'s handles: `pool` is the last one.
        drop(self);
        Ok(pool.close()?)
    }

    /// The database name (the file stem), used by `SHOW TABLES`.
    pub fn name(&self) -> &str {
        &self.name
    }
}

impl Drop for Database {
    /// Without `close`: rolls back an open transaction (best effort, and
    /// not when broken) and does nothing else; the next open recovers from
    /// the log.
    fn drop(&mut self) {
        if let Some(txn) = self.txn.take() {
            if self.broken {
                // Leave it to the next open's recovery.
                txn.abandon();
            } else {
                let _ = txn.rollback();
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::catalog::{Column, TableDef};
    use crate::error::Error;
    use crate::test_util::{crash_and_reopen, open_sim, tmp};
    use rustql_sql::DataType;
    use rustql_storage::PageId;

    /// Pages in use, not counting the undo logs of committed transactions
    /// (one page per small transaction), which stay in the history list
    /// until purge frees them.
    fn used_pages(db: &Database) -> u64 {
        db.pool.page_count() - db.pool.history_pages().unwrap()
    }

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
        let before = used_pages(&db);
        db.execute("DROP TABLE a").unwrap();
        db.execute("CREATE TABLE a (x INT PRIMARY KEY)").unwrap();
        assert_eq!(used_pages(&db), before);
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
        let before = used_pages(&db);
        assert_eq!(
            err(&mut db, &format!("CREATE TABLE wide ({})", cols.join(", "))),
            "ERROR 1118: Row size too large. The maximum row size for the used table type is 4000 bytes"
        );
        assert!(rows(db.execute("SHOW TABLES").unwrap()).is_empty());
        // The failed table's tree was freed, so a new table reuses its pages.
        db.execute("CREATE TABLE small (a INT)").unwrap();
        assert_eq!(used_pages(&db), before);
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
            let before = used_pages(&db);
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
        assert_eq!(used_pages(&db), before);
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
        let grown = used_pages(&db);
        db.execute("DROP INDEX ia ON t").unwrap();
        assert_eq!(index_names(&db, "t"), ["ib"]);
        assert_eq!(rows(db.execute("SHOW INDEX FROM t").unwrap()).len(), 1);
        // The freed pages are reused: re-creating does not grow the file.
        db.execute("CREATE INDEX ia ON t (a)").unwrap();
        assert_eq!(used_pages(&db), grown);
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
        assert_eq!(used_pages(&db), grown);
        db.close().unwrap();
    }

    fn ids(db: &mut Database) -> Vec<Vec<Value>> {
        rows(db.execute("SELECT id FROM t").unwrap())
    }

    fn ints(v: &[i64]) -> Vec<Vec<Value>> {
        v.iter().map(|&i| vec![Value::Int(i)]).collect()
    }

    #[test]
    fn transactions_across_reopen() {
        let (_g, p) = tmp();
        let mut db = Database::open(&p).unwrap();
        assert!(!db.in_transaction());
        db.execute("CREATE TABLE t (id INT PRIMARY KEY, u INT UNIQUE)")
            .unwrap();
        assert!(!db.in_transaction());
        db.execute("BEGIN; INSERT INTO t VALUES (1, 1); COMMIT")
            .unwrap();
        db.execute("BEGIN; INSERT INTO t VALUES (2, 2)").unwrap();
        assert!(db.in_transaction());
        db.execute("ROLLBACK").unwrap();
        assert!(!db.in_transaction());
        // An open transaction is rolled back by `close`.
        db.execute("START TRANSACTION; INSERT INTO t VALUES (3, 3)")
            .unwrap();
        db.close().unwrap();

        let mut db = Database::open(&p).unwrap();
        assert_eq!(ids(&mut db), ints(&[1]));
        // ... and by a drop without `close`.
        db.execute("BEGIN; INSERT INTO t VALUES (4, 4)").unwrap();
        drop(db);
        let mut db = Database::open(&p).unwrap();
        assert_eq!(ids(&mut db), ints(&[1]));
        // A committed transaction survives a kill (no close, no drop).
        db.execute("BEGIN; INSERT INTO t VALUES (5, 5); COMMIT; INSERT INTO t VALUES (6, 6)")
            .unwrap();
        db.execute("BEGIN; INSERT INTO t VALUES (7, 7)").unwrap();
        std::mem::forget(db);
        let mut db = Database::open(&p).unwrap();
        assert!(!db.in_transaction());
        assert_eq!(ids(&mut db), ints(&[1, 5, 6]));
        crate::index::check_indexes(&db, "t").unwrap();
        db.close().unwrap();
    }

    #[test]
    fn autocommit_off_opens_a_transaction() {
        let (_g, p) = tmp();
        let mut db = Database::open(&p).unwrap();
        db.execute("CREATE TABLE t (id INT PRIMARY KEY)").unwrap();
        db.execute("SET autocommit = 0").unwrap();
        // A read alone does not open one.
        db.execute("SELECT * FROM t").unwrap();
        assert!(!db.in_transaction());
        db.execute("INSERT INTO t VALUES (1)").unwrap();
        assert!(db.in_transaction());
        // A failed statement keeps the transaction and the earlier rows.
        assert!(db.execute("INSERT INTO t VALUES (2), (1)").is_err());
        assert!(db.in_transaction());
        assert_eq!(ids(&mut db), ints(&[1]));
        db.execute("COMMIT").unwrap();
        assert!(!db.in_transaction());
        db.execute("INSERT INTO t VALUES (3); ROLLBACK").unwrap();
        // DDL commits, then the next write opens a new transaction.
        db.execute("INSERT INTO t VALUES (4); CREATE TABLE u (a INT)")
            .unwrap();
        assert!(!db.in_transaction());
        db.execute("INSERT INTO t VALUES (5); SET autocommit = 1")
            .unwrap();
        assert!(!db.in_transaction());
        db.execute("INSERT INTO t VALUES (6); ROLLBACK").unwrap();
        assert_eq!(ids(&mut db), ints(&[1, 4, 5, 6]));
        db.close().unwrap();
    }

    #[test]
    fn failed_ddl_in_a_transaction_commits_first() {
        let (_g, p) = tmp();
        let mut db = Database::open(&p).unwrap();
        db.execute("CREATE TABLE t (id INT PRIMARY KEY, a INT)")
            .unwrap();
        db.execute("BEGIN; INSERT INTO t VALUES (1, 1), (2, 1)")
            .unwrap();
        let before = used_pages(&db);
        assert!(err(&mut db, "CREATE UNIQUE INDEX ua ON t (a)").starts_with("ERROR 1062"),);
        assert!(!db.in_transaction());
        db.execute("ROLLBACK").unwrap();
        assert_eq!(ids(&mut db), ints(&[1, 2]));
        assert!(index_names(&db, "t").is_empty());
        // The failed index's tree was freed by the rollback and is reused
        // (+2 pages). The open transaction's undo page, counted in `before`,
        // went to the history list with the DDL's implicit commit (-1).
        db.execute("CREATE INDEX ia ON t (a)").unwrap();
        assert_eq!(used_pages(&db), before + 1);
        crate::index::check_indexes(&db, "t").unwrap();
        // DROP INDEX inside a transaction is committed at once.
        db.execute("BEGIN; DROP INDEX ia ON t; ROLLBACK").unwrap();
        assert!(index_names(&db, "t").is_empty());
    }

    #[test]
    fn open_on_sim_disk_survives_crash() {
        let disk = rustql_storage::SimDisk::new(7);
        let open = |disk: &rustql_storage::SimDisk| {
            Database::open_on(
                Box::new(disk.file("db")),
                Box::new(disk.file("db.wal")),
                StorageOptions::default(),
            )
            .unwrap()
        };
        let mut db = open(&disk);
        assert_eq!(db.name(), "rustql");
        db.execute("CREATE TABLE t (id INT PRIMARY KEY); INSERT INTO t VALUES (1)")
            .unwrap();
        db.execute("BEGIN; INSERT INTO t VALUES (2)").unwrap();
        std::mem::forget(db);
        disk.crash();
        let mut db = open(&disk);
        assert_eq!(ids(&mut db), ints(&[1]));
        db.close().unwrap();
    }

    const BROKEN: &str =
        "ERROR 1105: Unknown error: database must be reopened after a failed commit or rollback";

    /// An I/O failure at each point of a COMMIT. If the COMMIT fails, the
    /// database refuses every later statement; after a crash, the
    /// transaction is either all there or absent. If it succeeds, it is
    /// durable.
    #[test]
    fn failed_commit_breaks_until_reopen() {
        let mut failures = 0;
        for n in 0..6 {
            let disk = rustql_storage::SimDisk::new(n);
            let mut db = open_sim(&disk, 1024);
            db.execute(
                "CREATE TABLE t (id INT PRIMARY KEY, u INT UNIQUE); INSERT INTO t VALUES (1, 1)",
            )
            .unwrap();
            db.execute("BEGIN; INSERT INTO t VALUES (2, 2), (3, 3)")
                .unwrap();
            disk.set_fail_after(Some(n));
            let committed = db.execute("COMMIT").is_ok();
            if committed {
                std::mem::forget(db);
            } else {
                failures += 1;
                // Autocommit writes and reads are refused, not run in the
                // dangling transaction.
                assert_eq!(err(&mut db, "INSERT INTO t VALUES (4, 4)"), BROKEN);
                assert_eq!(err(&mut db, "SELECT * FROM t"), BROKEN);
                assert_eq!(err(&mut db, "COMMIT"), BROKEN);
                db.close().unwrap();
            }
            let mut db = crash_and_reopen(&disk, 1024);
            let got = ids(&mut db);
            if committed {
                assert_eq!(got, ints(&[1, 2, 3]), "n={n}");
            } else {
                assert!(
                    got == ints(&[1]) || got == ints(&[1, 2, 3]),
                    "n={n}: {got:?}"
                );
            }
            crate::index::check_indexes(&db, "t").unwrap();
            db.execute("INSERT INTO t VALUES (9, 9)").unwrap();
            db.close().unwrap();
        }
        assert!(failures > 0, "no COMMIT failed");
    }

    /// A statement inside BEGIN fails on I/O after writing; its rollback
    /// fails too, so the database refuses every later statement. After a
    /// crash, only the committed state remains.
    #[test]
    fn failed_statement_rollback_breaks_until_reopen() {
        let disk = rustql_storage::SimDisk::new(3);
        // A small pool: the big INSERT has to evict (and so write) pages.
        let mut db = open_sim(&disk, 32);
        db.execute("CREATE TABLE t (id INT PRIMARY KEY, v TEXT); INSERT INTO t VALUES (1, 'a')")
            .unwrap();
        db.execute("BEGIN; INSERT INTO t VALUES (2, 'b')").unwrap();
        let rows: Vec<String> = (10..2000)
            .map(|i| format!("({i}, '{}')", "x".repeat(300)))
            .collect();
        disk.set_fail_after(Some(0));
        let e = db
            .execute(&format!("INSERT INTO t VALUES {}", rows.join(", ")))
            .expect_err("the INSERT must hit the I/O failure")
            .to_string();
        assert_ne!(e, BROKEN);
        let after = db.execute("SELECT * FROM t").map(|_| ());
        assert_eq!(
            after.map_err(|e| e.to_string()),
            Err(BROKEN.to_string()),
            "INSERT failed with: {e}"
        );
        assert_eq!(err(&mut db, "COMMIT"), BROKEN);
        assert_eq!(err(&mut db, "ROLLBACK"), BROKEN);
        db.close().unwrap();
        let mut db = crash_and_reopen(&disk, 32);
        assert_eq!(ids(&mut db), ints(&[1]));
        crate::index::check_indexes(&db, "t").unwrap();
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
