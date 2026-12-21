//! Row locks: InnoDB's lock system, in memory only (nothing is logged; a
//! restart starts with no locks).
//!
//! # Lock objects
//!
//! A lock is on one index record of one tree, or on the gap before it,
//! named by `(tree meta page, LockKey)`. `LockKey::Supremum` is the tree's
//! pseudo-record after its last key: its record part is never locked, so a
//! next-key lock on it is a lock on the gap after the last key, and a
//! record-only lock on it locks nothing.
//!
//! A lock has a mode (`LockMode`, S or X) and a kind (`LockKind`): next-key
//! (record and the gap before it), record-only, gap-only, or
//! insert-intention (a gap kind used only by inserts).
//!
//! # Compatibility (InnoDB's matrix)
//!
//! Between two owners (an owner never conflicts with itself):
//!
//! - record parts conflict S/X as usual;
//! - gap parts (gap-only and the gap of next-key, S or X) never conflict
//!   with each other;
//! - an insert-intention request conflicts with the other owners' gap and
//!   next-key locks on the key;
//! - nothing conflicts with an insert-intention lock. A granted one blocks
//!   nothing, so it is never kept: an insert-intention entry exists only
//!   while it waits, and is removed as its waiter returns.
//!
//! A request already covered by a granted lock of the same owner on the
//! key (a mode at least as strong, and every part the request needs) is
//! granted with no new entry.
//!
//! # Queues and waits
//!
//! Each `(tree, key)` has a queue of requests in arrival order, granted or
//! waiting. A new request must wait if it conflicts with any other owner's
//! entry, granted *or waiting* (FIFO: it queues behind an earlier waiter it
//! conflicts with). A waiting request is granted once it conflicts with no
//! other owner's granted entry anywhere in the queue and no other owner's
//! waiting entry before it. The queues are therefore the wait-for relation:
//! a waiter waits for the owners of exactly those entries.
//!
//! A waiter sleeps on the lock system's condition variable (one for all
//! waits; every change that may grant a request wakes them all) until it is
//! granted, its request is removed by another thread, or its timeout
//! passes. On timeout its request is removed and the waiters behind it are
//! re-examined.
//!
//! A thread that removes another thread's waiting request records an
//! *outcome* for it (`Table::outcomes`, by request id) before waking the
//! waiters; the waiter, finding its entry gone, returns what the outcome
//! says (`Outcome::result`): `Deadlock`, or `Moved` (its record was
//! removed: the caller re-runs the request from the start). A
//! waiting request dropped with no outcome (`release_all` of its owner from
//! another thread, which the transaction API never does) ends its wait as
//! a timeout would; it never panics.
//!
//! # Implicit locks
//!
//! A write takes no lock entry: the record it wrote is implicitly X-locked
//! by its transaction while that is active (InnoDB's implicit locks). A
//! request says where the holder is found (`Implicit`): the latest
//! version's writer of the locked record, or for a secondary entry, of its
//! clustered record. `Txn::lock` reads that writer's id under the tree's
//! shared latch (the clustered tree's, then the index's, for a secondary
//! entry) and, still under it, `convert_implicit` asks the transaction
//! system (its mutex taken inside the lock-system mutex) for the id's
//! owner. If the id is active, still holds its locks, and is not the
//! requester's, the owner is given a granted X record-only entry (unless
//! it has one covering it). Removal (`on_remove`) runs under the tree's
//! exclusive latch, so a record is never converted after it is gone. The
//! latch is then released and the request queues as usual.
//! Commit and rollback take the id out of `active` (or mark it as holding
//! no locks: `abandon`, a failed rollback) before `release_all`, so a lock
//! is never made in the name of an owner that has already released.
//! After a grant, `Txn::lock` reads the writer again and requests again if
//! it is now another active transaction.
//!
//! # Inheritance
//!
//! A gap is "the gap before key K", so gap locks follow the records:
//!
//! - **Removal** (`on_remove`: a rollback deleting an insert, purge): every
//!   entry on the removed key except insert-intention ones, granted or
//!   waiting, becomes a granted gap-only entry of the same mode and owner
//!   on the next key (or the supremum), InnoDB's `lock_rec_inherit_to_gap`.
//!   The removed key's waiters wake with `Moved` and re-run their request.
//!   This is how two waiters for S on a rolled-back insert both end up
//!   holding S gap locks there (the classic insert deadlock). The new
//!   granted entries may close a cycle through a waiter on the next key
//!   that no new wait would detect, so `on_remove` searches from those
//!   waiters too.
//! - **Insert** (`on_insert`): a key inserted before N gets a gap-only copy
//!   of the gap locks granted on N.
//!
//! # Deadlocks
//!
//! The wait-for graph is over owners: a waiting entry's owner waits for the
//! owners of the entries that block it (above). When a request is about to
//! wait, its entry is queued and a depth-first search looks for a cycle
//! through its owner (any cycle the new wait closes passes through it). On
//! a cycle, the victim is the member with the lowest *weight*, its undo
//! records (the count a `Txn` shares through `set_weight_source`) plus its
//! granted locks; the requester on a tie. If the victim is the requester,
//! its entry is removed and `lock` returns `Deadlock` at once. Otherwise
//! the victim's waiting entry is removed with outcome `Deadlock` and its
//! waiter woken; the search runs again (the new wait may close another
//! cycle) until none is left, and the requester then waits as usual.
//!
//! The lock system never releases a victim's locks: its `lock` call
//! returns `Deadlock`, and the caller rolls the transaction back from its
//! own thread, which releases them.
//!
//! # Owners
//!
//! Locks belong to a lock owner, an id handed out by `LockSys::new_owner`
//! (every `Txn` takes one at `begin`): not the transaction id, which only
//! writing transactions get. Each owner's set of keys with entries is kept,
//! so `release_all` (commit, rollback, abandon, drop) touches only those.
//!
//! # Latches
//!
//! A row-lock wait must never happen while the thread holds a tree latch:
//! the waiter would block the lock holder's tree access, a deadlock no
//! lock-level detection can see. Every tree-latch guard is a `Latched`,
//! which counts itself in the thread-local `LATCHES_HELD`, and a request
//! that may wait `debug_assert!`s the count is zero.
//!
//! The checkpoint gate an `Mtr` holds is counted the same way, so a
//! request that may wait inside an mtr trips the check too.
//!
//! # Locking
//!
//! The lock-system mutex (`LockSys::table`) may be taken under a tree
//! latch (a request that cannot wait, a release). While it is held nothing
//! is acquired except the transaction-system mutex (never the reverse), and
//! it is never held across a wait other than its own condition-variable
//! wait, which releases it.

use std::cell::Cell;
use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use crate::btree::BTree;
use crate::error::{Error, Result};
use crate::page::PageId;

/// A lock's mode.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum LockMode {
    Shared,
    Exclusive,
}

/// What part of a record a lock covers (see the module docs).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum LockKind {
    /// The record and the gap before it.
    NextKey,
    /// The record only.
    RecordOnly,
    /// The gap before the record only.
    GapOnly,
    /// An insert's intention to insert into the gap before the record.
    InsertIntention,
}

/// The record a lock is on, within its tree.
#[derive(Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum LockKey {
    /// An index record, by its full key bytes.
    Key(Vec<u8>),
    /// The pseudo-record after the tree's last key (its gap only).
    Supremum,
}

/// What a request does when it can't be granted at once.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LockWait {
    /// Wait at most this long, then fail with `LockWaitTimeout`.
    Wait(Duration),
    /// Fail with `LockNotAvailable`.
    NoWait,
    /// Return `Locked::Skipped`.
    SkipLocked,
}

/// The result of a lock request that did not fail.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Locked {
    Granted,
    /// Not granted at once under `LockWait::SkipLocked`: nothing was taken.
    Skipped,
}

thread_local! {
    /// How many tree latches this thread holds (see the module docs).
    static LATCHES_HELD: Cell<usize> = const { Cell::new(0) };
}

/// The number of tree-latch guards this thread holds.
pub(crate) fn latches_held() -> usize {
    LATCHES_HELD.with(Cell::get)
}

/// A tree-latch guard, counted in this thread's `LATCHES_HELD` for its
/// life.
pub(crate) struct Latched<G> {
    _guard: G,
}

impl<G> Latched<G> {
    pub(crate) fn new(guard: G) -> Latched<G> {
        LATCHES_HELD.with(|n| n.set(n.get() + 1));
        Latched { _guard: guard }
    }
}

impl<G> Drop for Latched<G> {
    fn drop(&mut self) {
        LATCHES_HELD.with(|n| n.set(n.get() - 1));
    }
}

/// A lock's identity: the tree's meta page and the record.
type Rec = (PageId, LockKey);

/// One entry of a record's queue.
#[derive(Clone, Copy, Debug)]
struct Request {
    /// Unique among all requests, so a waiter can find its own entry.
    id: u64,
    owner: u64,
    mode: LockMode,
    kind: LockKind,
    granted: bool,
    /// A thread is in `wait` for this request (queued waiting, and its
    /// waiter has not yet returned): whoever removes it records an outcome.
    waited: bool,
}

/// The lock table, behind `LockSys::table`.
#[derive(Default)]
struct Table {
    /// Each record's requests in arrival order. No queue is empty.
    queues: HashMap<Rec, Vec<Request>>,
    /// For each owner, the records where it has at least one entry.
    held: HashMap<u64, HashSet<Rec>>,
    /// How a waiting request removed by another thread ended, by request
    /// id: set as the entry is removed, taken by its waiter.
    outcomes: HashMap<u64, Outcome>,
    /// Each owner's undo-record count, for its deadlock weight (an owner
    /// without one counts 0).
    undo: HashMap<u64, Arc<AtomicU64>>,
    next_owner: u64,
    next_request: u64,
}

/// Why a waiting request was removed by a thread other than its waiter's
/// (see the module docs).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Outcome {
    /// Its owner was chosen as a deadlock victim.
    Deadlock,
    /// Its record was physically removed (`LockSys::on_remove`): the
    /// request became a granted gap lock on the next record, and the
    /// caller re-runs its request from the start.
    Moved,
}

impl Outcome {
    /// What the waiter's `request` call returns (`None`: re-run it).
    fn result(self) -> Result<Option<Locked>> {
        match self {
            Outcome::Deadlock => Err(Error::Deadlock),
            Outcome::Moved => Ok(None),
        }
    }
}

/// Where a lock request's record may be implicitly X-locked by the active
/// transaction that last wrote it (see the module docs).
#[derive(Clone, Copy)]
pub enum Implicit<'a> {
    /// No implicit lock to check (a gap, an insert-intention request, a
    /// tree whose records carry no writer).
    None,
    /// The locked tree is versioned: the holder is the latest version's
    /// writer at the locked key.
    Record,
    /// The locked tree is a secondary index: the holder is the latest
    /// version's writer of the clustered record `key` in `tree`.
    Clustered { tree: &'a BTree, key: &'a [u8] },
}

/// The pool's lock system (see the module docs).
#[derive(Default)]
pub(crate) struct LockSys {
    table: Mutex<Table>,
    /// Signalled whenever a waiting request may have been granted.
    changed: Condvar,
}

/// Whether `kind` locks the record itself (never on the supremum).
fn has_record(kind: LockKind, supremum: bool) -> bool {
    !supremum && matches!(kind, LockKind::NextKey | LockKind::RecordOnly)
}

/// Whether `kind` is a gap lock that blocks inserts.
fn has_gap(kind: LockKind) -> bool {
    matches!(kind, LockKind::NextKey | LockKind::GapOnly)
}

/// Whether a request of `mode`/`kind` must wait for `other`, an entry of
/// another owner on the same record (granted or waiting: the rule is the
/// same).
fn conflicts(mode: LockMode, kind: LockKind, other: &Request, supremum: bool) -> bool {
    if kind == LockKind::InsertIntention {
        return has_gap(other.kind);
    }
    if other.kind == LockKind::InsertIntention {
        return false;
    }
    has_record(kind, supremum)
        && has_record(other.kind, supremum)
        && (mode == LockMode::Exclusive || other.mode == LockMode::Exclusive)
}

/// Whether `held`, a granted entry of the requester, makes a request of
/// `mode`/`kind` redundant.
fn covers(held: &Request, mode: LockMode, kind: LockKind, supremum: bool) -> bool {
    held.granted
        && kind != LockKind::InsertIntention
        && held.kind != LockKind::InsertIntention
        && (held.mode == LockMode::Exclusive || mode == LockMode::Shared)
        && (!has_record(kind, supremum) || has_record(held.kind, supremum))
        && (!has_gap(kind) || has_gap(held.kind))
}

impl Table {
    /// Appends an entry to `rec`'s queue; returns its request id.
    fn push(
        &mut self,
        rec: &Rec,
        owner: u64,
        mode: LockMode,
        kind: LockKind,
        granted: bool,
    ) -> u64 {
        self.next_request += 1;
        let id = self.next_request;
        self.queues.entry(rec.clone()).or_default().push(Request {
            id,
            owner,
            mode,
            kind,
            granted,
            waited: !granted,
        });
        self.held.entry(owner).or_default().insert(rec.clone());
        id
    }

    /// The entry with request id `id` in `rec`'s queue.
    fn find(&self, rec: &Rec, id: u64) -> Option<&Request> {
        self.queues.get(rec)?.iter().find(|r| r.id == id)
    }

    /// Whether `owner` holds a granted entry on `rec` covering a request
    /// of `mode`/`kind`.
    fn covered(&self, rec: &Rec, owner: u64, mode: LockMode, kind: LockKind) -> bool {
        let supremum = rec.1 == LockKey::Supremum;
        self.queues.get(rec).is_some_and(|q| {
            q.iter()
                .any(|r| r.owner == owner && covers(r, mode, kind, supremum))
        })
    }

    /// Whether a request of `owner` for `mode`/`kind` on `rec` conflicts
    /// with another owner's entry there, granted or waiting (FIFO).
    fn must_wait(&self, rec: &Rec, owner: u64, mode: LockMode, kind: LockKind) -> bool {
        let supremum = rec.1 == LockKey::Supremum;
        self.queues.get(rec).is_some_and(|q| {
            q.iter()
                .any(|r| r.owner != owner && conflicts(mode, kind, r, supremum))
        })
    }

    /// Gives `owner` a granted `mode`/`kind` entry on `rec` unless one it
    /// holds covers it. Never waits: whatever it conflicts with stays
    /// granted (implicit-lock conversion, inheritance).
    fn add_granted(&mut self, rec: &Rec, owner: u64, mode: LockMode, kind: LockKind) {
        if !self.covered(rec, owner, mode, kind) {
            self.push(rec, owner, mode, kind, true);
        }
    }

    /// Breaks every deadlock cycle through an owner waiting on `rec`, each
    /// time withdrawing the lightest member's waits (outcome `Deadlock`).
    /// For a change that adds granted entries in front of existing waiters
    /// (`on_remove`), which no new wait's detection would see. Returns
    /// whether it withdrew anything.
    fn break_cycles(&mut self, rec: &Rec) -> bool {
        let mut waiters: Vec<u64> = Vec::new();
        for r in self.queues.get(rec).into_iter().flatten() {
            if !r.granted && !waiters.contains(&r.owner) {
                waiters.push(r.owner);
            }
        }
        let mut any = false;
        for w in waiters {
            while let Some(cycle) = self.find_cycle(w) {
                let victim = self.victim(&cycle);
                self.withdraw_waits(victim, Outcome::Deadlock);
                any = true;
            }
        }
        any
    }

    /// Removes the entries of `rec`'s queue that `remove` selects, keeping
    /// `held` in step; then grants the waiters that unblocked. Returns
    /// whether any waiter was granted.
    fn remove_where(&mut self, rec: &Rec, remove: impl Fn(&Request) -> bool) -> bool {
        let Some(queue) = self.queues.get_mut(rec) else {
            return false;
        };
        let mut owners = Vec::new();
        queue.retain(|r| {
            if remove(r) {
                owners.push(r.owner);
                false
            } else {
                true
            }
        });
        let queue_empty = queue.is_empty();
        for owner in owners {
            let still = self
                .queues
                .get(rec)
                .is_some_and(|q| q.iter().any(|r| r.owner == owner));
            if !still && let Some(set) = self.held.get_mut(&owner) {
                set.remove(rec);
                if set.is_empty() {
                    self.held.remove(&owner);
                }
            }
        }
        if queue_empty {
            self.queues.remove(rec);
            return false;
        }
        self.grant(rec)
    }

    /// Grants, in queue order, every waiting entry of `rec` that conflicts
    /// with no other owner's granted entry and no other owner's earlier
    /// waiting one. Returns whether any was granted.
    fn grant(&mut self, rec: &Rec) -> bool {
        let supremum = rec.1 == LockKey::Supremum;
        let Some(queue) = self.queues.get_mut(rec) else {
            return false;
        };
        let mut any = false;
        for i in 0..queue.len() {
            let r = queue[i];
            if r.granted {
                continue;
            }
            let blocked = queue.iter().enumerate().any(|(j, o)| {
                o.owner != r.owner && (o.granted || j < i) && conflicts(r.mode, r.kind, o, supremum)
            });
            if !blocked {
                queue[i].granted = true;
                any = true;
            }
        }
        any
    }

    /// `owner`'s waiting entries, with their records.
    fn waits_of(&self, owner: u64) -> Vec<(Rec, Request)> {
        let Some(recs) = self.held.get(&owner) else {
            return Vec::new();
        };
        recs.iter()
            .flat_map(|rec| {
                self.queues[rec]
                    .iter()
                    .filter(|r| r.owner == owner && !r.granted)
                    .map(move |r| (rec.clone(), *r))
            })
            .collect()
    }

    /// The owners `owner` waits for: those of the entries its waiting
    /// entries conflict with, granted or before them in their queue (the
    /// rule `grant` applies).
    fn waits_for(&self, owner: u64) -> Vec<u64> {
        let mut out = Vec::new();
        for (rec, w) in self.waits_of(owner) {
            let supremum = rec.1 == LockKey::Supremum;
            let queue = &self.queues[&rec];
            let at = queue
                .iter()
                .position(|r| r.id == w.id)
                .expect("a waiting entry is in its queue");
            for (j, o) in queue.iter().enumerate() {
                if o.owner != owner
                    && (o.granted || j < at)
                    && conflicts(w.mode, w.kind, o, supremum)
                    && !out.contains(&o.owner)
                {
                    out.push(o.owner);
                }
            }
        }
        out
    }

    /// A cycle of the wait-for graph through `start`, as the owners on it
    /// from `start` on; `None` if there is none. A depth-first search: an
    /// owner whose successors were all searched is not searched again (no
    /// path from it leads back to `start`).
    fn find_cycle(&self, start: u64) -> Option<Vec<u64>> {
        let mut path = vec![start];
        let mut seen = HashSet::from([start]);
        let mut todo = vec![self.waits_for(start)];
        while let Some(next) = todo.last_mut() {
            match next.pop() {
                None => {
                    todo.pop();
                    path.pop();
                }
                Some(o) if o == start => return Some(path),
                Some(o) => {
                    if seen.insert(o) {
                        path.push(o);
                        todo.push(self.waits_for(o));
                    }
                }
            }
        }
        None
    }

    /// `owner`'s deadlock weight: its undo records plus its granted locks.
    fn weight(&self, owner: u64) -> u64 {
        let undo = self
            .undo
            .get(&owner)
            .map_or(0, |n| n.load(Ordering::Relaxed));
        let locks = self.held.get(&owner).map_or(0, |recs| {
            recs.iter()
                .map(|rec| {
                    let q = &self.queues[rec];
                    q.iter().filter(|r| r.owner == owner && r.granted).count()
                })
                .sum::<usize>()
        });
        undo + locks as u64
    }

    /// The victim of `cycle`, whose first member is the requester: the
    /// lightest member, the requester on a tie.
    fn victim(&self, cycle: &[u64]) -> u64 {
        let requester = cycle[0];
        cycle
            .iter()
            .copied()
            .min_by_key(|&o| (self.weight(o), o != requester))
            .expect("a cycle has members")
    }

    /// Removes `owner`'s waiting entries, recording `outcome` for their
    /// waiters, and grants what that unblocked.
    fn withdraw_waits(&mut self, owner: u64, outcome: Outcome) {
        for (rec, w) in self.waits_of(owner) {
            self.outcomes.insert(w.id, outcome);
            self.remove_where(&rec, |r| r.id == w.id);
        }
    }
}

impl LockSys {
    fn table(&self) -> MutexGuard<'_, Table> {
        self.table.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// A new lock-owner id.
    pub(crate) fn new_owner(&self) -> u64 {
        let mut t = self.table();
        t.next_owner += 1;
        t.next_owner
    }

    /// Gives `owner` its undo-record count, read for its deadlock weight
    /// (see the module docs) until `release_all(owner)`.
    pub(crate) fn set_weight_source(&self, owner: u64, undo: Arc<AtomicU64>) {
        self.table().undo.insert(owner, undo);
    }

    /// Requests a lock for `owner` on `key` of the tree with meta page
    /// `tree`, as `request` with no implicit holder, re-running it if its
    /// record is removed while it waits (`Outcome::Moved`). For tests:
    /// `Txn::lock` calls `request`.
    #[cfg(test)]
    pub(crate) fn lock(
        &self,
        owner: u64,
        tree: PageId,
        key: LockKey,
        mode: LockMode,
        kind: LockKind,
        wait: LockWait,
    ) -> Result<Locked> {
        loop {
            if let Some(r) = self.request(owner, tree, key.clone(), mode, kind, wait)? {
                return Ok(r);
            }
        }
    }

    /// Implicit to explicit (see the module docs): if `holder` (called
    /// under the lock-system mutex, so it may take the transaction-system
    /// mutex) names an owner other than `requester`, that owner gets a
    /// granted X record-only lock on `key` of `tree`, unless it holds one
    /// covering it. The check and the creation are one hold of the table,
    /// so an owner that has released its locks never gets one. Called
    /// under the tree latch the holder was read under, so the record cannot
    /// be removed (`on_remove`, under the exclusive latch) in between.
    pub(crate) fn convert_implicit(
        &self,
        requester: u64,
        tree: PageId,
        key: &[u8],
        holder: &dyn Fn() -> Option<u64>,
    ) {
        let mut t = self.table();
        if let Some(h) = holder()
            && h != requester
        {
            let rec = (tree, LockKey::Key(key.to_vec()));
            t.add_granted(&rec, h, LockMode::Exclusive, LockKind::RecordOnly);
        }
    }

    /// Requests a lock for `owner` on `key` of the tree with meta page
    /// `tree`. Granted at once if covered by a lock `owner`
    /// holds or if it conflicts with no other owner's entry; otherwise
    /// `wait` decides. Before waiting it runs deadlock detection:
    /// `Deadlock` if `owner` is the victim, now or later while it waits.
    /// `Ok(None)`: the record was removed while the request waited
    /// (`on_remove`); the caller re-runs it from the start.
    ///
    /// A request that may wait must come with no tree latch held (checked
    /// in debug builds even when it is granted at once, so a test catches
    /// the mistake without needing the contention). `Txn::lock_new` uses
    /// `request_entry`.
    #[cfg(test)]
    pub(crate) fn request(
        &self,
        owner: u64,
        tree: PageId,
        key: LockKey,
        mode: LockMode,
        kind: LockKind,
        wait: LockWait,
    ) -> Result<Option<Locked>> {
        Ok(self
            .request_entry(owner, tree, key, mode, kind, wait)?
            .map(|(r, _)| r))
    }

    /// `request`, also returning the id of the entry a grant created:
    /// `None` when a lock `owner` already held covered the request (or for
    /// an insert-intention request, which keeps no entry). The id names
    /// that entry only (`release_entry`).
    pub(crate) fn request_entry(
        &self,
        owner: u64,
        tree: PageId,
        key: LockKey,
        mode: LockMode,
        kind: LockKind,
        wait: LockWait,
    ) -> Result<Option<(Locked, Option<u64>)>> {
        if let LockWait::Wait(_) = wait {
            debug_assert_eq!(
                latches_held(),
                0,
                "a row-lock request that may wait is made with a tree latch or mtr held"
            );
        }
        let supremum = key == LockKey::Supremum;
        if supremum && kind == LockKind::RecordOnly {
            // The supremum has no record part: this locks nothing.
            return Ok(Some((Locked::Granted, None)));
        }
        let rec = (tree, key);
        let mut t = self.table();
        if t.covered(&rec, owner, mode, kind) {
            return Ok(Some((Locked::Granted, None)));
        }
        if !t.must_wait(&rec, owner, mode, kind) {
            // A granted insert-intention lock blocks nothing: not kept.
            let id =
                (kind != LockKind::InsertIntention).then(|| t.push(&rec, owner, mode, kind, true));
            return Ok(Some((Locked::Granted, id)));
        }
        let timeout = match wait {
            LockWait::NoWait => return Err(Error::LockNotAvailable),
            LockWait::SkipLocked => return Ok(Some((Locked::Skipped, None))),
            LockWait::Wait(d) => d,
        };
        let id = t.push(&rec, owner, mode, kind, false);
        // Break every cycle the new wait closes. Each round removes a
        // victim's waiting entry, so it ends.
        while let Some(cycle) = t.find_cycle(owner) {
            let victim = t.victim(&cycle);
            if victim == owner {
                if t.remove_where(&rec, |r| r.id == id) {
                    self.changed.notify_all();
                }
                return Err(Error::Deadlock);
            }
            t.withdraw_waits(victim, Outcome::Deadlock);
            // The victim's waiter must wake, whether or not that granted
            // anything.
            self.changed.notify_all();
        }
        let deadline = Instant::now().checked_add(timeout);
        let kept = kind != LockKind::InsertIntention;
        Ok(self
            .wait(t, &rec, id, kind, deadline)?
            .map(|r| (r, (kept && r == Locked::Granted).then_some(id))))
    }

    /// Waits until request `id`, queued waiting on `rec`, is granted, is
    /// removed by another thread (its outcome then decides; `Ok(None)`:
    /// re-run the request), or `deadline` passes (`None`: no deadline).
    fn wait(
        &self,
        mut t: MutexGuard<'_, Table>,
        rec: &Rec,
        id: u64,
        kind: LockKind,
        deadline: Option<Instant>,
    ) -> Result<Option<Locked>> {
        loop {
            let Some(granted) = t.find(rec, id).map(|r| r.granted) else {
                // Removed by another thread. With no outcome, the owner's
                // entries were dropped by `release_all` (its transaction is
                // ending): the wait ends unanswered, as on a timeout.
                return match t.outcomes.remove(&id) {
                    Some(outcome) => outcome.result(),
                    None => Err(Error::LockWaitTimeout),
                };
            };
            if granted {
                if kind == LockKind::InsertIntention {
                    if t.remove_where(rec, |r| r.id == id) {
                        self.changed.notify_all();
                    }
                } else if let Some(r) = t
                    .queues
                    .get_mut(rec)
                    .and_then(|q| q.iter_mut().find(|r| r.id == id))
                {
                    r.waited = false;
                }
                return Ok(Some(Locked::Granted));
            }
            let now = Instant::now();
            t = match deadline {
                Some(deadline) if now >= deadline => {
                    if t.remove_where(rec, |r| r.id == id) {
                        self.changed.notify_all();
                    }
                    return Err(Error::LockWaitTimeout);
                }
                Some(deadline) => {
                    self.changed
                        .wait_timeout(t, deadline - now)
                        .unwrap_or_else(PoisonError::into_inner)
                        .0
                }
                None => self.changed.wait(t).unwrap_or_else(PoisonError::into_inner),
            };
        }
    }

    /// Whether `owner`'s insert into the gap before `n` of `tree` is
    /// blocked, asked under the tree's exclusive latch without waiting
    /// (`BTree::try_insert_*`): another owner has an entry on `n`, granted
    /// or waiting, that an insert-intention request conflicts with (as
    /// `request` decides it), and `owner` holds no granted
    /// insert-intention lock on `n`. As a granted insert-intention entry
    /// is removed when its waiter returns, the exemption only covers a
    /// grant not yet returned; it never outlives the wait, so an old one
    /// can't let an insert through a gap whose next record has changed.
    pub(crate) fn insert_blocked(&self, owner: u64, tree: PageId, n: &LockKey) -> bool {
        let rec = (tree, n.clone());
        let t = self.table();
        let (x, ii) = (LockMode::Exclusive, LockKind::InsertIntention);
        let own_ii = t.queues.get(&rec).is_some_and(|q| {
            q.iter()
                .any(|r| r.owner == owner && r.granted && r.kind == ii)
        });
        !own_ii && t.must_wait(&rec, owner, x, ii)
    }

    /// Whether `owner` holds a granted lock on `key` of `tree` covering a
    /// `mode`/`kind` request (for `BTree::try_insert_version`: an X lock on
    /// a delete-marked record).
    pub(crate) fn holds(
        &self,
        owner: u64,
        tree: PageId,
        key: &LockKey,
        mode: LockMode,
        kind: LockKind,
    ) -> bool {
        self.table()
            .covered(&(tree, key.clone()), owner, mode, kind)
    }

    /// Inheritance on physical removal (see the module docs): every entry
    /// on `removed` of `tree` except insert-intention ones, granted or
    /// waiting, becomes a granted gap-only lock of the same mode and owner
    /// on `next` (the record after it, or the supremum); `removed`'s queue
    /// is emptied and its waiters woken with `Moved`. Cycles the new gap
    /// locks close through `next`'s waiters are broken. Called under the
    /// tree's exclusive latch, once the removal has committed.
    pub(crate) fn on_remove(&self, tree: PageId, removed: &[u8], next: &LockKey) {
        let rec = (tree, LockKey::Key(removed.to_vec()));
        let to = (tree, next.clone());
        let mut t = self.table();
        let Some(queue) = t.queues.get(&rec).cloned() else {
            return;
        };
        let mut woke = false;
        for r in &queue {
            if r.waited {
                t.outcomes.insert(r.id, Outcome::Moved);
                woke = true;
            }
            if r.kind != LockKind::InsertIntention {
                t.add_granted(&to, r.owner, r.mode, LockKind::GapOnly);
            }
        }
        t.remove_where(&rec, |_| true);
        woke |= t.break_cycles(&to);
        if woke {
            self.changed.notify_all();
        }
    }

    /// Inheritance on insert (see the module docs): `k`, inserted into the
    /// gap before `n` of `tree`, gets a granted gap-only copy of every
    /// granted lock with a gap part on `n` (only the inserter's can be
    /// there: another owner's would have blocked its insert intention).
    /// Called by `BTree::try_insert_*` under the tree's exclusive latch,
    /// once the insert has committed.
    pub(crate) fn on_insert(&self, tree: PageId, k: &[u8], n: &LockKey) {
        let from = (tree, n.clone());
        let to = (tree, LockKey::Key(k.to_vec()));
        let mut t = self.table();
        let Some(queue) = t.queues.get(&from).cloned() else {
            return;
        };
        for r in queue.iter().filter(|r| r.granted && has_gap(r.kind)) {
            t.add_granted(&to, r.owner, r.mode, LockKind::GapOnly);
        }
    }

    /// Drops `owner`'s granted entry `id` on `key` of `tree`, one that
    /// `request_entry` created, if it is still there (a removal of its
    /// record may have moved it to the next record as a gap lock, which
    /// stays), then grants what that unblocked.
    pub(crate) fn release_entry(&self, owner: u64, tree: PageId, key: &LockKey, id: u64) {
        let rec = (tree, key.clone());
        let mut t = self.table();
        if t.remove_where(&rec, |r| r.id == id && r.owner == owner && r.granted) {
            self.changed.notify_all();
        }
    }

    /// Drops `owner`'s granted record-only and next-key locks on `key` of
    /// `tree` (READ COMMITTED's early release), then grants what that
    /// unblocked.
    pub(crate) fn unlock_record(&self, owner: u64, tree: PageId, key: &[u8]) {
        let rec = (tree, LockKey::Key(key.to_vec()));
        let mut t = self.table();
        let woke = t.remove_where(&rec, |r| {
            r.owner == owner
                && r.granted
                && matches!(r.kind, LockKind::NextKey | LockKind::RecordOnly)
        });
        if woke {
            self.changed.notify_all();
        }
    }

    /// Drops every entry of `owner` and forgets its weight source, then
    /// grants what that unblocked. Called as the owner's transaction ends,
    /// so from its own thread, never while it waits; called from another
    /// thread during a wait, it ends that wait (see `wait`).
    pub(crate) fn release_all(&self, owner: u64) {
        let mut t = self.table();
        t.undo.remove(&owner);
        let mut woke = !t.waits_of(owner).is_empty();
        let Some(recs) = t.held.remove(&owner) else {
            return;
        };
        for rec in recs {
            woke |= t.remove_where(&rec, |r| r.owner == owner);
        }
        if woke {
            self.changed.notify_all();
        }
    }

    /// The number of entries, granted or waiting, in the whole table.
    pub(crate) fn lock_count(&self) -> usize {
        self.table().queues.values().map(Vec::len).sum()
    }
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, RwLock};
    use std::thread;
    use std::time::{Duration, Instant};

    use super::*;

    const TREE: PageId = PageId(7);
    const LONG: LockWait = LockWait::Wait(Duration::from_secs(2));

    use LockKind::{GapOnly, InsertIntention, NextKey, RecordOnly};
    use LockMode::{Exclusive, Shared};

    fn k(s: &str) -> LockKey {
        LockKey::Key(s.as_bytes().to_vec())
    }

    fn try_lock(sys: &LockSys, owner: u64, key: &str, mode: LockMode, kind: LockKind) -> bool {
        match sys.lock(owner, TREE, k(key), mode, kind, LockWait::NoWait) {
            Ok(Locked::Granted) => true,
            Err(Error::LockNotAvailable) => false,
            r => panic!("unexpected {r:?}"),
        }
    }

    /// Polls `f` until it holds, failing after 2 s.
    fn wait_until(f: impl Fn() -> bool) {
        let deadline = Instant::now() + Duration::from_secs(2);
        while !f() {
            assert!(Instant::now() < deadline, "condition not reached in 2 s");
            thread::sleep(Duration::from_millis(5));
        }
    }

    /// Starts a thread that requests `key` for `owner` with a wait of
    /// `wait`, returning the result and when it returned.
    fn spawn_lock(
        sys: &Arc<LockSys>,
        owner: u64,
        key: &str,
        mode: LockMode,
        kind: LockKind,
        wait: LockWait,
    ) -> thread::JoinHandle<(Result<Locked>, Instant)> {
        let sys = Arc::clone(sys);
        let key = k(key);
        thread::spawn(move || {
            let r = sys.lock(owner, TREE, key, mode, kind, wait);
            (r, Instant::now())
        })
    }

    #[test]
    fn compat_matrix() {
        let cols = [
            (Shared, NextKey),
            (Shared, RecordOnly),
            (Shared, GapOnly),
            (Shared, InsertIntention),
            (Exclusive, NextKey),
            (Exclusive, RecordOnly),
            (Exclusive, GapOnly),
            (Exclusive, InsertIntention),
        ];
        // Row: the lock held by A; column: B's request (same order as
        // `cols`); true: B must wait.
        let o = false;
        let x = true;
        let table = [
            ((Shared, NextKey), [o, o, o, x, x, x, o, x]),
            ((Shared, RecordOnly), [o, o, o, o, x, x, o, o]),
            ((Shared, GapOnly), [o, o, o, x, o, o, o, x]),
            ((Shared, InsertIntention), [o, o, o, o, o, o, o, o]),
            ((Exclusive, NextKey), [x, x, o, x, x, x, o, x]),
            ((Exclusive, RecordOnly), [x, x, o, o, x, x, o, o]),
            ((Exclusive, GapOnly), [o, o, o, x, o, o, o, x]),
            ((Exclusive, InsertIntention), [o, o, o, o, o, o, o, o]),
        ];
        for ((hm, hk), row) in table {
            for ((rm, rk), conflict) in cols.into_iter().zip(row) {
                let sys = LockSys::default();
                let (a, b) = (sys.new_owner(), sys.new_owner());
                assert!(try_lock(&sys, a, "k", hm, hk));
                assert_eq!(
                    try_lock(&sys, b, "k", rm, rk),
                    !conflict,
                    "held {hm:?} {hk:?}, requested {rm:?} {rk:?}"
                );
            }
        }
    }

    #[test]
    fn supremum_has_no_record_part() {
        let sys = LockSys::default();
        let (a, b) = (sys.new_owner(), sys.new_owner());
        let sup = |o, m, kind| sys.lock(o, TREE, LockKey::Supremum, m, kind, LockWait::NoWait);
        assert_eq!(sup(a, Exclusive, NextKey).unwrap(), Locked::Granted);
        assert_eq!(sup(b, Exclusive, NextKey).unwrap(), Locked::Granted);
        assert!(matches!(
            sup(b, Exclusive, InsertIntention),
            Err(Error::LockNotAvailable)
        ));
    }

    #[test]
    fn same_owner_never_conflicts() {
        let sys = LockSys::default();
        let a = sys.new_owner();
        assert!(try_lock(&sys, a, "k", Shared, NextKey));
        assert!(try_lock(&sys, a, "k", Exclusive, GapOnly));
        assert!(try_lock(&sys, a, "k", Exclusive, InsertIntention));
        assert!(try_lock(&sys, a, "k", Exclusive, NextKey));
        assert!(try_lock(&sys, a, "k", Exclusive, RecordOnly));
    }

    #[test]
    fn stronger_lock_covers_weaker() {
        let sys = LockSys::default();
        let a = sys.new_owner();
        assert!(try_lock(&sys, a, "k", Exclusive, NextKey));
        assert_eq!(sys.lock_count(), 1);
        for (m, kind) in [
            (Shared, RecordOnly),
            (Shared, GapOnly),
            (Shared, NextKey),
            (Exclusive, RecordOnly),
            (Exclusive, NextKey),
        ] {
            assert!(try_lock(&sys, a, "k", m, kind));
        }
        assert_eq!(sys.lock_count(), 1);
        // A weaker lock does not cover a stronger one.
        assert!(try_lock(&sys, a, "j", Shared, RecordOnly));
        assert!(try_lock(&sys, a, "j", Exclusive, RecordOnly));
        assert!(try_lock(&sys, a, "j", Exclusive, GapOnly));
        assert_eq!(sys.lock_count(), 4);
    }

    #[test]
    fn fifo_waiter_blocks_later_compatible_request() {
        let sys = Arc::new(LockSys::default());
        let (a, b, c) = (sys.new_owner(), sys.new_owner(), sys.new_owner());
        assert!(try_lock(&sys, a, "k", Shared, RecordOnly));
        let waiter = spawn_lock(&sys, b, "k", Exclusive, RecordOnly, LONG);
        wait_until(|| sys.lock_count() == 2);
        // Compatible with A's S, but behind B's waiting X.
        assert!(!try_lock(&sys, c, "k", Shared, RecordOnly));
        sys.release_all(a);
        assert_eq!(waiter.join().unwrap().0.unwrap(), Locked::Granted);
        assert!(!try_lock(&sys, c, "k", Shared, RecordOnly));
        sys.release_all(b);
        assert!(try_lock(&sys, c, "k", Shared, RecordOnly));
    }

    #[test]
    fn release_all_wakes_waiter() {
        let sys = Arc::new(LockSys::default());
        let (a, b) = (sys.new_owner(), sys.new_owner());
        assert!(try_lock(&sys, a, "k", Exclusive, NextKey));
        let waiter = spawn_lock(&sys, b, "k", Exclusive, NextKey, LONG);
        wait_until(|| sys.lock_count() == 2);
        let released = Instant::now();
        sys.release_all(a);
        let (r, at) = waiter.join().unwrap();
        assert_eq!(r.unwrap(), Locked::Granted);
        assert!(at.duration_since(released) < Duration::from_secs(1));
        assert_eq!(sys.lock_count(), 1);
    }

    #[test]
    fn wait_times_out() {
        let sys = LockSys::default();
        let (a, b) = (sys.new_owner(), sys.new_owner());
        assert!(try_lock(&sys, a, "k", Exclusive, RecordOnly));
        let start = Instant::now();
        let r = sys.lock(
            b,
            TREE,
            k("k"),
            Shared,
            RecordOnly,
            LockWait::Wait(Duration::from_millis(200)),
        );
        let took = start.elapsed();
        assert!(matches!(r, Err(Error::LockWaitTimeout)), "{r:?}");
        assert!(took >= Duration::from_millis(200), "{took:?}");
        assert!(took < Duration::from_secs(2), "{took:?}");
        // B's request is gone: only A's lock is left.
        assert_eq!(sys.lock_count(), 1);
        sys.release_all(a);
        assert_eq!(sys.lock_count(), 0);
    }

    #[test]
    fn timeout_regrants_waiters_behind() {
        let sys = Arc::new(LockSys::default());
        let (a, b, c) = (sys.new_owner(), sys.new_owner(), sys.new_owner());
        assert!(try_lock(&sys, a, "k", Shared, RecordOnly));
        // B's X, then C's S (compatible with A but behind B's X), queued in
        // one hold of the table mutex: C is queued before B can time out.
        let rec = (TREE, k("k"));
        let (b_id, c_id) = {
            let mut t = sys.table();
            let b_id = t.push(&rec, b, Exclusive, RecordOnly, false);
            (b_id, t.push(&rec, c, Shared, RecordOnly, false))
        };
        let now = Instant::now();
        let waiter = |id, deadline| {
            let (sys, rec) = (Arc::clone(&sys), rec.clone());
            thread::spawn(move || {
                let r = sys.wait(sys.table(), &rec, id, RecordOnly, Some(deadline));
                (r, Instant::now())
            })
        };
        let b_wait = waiter(b_id, now + Duration::from_millis(200));
        let c_wait = waiter(c_id, now + Duration::from_secs(2));
        let (rb, b_at) = b_wait.join().unwrap();
        assert!(matches!(rb, Err(Error::LockWaitTimeout)), "{rb:?}");
        let (rc, c_at) = c_wait.join().unwrap();
        assert_eq!(rc.unwrap(), Some(Locked::Granted));
        assert!(c_at.duration_since(b_at) < Duration::from_secs(1));
    }

    #[test]
    fn nowait_and_skip_locked() {
        let sys = LockSys::default();
        let (a, b) = (sys.new_owner(), sys.new_owner());
        assert!(try_lock(&sys, a, "k", Exclusive, RecordOnly));
        let r = sys.lock(b, TREE, k("k"), Shared, NextKey, LockWait::NoWait);
        assert!(matches!(r, Err(Error::LockNotAvailable)), "{r:?}");
        let r = sys.lock(b, TREE, k("k"), Shared, NextKey, LockWait::SkipLocked);
        assert_eq!(r.unwrap(), Locked::Skipped);
        // Grantable requests are granted under either policy.
        let r = sys.lock(b, TREE, k("j"), Shared, NextKey, LockWait::SkipLocked);
        assert_eq!(r.unwrap(), Locked::Granted);
        assert_eq!(sys.lock_count(), 2);
    }

    #[test]
    fn insert_intention_waits_for_gap_then_is_granted_on_release() {
        let sys = Arc::new(LockSys::default());
        let (a, b) = (sys.new_owner(), sys.new_owner());
        assert!(try_lock(&sys, a, "k", Shared, GapOnly));
        let waiter = spawn_lock(&sys, b, "k", Exclusive, InsertIntention, LONG);
        wait_until(|| sys.lock_count() == 2);
        let released = Instant::now();
        sys.release_all(a);
        let (r, at) = waiter.join().unwrap();
        assert_eq!(r.unwrap(), Locked::Granted);
        assert!(at.duration_since(released) < Duration::from_secs(1));
        // A granted insert-intention lock is not kept.
        assert_eq!(sys.lock_count(), 0);
    }

    #[test]
    fn granted_insert_intention_blocks_nothing() {
        let sys = LockSys::default();
        let (a, b) = (sys.new_owner(), sys.new_owner());
        assert!(try_lock(&sys, a, "k", Exclusive, InsertIntention));
        assert!(try_lock(&sys, b, "k", Shared, GapOnly));
        assert!(try_lock(&sys, b, "k", Exclusive, NextKey));
        assert!(try_lock(&sys, b, "k", Exclusive, InsertIntention));
    }

    #[test]
    fn unlock_record_releases_only_record_locks() {
        let sys = LockSys::default();
        let (a, b) = (sys.new_owner(), sys.new_owner());
        assert!(try_lock(&sys, a, "k", Shared, NextKey));
        assert!(try_lock(&sys, a, "k", Exclusive, GapOnly));
        assert!(try_lock(&sys, a, "j", Exclusive, RecordOnly));
        assert_eq!(sys.lock_count(), 3);
        sys.unlock_record(a, TREE, b"k");
        assert_eq!(sys.lock_count(), 2);
        // The record is free, the gap is still A's.
        assert!(try_lock(&sys, b, "k", Exclusive, RecordOnly));
        assert!(!try_lock(&sys, b, "k", Exclusive, InsertIntention));
        // Another key's lock is untouched.
        assert!(!try_lock(&sys, b, "j", Shared, RecordOnly));
        // Another tree's key of the same bytes is untouched.
        let other = PageId(8);
        assert_eq!(
            sys.lock(a, other, k("k"), Exclusive, RecordOnly, LockWait::NoWait)
                .unwrap(),
            Locked::Granted
        );
        sys.unlock_record(a, TREE, b"k");
        let r = sys.lock(b, other, k("k"), Shared, RecordOnly, LockWait::NoWait);
        assert!(matches!(r, Err(Error::LockNotAvailable)), "{r:?}");
    }

    #[test]
    fn request_entry_reports_new_entries_only() {
        let sys = LockSys::default();
        let (a, b) = (sys.new_owner(), sys.new_owner());
        let req = |mode, kind| {
            sys.request_entry(a, TREE, k("k"), mode, kind, LockWait::NoWait)
                .unwrap()
                .unwrap()
        };
        // A new entry, then requests it covers: no new entry.
        let (r, s_id) = req(Shared, RecordOnly);
        assert_eq!(r, Locked::Granted);
        let s_id = s_id.expect("a new entry");
        assert_eq!(req(Shared, RecordOnly), (Locked::Granted, None));
        // A stronger request is a new entry beside the old one.
        let (_, x_id) = req(Exclusive, RecordOnly);
        let x_id = x_id.expect("a new entry");
        assert_ne!(x_id, s_id);
        assert_eq!(req(Shared, RecordOnly), (Locked::Granted, None));
        assert_eq!(req(Exclusive, InsertIntention), (Locked::Granted, None));
        assert_eq!(sys.lock_count(), 2);
        // Releasing the new X entry keeps the S one A held before.
        sys.release_entry(a, TREE, &k("k"), x_id);
        assert_eq!(sys.lock_count(), 1);
        assert!(try_lock(&sys, b, "k", Shared, RecordOnly));
        assert!(!try_lock(&sys, b, "k", Exclusive, RecordOnly));
        // Another owner's id, or one already gone, releases nothing.
        sys.release_entry(b, TREE, &k("k"), s_id);
        sys.release_entry(a, TREE, &k("k"), x_id);
        assert!(!try_lock(&sys, b, "k", Exclusive, RecordOnly));
    }

    #[test]
    fn unlock_record_wakes_waiter() {
        let sys = Arc::new(LockSys::default());
        let (a, b) = (sys.new_owner(), sys.new_owner());
        assert!(try_lock(&sys, a, "k", Exclusive, RecordOnly));
        let waiter = spawn_lock(&sys, b, "k", Exclusive, RecordOnly, LONG);
        wait_until(|| sys.lock_count() == 2);
        sys.unlock_record(a, TREE, b"k");
        assert_eq!(waiter.join().unwrap().0.unwrap(), Locked::Granted);
        assert_eq!(sys.lock_count(), 1);
    }

    #[test]
    fn lock_count_zero_after_release_all() {
        let sys = LockSys::default();
        let (a, b) = (sys.new_owner(), sys.new_owner());
        assert!(try_lock(&sys, a, "k", Exclusive, NextKey));
        assert!(try_lock(&sys, a, "j", Shared, GapOnly));
        assert!(try_lock(&sys, b, "j", Shared, NextKey));
        let sup = sys.lock(
            a,
            TREE,
            LockKey::Supremum,
            Shared,
            NextKey,
            LockWait::NoWait,
        );
        assert_eq!(sup.unwrap(), Locked::Granted);
        assert_eq!(sys.lock_count(), 4);
        sys.release_all(a);
        assert_eq!(sys.lock_count(), 1);
        sys.release_all(b);
        assert_eq!(sys.lock_count(), 0);
        sys.release_all(b);
        assert_eq!(sys.lock_count(), 0);
    }

    #[test]
    #[cfg(debug_assertions)]
    #[should_panic(expected = "tree latch or mtr held")]
    fn waiting_with_latch_held_panics_in_debug() {
        let sys = LockSys::default();
        let (a, b) = (sys.new_owner(), sys.new_owner());
        assert!(try_lock(&sys, a, "k", Exclusive, RecordOnly));
        let latch = RwLock::new(());
        let _s = Latched::new(latch.read().unwrap());
        assert_eq!(latches_held(), 1);
        let _ = sys.lock(
            b,
            TREE,
            k("k"),
            Exclusive,
            RecordOnly,
            LockWait::Wait(Duration::from_millis(100)),
        );
    }

    #[test]
    fn insert_intention_waits_for_gap_granted_behind_it() {
        let sys = Arc::new(LockSys::default());
        let (a, b, c) = (sys.new_owner(), sys.new_owner(), sys.new_owner());
        assert!(try_lock(&sys, a, "k", Shared, GapOnly));
        let b_wait = spawn_lock(&sys, b, "k", Exclusive, InsertIntention, LONG);
        wait_until(|| sys.lock_count() == 2);
        // Nothing conflicts with a waiting insert-intention request: C's
        // gap lock is granted behind it.
        assert!(try_lock(&sys, c, "k", Shared, GapOnly));
        sys.release_all(a);
        // B still waits, for C's gap lock.
        thread::sleep(Duration::from_millis(100));
        assert!(!b_wait.is_finished());
        assert_eq!(sys.lock_count(), 2);
        let released = Instant::now();
        sys.release_all(c);
        let (r, at) = b_wait.join().unwrap();
        assert_eq!(r.unwrap(), Locked::Granted);
        assert!(at.duration_since(released) < Duration::from_secs(1));
        assert_eq!(sys.lock_count(), 0);
    }

    #[test]
    fn record_only_on_supremum_makes_no_entry() {
        let sys = LockSys::default();
        let (a, b) = (sys.new_owner(), sys.new_owner());
        for (o, m) in [(a, Exclusive), (b, Exclusive), (a, Shared)] {
            let r = sys.lock(o, TREE, LockKey::Supremum, m, RecordOnly, LockWait::NoWait);
            assert_eq!(r.unwrap(), Locked::Granted);
        }
        assert_eq!(sys.lock_count(), 0);
        // It blocks no insert either.
        let r = sys.lock(
            b,
            TREE,
            LockKey::Supremum,
            Exclusive,
            InsertIntention,
            LockWait::NoWait,
        );
        assert_eq!(r.unwrap(), Locked::Granted);
    }

    #[test]
    fn release_all_of_a_waiting_owner_ends_its_wait() {
        let sys = Arc::new(LockSys::default());
        let (a, b, c) = (sys.new_owner(), sys.new_owner(), sys.new_owner());
        assert!(try_lock(&sys, a, "k", Shared, RecordOnly));
        let b_wait = spawn_lock(&sys, b, "k", Exclusive, RecordOnly, LONG);
        wait_until(|| sys.lock_count() == 2);
        let c_wait = spawn_lock(&sys, c, "k", Shared, RecordOnly, LONG);
        wait_until(|| sys.lock_count() == 3);
        // Another thread drops B's waiting request: B's wait ends without
        // a panic, and C, queued behind it, is granted.
        sys.release_all(b);
        let (rb, _) = b_wait.join().unwrap();
        assert!(matches!(rb, Err(Error::LockWaitTimeout)), "{rb:?}");
        assert_eq!(c_wait.join().unwrap().0.unwrap(), Locked::Granted);
        assert_eq!(sys.lock_count(), 2);
    }

    /// Deadlock detection (Task 3).
    mod deadlock {
        use std::sync::atomic::{AtomicU64, Ordering};

        use super::*;

        /// Requests `key` for `owner` in a new thread and waits until its
        /// entry is queued (the table then holds `count` entries).
        fn spawn_waiter(
            sys: &Arc<LockSys>,
            owner: u64,
            key: &str,
            count: usize,
        ) -> thread::JoinHandle<(Result<Locked>, Instant)> {
            let h = spawn_lock(sys, owner, key, Exclusive, RecordOnly, LONG);
            wait_until(|| sys.lock_count() == count);
            h
        }

        #[test]
        fn two_owner_cycle_victim_is_requester_on_tie() {
            let sys = Arc::new(LockSys::default());
            let (a, b) = (sys.new_owner(), sys.new_owner());
            assert!(try_lock(&sys, a, "k1", Exclusive, RecordOnly));
            assert!(try_lock(&sys, b, "k2", Exclusive, RecordOnly));
            let a_wait = spawn_waiter(&sys, a, "k2", 3);
            let start = Instant::now();
            let r = sys.lock(b, TREE, k("k1"), Exclusive, RecordOnly, LONG);
            assert!(matches!(r, Err(Error::Deadlock)), "{r:?}");
            assert!(start.elapsed() < Duration::from_secs(1));
            // B's request is gone; A still waits, and gets k2 once B ends.
            assert_eq!(sys.lock_count(), 3);
            assert!(!a_wait.is_finished());
            sys.release_all(b);
            assert_eq!(a_wait.join().unwrap().0.unwrap(), Locked::Granted);
        }

        #[test]
        fn two_owner_cycle_lighter_holder_is_victim() {
            let sys = Arc::new(LockSys::default());
            let (a, b) = (sys.new_owner(), sys.new_owner());
            assert!(try_lock(&sys, a, "k1", Exclusive, RecordOnly));
            assert!(try_lock(&sys, b, "k2", Exclusive, RecordOnly));
            assert!(try_lock(&sys, b, "k3", Exclusive, RecordOnly));
            let a_wait = spawn_waiter(&sys, a, "k2", 4);
            // B (2 locks) is heavier than A (1): A is the victim, B waits.
            let b_wait = spawn_lock(&sys, b, "k1", Exclusive, RecordOnly, LONG);
            let (ra, _) = a_wait.join().unwrap();
            assert!(matches!(ra, Err(Error::Deadlock)), "{ra:?}");
            // The victim's locks are kept until its transaction ends.
            assert_eq!(sys.lock_count(), 4);
            assert!(!b_wait.is_finished());
            sys.release_all(a);
            assert_eq!(b_wait.join().unwrap().0.unwrap(), Locked::Granted);
        }

        #[test]
        fn weight_counts_undo_records() {
            let sys = Arc::new(LockSys::default());
            let (a, b) = (sys.new_owner(), sys.new_owner());
            let undo = Arc::new(AtomicU64::new(0));
            sys.set_weight_source(a, Arc::clone(&undo));
            assert!(try_lock(&sys, a, "k1", Exclusive, RecordOnly));
            assert!(try_lock(&sys, b, "k2", Exclusive, RecordOnly));
            assert!(try_lock(&sys, b, "k3", Exclusive, RecordOnly));
            // A: 1 lock + 5 undo records outweighs B's 2 locks.
            undo.store(5, Ordering::Relaxed);
            let a_wait = spawn_waiter(&sys, a, "k2", 4);
            let r = sys.lock(b, TREE, k("k1"), Exclusive, RecordOnly, LONG);
            assert!(matches!(r, Err(Error::Deadlock)), "{r:?}");
            sys.release_all(b);
            assert_eq!(a_wait.join().unwrap().0.unwrap(), Locked::Granted);
        }

        #[test]
        fn three_owner_cycle_detected() {
            let sys = Arc::new(LockSys::default());
            let (a, b, c) = (sys.new_owner(), sys.new_owner(), sys.new_owner());
            for (o, key) in [(a, "k1"), (b, "k2"), (c, "k3")] {
                assert!(try_lock(&sys, o, key, Exclusive, RecordOnly));
            }
            let a_wait = spawn_waiter(&sys, a, "k2", 4);
            let b_wait = spawn_waiter(&sys, b, "k3", 5);
            let r = sys.lock(c, TREE, k("k1"), Exclusive, RecordOnly, LONG);
            assert!(matches!(r, Err(Error::Deadlock)), "{r:?}");
            assert!(!a_wait.is_finished() && !b_wait.is_finished());
            sys.release_all(c);
            assert_eq!(b_wait.join().unwrap().0.unwrap(), Locked::Granted);
            sys.release_all(b);
            assert_eq!(a_wait.join().unwrap().0.unwrap(), Locked::Granted);
        }

        #[test]
        fn shared_to_exclusive_upgrade() {
            let sys = Arc::new(LockSys::default());
            let (a, b) = (sys.new_owner(), sys.new_owner());
            assert!(try_lock(&sys, a, "k", Shared, RecordOnly));
            assert!(try_lock(&sys, b, "k", Shared, RecordOnly));
            let a_wait = spawn_waiter(&sys, a, "k", 3);
            let r = sys.lock(b, TREE, k("k"), Exclusive, RecordOnly, LONG);
            assert!(matches!(r, Err(Error::Deadlock)), "{r:?}");
            sys.release_all(b);
            assert_eq!(a_wait.join().unwrap().0.unwrap(), Locked::Granted);
        }

        #[test]
        fn no_false_deadlock_on_chain() {
            let sys = Arc::new(LockSys::default());
            let (a, b, c) = (sys.new_owner(), sys.new_owner(), sys.new_owner());
            for (o, key) in [(a, "k1"), (b, "k2"), (c, "k3")] {
                assert!(try_lock(&sys, o, key, Exclusive, RecordOnly));
            }
            // A waits for B, B for C; C waits for nobody.
            let a_wait = spawn_waiter(&sys, a, "k2", 4);
            let b_wait = spawn_waiter(&sys, b, "k3", 5);
            // C's new lock on a free key closes no cycle.
            assert!(try_lock(&sys, c, "k4", Exclusive, RecordOnly));
            thread::sleep(Duration::from_millis(100));
            assert!(!a_wait.is_finished() && !b_wait.is_finished());
            sys.release_all(c);
            assert_eq!(b_wait.join().unwrap().0.unwrap(), Locked::Granted);
            sys.release_all(b);
            assert_eq!(a_wait.join().unwrap().0.unwrap(), Locked::Granted);
        }

        /// The cycle goes through a FIFO edge: C waits behind B's waiting X
        /// (compatible with A's granted S, but queued after B).
        #[test]
        fn cycle_through_waiter_behind_waiter() {
            let sys = Arc::new(LockSys::default());
            let (a, b, c) = (sys.new_owner(), sys.new_owner(), sys.new_owner());
            // B is heavy, so the tie between A and C goes to A, the
            // requester.
            sys.set_weight_source(b, Arc::new(AtomicU64::new(10)));
            assert!(try_lock(&sys, a, "k", Shared, RecordOnly));
            assert!(try_lock(&sys, c, "k2", Exclusive, RecordOnly));
            let b_wait = spawn_lock(&sys, b, "k", Exclusive, RecordOnly, LONG);
            wait_until(|| sys.lock_count() == 3);
            let c_wait = spawn_lock(&sys, c, "k", Shared, RecordOnly, LONG);
            wait_until(|| sys.lock_count() == 4);
            // A -> C (k2), C -> B (FIFO on k), B -> A (k).
            let r = sys.lock(a, TREE, k("k2"), Exclusive, RecordOnly, LONG);
            assert!(matches!(r, Err(Error::Deadlock)), "{r:?}");
            sys.release_all(a);
            assert_eq!(b_wait.join().unwrap().0.unwrap(), Locked::Granted);
            sys.release_all(b);
            assert_eq!(c_wait.join().unwrap().0.unwrap(), Locked::Granted);
        }

        /// The cycle closes through a waiting insert-intention request.
        #[test]
        fn cycle_through_waiting_insert_intention() {
            let sys = Arc::new(LockSys::default());
            let (a, b) = (sys.new_owner(), sys.new_owner());
            assert!(try_lock(&sys, a, "k", Shared, GapOnly));
            assert!(try_lock(&sys, b, "j", Exclusive, RecordOnly));
            // B's insert waits for A's gap lock.
            let b_wait = spawn_lock(&sys, b, "k", Exclusive, InsertIntention, LONG);
            wait_until(|| sys.lock_count() == 3);
            let r = sys.lock(a, TREE, k("j"), Exclusive, RecordOnly, LONG);
            assert!(matches!(r, Err(Error::Deadlock)), "{r:?}");
            sys.release_all(a);
            assert_eq!(b_wait.join().unwrap().0.unwrap(), Locked::Granted);
            assert_eq!(sys.lock_count(), 1, "only B's lock on j");
        }

        /// In a 3-cycle the lightest member, not the requester, is the
        /// victim; the others keep waiting.
        #[test]
        fn non_requester_victim_in_three_cycle() {
            let sys = Arc::new(LockSys::default());
            let (a, b, c) = (sys.new_owner(), sys.new_owner(), sys.new_owner());
            sys.set_weight_source(b, Arc::new(AtomicU64::new(5)));
            for (o, key) in [(a, "k1"), (b, "k2"), (c, "k3"), (c, "k4"), (c, "k5")] {
                assert!(try_lock(&sys, o, key, Exclusive, RecordOnly));
            }
            let a_wait = spawn_waiter(&sys, a, "k2", 6);
            let b_wait = spawn_waiter(&sys, b, "k3", 7);
            // C -> A -> B -> C. Weights: A 1, B 6, C 3: A is the victim.
            let c_wait = spawn_lock(&sys, c, "k1", Exclusive, RecordOnly, LONG);
            let (ra, _) = a_wait.join().unwrap();
            assert!(matches!(ra, Err(Error::Deadlock)), "{ra:?}");
            assert!(!b_wait.is_finished() && !c_wait.is_finished());
            sys.release_all(a);
            assert_eq!(c_wait.join().unwrap().0.unwrap(), Locked::Granted);
            sys.release_all(c);
            assert_eq!(b_wait.join().unwrap().0.unwrap(), Locked::Granted);
        }

        #[test]
        fn victim_thread_wakes_with_deadlock_within_1s() {
            let sys = Arc::new(LockSys::default());
            let (a, b) = (sys.new_owner(), sys.new_owner());
            assert!(try_lock(&sys, a, "k1", Exclusive, RecordOnly));
            assert!(try_lock(&sys, b, "k2", Exclusive, RecordOnly));
            assert!(try_lock(&sys, b, "k3", Exclusive, RecordOnly));
            let a_wait = spawn_waiter(&sys, a, "k2", 4);
            let start = Instant::now();
            let b_wait = spawn_lock(&sys, b, "k1", Exclusive, RecordOnly, LONG);
            let (ra, at) = a_wait.join().unwrap();
            assert!(matches!(ra, Err(Error::Deadlock)), "{ra:?}");
            assert!(at.duration_since(start) < Duration::from_secs(1));
            sys.release_all(a);
            assert_eq!(b_wait.join().unwrap().0.unwrap(), Locked::Granted);
        }
    }

    /// Implicit locks and inheritance (Task 4).
    mod inherit {
        use super::*;

        /// `request` for `owner` in a new thread with a 2 s wait.
        fn spawn_request(
            sys: &Arc<LockSys>,
            owner: u64,
            key: &str,
            mode: LockMode,
            kind: LockKind,
        ) -> thread::JoinHandle<Result<Option<Locked>>> {
            let sys = Arc::clone(sys);
            let key = k(key);
            thread::spawn(move || sys.request(owner, TREE, key, mode, kind, LONG))
        }

        #[test]
        fn implicit_holder_gets_x_record_lock() {
            let sys = LockSys::default();
            let (a, b) = (sys.new_owner(), sys.new_owner());
            sys.convert_implicit(b, TREE, b"k", &|| Some(a));
            sys.convert_implicit(b, TREE, b"k", &|| Some(a));
            // A's lock is explicit now, made once.
            assert_eq!(sys.lock_count(), 1);
            assert!(!try_lock(&sys, b, "k", Shared, RecordOnly));
            assert!(
                try_lock(&sys, b, "k", Shared, GapOnly),
                "a gap is not the record"
            );
            assert_eq!(sys.lock_count(), 2);
            sys.release_all(a);
            assert!(try_lock(&sys, b, "k", Exclusive, RecordOnly));
        }

        #[test]
        fn own_or_no_implicit_holder_makes_no_entry() {
            let sys = LockSys::default();
            let a = sys.new_owner();
            sys.convert_implicit(a, TREE, b"k", &|| Some(a));
            sys.convert_implicit(a, TREE, b"k", &|| None);
            assert_eq!(sys.lock_count(), 0);
            assert!(try_lock(&sys, a, "k", Exclusive, RecordOnly));
            assert_eq!(sys.lock_count(), 1, "only A's requested lock");
        }

        #[test]
        fn on_remove_moves_locks_and_waiters() {
            let sys = Arc::new(LockSys::default());
            let (a, b, c, d) = (
                sys.new_owner(),
                sys.new_owner(),
                sys.new_owner(),
                sys.new_owner(),
            );
            assert!(try_lock(&sys, a, "k", Shared, NextKey));
            let b_wait = spawn_request(&sys, b, "k", Exclusive, RecordOnly);
            wait_until(|| sys.lock_count() == 2);
            let c_wait = spawn_request(&sys, c, "k", Exclusive, InsertIntention);
            wait_until(|| sys.lock_count() == 3);
            sys.on_remove(TREE, b"k", &k("n"));
            // Both waiters are told to re-run their request.
            assert_eq!(b_wait.join().unwrap().unwrap(), None);
            assert_eq!(c_wait.join().unwrap().unwrap(), None);
            // A's S and B's X are gap locks on n now; C's insert intention
            // is gone.
            assert_eq!(sys.lock_count(), 2);
            assert!(!try_lock(&sys, d, "n", Exclusive, InsertIntention));
            assert!(try_lock(&sys, d, "n", Exclusive, RecordOnly));
            assert!(try_lock(&sys, d, "k", Exclusive, RecordOnly));
            sys.release_all(a);
            sys.release_all(b);
            assert!(try_lock(&sys, d, "n", Exclusive, InsertIntention));
        }

        #[test]
        fn on_remove_to_supremum_and_without_locks() {
            let sys = LockSys::default();
            let (a, b) = (sys.new_owner(), sys.new_owner());
            sys.on_remove(TREE, b"k", &LockKey::Supremum);
            assert_eq!(sys.lock_count(), 0);
            assert!(try_lock(&sys, a, "k", Exclusive, RecordOnly));
            sys.on_remove(TREE, b"k", &LockKey::Supremum);
            assert_eq!(sys.lock_count(), 1);
            let r = sys.lock(
                b,
                TREE,
                LockKey::Supremum,
                Exclusive,
                InsertIntention,
                LockWait::NoWait,
            );
            assert!(matches!(r, Err(Error::LockNotAvailable)), "{r:?}");
            sys.release_all(a);
            assert_eq!(sys.lock_count(), 0);
        }

        /// The gap lock O inherits on n closes W -> O -> W, with no new
        /// wait to detect it: `on_remove` breaks it.
        #[test]
        fn on_remove_breaks_cycle_it_closes() {
            let sys = Arc::new(LockSys::default());
            let (w, o, z) = (sys.new_owner(), sys.new_owner(), sys.new_owner());
            assert!(try_lock(&sys, w, "j", Exclusive, RecordOnly));
            assert!(try_lock(&sys, z, "n", Shared, GapOnly));
            assert!(try_lock(&sys, o, "k", Shared, NextKey));
            let w_wait = spawn_lock(&sys, w, "n", Exclusive, InsertIntention, LONG);
            wait_until(|| sys.lock_count() == 4);
            let o_wait = spawn_lock(&sys, o, "j", Exclusive, RecordOnly, LONG);
            wait_until(|| sys.lock_count() == 5);
            let start = Instant::now();
            sys.on_remove(TREE, b"k", &k("n"));
            let (rw, at) = w_wait.join().unwrap();
            assert!(matches!(rw, Err(Error::Deadlock)), "{rw:?}");
            assert!(at.duration_since(start) < Duration::from_secs(1));
            sys.release_all(w);
            assert_eq!(o_wait.join().unwrap().0.unwrap(), Locked::Granted);
        }

        #[test]
        fn on_insert_copies_gap_locks() {
            let sys = LockSys::default();
            let (a, b) = (sys.new_owner(), sys.new_owner());
            assert!(try_lock(&sys, a, "n", Shared, NextKey));
            assert!(try_lock(&sys, a, "n", Exclusive, RecordOnly));
            sys.on_insert(TREE, b"k", &k("n"));
            // The next-key lock's gap part is copied; the record lock is
            // not.
            assert_eq!(sys.lock_count(), 3);
            assert!(!try_lock(&sys, b, "k", Exclusive, InsertIntention));
            assert!(try_lock(&sys, b, "k", Exclusive, RecordOnly));
            sys.release_all(a);
            assert!(try_lock(&sys, b, "k", Exclusive, InsertIntention));
            // Nothing to copy: nothing happens.
            sys.on_insert(TREE, b"m", &k("zz"));
            assert_eq!(sys.lock_count(), 1);
        }
    }

    #[test]
    fn insert_blocked_follows_the_matrix() {
        let sys = LockSys::default();
        let (a, b) = (sys.new_owner(), sys.new_owner());
        assert!(!sys.insert_blocked(b, TREE, &k("n")));
        assert!(try_lock(&sys, a, "n", Exclusive, RecordOnly));
        assert!(!sys.insert_blocked(b, TREE, &k("n")), "record only");
        assert!(try_lock(&sys, a, "n", Shared, GapOnly));
        assert!(sys.insert_blocked(b, TREE, &k("n")));
        assert!(!sys.insert_blocked(a, TREE, &k("n")), "its own gap");
        assert!(try_lock(&sys, a, "s", Shared, NextKey));
        assert!(!sys.insert_blocked(b, TREE, &LockKey::Supremum));
        assert!(sys.insert_blocked(b, TREE, &k("s")));
        // A granted insert-intention entry of B's (one whose waiter has not
        // yet returned) lets B through; only on that key.
        sys.table()
            .push(&(TREE, k("n")), b, Exclusive, InsertIntention, true);
        assert!(!sys.insert_blocked(b, TREE, &k("n")));
        assert!(sys.insert_blocked(b, TREE, &k("s")));
        // Holding: a covering granted lock.
        assert!(sys.holds(a, TREE, &k("n"), Exclusive, RecordOnly));
        assert!(!sys.holds(a, TREE, &k("s"), Exclusive, RecordOnly));
        assert!(sys.holds(a, TREE, &k("s"), Shared, RecordOnly));
        assert!(!sys.holds(b, TREE, &k("n"), Exclusive, RecordOnly));
    }

    #[test]
    fn latched_counts_guards() {
        let latch = RwLock::new(());
        assert_eq!(latches_held(), 0);
        {
            let _a = Latched::new(latch.read().unwrap());
            let _b = Latched::new(latch.read().unwrap());
            assert_eq!(latches_held(), 2);
        }
        assert_eq!(latches_held(), 0);
    }
}
