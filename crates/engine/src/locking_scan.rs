//! The locking scan of UPDATE, DELETE (and locking reads): a current read
//! of one table through an access path (`Access`) that locks every index
//! record it visits, InnoDB style (see the design's "Which locks a
//! statement takes"):
//!
//! - Each record of the scanned index within the range, delete-marked or
//!   stale ones included, gets a lock of the statement's mode: next-key
//!   under REPEATABLE READ, record-only under READ COMMITTED. An equality
//!   lookup on a unique key (`eq_unique`) that finds a live row locks it
//!   record-only, and stops there.
//! - Through a secondary index, each entry's row also gets a record-only
//!   lock of the same mode on its clustered record (entry first, then
//!   clustered record), before the row is looked at.
//! - Once its locks are granted, the row is read again (`BTree::latest`):
//!   a delete-marked row, or one the entry no longer matches, is skipped.
//!   Each live row goes to the caller; under READ COMMITTED a row it
//!   rejects gives back at once the locks this scan's requests newly
//!   created for it (`Txn::lock_new`, InnoDB's `new_rec_locks`): a lock
//!   the transaction already held, from an earlier statement or earlier
//!   in this one, stays, and nothing is given back for a row this
//!   transaction wrote. A skipped row's new locks are given back too under
//!   READ COMMITTED (InnoDB does the same, and so purge never turns them
//!   into gap locks); REPEATABLE READ keeps them.
//! - Under REPEATABLE READ the range is closed by a lock on the first
//!   record after it (`key_after` of the range's end, the supremum for a
//!   full scan): next-key, or gap-only for an `eq_unique` lookup that
//!   found no live row.
//! - `SKIP LOCKED` skips a row whose lock is not granted at once, keeping
//!   no lock this scan took for it (no gap lock is taken for a skipped
//!   row): through a secondary index, the entry's lock is given back when
//!   the clustered record's is not granted. A range end it cannot lock at
//!   once is given up: SKIP LOCKED does not protect the range. `NOWAIT`
//!   fails the statement with ERROR 3572 (`RowLocking::lock`).
//!
//! No latch is held across a lock request: the scan never keeps a range
//! iterator. It finds each next record with `key_after` (one B+tree
//! descent under the shared latch, released before it returns), locks it,
//! and then checks that the next record after the previous position is
//! still the one it locked: a key inserted into the gap meanwhile (before
//! the gap lock was granted) is then visited too, instead of being
//! skipped. Each step resumes from the last visited key, so rows are
//! visited in key order, each at most once. A record whose re-check failed
//! is visited again later; the locks its first visit created are kept for
//! that visit, so a READ COMMITTED rejection gives them all back.
//!
//! The scan is a `LockingCursor`, which holds only owned position state
//! between rows: UPDATE and DELETE drive it through `locking_scan`, and a
//! locking read's table and index scans (`query::exec`) pull it one row
//! at a time.

use std::collections::BTreeMap;
use std::ops::Bound;

use rustql_sql::{DataType, LockWaitPolicy};
use rustql_storage::{BTree, Implicit, LockKey, LockKind, LockMode, Locked, NewLock};

use crate::catalog::{IndexDef, TableDef};
use crate::database::Shared;
use crate::encoding::decode_row;
use crate::error::{Error, Result};
use crate::index::{entry_key, open_tree};
use crate::query::access::Access;
use crate::rowlock::RowLocking;
use crate::session::Exec;
use crate::value::Value;

/// What the caller of `locking_scan` made of a row.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ScanStep {
    /// The row matched: its locks are kept.
    Keep,
    /// The WHERE clause rejected it: under READ COMMITTED its locks are
    /// released.
    Reject,
}

/// The row `visit` is called with: its clustered key and decoded values.
pub(crate) type Visit<'v> = dyn FnMut(&mut Exec<'_>, &[u8], Vec<Value>) -> Result<ScanStep> + 'v;

/// The first key of `tree` at or after `from` read as a range's lower
/// bound, or `Supremum`. `key_after` reads a bound as a range's end, so the
/// bound is turned around: at or above `k` is "after `Excluded(k)`".
fn first_key(tree: &BTree, from: &Bound<Vec<u8>>) -> Result<LockKey> {
    Ok(match from {
        Bound::Unbounded => tree.key_after(Bound::Excluded(&[]))?,
        Bound::Included(k) => tree.key_after(Bound::Excluded(k))?,
        Bound::Excluded(k) => tree.key_after(Bound::Included(k))?,
    })
}

/// Where the implicit lock holder of a scanned record whose row has the
/// clustered key `ck` is found: the record itself in the table tree, the
/// row's clustered record for an entry of a secondary index.
fn implicit<'a>(through_index: bool, table: &'a BTree, ck: &'a [u8]) -> Implicit<'a> {
    if through_index {
        Implicit::Clustered {
            tree: table,
            key: ck,
        }
    } else {
        Implicit::Record
    }
}

/// Whether `key` is below the range end `upper`.
fn below(upper: &Bound<Vec<u8>>, key: &[u8]) -> bool {
    match upper {
        Bound::Unbounded => true,
        Bound::Included(u) => key <= u.as_slice(),
        Bound::Excluded(u) => key < u.as_slice(),
    }
}

/// A locking scan of one table through an access path, one live row at a
/// time (see the module docs). Between rows it holds no latch and no
/// iterator, only where to resume.
pub(crate) struct LockingCursor {
    table: BTree,
    /// The secondary index scanned and its tree, `None` for the table tree.
    secondary: Option<(IndexDef, BTree)>,
    types: Vec<DataType>,
    upper: Bound<Vec<u8>>,
    eq_unique: bool,
    /// Where the next record is looked for.
    from: Bound<Vec<u8>>,
    /// Whether a live row was found (an `eq_unique` lookup then takes no
    /// range-end lock).
    found_live: bool,
    done: bool,
    /// The locks this scan created for records whose re-check failed, by
    /// scanned key, until they are visited again.
    revisit: BTreeMap<Vec<u8>, Vec<NewLock>>,
    /// The row last returned: its clustered key and the locks this scan
    /// created for it.
    last: Option<(Vec<u8>, Vec<NewLock>)>,
}

impl LockingCursor {
    /// A scan of `def`'s table through `access`, not started yet.
    pub(crate) fn open(db: &Shared, def: &TableDef, access: &Access) -> Result<LockingCursor> {
        let (secondary, lower, upper, eq_unique) = match access {
            Access::Full => (None, Bound::Unbounded, Bound::Unbounded, false),
            Access::Primary {
                lower,
                upper,
                eq_unique,
            } => (None, lower.clone(), upper.clone(), *eq_unique),
            Access::Secondary {
                index,
                lower,
                upper,
                eq_unique,
            } => {
                let idx = def.indexes.get(*index).ok_or_else(|| {
                    Error::sql(1105, "Unknown error: locking scan on a missing index")
                })?;
                let tree = open_tree(db, idx)?;
                (
                    Some((idx.clone(), tree)),
                    lower.clone(),
                    upper.clone(),
                    *eq_unique,
                )
            }
        };
        Ok(LockingCursor {
            table: db.tree(def)?,
            secondary,
            types: def.columns.iter().map(|c| c.ty.clone()).collect(),
            upper,
            eq_unique,
            from: lower,
            found_live: false,
            done: false,
            revisit: BTreeMap::new(),
            last: None,
        })
    }

    /// The tree scanned: the secondary index's, else the table's.
    fn scanned(&self) -> &BTree {
        match &self.secondary {
            Some((_, t)) => t,
            None => &self.table,
        }
    }

    /// The clustered key behind record `k` of the scanned tree (`None`:
    /// the entry is gone).
    fn clustered(&self, k: &[u8]) -> Result<Option<Vec<u8>>> {
        match &self.secondary {
            None => Ok(Some(k.to_vec())),
            Some((_, t)) => Ok(t.get(k)?),
        }
    }

    /// Where the implicit lock holder of record `k` (row `ck`) is found.
    fn implicit<'a>(&'a self, ck: &'a [u8]) -> Implicit<'a> {
        implicit(self.secondary.is_some(), &self.table, ck)
    }

    /// The live row record `k` (clustered key `ck`) leads to now: `None` if
    /// the row is gone or delete-marked, or no longer matches the entry
    /// `k`.
    fn live_row(&self, k: &[u8], ck: &[u8]) -> Result<Option<Vec<Value>>> {
        let Some(latest) = self.table.latest(ck)? else {
            return Ok(None);
        };
        if latest.deleted {
            return Ok(None);
        }
        let row = decode_row(&latest.row, &self.types)?;
        Ok(match &self.secondary {
            Some((idx, _)) if entry_key(idx, &row, ck) != k => None,
            _ => Some(row),
        })
    }

    /// Whether the transaction of `lk` wrote the latest version of row
    /// `ck`: its locks are then kept to the end.
    fn wrote(&self, lk: &RowLocking<'_>, ck: &[u8]) -> Result<bool> {
        let own = lk.txn.id();
        Ok(own.is_some() && self.table.latest(ck)?.map(|l| l.trx) == own)
    }

    /// Under READ COMMITTED, gives back `created` for row `ck`, unless
    /// this transaction wrote it.
    fn release_rc(&self, lk: &RowLocking<'_>, ck: &[u8], created: Vec<NewLock>) -> Result<()> {
        if lk.read_committed && !created.is_empty() && !self.wrote(lk, ck)? {
            lk.release(created);
        }
        Ok(())
    }

    /// The next live row, its clustered key and values (latest version),
    /// locked as the module docs say; `None` once the range is done (and,
    /// under REPEATABLE READ, closed). An error ends the scan, keeping the
    /// locks taken.
    pub(crate) fn next(&mut self, lk: &RowLocking<'_>) -> Result<Option<(Vec<u8>, Vec<Value>)>> {
        self.last = None;
        let rr = !lk.read_committed;
        while !self.done {
            let next = first_key(self.scanned(), &self.from)?;
            let in_range = match &next {
                LockKey::Key(k) => below(&self.upper, k),
                LockKey::Supremum => false,
            };
            if !in_range {
                if !rr || (self.eq_unique && self.found_live) || self.close_range(lk, next)? {
                    self.end(lk);
                }
                continue;
            }
            let LockKey::Key(k) = next else {
                unreachable!("the supremum is never in range")
            };
            if let Some(row) = self.visit(lk, k)? {
                return Ok(Some(row));
            }
        }
        Ok(None)
    }

    /// Ends the scan. Under READ COMMITTED, locks kept for records never
    /// visited again (removed meanwhile) are given back.
    fn end(&mut self, lk: &RowLocking<'_>) {
        self.done = true;
        let left = std::mem::take(&mut self.revisit);
        // No `wrote` guard as in `release_rc`: rows this transaction wrote stay
        // protected by its implicit lock, its trx id still being the latest
        // writer.
        if lk.read_committed {
            for (_, created) in left {
                lk.release(created);
            }
        }
    }

    /// Locks the range end `next` (REPEATABLE READ): whether the range is
    /// closed, `false` if a key entered the range before the gap was
    /// locked (it is visited, then the range is closed again).
    fn close_range(&mut self, lk: &RowLocking<'_>, next: LockKey) -> Result<bool> {
        let (kind, ck) = match &next {
            _ if self.eq_unique => (LockKind::GapOnly, None),
            LockKey::Key(k) => (LockKind::NextKey, self.clustered(k)?),
            LockKey::Supremum => (LockKind::NextKey, None),
        };
        let imp = match &ck {
            Some(ck) => self.implicit(ck),
            None => Implicit::None,
        };
        let (granted, _) = lk.lock(self.scanned(), next.clone(), kind, imp)?;
        if granted == Locked::Skipped {
            // SKIP LOCKED gives the range end up: it does not protect the
            // range (MySQL documents SKIP LOCKED as giving an inconsistent
            // view).
            return Ok(true);
        }
        Ok(first_key(self.scanned(), &self.from)? == next)
    }

    /// Locks and reads in-range record `k` of the scanned tree: its live
    /// row, or `None` to go on with the next record.
    fn visit(&mut self, lk: &RowLocking<'_>, k: Vec<u8>) -> Result<Option<(Vec<u8>, Vec<Value>)>> {
        let rr = !lk.read_committed;
        let Some(ck) = self.clustered(&k)? else {
            // Removed since `first_key` found it: look again.
            return Ok(None);
        };
        // InnoDB's unique-search optimization: a live row found by an
        // equality on a unique key is locked record-only.
        let kind = if !rr || (self.eq_unique && self.live_row(&k, &ck)?.is_some()) {
            LockKind::RecordOnly
        } else {
            LockKind::NextKey
        };
        // The locks this scan's requests newly created for `k` (an earlier
        // visit's included): under READ COMMITTED, the only ones a
        // rejected row gives back (a lock the transaction held before
        // stays).
        let mut created = self.revisit.remove(&k).unwrap_or_default();
        let entry = LockKey::Key(k.clone());
        let (mut granted, new) = lk.lock(self.scanned(), entry, kind, self.implicit(&ck))?;
        created.extend(new);
        if granted == Locked::Granted && self.secondary.is_some() {
            let new;
            (granted, new) = lk.lock(
                &self.table,
                LockKey::Key(ck.clone()),
                LockKind::RecordOnly,
                Implicit::Record,
            )?;
            created.extend(new);
        }
        if granted == Locked::Skipped {
            // SKIP LOCKED: the row keeps no lock of this scan's, not even
            // its entry's (no gap lock is taken for a skipped row).
            lk.release(created);
            self.from = Bound::Excluded(k);
            return Ok(None);
        }
        // A key that entered the gap before `k` while we waited comes
        // first; `k` is visited again after it. Known limitation: `created`
        // is stashed per scan, so under READ COMMITTED a self-join's other
        // reference to this table can have relied on a lock the revisit then
        // releases (rare race: an insert into the gap while waiting, and a
        // WHERE that rejects the row on revisit). The real fix is
        // per-statement NewLock ownership.
        if first_key(self.scanned(), &self.from)? != LockKey::Key(k.clone()) {
            self.revisit.insert(k, created);
            return Ok(None);
        }
        let Some(row) = self.live_row(&k, &ck)? else {
            if kind == LockKind::RecordOnly && rr {
                // It was live when looked at, and deleted before the lock
                // was granted: lock the gap before it too, as any other
                // record.
                lk.lock(
                    self.scanned(),
                    LockKey::Key(k.clone()),
                    LockKind::NextKey,
                    self.implicit(&ck),
                )?;
            }
            self.release_rc(lk, &ck, created)?;
            self.from = Bound::Excluded(k);
            return Ok(None);
        };
        self.found_live = true;
        if self.eq_unique {
            // At most one live row has these values.
            self.end(lk);
        }
        self.from = Bound::Excluded(k);
        self.last = Some((ck.clone(), created));
        Ok(Some((ck, row)))
    }

    /// The caller rejected the row `next` last returned: under READ
    /// COMMITTED the locks this scan created for it are given back,
    /// unless this transaction wrote it.
    pub(crate) fn reject_last(&mut self, lk: &RowLocking<'_>) -> Result<()> {
        match self.last.take() {
            Some((ck, created)) => self.release_rc(lk, &ck, created),
            None => Ok(()),
        }
    }
}

/// Visits, in key order, the live rows `access` finds in `def`'s table,
/// locking as the module docs say with `mode` and `wait`. `visit` gets each
/// row's clustered key and values; an error from it (or from a lock
/// request) ends the scan with that error, keeping the locks taken.
pub(crate) fn locking_scan(
    exec: &mut Exec<'_>,
    def: &TableDef,
    access: &Access,
    mode: LockMode,
    wait: LockWaitPolicy,
    visit: &mut Visit<'_>,
) -> Result<()> {
    let mut cursor = LockingCursor::open(exec, def, access)?;
    loop {
        let next = cursor.next(&exec.row_locking(mode, wait)?)?;
        let Some((ck, row)) = next else {
            return Ok(());
        };
        if visit(exec, &ck, row)? == ScanStep::Reject {
            cursor.reject_last(&exec.row_locking(mode, wait)?)?;
        }
    }
}
