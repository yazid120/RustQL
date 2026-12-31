//! Query planning and execution: name resolution, plans and operators.

pub(crate) mod access;
pub(crate) mod aggregate;
pub(crate) mod bind;
pub(crate) mod cost;
pub(crate) mod exec;
pub(crate) mod explain;
pub(crate) mod join_order;
pub(crate) mod keys;
pub(crate) mod plan;
pub(crate) mod subquery;

use std::cell::RefCell;
use std::collections::HashMap;
use std::sync::Arc;

use rustql_sql::{
    IsolationLevel, LockClause, LockStrength, LockWaitPolicy, Select, TableName, TableSource,
};
use rustql_storage::{LockMode, ReadMode, ReadView, Snapshot};

use crate::catalog::TableDef;
use crate::coltype::fill_from_rows;
use crate::database::{QueryResult, Shared, broken_error};
use crate::error::{Error, Result};
use crate::eval::EvalCtx;
use crate::instance::Lease;
use crate::names::{self, Target};
use crate::query::cost::Estimator;
use crate::query::exec::{NodeCounts, Row, build, build_counted, needs_rows};
use crate::query::plan::{Planned, plan_select};
use crate::query::subquery::{SubqueryRun, level_exprs, subquery_selects};
use crate::rowlock::{RowLocking, lock_mode};
use crate::session::{Exec, unsupported};
use crate::sysvars::rewrite_session_exprs;

/// Another database a session reads, held for the life of the session's
/// snapshot of it (MySQL's metadata locks): from the first read of it in a
/// transaction until the transaction ends under REPEATABLE READ, until the
/// statement ends under READ COMMITTED and in autocommit statements. While
/// held, its lease keeps the database from being dropped or renamed and
/// its shared schema lock makes DDL there wait, as for readers in the
/// database itself.
///
/// Dropping it releases the read view, then the schema lock, then the
/// lease (`Drop`, then the fields in declaration order).
pub(crate) struct OtherDb {
    /// The database's name, lowercased.
    pub(crate) key: String,
    /// The snapshot its consistent reads see: made at the first statement
    /// that reads rows of it (not at name resolution, which a failing
    /// statement may get no further than), as for the session's own view.
    view: Option<Arc<ReadView>>,
    /// The schema-lock owner id this hold took there (an id of that
    /// database's own sequence).
    owner: u64,
    shared: Arc<Shared>,
    /// Held only to be released, last (declared last).
    _lease: Lease,
}

impl OtherDb {
    /// Takes `lease`'s database for reading: its schema lock shared,
    /// waiting at most `timeout` (ERROR 1205); ERROR 1105 if it is broken.
    pub(crate) fn open(lease: Lease, timeout: std::time::Duration) -> Result<OtherDb> {
        let shared = Arc::clone(&lease.database().shared);
        if shared.is_broken() {
            return Err(broken_error());
        }
        let owner = shared.next_session_id();
        shared.schema.lock_shared(owner, timeout)?;
        Ok(OtherDb {
            key: lease.name().to_ascii_lowercase(),
            view: None,
            owner,
            shared,
            _lease: lease,
        })
    }

    /// The database's shared state.
    pub(crate) fn shared(&self) -> &Arc<Shared> {
        &self.shared
    }

    /// Makes the read view of its consistent reads, if there is none yet.
    fn snapshot(&mut self) {
        let pool = &self.shared.pool;
        self.view.get_or_insert_with(|| pool.read_view());
    }

    /// The read mode of its consistent reads; `None` before `snapshot`.
    fn read_mode(&self) -> Option<ReadMode> {
        let view = self.view.as_ref()?;
        Some(ReadMode::Snapshot(Snapshot::reader(Arc::clone(view))))
    }
}

impl Drop for OtherDb {
    /// The read view, then the schema lock; the lease goes last, with the
    /// fields.
    fn drop(&mut self) {
        self.view = None;
        self.shared.schema.unlock_shared(self.owner);
    }
}

/// The databases a statement's names resolve in: the session's own one,
/// under the current database's name, and each other database it holds
/// (`OtherDb`), by lowercased name. It owns what it holds of the session
/// (names, `Arc`s), so it borrows nothing but the own database.
#[derive(Clone)]
pub(crate) struct Databases<'a> {
    pub(crate) local: &'a Shared,
    /// The current database's name, `None` with none selected (then every
    /// table name must name its database).
    pub(crate) current: Option<String>,
    others: Vec<(String, Arc<Shared>)>,
}

impl<'a> Databases<'a> {
    /// A single database, current under its own name, with no other one to
    /// reach (another database's name is then ERROR 1049).
    pub(crate) fn local(shared: &'a Shared) -> Databases<'a> {
        Databases {
            local: shared,
            current: Some(shared.name.clone()),
            others: Vec::new(),
        }
    }

    /// The database a table belongs to: the own one for `None`, else the
    /// other database of that (lowercased) name; ERROR 1049 if it is not
    /// held.
    pub(crate) fn of(&self, db: Option<&str>) -> Result<&Shared> {
        let Some(db) = db else {
            return Ok(self.local);
        };
        self.others
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(db))
            .map(|(_, s)| &**s)
            .ok_or_else(|| names::unknown_database(db))
    }

    /// The database `def` was read from (see `TableDef::other_db`).
    pub(crate) fn of_table(&self, def: &TableDef) -> Result<&Shared> {
        self.of(def.other_db.as_deref())
    }
}

/// How the query levels of one statement (the statement itself, each
/// subquery, each derived table) lock the rows of the own database they
/// read: a level with a lock clause of its own locks as the clause says;
/// one without locks as `default` says, and with no default it is a
/// consistent read. Another database's tables are never locked.
///
/// - A `SELECT` has no default: its outer lock clause locks the outer
///   query's tables only, and its subqueries and derived tables read the
///   statement's snapshot unless they carry a lock clause of their own.
/// - A write statement (`INSERT ... SELECT`, subqueries of
///   `UPDATE`/`DELETE`/`INSERT ... VALUES`) under REPEATABLE READ has the
///   default `FOR SHARE`: what it reads is S-locked with next-key locks,
///   as InnoDB does, so a concurrent insert can't change its result.
///   Under READ COMMITTED it has none.
pub(crate) struct Locks<'a> {
    default: Option<RowLocking<'a>>,
    /// One per lock clause (strength and wait policy).
    clauses: Vec<(LockClause, RowLocking<'a>)>,
}

/// What the operators of one statement read through: each database's
/// `Shared` and the `ReadMode` its tables are read with. The own database
/// is read as the statement's rules say (its transaction's snapshot, or
/// the latest versions in a locking read or a write); another database
/// always through its own snapshot (`OtherDb`), never with locks. Built
/// per statement from the session's holds.
///
/// It also holds the statement's materialized derived tables, by number:
/// those the outer query reads, put there as the planner materializes each
/// (`Estimator::materialize`); those inside a subquery, by the subquery's
/// first run (see `exec::build`). Their scans read them from here.
///
/// And how each query level locks what it reads (`Locks`, `locking`).
pub(crate) struct Sources<'a> {
    dbs: Databases<'a>,
    mode: ReadMode,
    /// One per `dbs.others`, in the same order; `None` for one this
    /// statement does not read (it has no snapshot yet).
    modes: Vec<Option<ReadMode>>,
    derived: RefCell<HashMap<usize, Arc<Vec<Row>>>>,
    /// The numbers of the derived tables a subquery's run materialized
    /// (see `forget_inner_derived`).
    inner_derived: RefCell<Vec<usize>>,
    /// `None` only for tests' sources, which lock nothing.
    locks: Option<Locks<'a>>,
    /// Plain `EXPLAIN`'s sources: no query level locks (`unlocked`).
    unlocked: bool,
    /// `EXPLAIN ANALYZE`'s measurements of the plans of subqueries and
    /// derived tables, which are built as they run (`exec::build_inner`).
    counts: Option<&'a NodeCounts>,
    /// How many derived tables were materialized.
    #[cfg(test)]
    materialized: std::cell::Cell<usize>,
}

impl<'a> Sources<'a> {
    /// The own database only, read with `mode`, locking nothing.
    #[cfg(test)]
    pub(crate) fn local(shared: &'a Shared, mode: ReadMode) -> Sources<'a> {
        Sources {
            dbs: Databases::local(shared),
            mode,
            modes: Vec::new(),
            derived: RefCell::default(),
            inner_derived: RefCell::default(),
            locks: None,
            unlocked: false,
            counts: None,
            materialized: std::cell::Cell::new(0),
        }
    }

    /// Whether `lock` is the statement's default locking (a write's
    /// implicit shared locks, see `Locks`), not a lock clause's.
    pub(crate) fn is_default_locking(&self, lock: &RowLocking<'_>) -> bool {
        self.locks
            .as_ref()
            .and_then(|l| l.default.as_ref())
            .is_some_and(|d| std::ptr::eq(d, lock))
    }

    /// How a query level whose lock clause is `clause` locks what it reads
    /// of the own database (see `Locks`); `None` for a consistent read
    /// through the own `ReadMode`.
    pub(crate) fn locking(&self, clause: Option<&LockClause>) -> Result<Option<&RowLocking<'a>>> {
        if self.unlocked {
            return Ok(None);
        }
        let Some(locks) = &self.locks else {
            return match clause {
                Some(_) => Err(Error::sql(
                    1105,
                    "Unknown error: a locking read without a transaction",
                )),
                None => Ok(None),
            };
        };
        match clause {
            None => Ok(locks.default.as_ref()),
            Some(c) => locks
                .clauses
                .iter()
                .find(|(k, _)| k == c)
                .map(|(_, l)| Some(l))
                .ok_or_else(|| Error::sql(1105, "Unknown error: no locking for a lock clause")),
        }
    }

    /// These sources lock nothing: every query level, lock clause or not,
    /// is a consistent read (plain `EXPLAIN`, which reads only to
    /// materialize derived tables).
    pub(crate) fn unlock(&mut self) {
        self.unlocked = true;
    }

    /// Measures the plans of subqueries and derived tables read through
    /// these sources into `counts` (`EXPLAIN ANALYZE`).
    pub(crate) fn measure(&mut self, counts: &'a NodeCounts) {
        self.counts = Some(counts);
    }

    /// What `measure` set.
    pub(crate) fn counts(&self) -> Option<&'a NodeCounts> {
        self.counts
    }

    /// How many derived tables were materialized through these sources.
    #[cfg(test)]
    pub(crate) fn materialized(&self) -> usize {
        self.materialized.get()
    }

    /// The rows of derived table `id`, once materialized.
    pub(crate) fn derived(&self, id: usize) -> Option<Arc<Vec<Row>>> {
        self.derived.borrow().get(&id).cloned()
    }

    /// Keeps the materialized rows of derived table `id`; they are returned.
    pub(crate) fn keep_derived(&self, id: usize, rows: Vec<Row>) -> Arc<Vec<Row>> {
        #[cfg(test)]
        self.materialized.set(self.materialized.get() + 1);
        let rows = Arc::new(rows);
        self.derived.borrow_mut().insert(id, Arc::clone(&rows));
        rows
    }

    /// Keeps the rows of derived table `id`, materialized by a subquery's
    /// run (`exec::build`); `forget_inner_derived` drops them.
    pub(crate) fn keep_inner_derived(&self, id: usize, rows: Vec<Row>) -> Arc<Vec<Row>> {
        self.inner_derived.borrow_mut().push(id);
        self.keep_derived(id, rows)
    }

    /// Drops the derived tables subqueries materialized, so the next run
    /// of one that calls `RAND` reads them anew.
    pub(crate) fn forget_inner_derived(&self) {
        let mut derived = self.derived.borrow_mut();
        for id in self.inner_derived.borrow_mut().drain(..) {
            derived.remove(&id);
        }
    }

    /// The own database, `Shared` and its tables' `ReadMode`.
    pub(crate) fn own(&self) -> (&'a Shared, &ReadMode) {
        (self.dbs.local, &self.mode)
    }

    /// The `Shared` and `ReadMode` of `def`'s database.
    pub(crate) fn table(&self, def: &TableDef) -> Result<(&Shared, &ReadMode)> {
        let Some(db) = def.other_db.as_deref() else {
            return Ok(self.own());
        };
        self.dbs
            .others
            .iter()
            .zip(&self.modes)
            .find(|((k, _), _)| k.eq_ignore_ascii_case(db))
            .and_then(|((_, s), m)| Some((&**s, m.as_ref()?)))
            .ok_or_else(|| {
                Error::sql(
                    1105,
                    format!("Unknown error: no snapshot of database '{db}'"),
                )
            })
    }
}

/// `sel` and every query level inside it (subqueries and derived tables,
/// at any depth), `sel` first.
fn levels(sel: &Select) -> Vec<&Select> {
    let mut out = vec![sel];
    let mut i = 0;
    while let Some(&s) = out.get(i) {
        let froms = s
            .from
            .iter()
            .flat_map(|c| std::iter::once(&c.base).chain(c.joins.iter().map(|j| &j.table)));
        for t in froms {
            if let TableSource::Derived(d) = &t.source {
                out.push(d);
            }
        }
        for e in level_exprs(s) {
            out.extend(subquery_selects(e));
        }
        i += 1;
    }
    out
}

/// The other databases `sel` reads (with its subqueries), relative to
/// `current`, each once, as written.
fn other_dbs<'s>(sel: &'s Select, current: Option<&str>) -> Result<Vec<&'s str>> {
    let mut out: Vec<&str> = Vec::new();
    for t in names::scan_select(sel).tables {
        if let Target::Other { db, .. } = names::target(t, current)?
            && !out.iter().any(|d| d.eq_ignore_ascii_case(db))
        {
            out.push(db);
        }
    }
    Ok(out)
}

impl<'a> Exec<'a> {
    /// The current database's name for name resolution: the selected one
    /// when the session belongs to an instance (none on its scratch
    /// database), else the database's own name.
    pub(crate) fn current_name(&self) -> Option<&str> {
        match self.st.instance {
            Some(_) => self.st.current_db.as_deref(),
            None => Some(&self.shared.name),
        }
    }

    /// Where `name` points. Without an instance there is no other database
    /// to reach: another database's name is ERROR 1049.
    pub(crate) fn target<'n>(&self, name: &'n rustql_sql::TableName) -> Result<Target<'n>> {
        match self.st.instance {
            Some(_) => names::target(name, self.current_name()),
            None => names::local(name, &self.shared.name).map(Target::Local),
        }
    }

    /// The session's hold on other database `db` (any case), taking it now
    /// if this transaction holds none yet (see `OtherDb`): a lease, then
    /// the schema lock shared. ERROR 1049 for a database that is not open
    /// (or with no instance to find it in).
    pub(crate) fn hold_other(&mut self, db: &str) -> Result<&mut OtherDb> {
        let i = match self
            .st
            .others
            .iter()
            .position(|o| o.key.eq_ignore_ascii_case(db))
        {
            Some(i) => i,
            None => {
                let instance = self
                    .st
                    .instance
                    .as_ref()
                    .ok_or_else(|| names::unknown_database(db))?;
                let lease = instance.lease(db)?;
                let held = OtherDb::open(lease, self.lock_wait_timeout())?;
                self.st.others.push(held);
                self.st.others.len() - 1
            }
        };
        self.st
            .others
            .get_mut(i)
            .ok_or_else(|| Error::sql(1105, "Unknown error: lost a database hold"))
    }

    /// Holds every other database `sel` names (`hold_other`).
    pub(crate) fn hold_others(&mut self, sel: &Select) -> Result<()> {
        let current = self.current_name().map(str::to_string);
        for db in other_dbs(sel, current.as_deref())? {
            self.hold_other(db)?;
        }
        Ok(())
    }

    /// The databases names resolve in: the own one and every other one
    /// held.
    pub(crate) fn databases(&self) -> Databases<'a> {
        Databases {
            local: self.shared,
            current: self.current_name().map(str::to_string),
            others: self
                .st
                .others
                .iter()
                .map(|o| (o.key.clone(), Arc::clone(&o.shared)))
                .collect(),
        }
    }

    /// Releases every other database the session holds (see `OtherDb`):
    /// as the transaction ends, or the statement under READ COMMITTED.
    pub(crate) fn release_others(&mut self) {
        self.st.others.clear();
    }

    /// Makes the snapshot of each other database `sel` reads, if it has
    /// none yet (holding the database first if needed).
    pub(crate) fn snapshot_others(&mut self, sel: &Select) -> Result<()> {
        let current = self.current_name().map(str::to_string);
        for db in other_dbs(sel, current.as_deref())? {
            self.hold_other(db)?.snapshot();
        }
        Ok(())
    }

    /// The `Locks` of a statement whose query levels without a lock clause
    /// lock in `default` (none: consistent reads).
    fn locks(&self, default: Option<LockMode>) -> Result<Locks<'_>> {
        let mut clauses = Vec::with_capacity(6);
        for mode in [LockStrength::Share, LockStrength::Update] {
            for wait in [
                LockWaitPolicy::Wait,
                LockWaitPolicy::NoWait,
                LockWaitPolicy::SkipLocked,
            ] {
                let locking = self.row_locking(lock_mode(mode), wait)?;
                clauses.push((LockClause { mode, wait }, locking));
            }
        }
        let default = default
            .map(|m| self.row_locking(m, LockWaitPolicy::Wait))
            .transpose()?;
        Ok(Locks { default, clauses })
    }

    /// The `Sources` of a statement: the own database read with `mode`, the
    /// others through their snapshots (`snapshot_others` first), each
    /// query level locking as `Locks` says with `default`. It borrows the
    /// session's transaction, so everything that needs the session mutably
    /// (snapshots, holds) comes first.
    pub(crate) fn sources(&self, mode: ReadMode, default: Option<LockMode>) -> Result<Sources<'_>> {
        Ok(Sources {
            dbs: self.databases(),
            mode,
            modes: self.st.others.iter().map(OtherDb::read_mode).collect(),
            derived: RefCell::default(),
            inner_derived: RefCell::default(),
            locks: Some(self.locks(default)?),
            unlocked: false,
            counts: None,
            #[cfg(test)]
            materialized: std::cell::Cell::new(0),
        })
    }

    /// Prepares the reads of `sel` as a `SELECT` (holding, then
    /// snapshotting, the other databases it reads) and returns the
    /// `ReadMode` of its own-database tables: the transaction's snapshot,
    /// made now if needed, for a consistent read; for a locking read the
    /// latest versions (its outer query locks what it reads), without
    /// making a read view unless a subquery or derived table reads the
    /// snapshot.
    fn select_reads(&mut self, sel: &Select) -> Result<ReadMode> {
        self.snapshot_others(sel)?;
        Ok(match sel.lock {
            Some(_) if !names::scan_select(sel).subqueries => ReadMode::Latest,
            _ => self.read_mode(),
        })
    }

    /// Prepares the reads of a write statement that reads `sels` (its
    /// `INSERT ... SELECT` source or the subqueries of its expressions):
    /// holds and snapshots the other databases they read, and returns the
    /// own database's `ReadMode` and the default locking of its query
    /// levels (see `Locks`): under REPEATABLE READ, shared next-key locks
    /// on the latest versions; under READ COMMITTED, consistent reads
    /// (a snapshot of the statement's own). The caller has refused their
    /// lock clauses over other databases (`refuse_other_locking`).
    pub(crate) fn write_reads(&mut self, sels: &[&Select]) -> Result<(ReadMode, Option<LockMode>)> {
        for sel in sels {
            self.snapshot_others(sel)?;
        }
        Ok(match self.st.txn_isolation {
            IsolationLevel::ReadCommitted => (self.read_mode(), None),
            _ => (ReadMode::Latest, Some(LockMode::Shared)),
        })
    }

    /// ERROR 1235 for a locking clause, in `sel` or in a subquery or
    /// derived table inside it, over a table of another database (each
    /// clause covers its own `FROM`, not its subqueries').
    pub(crate) fn refuse_other_locking(&self, sel: &Select) -> Result<()> {
        for level in levels(sel) {
            if level.lock.is_none() {
                continue;
            }
            let froms = level
                .from
                .iter()
                .flat_map(|c| std::iter::once(&c.base).chain(c.joins.iter().map(|j| &j.table)));
            for t in froms {
                if let TableSource::Named(n) = &t.source
                    && let Target::Other { .. } = self.target(n)?
                {
                    return Err(unsupported("locking reads of another database"));
                }
            }
        }
        Ok(())
    }

    /// Whether a subquery in `exprs` (at any depth, not inside a derived
    /// table, which is materialized first) reads `table` of the current
    /// database: ERROR 1093 naming `target` as written, as MySQL refuses a
    /// write whose subquery reads the table it writes.
    pub(crate) fn refuse_target_read<'e>(
        &self,
        target: &TableName,
        table: &str,
        exprs: impl Iterator<Item = &'e rustql_sql::Expr>,
    ) -> Result<()> {
        let mut todo: Vec<&Select> = exprs.flat_map(subquery_selects).collect();
        while let Some(sel) = todo.pop() {
            let froms = sel
                .from
                .iter()
                .flat_map(|c| std::iter::once(&c.base).chain(c.joins.iter().map(|j| &j.table)));
            for t in froms {
                if let TableSource::Named(n) = &t.source
                    && let Target::Local(name) = self.target(n)?
                    && name.eq_ignore_ascii_case(table)
                {
                    return Err(Error::sql(
                        1093,
                        format!(
                            "You can't specify target table '{}' for update in FROM clause",
                            target.name
                        ),
                    ));
                }
            }
            todo.extend(level_exprs(sel).flat_map(subquery_selects));
        }
        Ok(())
    }
}

impl Exec<'_> {
    /// Plans and runs a `SELECT`, collecting the top operator's rows. A
    /// consistent read: it reads through the transaction's read view.
    /// A locking read (`FOR UPDATE`, `FOR SHARE`) is a current read
    /// instead: it locks what its own `FROM` scans and reads the latest
    /// versions (see `exec::build`); its subqueries and derived tables
    /// read the transaction's snapshot unless they carry a lock clause of
    /// their own (see `Locks`). System variables and session functions are
    /// replaced by their values first (`rewrite_session_exprs`).
    ///
    /// A statement with derived tables reads before it is planned: the
    /// planner materializes each derived table (through the statement's
    /// `Sources`) to know its rows.
    pub(crate) fn select(&mut self, sel: &Select) -> Result<QueryResult> {
        let sel = rewrite_session_exprs(sel, &self.session_ctx())?;
        let (rows, planned) = self.read_select(&sel, None)?;
        let Planned {
            headers, mut types, ..
        } = planned;
        fill_from_rows(&mut types, &rows);
        self.st.stmt_types = types;
        Ok(QueryResult::Rows {
            columns: headers,
            rows,
        })
    }

    /// Plans and runs `sel` (rewritten already, see `select`) to the end,
    /// keeping each row's visible columns, with its plan. `width` is `None`
    /// for a `SELECT` statement (`select_reads`). For the source of an
    /// `INSERT ... SELECT` it is the number of columns inserted: another
    /// number of visible columns is ERROR 1136, before any row is read
    /// (derived tables aside, read as they are planned), and the source
    /// reads as a write statement's reads do (`write_reads`).
    pub(crate) fn read_select(
        &mut self,
        sel: &Select,
        width: Option<usize>,
    ) -> Result<(Vec<Row>, Planned)> {
        let check = |planned: Planned| match width {
            Some(w) if w != planned.visible => Err(crate::dml::column_count(1)),
            _ => Ok(planned),
        };
        self.refuse_other_locking(sel)?;
        self.hold_others(sel)?;
        let early = if names::scan_select(sel).derived {
            None
        } else {
            Some(check(plan_select(
                &Estimator::over(self.databases()),
                sel,
            )?)?)
        };
        let (mode, default) = match width {
            Some(_) => self.write_reads(&[sel])?,
            None => (self.select_reads(sel)?, None),
        };
        let src = self.sources(mode, default)?;
        let planned = match early {
            Some(planned) => planned,
            None => check(plan_select(&Estimator::reading(&src), sel)?)?,
        };
        let mut rows = Vec::new();
        let visible = planned.visible;
        self.run_with(sel, &planned, &src, None, |mut row| {
            row.truncate(visible);
            rows.push(row);
        })?;
        Ok((rows, planned))
    }

    /// Runs `planned` (of `sel`) to the end through `src`, `sel`'s sources
    /// (`select_reads`, holding the derived tables the planner
    /// materialized), handing each row to `sink`: a consistent read through
    /// the transaction's read view, or for a locking read a current read
    /// that locks what it scans. Tables of other databases are read through
    /// those databases' own snapshots (see `OtherDb`), locking nothing. With
    /// `counts`, measures each plan line into it (`build_counted`). The
    /// caller has refused a lock clause over a table of another database,
    /// at any level (`refuse_other_locking`, ERROR 1235).
    ///
    /// Subqueries run on first use, through an `EvalCtx` over the same
    /// sources, each level locking as `Locks` says; a statement with
    /// subqueries or derived tables runs on row operators only.
    fn run_with(
        &self,
        sel: &Select,
        planned: &Planned,
        src: &Sources<'_>,
        counts: Option<&NodeCounts>,
        mut sink: impl FnMut(Row),
    ) -> Result<()> {
        let plan = &planned.plan;
        let lock = src.locking(sel.lock.as_ref())?;
        let mut opts = self.exec_options();
        let subqueries = !planned.subqueries.is_empty();
        let ctx = EvalCtx::new(SubqueryRun::new(&planned.subqueries), src);
        let ctx = subqueries.then_some(&ctx);
        // Batch operators run neither subqueries nor derived tables.
        opts.vectorized &= !subqueries && !needs_rows(plan);
        let mut top = match counts {
            Some(counts) => build_counted(plan, src, lock, counts, opts, ctx)?,
            None => build(plan, src, lock, opts, ctx)?,
        };
        while let Some(row) = top.next()? {
            sink(row);
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use crate::database::{Database, QueryResult};
    use crate::test_util::tmp;
    use crate::value::Value;

    fn run(db: &mut Database, sql: &str) -> QueryResult {
        db.execute(sql).unwrap().pop().unwrap()
    }

    #[test]
    fn join_headers_and_rows() {
        let (_g, p) = tmp();
        let mut db = Database::open(&p).unwrap();
        db.execute("CREATE TABLE a (id INT PRIMARY KEY, v INT)")
            .unwrap();
        db.execute("CREATE TABLE b (id INT PRIMARY KEY)").unwrap();
        db.execute("INSERT INTO a VALUES (2, 20), (1, 10)").unwrap();
        db.execute("INSERT INTO b VALUES (2)").unwrap();
        // Duplicate headers, as in MySQL.
        assert_eq!(
            run(&mut db, "SELECT * FROM a LEFT JOIN b ON b.id = a.id"),
            QueryResult::Rows {
                columns: vec!["id".into(), "v".into(), "id".into()],
                rows: vec![
                    vec![Value::Int(1), Value::Int(10), Value::Null],
                    vec![Value::Int(2), Value::Int(20), Value::Int(2)],
                ],
            }
        );
    }

    #[test]
    fn column_headers_as_written() {
        let (_g, p) = tmp();
        let mut db = Database::open(&p).unwrap();
        db.execute("CREATE TABLE users (id INT PRIMARY KEY, name TEXT)")
            .unwrap();
        db.execute("INSERT INTO users VALUES (1, 'ann')").unwrap();
        let columns = |r: QueryResult| match r {
            QueryResult::Rows { columns, .. } => columns,
            other => panic!("{other:?}"),
        };
        // A plain column is headed by its name as written, without the qualifier;
        // other expressions keep their source text, aliases win.
        assert_eq!(
            columns(run(
                &mut db,
                "SELECT u.name, u.NaMe, NAME, `name`, u.id + 1, u.id AS k, 'lit' FROM users u"
            )),
            ["name", "NaMe", "NAME", "name", "u.id + 1", "k", "lit"]
        );
    }

    #[test]
    fn without_from() {
        let (_g, p) = tmp();
        let mut db = Database::open(&p).unwrap();
        let empty = QueryResult::Rows {
            columns: vec!["x".into()],
            rows: vec![],
        };
        assert_eq!(run(&mut db, "SELECT 1 AS x WHERE 1 = 0"), empty);
        assert_eq!(
            run(&mut db, "SELECT 1 AS x WHERE 1 = 1"),
            QueryResult::Rows {
                columns: vec!["x".into()],
                rows: vec![vec![Value::Int(1)]],
            }
        );
        let err = |db: &mut Database, sql: &str| db.execute(sql).unwrap_err().to_string();
        assert_eq!(err(&mut db, "SELECT *"), "ERROR 1096: No tables used");
        assert_eq!(
            err(&mut db, "SELECT 1 WHERE y = 1"),
            "ERROR 1054: Unknown column 'y' in 'where clause'"
        );
    }

    #[test]
    fn grouped_queries_run() {
        let (_g, p) = tmp();
        let mut db = Database::open(&p).unwrap();
        db.execute("CREATE TABLE a (id INT PRIMARY KEY, g INT)")
            .unwrap();
        let rows = |db: &mut Database, sql: &str| match run(db, sql) {
            QueryResult::Rows { rows, .. } => rows,
            other => panic!("{sql}: {other:?}"),
        };
        assert_eq!(
            rows(&mut db, "SELECT COUNT(*) FROM a"),
            vec![vec![Value::Int(0)]]
        );
        assert!(rows(&mut db, "SELECT g FROM a GROUP BY g").is_empty());
        db.execute("INSERT INTO a VALUES (1, 5), (2, NULL), (3, 5)")
            .unwrap();
        assert_eq!(
            rows(&mut db, "SELECT g, COUNT(*) FROM a GROUP BY g"),
            vec![
                vec![Value::Null, Value::Int(1)],
                vec![Value::Int(5), Value::Int(2)]
            ]
        );
        assert_eq!(
            rows(
                &mut db,
                "SELECT id FROM a GROUP BY id ORDER BY COUNT(*), id DESC"
            ),
            vec![
                vec![Value::Int(3)],
                vec![Value::Int(2)],
                vec![Value::Int(1)]
            ]
        );
    }
}
