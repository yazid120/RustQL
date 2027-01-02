//! `Connection`: one client connection to an `Instance`, moving between its
//! databases.
//!
//! A connection holds a `Lease` on its current database and a session made
//! from it; with no database it holds no lease and a session on the
//! instance's scratch database. Its batch runner handles `USE` and the
//! database statements itself and passes every other statement to the
//! session, consecutive ones as one slice of the batch's text.

use std::sync::Arc;
use std::time::UNIX_EPOCH;

use rustql_sql::{AlterItem, DataType, Statement, parse_first};

use crate::accounts::{self, is_grant_table, system_schema_error};
use crate::coltype::ColumnType;
use crate::database::QueryResult;
use crate::error::{Error, Result};
use crate::grants::AccountKey;
use crate::instance::{DatabaseStatus, Instance, Lease};
use crate::names;
use crate::privcheck;
use crate::session::{BatchOutcome, Session, SessionSettings, StatementResult, unsupported};
use crate::sysvars::create_database_result;
use crate::value::Value;

/// One client connection to an `Instance`: a stable id, a current database
/// (or none) and a session in it, carried across `USE`.
///
/// Fields drop in declaration order: the session, then the lease, then the
/// instance, so that a caller holding the last `Arc<Instance>` through a
/// connection gets every database closed cleanly (the instance closes only
/// databases no session or lease holds any more).
pub struct Connection {
    id: u64,
    /// The session in the current database, or on the scratch database
    /// when there is none. Declared before `lease`, so it is dropped first.
    session: Session<'static>,
    /// The hold on the current database; `None` with no database selected.
    lease: Option<Lease>,
    /// The account logged in as; `None` is the built-in all-powerful one.
    account: Option<AccountKey>,
    /// Where the client connects from, for `USER()` and error texts.
    client_host: String,
    /// Declared last, so it is dropped last.
    instance: Arc<Instance>,
}

/// ERROR 1046.
fn no_database() -> Error {
    Error::sql(1046, "No database selected")
}

/// Whether `stmt` (an ordinary statement, not one the connection handles)
/// needs a current database: a read that names a table without its
/// database, or any other statement that names a table.
fn needs_database(stmt: &Statement) -> bool {
    match stmt {
        Statement::Select(_)
        | Statement::Describe(_)
        | Statement::ShowIndex(_)
        | Statement::ShowCreateTable(_) => names::scan(stmt).tables.iter().any(|t| t.db.is_none()),
        Statement::Begin
        | Statement::Commit
        | Statement::Rollback
        | Statement::SetAutocommit(_)
        | Statement::SetIsolation { .. }
        | Statement::SetVariables(_)
        | Statement::SetNames { .. } => false,
        _ => true,
    }
}

/// Whether the connection, not the session, runs `stmt`.
fn is_connection_statement(stmt: &Statement) -> bool {
    matches!(
        stmt,
        Statement::Use(_)
            | Statement::CreateDatabase { .. }
            | Statement::DropDatabase { .. }
            | Statement::RenameDatabase { .. }
            | Statement::ShowDatabases { .. }
            | Statement::ShowCreateDatabase { .. }
            | Statement::ShowDatabaseStatus { .. }
            | Statement::ShowTables { .. }
    ) || accounts::is_account_statement(stmt)
}

/// A result of `rows` rows (OK packet) made by the connection.
fn affected(rows: u64) -> StatementResult {
    StatementResult {
        result: QueryResult::Affected { rows },
        types: Vec::new(),
        last_insert_id: 0,
    }
}

/// A result set made by the connection, its columns of the types `types`.
fn rows_result(result: QueryResult, types: &[DataType]) -> StatementResult {
    StatementResult {
        result,
        types: types
            .iter()
            .map(|t| ColumnType::of(Some(t.clone())))
            .collect(),
        last_insert_id: 0,
    }
}

/// `SHOW DATABASE STATUS` as a result set.
fn status_result(list: Vec<DatabaseStatus>) -> StatementResult {
    let int = |n: u64| Value::Int(i64::try_from(n).unwrap_or(i64::MAX));
    let rows = list
        .into_iter()
        .map(|s| {
            let created = s
                .created
                .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
                .and_then(|d| i64::try_from(d.as_secs()).ok())
                .map_or(Value::Null, Value::DateTime);
            vec![
                Value::Text(s.name),
                int(s.tables),
                int(s.data_length),
                int(s.log_length),
                int(s.data_length.saturating_add(s.log_length)),
                created,
                Value::Int(i64::from(s.format)),
            ]
        })
        .collect();
    let columns = [
        "Database",
        "Tables",
        "Data_length",
        "Log_length",
        "Total_length",
        "Create_time",
        "Format",
    ];
    rows_result(
        QueryResult::Rows {
            columns: columns.iter().map(|c| c.to_string()).collect(),
            rows,
        },
        &[
            DataType::Text,
            DataType::BigInt,
            DataType::BigInt,
            DataType::BigInt,
            DataType::BigInt,
            DataType::DateTime,
            DataType::Int,
        ],
    )
}

impl Connection {
    /// A new connection with the next connection id, in the starting
    /// database (selected) if the instance has one, else with none.
    pub fn new(instance: Arc<Instance>) -> Connection {
        let id = instance.next_connection_id();
        let lease = instance.starting().and_then(|n| instance.lease(&n).ok());
        let mut session = instance.scratch_session();
        session.set_connection_id(id);
        session.attach_instance(Arc::clone(&instance));
        let mut conn = Connection {
            id,
            session,
            lease: None,
            account: None,
            client_host: "localhost".to_string(),
            instance,
        };
        if let Some(lease) = lease {
            let settings = conn.session.settings();
            conn.enter(Some(lease), &settings);
        }
        conn
    }

    /// Runs the statements of `sql` one at a time, as
    /// `Session::execute_batch` does: the first parse or run error stops
    /// the batch, keeping the effects of the statements before it; a batch
    /// with no statement is ERROR 1065.
    pub fn execute_batch(&mut self, sql: &str) -> BatchOutcome {
        let mut results = Vec::new();
        let error = self.batch_loop(sql, &mut results).err();
        BatchOutcome { results, error }
    }

    /// Makes `name` (any case) the current database, as `USE` does (also
    /// for a login database and `COM_INIT_DB`). The current database is a
    /// no-op; another one is refused while a transaction is open in the
    /// current database. With no database selected, an open transaction on
    /// the scratch session (it can touch no table) is rolled back instead.
    pub fn select_db(&mut self, name: &str) -> Result<()> {
        self.check_any_on_db(name)?;
        if self.is_current(name) {
            return Ok(());
        }
        let lease = self.instance.lease(name)?;
        if self.lease.is_some() && self.session.in_transaction() {
            return Err(Error::sql(
                1105,
                "Cannot change the database while a transaction is open; COMMIT or ROLLBACK first",
            ));
        }
        let settings = self.session.settings();
        self.enter(Some(lease), &settings);
        Ok(())
    }

    /// The current database's name (its stored spelling), if any.
    pub fn database(&self) -> Option<&str> {
        self.lease.as_ref().map(Lease::name)
    }

    /// Whether the session has a transaction open.
    pub fn in_transaction(&self) -> bool {
        self.session.in_transaction()
    }

    /// Whether autocommit is on (`@@autocommit`).
    pub fn autocommit(&self) -> bool {
        self.session.autocommit()
    }

    /// `@@wait_timeout`, in seconds.
    pub fn wait_timeout(&self) -> u64 {
        self.session.wait_timeout()
    }

    /// The connection id, stable for the life of the connection.
    pub fn id(&self) -> u64 {
        self.id
    }

    /// The current database's name, if it is broken (it refuses every
    /// statement until the server restarts).
    pub fn is_database_broken(&self) -> Option<String> {
        self.lease
            .as_ref()
            .filter(|l| l.database().is_broken())
            .map(|l| l.name().to_string())
    }

    /// `COM_RESET_CONNECTION`: a fresh session in the same database (its
    /// open transaction rolled back, settings back to the defaults), with
    /// the same id.
    pub fn reset(&mut self) {
        let lease = self.lease.take();
        let defaults = self.instance.scratch_session().settings();
        self.enter(lease, &defaults);
    }

    /// After login: leaves the current database for no database when the
    /// logged-in account has no privilege on it (the server's starting
    /// database may be one it cannot use).
    pub fn leave_database_if_denied(&mut self) {
        let Some(name) = self.database().map(str::to_string) else {
            return;
        };
        if self.check_any_on_db(&name).is_err() {
            let settings = self.session.settings();
            self.enter(None, &settings);
        }
    }

    /// Makes `lease` (or no database) current, with a new session carrying
    /// `settings` and the connection id; the old session, then the old
    /// lease, are dropped after the new ones are made.
    fn enter(&mut self, lease: Option<Lease>, settings: &SessionSettings) {
        let mut session = match &lease {
            Some(l) => l.database().owned_session(),
            None => self.instance.scratch_session(),
        };
        session.apply_settings(settings);
        session.set_connection_id(self.id);
        session.set_user_values(self.user_values());
        session.attach_instance(Arc::clone(&self.instance));
        if let Some(l) = &lease {
            // The database's own name: the lease's spelling always matches.
            let _ = session.select_db(l.name());
        }
        let old_session = std::mem::replace(&mut self.session, session);
        let old_lease = std::mem::replace(&mut self.lease, lease);
        drop(old_session);
        drop(old_lease);
    }

    /// Whether `name` is the current database (compared case-insensitively).
    fn is_current(&self, name: &str) -> bool {
        self.database()
            .is_some_and(|d| d.eq_ignore_ascii_case(name))
    }

    /// The batch loop: ordinary statements are gathered into a run, sent to
    /// the session as one slice of `sql` when a statement the connection
    /// handles (or the end, or an error) comes.
    fn batch_loop(&mut self, sql: &str, results: &mut Vec<StatementResult>) -> Result<()> {
        let mut at = 0;
        let mut any = false;
        // The start of the pending run of ordinary statements and the end
        // of its last one.
        let mut run: Option<(usize, usize)> = None;
        loop {
            let parsed = match parse_first(sql, at) {
                Ok(p) => p,
                Err(e) => {
                    self.flush(sql, &mut run, results)?;
                    return Err(e.into());
                }
            };
            let Some((stmt, next)) = parsed else { break };
            any = true;
            if let Err(e) = self
                .check_privileges(&stmt)
                .and_then(|()| self.check_names(&stmt))
            {
                self.flush(sql, &mut run, results)?;
                return Err(e);
            }
            if is_connection_statement(&stmt) {
                self.flush(sql, &mut run, results)?;
                results.push(self.run_connection_statement(&stmt)?);
            } else if let Err(e) = self.guard(&stmt) {
                self.flush(sql, &mut run, results)?;
                return Err(e);
            } else if self.lease.is_none() && needs_database(&stmt) {
                self.flush(sql, &mut run, results)?;
                return Err(no_database());
            } else {
                run = Some((run.map_or(at, |(start, _)| start), next));
            }
            at = next;
        }
        self.flush(sql, &mut run, results)?;
        if !any {
            return Err(Error::sql(1065, "Query was empty"));
        }
        Ok(())
    }

    /// The privilege check of a logged-in connection (none for the built-in
    /// account); ERROR 1142, 1044 or 1227 for the first unmet need.
    fn check_privileges(&self, stmt: &Statement) -> Result<()> {
        let (Some(me), Some(grants)) = (self.account.as_ref(), self.instance.grants()) else {
            return Ok(());
        };
        let needs = privcheck::needs(stmt, self.database());
        privcheck::check(&grants, me, &me.user, &self.client_host, &needs)
    }

    /// The tables a statement names in other databases: a write to one is
    /// refused (1235), a read of one that does not exist is ERROR 1049.
    /// (The session reads the others; see `query::OtherDb`.)
    fn check_names(&self, stmt: &Statement) -> Result<()> {
        let current = self.database();
        let other = |t: &rustql_sql::TableName| -> Result<Option<String>> {
            Ok(match names::target(t, current)? {
                names::Target::Local(_) => None,
                names::Target::Other { db, .. } => Some(db.to_string()),
            })
        };
        for t in names::write_targets(stmt) {
            if other(t)?.is_some() {
                return Err(unsupported("writing to another database"));
            }
        }
        let open = self.instance.names();
        for t in names::scan(stmt).tables {
            if let Some(db) = other(t)?
                && !open.iter().any(|n| n.eq_ignore_ascii_case(&db))
            {
                return Err(names::unknown_database(&db));
            }
        }
        Ok(())
    }

    /// Runs the pending run of ordinary statements, if any, on the session.
    fn flush(
        &mut self,
        sql: &str,
        run: &mut Option<(usize, usize)>,
        results: &mut Vec<StatementResult>,
    ) -> Result<()> {
        let Some((start, end)) = run.take() else {
            return Ok(());
        };
        let out = self.session.execute_batch(&sql[start..end]);
        results.extend(out.results);
        match out.error {
            Some(e) => Err(e),
            None => Ok(()),
        }
    }

    fn run_connection_statement(&mut self, stmt: &Statement) -> Result<StatementResult> {
        match stmt {
            Statement::Use(name) => {
                self.select_db(name)?;
                Ok(affected(0))
            }
            Statement::CreateDatabase {
                name,
                if_not_exists,
            } => {
                self.commit_open()?;
                Ok(affected(self.instance.create(name, *if_not_exists)?))
            }
            Statement::DropDatabase { name, if_exists } => {
                self.commit_open()?;
                self.drop_database(name, *if_exists).map(affected)
            }
            Statement::RenameDatabase { from, to } => {
                self.commit_open()?;
                self.rename_database(from, to)?;
                Ok(affected(0))
            }
            Statement::ShowDatabases { like } => {
                let pattern = like.as_deref().map(str::to_lowercase);
                let rows = self
                    .instance
                    .names()
                    .into_iter()
                    .filter(|n| self.sees_db(n))
                    .filter(|n| {
                        pattern
                            .as_deref()
                            .is_none_or(|p| crate::eval::like(&n.to_lowercase(), p))
                    })
                    .map(|n| vec![Value::Text(n)])
                    .collect();
                let result = QueryResult::Rows {
                    columns: vec!["Database".to_string()],
                    rows,
                };
                Ok(rows_result(result, &[DataType::Text]))
            }
            Statement::ShowCreateDatabase {
                name,
                if_not_exists,
            } => {
                let stored = self
                    .instance
                    .names()
                    .into_iter()
                    .find(|n| n.eq_ignore_ascii_case(name))
                    .ok_or_else(|| Error::sql(1049, format!("Unknown database '{name}'")))?;
                Ok(rows_result(
                    create_database_result(&stored, *if_not_exists),
                    &[DataType::Text, DataType::Text],
                ))
            }
            Statement::ShowDatabaseStatus { like } => {
                let mut list = self.instance.status(like.as_deref())?;
                list.retain(|d| self.sees_db(&d.name));
                Ok(status_result(list))
            }
            Statement::ShowTables { from } => self.show_tables(from.as_deref()),
            _ => self.run_account_statement(stmt),
        }
    }

    /// ERROR 1044 unless the connection holds some privilege reaching
    /// database `name` (never for the built-in account).
    fn check_any_on_db(&self, name: &str) -> Result<()> {
        let (Some(me), Some(g)) = (self.account.as_ref(), self.instance.grants()) else {
            return Ok(());
        };
        let needs = [privcheck::Need::AnyOnDb(name.to_ascii_lowercase())];
        privcheck::check(&g, me, &me.user, &self.client_host, &needs)
    }

    /// Whether the connection may list database `name`.
    fn sees_db(&self, name: &str) -> bool {
        match (self.account.as_ref(), self.instance.grants()) {
            (Some(me), Some(g)) => g.any_on_db(me, &name.to_ascii_lowercase()),
            _ => true,
        }
    }

    /// `SHOW TABLES [FROM db]`: the current database's tables, or those of
    /// `from` without switching to it; a logged-in connection needs a
    /// privilege on the database and sees the tables it has one on.
    fn show_tables(&mut self, from: Option<&str>) -> Result<StatementResult> {
        let target = match from {
            Some(db) => db.to_string(),
            None => self.database().ok_or_else(no_database)?.to_string(),
        };
        self.check_any_on_db(&target)?;
        let (stored, mut names) = if self.is_current(&target) {
            let name = self.database().unwrap_or_default().to_string();
            (name, self.session.table_names()?)
        } else {
            self.instance.table_names(&target)?
        };
        if let (Some(me), Some(g)) = (self.account.as_ref(), self.instance.grants()) {
            let db = stored.to_ascii_lowercase();
            names.retain(|t| g.any_on_table(me, &db, &t.to_ascii_lowercase()));
        }
        let rows = names.into_iter().map(|n| vec![Value::Text(n)]).collect();
        let result = QueryResult::Rows {
            columns: vec![format!("Tables_in_{stored}")],
            rows,
        };
        Ok(rows_result(result, &[DataType::Text]))
    }

    /// The `USER()` / `CURRENT_USER()` values of the logged-in account.
    fn user_values(&self) -> Option<(String, String)> {
        self.account.as_ref().map(|a| {
            (
                format!("{}@{}", a.user, self.client_host),
                format!("{}@{}", a.user, a.host),
            )
        })
    }

    /// Records the account this connection runs as and where the client
    /// connects from. A connection never logged in runs as the built-in
    /// all-powerful account.
    pub fn login(&mut self, account: AccountKey, client_host: &str) {
        self.account = Some(account);
        self.client_host = client_host.to_string();
        self.session.set_user_values(self.user_values());
    }

    /// The account logged in as; `None` is the built-in account.
    pub fn account(&self) -> Option<&AccountKey> {
        self.account.as_ref()
    }

    /// Where the client connects from.
    pub fn client_host(&self) -> &str {
        &self.client_host
    }

    /// An account or privilege statement (see `accounts::run`).
    fn run_account_statement(&mut self, stmt: &Statement) -> Result<StatementResult> {
        let instance = Arc::clone(&self.instance);
        let Some(grants) = instance.grants() else {
            return Err(accounts::needs_server(stmt));
        };
        let current = self.database().map(str::to_string);
        let actor = accounts::Actor {
            instance: &instance,
            grants: &grants,
            me: self.account.as_ref(),
            client_host: &self.client_host,
            current_db: current.as_deref(),
        };
        let session = &mut self.session;
        let outcome = accounts::run(stmt, &actor, &mut || {
            if session.in_transaction() {
                session.execute("COMMIT")?;
            }
            Ok(())
        })?;
        Ok(match outcome {
            accounts::Outcome::Done => affected(0),
            accounts::Outcome::Grants { header, lines } => rows_result(
                QueryResult::Rows {
                    columns: vec![header],
                    rows: lines.into_iter().map(|l| vec![Value::Text(l)]).collect(),
                },
                &[DataType::Text],
            ),
        })
    }

    /// ERROR 3552 for a statement that would drop or index a grant table
    /// while `mysql` is the current database and accounts are enabled.
    fn guard(&self, stmt: &Statement) -> Result<()> {
        if !self.is_current("mysql") || self.instance.grants().is_none() {
            return Ok(());
        }
        let hit = match stmt {
            Statement::DropTable { names, .. } => names.iter().any(|n| is_grant_table(&n.name)),
            Statement::CreateIndex(c) => is_grant_table(&c.table.name),
            Statement::DropIndex { table, .. } => is_grant_table(&table.name),
            Statement::AlterTable { table, items } => {
                is_grant_table(&table.name)
                    || items.iter().any(
                        |i| matches!(i, AlterItem::RenameTable(to) if is_grant_table(&to.name)),
                    )
            }
            Statement::RenameTable(pairs) => pairs
                .iter()
                .any(|(a, b)| is_grant_table(&a.name) || is_grant_table(&b.name)),
            _ => false,
        };
        if hit {
            return Err(system_schema_error());
        }
        Ok(())
    }

    /// Commits the session's open transaction, as DDL does, before a
    /// database statement that changes the instance.
    fn commit_open(&mut self) -> Result<()> {
        if self.session.in_transaction() {
            self.session.execute("COMMIT")?;
        }
        Ok(())
    }

    /// Takes the connection out of its current database for a drop or
    /// rename of it: the session goes (the instance refuses while it
    /// lives), replaced by a scratch one; the settings to carry and the
    /// lease are returned.
    fn leave(&mut self) -> (SessionSettings, Option<Lease>) {
        let settings = self.session.settings();
        let mut scratch = self.instance.scratch_session();
        scratch.apply_settings(&settings);
        scratch.set_connection_id(self.id);
        scratch.set_user_values(self.user_values());
        scratch.attach_instance(Arc::clone(&self.instance));
        drop(std::mem::replace(&mut self.session, scratch));
        (settings, self.lease.take())
    }

    /// `DROP DATABASE`; dropping the current one leaves no database.
    fn drop_database(&mut self, name: &str, if_exists: bool) -> Result<u64> {
        if !self.is_current(name) {
            return self
                .instance
                .drop_database(name, if_exists, None)
                .map_err(|(e, _)| e);
        }
        let (settings, own) = self.leave();
        let current = own.as_ref().map(|l| l.name().to_string());
        match self.instance.drop_database(name, if_exists, own) {
            Ok(n) => Ok(n),
            Err((e, back)) => {
                self.reenter(back, current.as_deref(), &settings);
                Err(e)
            }
        }
    }

    /// `RENAME DATABASE`; renaming the current one follows it.
    fn rename_database(&mut self, from: &str, to: &str) -> Result<()> {
        if !self.is_current(from) {
            return self
                .instance
                .rename(from, to, None)
                .map(drop)
                .map_err(|(e, _)| e);
        }
        let (settings, own) = self.leave();
        let current = own.as_ref().map(|l| l.name().to_string());
        match self.instance.rename(from, to, own) {
            Ok(lease) => {
                self.reenter(lease, Some(to), &settings);
                Ok(())
            }
            Err((e, back)) => {
                self.reenter(back, current.as_deref(), &settings);
                Err(e)
            }
        }
    }

    /// After `leave`: back into `lease`, or, if the instance kept it, into
    /// `name` again if it is still open; else the connection stays with
    /// no database.
    fn reenter(&mut self, lease: Option<Lease>, name: Option<&str>, settings: &SessionSettings) {
        let lease = lease.or_else(|| name.and_then(|n| self.instance.lease(n).ok()));
        if lease.is_some() {
            self.enter(lease, settings);
        }
    }
}

#[cfg(test)]
mod tests {
    use std::path::{Path, PathBuf};
    use std::sync::Arc;
    use std::sync::atomic::{AtomicU64, Ordering};

    use rustql_sql::DataType;
    use rustql_storage::StorageOptions;

    use super::Connection;
    use crate::database::QueryResult;
    use crate::instance::Instance;
    use crate::session::StatementResult;
    use crate::value::Value;

    static COUNTER: AtomicU64 = AtomicU64::new(0);

    /// A fresh, empty temp folder, removed on drop.
    struct TempDir(PathBuf);

    impl TempDir {
        fn new() -> TempDir {
            let n = COUNTER.fetch_add(1, Ordering::SeqCst);
            let p = std::env::temp_dir()
                .join(format!("rustql-connection-test-{}-{n}", std::process::id()));
            let _ = std::fs::remove_dir_all(&p);
            TempDir(p)
        }

        fn path(&self) -> &Path {
            &self.0
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn open(dir: &TempDir, starting: Option<&str>) -> Arc<Instance> {
        Instance::open(dir.path(), starting, StorageOptions::default()).unwrap()
    }

    fn ok(c: &mut Connection, sql: &str) -> Vec<StatementResult> {
        let out = c.execute_batch(sql);
        if let Some(e) = out.error {
            panic!("{sql}: {e}");
        }
        out.results
    }

    fn err(c: &mut Connection, sql: &str) -> String {
        match c.execute_batch(sql).error {
            Some(e) => e.to_string(),
            None => panic!("{sql}: expected an error"),
        }
    }

    fn scalar(c: &mut Connection, sql: &str) -> Value {
        match ok(c, sql).pop().unwrap().result {
            QueryResult::Rows { mut rows, .. } => rows.pop().unwrap().pop().unwrap(),
            other => panic!("{sql}: {other:?}"),
        }
    }

    fn text(s: &str) -> Value {
        Value::Text(s.to_string())
    }

    #[test]
    fn connection_is_send() {
        fn send<T: Send>() {}
        send::<Connection>();
    }

    #[test]
    fn starts_in_the_starting_database() {
        let dir = TempDir::new();
        let inst = open(&dir, Some("a"));
        let mut c = Connection::new(Arc::clone(&inst));
        assert_eq!(c.database(), Some("a"));
        assert_eq!(scalar(&mut c, "SELECT DATABASE()"), text("a"));
        let inst = open(&TempDir::new(), None);
        let mut c = Connection::new(inst);
        assert_eq!(c.database(), None);
        assert_eq!(scalar(&mut c, "SELECT DATABASE()"), Value::Null);
    }

    #[test]
    fn connection_id_is_stable_across_use() {
        let dir = TempDir::new();
        let mut c = Connection::new(open(&dir, Some("a")));
        ok(&mut c, "CREATE DATABASE other");
        let before = scalar(&mut c, "SELECT CONNECTION_ID()");
        ok(&mut c, "USE other");
        assert_eq!(scalar(&mut c, "SELECT CONNECTION_ID()"), before);
        assert_eq!(before, Value::Int(i64::try_from(c.id()).unwrap()));
    }

    #[test]
    fn settings_survive_use() {
        let dir = TempDir::new();
        let mut c = Connection::new(open(&dir, Some("a")));
        ok(&mut c, "CREATE DATABASE other");
        ok(
            &mut c,
            "SET autocommit = 0; SET wait_timeout = 77; \
             SET SESSION TRANSACTION ISOLATION LEVEL READ COMMITTED",
        );
        ok(&mut c, "USE other");
        assert_eq!(c.database(), Some("other"));
        assert!(!c.autocommit());
        assert_eq!(c.wait_timeout(), 77);
        assert_eq!(scalar(&mut c, "SELECT @@autocommit"), Value::Int(0));
        assert_eq!(scalar(&mut c, "SELECT @@wait_timeout"), Value::Int(77));
        assert_eq!(
            scalar(&mut c, "SELECT @@transaction_isolation"),
            text("READ-COMMITTED")
        );
    }

    #[test]
    fn settings_set_with_no_database_survive_use() {
        let dir = TempDir::new();
        let mut c = Connection::new(open(&dir, None));
        ok(&mut c, "SET wait_timeout = 55; CREATE DATABASE x");
        ok(&mut c, "USE x");
        assert_eq!(scalar(&mut c, "SELECT @@wait_timeout"), Value::Int(55));
        assert_eq!(scalar(&mut c, "SELECT DATABASE()"), text("x"));
    }

    #[test]
    fn last_insert_id_survives_use() {
        let dir = TempDir::new();
        let mut c = Connection::new(open(&dir, Some("a")));
        ok(
            &mut c,
            "CREATE DATABASE b; \
             CREATE TABLE t (id INT AUTO_INCREMENT PRIMARY KEY, v INT); \
             INSERT INTO t (v) VALUES (1); INSERT INTO t (v) VALUES (2)",
        );
        assert_eq!(scalar(&mut c, "SELECT LAST_INSERT_ID()"), Value::Int(2));
        ok(&mut c, "USE b");
        assert_eq!(scalar(&mut c, "SELECT LAST_INSERT_ID()"), Value::Int(2));
    }

    #[test]
    fn refused_drop_keeps_settings() {
        let dir = TempDir::new();
        let inst = open(&dir, Some("a"));
        let _other = Connection::new(Arc::clone(&inst));
        let mut c = Connection::new(inst);
        ok(&mut c, "SET autocommit = 0; COMMIT");
        assert_eq!(
            err(&mut c, "DROP DATABASE a"),
            "ERROR 1105: Database 'a' is in use by another connection"
        );
        assert_eq!(scalar(&mut c, "SELECT @@autocommit"), Value::Int(0));
        assert_eq!(scalar(&mut c, "SELECT DATABASE()"), text("a"));
        assert_eq!(c.database(), Some("a"));
    }

    #[test]
    fn rename_current_database_follows() {
        let dir = TempDir::new();
        let mut c = Connection::new(open(&dir, Some("a")));
        ok(&mut c, "CREATE TABLE t (x INT); INSERT INTO t VALUES (7)");
        ok(&mut c, "RENAME DATABASE a TO b");
        assert_eq!(c.database(), Some("b"));
        assert_eq!(scalar(&mut c, "SELECT DATABASE()"), text("b"));
        assert_eq!(scalar(&mut c, "SELECT x FROM t"), Value::Int(7));
    }

    #[test]
    fn status_row_shape() {
        let dir = TempDir::new();
        let mut c = Connection::new(open(&dir, Some("a")));
        ok(&mut c, "CREATE TABLE t1 (x INT); CREATE TABLE t2 (y INT)");
        let r = ok(&mut c, "SHOW DATABASE STATUS LIKE 'A'").pop().unwrap();
        let QueryResult::Rows { columns, rows } = &r.result else {
            panic!("{r:?}");
        };
        assert_eq!(
            columns,
            &[
                "Database",
                "Tables",
                "Data_length",
                "Log_length",
                "Total_length",
                "Create_time",
                "Format"
            ]
        );
        let types: Vec<_> = r.types.iter().map(|t| t.ty.clone()).collect();
        assert_eq!(
            types,
            vec![
                Some(DataType::Text),
                Some(DataType::BigInt),
                Some(DataType::BigInt),
                Some(DataType::BigInt),
                Some(DataType::BigInt),
                Some(DataType::DateTime),
                Some(DataType::Int),
            ]
        );
        assert_eq!(rows.len(), 1);
        let row = &rows[0];
        assert_eq!(row[0], text("a"));
        assert_eq!(row[1], Value::Int(2));
        let (Value::Int(data), Value::Int(log), Value::Int(total)) = (&row[2], &row[3], &row[4])
        else {
            panic!("{row:?}");
        };
        assert!(*data > 0);
        assert_eq!(data + log, *total);
        assert!(
            matches!(row[5], Value::DateTime(_) | Value::Null),
            "{row:?}"
        );
        assert_eq!(row[6], Value::Int(5));
    }

    #[test]
    fn reset_keeps_database_and_id() {
        let dir = TempDir::new();
        let mut c = Connection::new(open(&dir, Some("s")));
        ok(&mut c, "CREATE DATABASE a; USE a; SET autocommit = 0");
        let id = c.id();
        c.reset();
        assert_eq!(c.database(), Some("a"));
        assert_eq!(scalar(&mut c, "SELECT DATABASE()"), text("a"));
        assert_eq!(scalar(&mut c, "SELECT @@autocommit"), Value::Int(1));
        assert_eq!(c.id(), id);
        assert_eq!(
            scalar(&mut c, "SELECT CONNECTION_ID()"),
            Value::Int(i64::try_from(id).unwrap())
        );
    }

    #[test]
    fn broken_database_reports_its_name() {
        let dir = TempDir::new();
        let mut c = Connection::new(open(&dir, Some("a")));
        ok(&mut c, "CREATE DATABASE b");
        c.lease.as_ref().unwrap().database().shared.set_broken();
        assert_eq!(c.is_database_broken(), Some("a".to_string()));
        ok(&mut c, "USE b");
        assert_eq!(c.is_database_broken(), None);
        ok(&mut c, "CREATE TABLE t (x INT); INSERT INTO t VALUES (3)");
        assert_eq!(scalar(&mut c, "SELECT x FROM t"), Value::Int(3));
    }

    #[test]
    fn broken_database_can_be_dropped() {
        let dir = TempDir::new();
        let mut c = Connection::new(open(&dir, Some("a")));
        ok(&mut c, "CREATE TABLE t (x INT); CREATE DATABASE b");
        c.lease.as_ref().unwrap().database().shared.set_broken();
        ok(&mut c, "USE b");
        ok(&mut c, "DROP DATABASE a");
        assert!(!dir.path().join("a.db").exists());
        assert!(!dir.path().join("a.db.wal").exists());
        assert_eq!(scalar(&mut c, "SHOW DATABASES"), text("b"));
    }

    /// A broken database's log may hold committed changes not yet in its
    /// data file: renaming it is refused, its files untouched.
    #[test]
    fn broken_database_rename_is_refused() {
        let dir = TempDir::new();
        let inst = open(&dir, Some("a"));
        let mut c = Connection::new(Arc::clone(&inst));
        ok(
            &mut c,
            "CREATE TABLE t (x INT); INSERT INTO t VALUES (1); CREATE DATABASE b",
        );
        c.lease.as_ref().unwrap().database().shared.set_broken();
        let data = std::fs::read(dir.path().join("a.db")).unwrap();
        let log = std::fs::read(dir.path().join("a.db.wal")).unwrap();
        let broken = "ERROR 1105: Unknown error: database must be reopened after a failed commit or rollback";
        // Renaming the current database (own lease) ...
        assert_eq!(err(&mut c, "RENAME DATABASE a TO z"), broken);
        assert_eq!(c.database(), Some("a"));
        // ... and from another database.
        ok(&mut c, "USE b");
        assert_eq!(err(&mut c, "RENAME DATABASE a TO z"), broken);
        assert_eq!(err(&mut c, "RENAME DATABASE a TO A"), broken);
        assert_eq!(std::fs::read(dir.path().join("a.db")).unwrap(), data);
        assert_eq!(std::fs::read(dir.path().join("a.db.wal")).unwrap(), log);
        assert!(!dir.path().join("z.db").exists());
        assert!(!dir.path().join("z.db.wal").exists());
        assert_eq!(inst.names(), vec!["a", "b"]);
    }

    /// A connection holding the last `Arc<Instance>` closes its database
    /// cleanly when dropped: everything checkpointed, the log emptied.
    #[test]
    fn last_instance_handle_in_a_connection_closes_cleanly() {
        let dir = TempDir::new();
        let mut c = Connection::new(open(&dir, Some("a")));
        ok(&mut c, "CREATE TABLE t (x INT); INSERT INTO t VALUES (1)");
        let log = dir.path().join("a.db.wal");
        assert!(std::fs::metadata(&log).unwrap().len() > 32);
        drop(c);
        // A checkpoint leaves only the log's 32-byte header.
        assert!(std::fs::metadata(&log).map_or(0, |m| m.len()) <= 32);
    }

    /// With no database selected, an open transaction on the scratch
    /// session (autocommit off) does not block `USE`: it is rolled back.
    #[test]
    fn no_database_use_with_open_transaction() {
        let dir = TempDir::new();
        let mut c = Connection::new(open(&dir, None));
        ok(&mut c, "CREATE DATABASE x; SET autocommit = 0; SELECT 1");
        assert!(c.in_transaction());
        ok(&mut c, "USE x");
        assert_eq!(c.database(), Some("x"));
        assert!(!c.in_transaction());
        assert_eq!(scalar(&mut c, "SELECT @@autocommit"), Value::Int(0));
        c.select_db("x").unwrap();
        // With a database, the rule stands.
        ok(
            &mut c,
            "CREATE DATABASE y; CREATE TABLE t (a INT); INSERT INTO t VALUES (1)",
        );
        assert!(c.in_transaction());
        assert_eq!(
            err(&mut c, "USE y"),
            "ERROR 1105: Cannot change the database while a transaction is open; COMMIT or ROLLBACK first"
        );
    }

    #[test]
    fn no_database_runs_what_needs_none() {
        let dir = TempDir::new();
        let mut c = Connection::new(open(&dir, None));
        ok(
            &mut c,
            "BEGIN; COMMIT; ROLLBACK; SET NAMES utf8mb4; SET autocommit = 1; SELECT 1",
        );
        for sql in [
            "SELECT * FROM t",
            "INSERT INTO t VALUES (1)",
            "UPDATE t SET a = 1",
            "DELETE FROM t",
            "CREATE TABLE t (a INT)",
            "DROP TABLE t",
            "CREATE INDEX i ON t (a)",
            "SHOW TABLES",
            "SHOW INDEX FROM t",
            "DESCRIBE t",
            "EXPLAIN SELECT 1",
            "ANALYZE TABLE t",
        ] {
            assert_eq!(
                err(&mut c, sql),
                "ERROR 1046: No database selected",
                "{sql}"
            );
        }
    }

    #[test]
    fn batch_keeps_effects_before_an_error() {
        let dir = TempDir::new();
        let mut c = Connection::new(open(&dir, Some("a")));
        let out = c.execute_batch("CREATE TABLE t (x INT); CREATE DATABASE p; SELEC 1");
        assert_eq!(out.results.len(), 2);
        assert_eq!(out.error.unwrap().code(), 1064);
        assert_eq!(scalar(&mut c, "SHOW DATABASES LIKE 'p'"), text("p"));
        assert_eq!(scalar(&mut c, "SHOW TABLES"), text("t"));
        assert_eq!(err(&mut c, " ; "), "ERROR 1065: Query was empty");
    }

    #[test]
    fn create_drop_rename_commit_first() {
        let dir = TempDir::new();
        let inst = open(&dir, Some("a"));
        let mut c = Connection::new(Arc::clone(&inst));
        ok(
            &mut c,
            "CREATE TABLE t (x INT); BEGIN; INSERT INTO t VALUES (1)",
        );
        assert!(c.in_transaction());
        ok(&mut c, "CREATE DATABASE b");
        assert!(!c.in_transaction());
        // Committed: another connection sees the row.
        let mut other = Connection::new(inst);
        assert_eq!(scalar(&mut other, "SELECT COUNT(*) FROM t"), Value::Int(1));
    }
}
