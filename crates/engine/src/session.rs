//! Sessions: the per-connection state, and the `Exec` context that runs a
//! session's statements against the shared `Database` state.

use std::ops::Deref;

use rustql_sql::{Statement, parse};
use rustql_storage::Txn;

use crate::database::{QueryResult, Shared, broken_error};
use crate::error::{Error, Result};

/// Stack size of the worker thread that runs statements (see `Exec::execute`).
const STATEMENT_STACK: usize = 64 * 1024 * 1024;

/// What a session owns: its settings, its open transaction and the locks
/// that transaction holds.
pub(crate) struct SessionState {
    /// The session id, the owner of its locks.
    pub(crate) id: u64,
    /// `SET autocommit`: when off, the first write opens a transaction
    /// that stays open until `COMMIT` or `ROLLBACK`.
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
    /// caller's thread, as if the work had run there.
    pub(crate) fn execute(mut self, sql: &str) -> Result<Vec<QueryResult>> {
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
    ///   exclusive and the write lock, and runs in its own transaction:
    ///   committed on success, rolled back on error. Both locks are released
    ///   at its end.
    /// - Any other statement first takes the schema lock shared, and a
    ///   write the write lock, unless its transaction holds them already;
    ///   the locks are kept until the transaction ends. A lock wait that
    ///   times out (ERROR 1205) fails the statement before it changes
    ///   anything; an open transaction stays open.
    /// - Inside a transaction, a statement takes a savepoint first and
    ///   rolls back to it on error, keeping the transaction open.
    /// - With no transaction, a read runs in a transaction of its own
    ///   (read-only, so its commit does no I/O). A write runs in its own
    ///   transaction (committed on success, rolled back on error) under
    ///   autocommit; without autocommit it opens a transaction that stays
    ///   open, and an error rolls back only the statement.
    ///
    /// The open transaction is `self.st.txn`; every write passes it to the
    /// storage layer. If the commit fails, or the rollback after an error
    /// fails, the database becomes broken (see `Database`): the statement's
    /// own error is returned (the commit's, for a failed commit), and every
    /// later statement of every session fails with ERROR 1105 until the
    /// database is reopened.
    fn run_in_txn(&mut self, stmt: &Statement) -> Result<QueryResult> {
        match kind(stmt) {
            Kind::Control => {
                match stmt {
                    Statement::Begin => {
                        self.commit_open()?;
                        self.st.txn = Some(self.pool.begin());
                    }
                    Statement::Commit => self.commit_open()?,
                    Statement::Rollback => self.rollback_open()?,
                    Statement::SetAutocommit(on) => {
                        if *on {
                            self.commit_open()?;
                        }
                        self.st.autocommit = *on;
                    }
                    _ => {}
                }
                Ok(QueryResult::Affected { rows: 0 })
            }
            Kind::Ddl => {
                self.commit_open()?;
                let r = self.lock_for_ddl().and_then(|()| self.in_own_txn(stmt));
                self.release_locks();
                r
            }
            k @ (Kind::Read | Kind::Write) => {
                let write = k == Kind::Write;
                self.lock_for(write)?;
                if self.st.txn.is_none() && (self.st.autocommit || !write) {
                    let r = self.in_own_txn(stmt);
                    self.release_locks();
                    return r;
                }
                let sp = self
                    .st
                    .txn
                    .get_or_insert_with(|| self.shared.pool.begin())
                    .savepoint();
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
        let r = match self.st.txn.take() {
            Some(txn) if commit => txn.commit(),
            Some(txn) => txn.rollback(),
            None => Ok(()),
        };
        self.release_locks();
        self.ended(r)
    }

    /// Ends the session: rolls back an open transaction (best effort, and
    /// not when broken: the next open's recovery handles it) and releases
    /// the locks. Ignores errors and never panics.
    pub(crate) fn finish(&mut self) {
        if let Some(txn) = self.st.txn.take() {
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
        debug_assert!(self.st.txn.is_none(), "a transaction is already open");
        self.st.txn = Some(self.pool.begin());
        let r = self.run(stmt);
        let txn = self.st.txn.take().expect("the statement's transaction");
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
            self.st.txn.is_some(),
            "drop_tree_at_commit outside a transaction"
        );
        if let Some(txn) = &self.st.txn {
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
}
