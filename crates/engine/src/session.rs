//! Sessions: the per-connection state, and the `Exec` context that runs a
//! session's statements against the shared `Database` state.

use std::ops::Deref;
use std::sync::Arc;

use rustql_sql::{IsolationLevel, IsolationScope, Statement, parse};
use rustql_storage::{ReadMode, ReadView, Txn};

use crate::database::{QueryResult, Shared, broken_error};
use crate::error::{Error, Result};
use crate::index::CatalogKeys;

/// Stack size of the worker thread that runs statements (see `Exec::execute`).
const STATEMENT_STACK: usize = 64 * 1024 * 1024;

/// How many committed undo logs the purge step after a commit handles at
/// most.
const PURGE_BATCH: usize = 8;

/// What a session owns: its settings, its open transaction and the locks
/// that transaction holds.
pub(crate) struct SessionState {
    /// The session id, the owner of its locks.
    pub(crate) id: u64,
    /// `SET autocommit`: when off, the first statement opens a
    /// transaction that stays open until `COMMIT` or `ROLLBACK`.
    pub(crate) autocommit: bool,
    /// The open transaction, if any (see `Exec::run_in_txn`).
    pub(crate) txn: Option<Txn>,
    /// Whether the session holds the schema lock shared (until its
    /// transaction ends).
    pub(crate) holds_schema: bool,
    /// Whether the session holds the write lock (until its transaction
    /// ends).
    pub(crate) holds_write: bool,
    /// Whether the session holds the schema lock exclusive (during a DDL
    /// statement).
    pub(crate) holds_schema_exclusive: bool,
    /// The session isolation level.
    pub(crate) isolation: IsolationLevel,
    /// The isolation level of the next transaction only (`SET
    /// TRANSACTION`), if set.
    pub(crate) next_isolation: Option<IsolationLevel>,
    /// The isolation level of the open transaction.
    pub(crate) txn_isolation: IsolationLevel,
    /// The read view of the open transaction's consistent reads: made at
    /// its first one, kept until the transaction ends under REPEATABLE
    /// READ, until the statement ends under READ COMMITTED. Dropping it
    /// lets purge advance.
    pub(crate) view: Option<Arc<ReadView>>,
    /// Set by a successful commit: the statement loop runs a purge step
    /// once the session's locks are released.
    pub(crate) purge_due: bool,
}

impl SessionState {
    pub(crate) fn new(id: u64) -> SessionState {
        SessionState {
            id,
            autocommit: true,
            txn: None,
            holds_schema: false,
            holds_write: false,
            holds_schema_exclusive: false,
            isolation: IsolationLevel::RepeatableRead,
            next_isolation: None,
            txn_isolation: IsolationLevel::RepeatableRead,
            view: None,
            purge_due: false,
        }
    }
}

/// A connection to a `Database`, from `Database::session`. It has its own
/// autocommit setting and transaction; several sessions may run
/// statements at once, from different threads. Dropping a session rolls
/// back its open transaction and releases its locks.
pub struct Session<'db> {
    shared: &'db Shared,
    state: SessionState,
}

impl<'db> Session<'db> {
    pub(crate) fn new(shared: &'db Shared) -> Session<'db> {
        Session {
            shared,
            state: SessionState::new(shared.next_session_id()),
        }
    }

    /// Runs `sql` as `Database::execute` does, in this session.
    pub fn execute(&mut self, sql: &str) -> Result<Vec<QueryResult>> {
        Exec::new(self.shared, &mut self.state).execute(sql)
    }

    /// Whether this session has a transaction open.
    pub fn in_transaction(&self) -> bool {
        self.state.txn.is_some()
    }
}

impl Drop for Session<'_> {
    /// Rolls back the open transaction (best effort; abandoned instead if
    /// the database is broken) and releases the session's locks. Never
    /// panics, so it is safe while unwinding.
    fn drop(&mut self) {
        Exec::new(self.shared, &mut self.state).finish();
    }
}

/// How the statement loop wraps a statement in a transaction.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Kind {
    /// `BEGIN`, `COMMIT`, `ROLLBACK`, `SET autocommit`.
    Control,
    /// CREATE / DROP of a table or an index: commits any open transaction,
    /// then runs in its own, holding the schema lock exclusive and the
    /// write lock.
    Ddl,
    /// SELECT, SHOW, DESCRIBE, EXPLAIN: never start a transaction that
    /// outlives them.
    Read,
    /// INSERT, UPDATE, DELETE.
    Write,
}

/// ERROR 1235 for a statement that parses but is not executed yet.
fn unsupported(feature: &str) -> Error {
    Error::sql(
        1235,
        format!("This version of RustQL doesn't yet support '{feature}'"),
    )
}

fn kind(stmt: &Statement) -> Kind {
    match stmt {
        Statement::Begin
        | Statement::Commit
        | Statement::Rollback
        | Statement::SetAutocommit(_)
        | Statement::SetIsolation { .. }
        | Statement::SetVariables(_)
        | Statement::SetNames { .. }
        | Statement::Use(_) => Kind::Control,
        Statement::CreateTable(_)
        | Statement::DropTable { .. }
        | Statement::CreateIndex(_)
        | Statement::DropIndex { .. } => Kind::Ddl,
        Statement::Select(_)
        | Statement::Explain(_)
        | Statement::ShowTables
        | Statement::ShowDatabases
        | Statement::Describe(_)
        | Statement::ShowIndex(_) => Kind::Read,
        Statement::Insert(_) | Statement::Update(_) | Statement::Delete(_) => Kind::Write,
    }
}

/// One session's view of the database while it runs statements: the
/// shared state (reachable through `Deref`) and the session's own state.
/// The statement loop and every statement method live here.
pub(crate) struct Exec<'a> {
    pub(crate) shared: &'a Shared,
    pub(crate) st: &'a mut SessionState,
}

impl Deref for Exec<'_> {
    type Target = Shared;

    fn deref(&self) -> &Shared {
        self.shared
    }
}

impl<'a> Exec<'a> {
    pub(crate) fn new(shared: &'a Shared, st: &'a mut SessionState) -> Exec<'a> {
        Exec { shared, st }
    }

    /// Parses all statements first (a syntax error runs nothing), then runs
    /// them in order, stopping at the first error. Each statement runs in a
    /// transaction (see `run_in_txn`), so a failed statement changes nothing.
    ///
    /// Parsing, binding and evaluation recurse over the expression tree, so a
    /// long operator chain needs a deep stack. The work runs on a scoped worker
    /// thread with a 64 MB stack so the caller's stack size (Rust test threads
    /// default to 2 MiB) does not matter. A panic in the worker is resumed on the
    /// caller's thread, as if the work had run there, after `finish` has
    /// rolled back the open transaction and released the session's locks:
    /// a caller that catches the panic and keeps the session leaks neither.
    pub(crate) fn execute(mut self, sql: &str) -> Result<Vec<QueryResult>> {
        let joined = std::thread::scope(|s| {
            let worker = std::thread::Builder::new()
                .stack_size(STATEMENT_STACK)
                .spawn_scoped(s, || self.execute_here(sql));
            match worker {
                Ok(worker) => worker.join(),
                Err(e) => Ok(Err(Error::sql(
                    1105,
                    format!("Unknown error: cannot start worker: {e}"),
                ))),
            }
        });
        match joined {
            Ok(r) => r,
            Err(panic) => {
                self.finish();
                std::panic::resume_unwind(panic)
            }
        }
    }

    fn execute_here(&mut self, sql: &str) -> Result<Vec<QueryResult>> {
        if self.is_broken() {
            return Err(broken_error());
        }
        let statements = parse(sql)?;
        let mut results = Vec::with_capacity(statements.len());
        for stmt in &statements {
            match self.run_in_txn(stmt) {
                Ok(r) => results.push(r),
                Err(e) => {
                    if matches!(e, Error::Storage(rustql_storage::Error::WalPoisoned)) {
                        self.set_broken();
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
            self.set_broken();
        }
        Ok(r?)
    }

    /// Runs one statement under the transaction rules:
    /// - `BEGIN` commits an open transaction, then starts one. `COMMIT` and
    ///   `ROLLBACK` end the open transaction, or do nothing without one.
    ///   `SET autocommit = 1` commits an open transaction.
    /// - DDL commits an open transaction, then takes the schema lock
    ///   exclusive and the write lock, purges the whole history (no other
    ///   transaction or read view can be open then), and runs in its own
    ///   transaction: committed on success, rolled back on error. Both
    ///   locks are released at its end.
    /// - Any other statement first takes the schema lock shared, and a
    ///   write the write lock, unless its transaction holds them already;
    ///   the locks are kept until the transaction ends. A lock wait that
    ///   times out (ERROR 1205) fails the statement before it changes
    ///   anything; an open transaction stays open.
    /// - Inside a transaction, a statement takes a savepoint first and
    ///   rolls back to it on error, keeping the transaction open.
    /// - With no transaction, under autocommit, a statement runs in a
    ///   transaction of its own (committed on success, rolled back on
    ///   error; a read's is read-only, so its commit does no I/O). Without
    ///   autocommit, any statement (a read too, as in MySQL) opens a
    ///   transaction that stays open, and an error rolls back only the
    ///   statement.
    /// - After a successful commit, once the session's locks are released,
    ///   a bounded purge step runs if the write lock is free
    ///   (`purge_step`).
    ///
    /// The open transaction is `self.st.txn`; every write passes it to the
    /// storage layer. If the commit fails, or the rollback after an error
    /// fails, the database becomes broken (see `Database`): the statement's
    /// own error is returned (the commit's, for a failed commit), and every
    /// later statement of every session fails with ERROR 1105 until the
    /// database is reopened.
    fn run_in_txn(&mut self, stmt: &Statement) -> Result<QueryResult> {
        let r = self.run_statement(stmt);
        if std::mem::take(&mut self.st.purge_due) {
            self.purge_step();
        }
        r
    }

    /// `run_in_txn` without the purge step after a commit.
    fn run_statement(&mut self, stmt: &Statement) -> Result<QueryResult> {
        match kind(stmt) {
            Kind::Control => {
                match stmt {
                    Statement::Begin => {
                        self.commit_open()?;
                        self.begin_txn();
                    }
                    Statement::Commit => self.commit_open()?,
                    Statement::Rollback => self.rollback_open()?,
                    Statement::SetAutocommit(on) => {
                        if *on {
                            self.commit_open()?;
                        }
                        self.st.autocommit = *on;
                    }
                    Statement::SetIsolation { scope, level } => {
                        self.set_isolation(*scope, *level)?;
                    }
                    // Placeholder until the system-variable work: every
                    // variable is unknown (1193), as before this syntax existed.
                    Statement::SetVariables(list) => {
                        let name = list.first().map_or("", |a| a.name.as_str());
                        return Err(Error::sql(
                            1193,
                            format!("Unknown system variable '{name}'"),
                        ));
                    }
                    Statement::SetNames { .. } => return Err(unsupported("SET NAMES")),
                    Statement::Use(_) => return Err(unsupported("USE")),
                    _ => {}
                }
                Ok(QueryResult::Affected { rows: 0 })
            }
            Kind::Ddl => {
                self.commit_open()?;
                let r = self
                    .lock_for_ddl()
                    .and_then(|()| self.shared.purge_all())
                    .and_then(|()| self.in_own_txn(stmt));
                self.release_locks();
                r
            }
            k @ (Kind::Read | Kind::Write) => {
                let write = k == Kind::Write;
                self.lock_for(write)?;
                if self.st.txn.is_none() && self.st.autocommit {
                    let r = self.in_own_txn(stmt);
                    self.release_locks();
                    return r;
                }
                if self.st.txn.is_none() {
                    self.begin_txn();
                }
                let sp = self.txn()?.savepoint();
                let r = self.run(stmt);
                if r.is_err()
                    && let Some(txn) = &self.st.txn
                {
                    let undone = txn.rollback_to(sp);
                    let _ = self.ended(undone);
                }
                r
            }
        }
    }

    /// `SET [SESSION] TRANSACTION ISOLATION LEVEL`: READ UNCOMMITTED and
    /// SERIALIZABLE are refused (1235); the one-shot form is refused inside
    /// a transaction (1568); the session form leaves an open transaction's
    /// level alone.
    fn set_isolation(&mut self, scope: IsolationScope, level: IsolationLevel) -> Result<()> {
        let name = match level {
            IsolationLevel::ReadUncommitted => Some("READ UNCOMMITTED"),
            IsolationLevel::Serializable => Some("SERIALIZABLE"),
            _ => None,
        };
        if let Some(name) = name {
            return Err(Error::sql(
                1235,
                format!("This version of RustQL doesn't yet support '{name}'"),
            ));
        }
        match scope {
            IsolationScope::Session => self.st.isolation = level,
            IsolationScope::Next => {
                if self.st.txn.is_some() {
                    return Err(Error::sql(
                        1568,
                        "Transaction characteristics can't be changed while a transaction is in progress",
                    ));
                }
                self.st.next_isolation = Some(level);
            }
        }
        Ok(())
    }

    /// Takes the schema lock shared and, for a write, the write lock,
    /// unless the session holds them. On a timeout with no transaction
    /// open, releases what it took, so a failed statement leaves nothing
    /// held.
    fn lock_for(&mut self, write: bool) -> Result<()> {
        let (id, timeout) = (self.st.id, self.lock_wait_timeout());
        let mut r = Ok(());
        if !self.st.holds_schema {
            r = self.schema.lock_shared(id, timeout);
            self.st.holds_schema = r.is_ok();
        }
        if r.is_ok() && write && !self.st.holds_write {
            r = self.write.lock(id, timeout);
            self.st.holds_write = r.is_ok();
        }
        if r.is_err() && self.st.txn.is_none() {
            self.release_locks();
        }
        r
    }

    /// Takes the schema lock exclusive, then the write lock, for a DDL
    /// statement (no transaction is open). On a timeout, the caller's
    /// `release_locks` releases what was taken.
    fn lock_for_ddl(&mut self) -> Result<()> {
        debug_assert!(self.st.txn.is_none() && !self.st.holds_schema);
        let (id, timeout) = (self.st.id, self.lock_wait_timeout());
        self.schema.lock_exclusive(id, timeout)?;
        self.st.holds_schema_exclusive = true;
        self.write.lock(id, timeout)?;
        self.st.holds_write = true;
        Ok(())
    }

    /// Releases the locks the session holds.
    fn release_locks(&mut self) {
        if self.st.holds_write {
            self.shared.write.unlock(self.st.id);
            self.st.holds_write = false;
        }
        if self.st.holds_schema {
            self.shared.schema.unlock_shared(self.st.id);
            self.st.holds_schema = false;
        }
        if self.st.holds_schema_exclusive {
            self.shared.schema.unlock_exclusive(self.st.id);
            self.st.holds_schema_exclusive = false;
        }
    }

    /// Commits the open transaction, if any, and releases its locks.
    fn commit_open(&mut self) -> Result<()> {
        self.end_open(true)
    }

    /// Rolls back the open transaction, if any, and releases its locks.
    pub(crate) fn rollback_open(&mut self) -> Result<()> {
        self.end_open(false)
    }

    fn end_open(&mut self, commit: bool) -> Result<()> {
        let r = match self.take_txn() {
            Some(txn) if commit => txn.commit(),
            Some(txn) => txn.rollback(),
            None => Ok(()),
        };
        self.st.purge_due |= commit && r.is_ok();
        self.release_locks();
        self.ended(r)
    }

    /// Opens a transaction at the next transaction's isolation level (the
    /// one-shot level if set, else the session's).
    fn begin_txn(&mut self) {
        debug_assert!(self.st.txn.is_none(), "a transaction is already open");
        self.st.txn_isolation = self.st.next_isolation.take().unwrap_or(self.st.isolation);
        self.st.view = None;
        self.st.txn = Some(self.shared.pool.begin());
    }

    /// Takes the open transaction out to end it, dropping its read view.
    fn take_txn(&mut self) -> Option<Txn> {
        self.st.view = None;
        self.st.txn.take()
    }

    /// The open transaction; every statement runs in one.
    pub(crate) fn txn(&self) -> Result<&Txn> {
        self.st
            .txn
            .as_ref()
            .ok_or_else(|| Error::sql(1105, "Unknown error: no open transaction"))
    }

    /// The `ReadMode` of a consistent read (a plain SELECT): a snapshot of
    /// the transaction's read view, made now if it has none yet (see
    /// `SessionState::view`). Writes read with `ReadMode::Latest` instead.
    pub(crate) fn read_mode(&mut self) -> ReadMode {
        let st = &mut *self.st;
        let Some(txn) = &st.txn else {
            debug_assert!(false, "a consistent read outside a transaction");
            return ReadMode::Latest;
        };
        let pool = &self.shared.pool;
        let view = st.view.get_or_insert_with(|| pool.read_view());
        ReadMode::Snapshot(txn.snapshot(Arc::clone(view)))
    }

    /// The purge step after a commit: purges at most `PURGE_BATCH` logs if
    /// the history list is not empty and the write lock is free (never
    /// waiting for it). An error doesn't fail the statement, whose commit
    /// has succeeded; one reporting the log poisoned breaks the database,
    /// as any such error does. Any other error is dropped silently, and the
    /// next purge retries the same log: a persistent one (a corrupt undo
    /// page, say) stalls purge for good, the history then grows without
    /// bound, and DDL and `Database::open`, which run `purge_all`, fail
    /// with it.
    fn purge_step(&mut self) {
        if self.st.holds_write || self.is_broken() {
            return;
        }
        // A read-only commit leaves the history as it was, often empty:
        // don't take the write lock for nothing. An error here is left to
        // the purge that next finds history.
        if !matches!(self.pool.has_history(), Ok(true)) || !self.write.try_lock(self.st.id) {
            return;
        }
        let r = self
            .pool
            .purge(PURGE_BATCH, &mut CatalogKeys::new(self.shared));
        self.write.unlock(self.st.id);
        if matches!(r, Err(rustql_storage::Error::WalPoisoned)) {
            self.set_broken();
        }
    }

    /// Ends the session: rolls back an open transaction (best effort, and
    /// not when broken: the next open's recovery handles it) and releases
    /// the locks. Ignores errors and never panics.
    pub(crate) fn finish(&mut self) {
        if let Some(txn) = self.take_txn() {
            if self.is_broken() {
                txn.abandon();
            } else {
                let _ = txn.rollback();
            }
        }
        self.release_locks();
    }

    /// Runs `stmt` in a transaction of its own (none may be open): commits
    /// on success, rolls back on error. The caller holds and releases the
    /// locks.
    fn in_own_txn(&mut self, stmt: &Statement) -> Result<QueryResult> {
        self.begin_txn();
        let r = self.run(stmt);
        let txn = self.take_txn().expect("the statement's transaction");
        match r {
            Ok(r) => {
                let committed = txn.commit();
                self.st.purge_due |= committed.is_ok();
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
            self.st.txn.is_some(),
            "drop_tree_at_commit outside a transaction"
        );
        if let Some(txn) = &self.st.txn {
            txn.drop_tree_at_commit(meta);
        }
    }

    /// Runs one statement in the open transaction. Under READ COMMITTED,
    /// its consistent reads get a read view of their own.
    fn run(&mut self, stmt: &Statement) -> Result<QueryResult> {
        let per_statement = self.st.txn_isolation == IsolationLevel::ReadCommitted;
        if per_statement {
            self.st.view = None;
        }
        let r = self.dispatch(stmt);
        if per_statement {
            self.st.view = None;
        }
        r
    }

    fn dispatch(&mut self, stmt: &Statement) -> Result<QueryResult> {
        match stmt {
            Statement::CreateTable(ct) => self.create_table(ct),
            Statement::CreateIndex(ci) => self.create_index(ci),
            Statement::DropIndex { name, table } => self.drop_index(name, table),
            Statement::ShowIndex(table) => self.show_index(table),
            Statement::DropTable { names, if_exists } => self.drop_tables(names, *if_exists),
            Statement::ShowTables => self.show_tables(),
            Statement::ShowDatabases => Err(unsupported("SHOW DATABASES")),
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
            | Statement::SetAutocommit(_)
            | Statement::SetIsolation { .. }
            | Statement::SetVariables(_)
            | Statement::SetNames { .. }
            | Statement::Use(_) => Ok(QueryResult::Affected { rows: 0 }),
        }
    }
}
