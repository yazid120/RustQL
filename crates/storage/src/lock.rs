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
//! granted or its timeout passes. On timeout its request is removed and the
//! waiters behind it are re-examined.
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
//! # Locking
//!
//! The lock-system mutex (`LockSys::table`) is taken with no latch, mtr or
//! page guard held. It may take the transaction-system mutex inside it,
//! never the reverse, and is held across a wait only inside its own
//! condition-variable wait.

use std::cell::Cell;
use std::collections::{HashMap, HashSet};
use std::sync::{Condvar, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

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
}

/// The lock table, behind `LockSys::table`.
#[derive(Default)]
struct Table {
    /// Each record's requests in arrival order. No queue is empty.
    queues: HashMap<Rec, Vec<Request>>,
    /// For each owner, the records where it has at least one entry.
    held: HashMap<u64, HashSet<Rec>>,
    next_owner: u64,
    next_request: u64,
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
        });
        self.held.entry(owner).or_default().insert(rec.clone());
        id
    }

    /// The entry with request id `id` in `rec`'s queue.
    fn find(&self, rec: &Rec, id: u64) -> Option<&Request> {
        self.queues.get(rec)?.iter().find(|r| r.id == id)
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

    /// Requests a lock for `owner` on `key` of the tree with meta page
    /// `tree`. Granted at once if covered by a lock `owner` holds or if it
    /// conflicts with no other owner's entry; otherwise `wait` decides.
    /// A request that may wait must come with no tree latch held (checked
    /// in debug builds even when it is granted at once, so a test catches
    /// the mistake without needing the contention).
    pub(crate) fn lock(
        &self,
        owner: u64,
        tree: PageId,
        key: LockKey,
        mode: LockMode,
        kind: LockKind,
        wait: LockWait,
    ) -> Result<Locked> {
        if let LockWait::Wait(_) = wait {
            debug_assert_eq!(
                latches_held(),
                0,
                "a row-lock request that may wait is made with a tree latch held"
            );
        }
        let supremum = key == LockKey::Supremum;
        let rec = (tree, key);
        let mut t = self.table();
        let queue = t.queues.get(&rec).map_or(&[][..], Vec::as_slice);
        if queue
            .iter()
            .any(|r| r.owner == owner && covers(r, mode, kind, supremum))
        {
            return Ok(Locked::Granted);
        }
        let must_wait = queue
            .iter()
            .any(|r| r.owner != owner && conflicts(mode, kind, r, supremum));
        if !must_wait {
            // A granted insert-intention lock blocks nothing: not kept.
            if kind != LockKind::InsertIntention {
                t.push(&rec, owner, mode, kind, true);
            }
            return Ok(Locked::Granted);
        }
        let timeout = match wait {
            LockWait::NoWait => return Err(Error::LockNotAvailable),
            LockWait::SkipLocked => return Ok(Locked::Skipped),
            LockWait::Wait(d) => d,
        };
        let id = t.push(&rec, owner, mode, kind, false);
        let deadline = Instant::now().checked_add(timeout);
        loop {
            let granted = t
                .find(&rec, id)
                .expect("a waiting request is removed only by its own thread")
                .granted;
            if granted {
                if kind == LockKind::InsertIntention && t.remove_where(&rec, |r| r.id == id) {
                    self.changed.notify_all();
                }
                return Ok(Locked::Granted);
            }
            let now = Instant::now();
            t = match deadline {
                Some(deadline) if now >= deadline => {
                    if t.remove_where(&rec, |r| r.id == id) {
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

    /// Drops every entry of `owner`, then grants what that unblocked.
    pub(crate) fn release_all(&self, owner: u64) {
        let mut t = self.table();
        let Some(recs) = t.held.remove(&owner) else {
            return;
        };
        let mut woke = false;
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
        let short = LockWait::Wait(Duration::from_millis(200));
        let b_wait = spawn_lock(&sys, b, "k", Exclusive, RecordOnly, short);
        wait_until(|| sys.lock_count() == 2);
        // C's S is compatible with A but queues behind B's X.
        let c_wait = spawn_lock(&sys, c, "k", Shared, RecordOnly, LONG);
        wait_until(|| sys.lock_count() == 3);
        let (rb, b_at) = b_wait.join().unwrap();
        assert!(matches!(rb, Err(Error::LockWaitTimeout)), "{rb:?}");
        let (rc, c_at) = c_wait.join().unwrap();
        assert_eq!(rc.unwrap(), Locked::Granted);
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
    #[should_panic(expected = "tree latch")]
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
