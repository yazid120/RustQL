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
//!   a delete-marked row, or one the entry no longer matches, is skipped,
//!   its locks kept. Each live row goes to the caller's `visit`; under READ
//!   COMMITTED a row it rejects gives back at once the locks this scan's
//!   requests newly created (`Txn::lock_new`, InnoDB's `new_rec_locks`):
//!   a lock the transaction already held, from an earlier statement or
//!   earlier in this one, stays, and nothing is given back for a row this
//!   transaction wrote.
//! - Under REPEATABLE READ the range is closed by a lock on the first
//!   record after it (`key_after` of the range's end, the supremum for a
//!   full scan): next-key, or gap-only for an `eq_unique` lookup that
//!   found no live row.
//! - `SKIP LOCKED` skips a row whose lock is not granted at once; `NOWAIT`
//!   fails the statement with ERROR 3572 (`Exec::lock_row`).
//!
//! No latch is held across a lock request: the scan never keeps a range
//! iterator. It finds each next record with `key_after` (one B+tree
//! descent under the shared latch, released before it returns), locks it,
//! and then checks that the next record after the previous position is
//! still the one it locked: a key inserted into the gap meanwhile (before
//! the gap lock was granted) is then visited too, instead of being
//! skipped. Each step resumes from the last visited key, so rows are
//! visited in key order, each at most once.

use std::ops::Bound;

use rustql_sql::{DataType, IsolationLevel, LockWaitPolicy};
use rustql_storage::{BTree, Implicit, LockKey, LockKind, LockMode, Locked, NewLock};

use crate::catalog::{IndexDef, TableDef};
use crate::encoding::decode_row;
use crate::error::{Error, Result};
use crate::index::{entry_key, open_tree};
use crate::query::access::Access;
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

/// The index a scan walks.
struct Scanned {
    /// The secondary index and its tree, `None` for the table tree.
    secondary: Option<(IndexDef, BTree)>,
    lower: Bound<Vec<u8>>,
    upper: Bound<Vec<u8>>,
    eq_unique: bool,
}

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

/// Gives back `created`, locks this scan's requests newly created.
fn release(exec: &Exec<'_>, created: Vec<NewLock>) -> Result<()> {
    let txn = exec.txn()?;
    for lock in created {
        txn.release_new(lock);
    }
    Ok(())
}

/// Whether `key` is below the range end `upper`.
fn below(upper: &Bound<Vec<u8>>, key: &[u8]) -> bool {
    match upper {
        Bound::Unbounded => true,
        Bound::Included(u) => key <= u.as_slice(),
        Bound::Excluded(u) => key < u.as_slice(),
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
    let rr = exec.st.txn_isolation != IsolationLevel::ReadCommitted;
    let own = exec.txn()?.id();
    let table = exec.tree(def)?;
    let types: Vec<DataType> = def.columns.iter().map(|c| c.ty.clone()).collect();
    let s = match access {
        Access::Full => Scanned {
            secondary: None,
            lower: Bound::Unbounded,
            upper: Bound::Unbounded,
            eq_unique: false,
        },
        Access::Primary {
            lower,
            upper,
            eq_unique,
        } => Scanned {
            secondary: None,
            lower: lower.clone(),
            upper: upper.clone(),
            eq_unique: *eq_unique,
        },
        Access::Secondary {
            index,
            lower,
            upper,
            eq_unique,
        } => {
            let idx = def.indexes.get(*index).ok_or_else(|| {
                Error::sql(1105, "Unknown error: locking scan on a missing index")
            })?;
            Scanned {
                secondary: Some((idx.clone(), open_tree(exec, idx)?)),
                lower: lower.clone(),
                upper: upper.clone(),
                eq_unique: *eq_unique,
            }
        }
    };
    let tree = match &s.secondary {
        Some((_, t)) => t,
        None => &table,
    };
    // The clustered key behind record `k` of the scanned tree (`None`: the
    // entry is gone) and where its implicit lock holder is found.
    let clustered = |k: &[u8]| -> Result<Option<Vec<u8>>> {
        match &s.secondary {
            None => Ok(Some(k.to_vec())),
            Some((_, t)) => Ok(t.get(k)?),
        }
    };
    let through_index = s.secondary.is_some();
    // The live row `k` (clustered key `ck`) leads to now: `None` if the row
    // is gone or delete-marked, or no longer matches the entry `k`.
    let live_row = |k: &[u8], ck: &[u8]| -> Result<Option<Vec<Value>>> {
        let Some(latest) = table.latest(ck)? else {
            return Ok(None);
        };
        if latest.deleted {
            return Ok(None);
        }
        let row = decode_row(&latest.row, &types)?;
        Ok(match &s.secondary {
            Some((idx, _)) if entry_key(idx, &row, ck) != k => None,
            _ => Some(row),
        })
    };

    let mut from = s.lower.clone();
    let mut found_live = false;
    loop {
        let next = first_key(tree, &from)?;
        let in_range = match &next {
            LockKey::Key(k) => below(&s.upper, k),
            LockKey::Supremum => false,
        };
        if !in_range {
            if !rr || (s.eq_unique && found_live) {
                return Ok(());
            }
            // Close the range: the gap before the first record after it.
            let (kind, ck) = match &next {
                _ if s.eq_unique => (LockKind::GapOnly, None),
                LockKey::Key(k) => (LockKind::NextKey, clustered(k)?),
                LockKey::Supremum => (LockKind::NextKey, None),
            };
            let imp = match &ck {
                Some(ck) => implicit(through_index, &table, ck),
                None => Implicit::None,
            };
            exec.lock_row(tree, next.clone(), mode, kind, wait, imp)?;
            // A key that entered the range before the gap was locked is
            // visited; then the range is closed again.
            if first_key(tree, &from)? == next {
                return Ok(());
            }
            continue;
        }
        let LockKey::Key(k) = next else {
            unreachable!("the supremum is never in range")
        };
        let Some(ck) = clustered(&k)? else {
            // Removed since `first_key` found it: look again.
            continue;
        };
        // InnoDB's unique-search optimization: a live row found by an
        // equality on a unique key is locked record-only.
        let kind = if !rr || (s.eq_unique && live_row(&k, &ck)?.is_some()) {
            LockKind::RecordOnly
        } else {
            LockKind::NextKey
        };
        // The locks this row's requests newly created: under READ
        // COMMITTED, the only ones a rejected row gives back (a lock the
        // transaction held before stays).
        let mut created: Vec<NewLock> = Vec::new();
        let entry = LockKey::Key(k.clone());
        let (mut granted, new) = exec.lock_row_new(
            tree,
            entry,
            mode,
            kind,
            wait,
            implicit(through_index, &table, &ck),
        )?;
        created.extend(new);
        if granted == Locked::Granted && through_index {
            let new;
            (granted, new) = exec.lock_row_new(
                &table,
                LockKey::Key(ck.clone()),
                mode,
                LockKind::RecordOnly,
                wait,
                Implicit::Record,
            )?;
            created.extend(new);
            if granted == Locked::Skipped && !rr {
                release(exec, created)?;
                from = Bound::Excluded(k);
                continue;
            }
        }
        if granted == Locked::Skipped {
            from = Bound::Excluded(k);
            continue;
        }
        // A key that entered the gap before `k` while we waited comes first.
        if first_key(tree, &from)? != LockKey::Key(k.clone()) {
            continue;
        }
        let row = live_row(&k, &ck)?;
        if row.is_none() && kind == LockKind::RecordOnly && rr {
            // It was live when looked at, and deleted before the lock was
            // granted: lock the gap before it too, as any other record.
            exec.lock_row(
                tree,
                LockKey::Key(k.clone()),
                mode,
                LockKind::NextKey,
                wait,
                implicit(through_index, &table, &ck),
            )?;
        }
        if let Some(row) = row {
            found_live = true;
            let wrote = || -> Result<bool> {
                Ok(own.is_some() && table.latest(&ck)?.map(|l| l.trx) == own)
            };
            if visit(exec, &ck, row)? == ScanStep::Reject && !rr && !wrote()? {
                release(exec, created)?;
            }
            if s.eq_unique {
                // At most one live row has these values.
                return Ok(());
            }
        }
        from = Bound::Excluded(k);
    }
}
