//! Page latches and the debug latch-order checker.
//!
//! # Page latch
//!
//! [`PageLatch`] is a buffer-pool frame: a page's bytes behind a
//! hand-written S/X latch (a `Mutex<LatchState>` plus a `Condvar`) with
//! explicit `lock_s`/`lock_x`/`try_lock_x`/`unlock_s`/`unlock_x`. Unlike a
//! std `RwLock` guard, a latch taken this way can be held beyond any
//! lexical scope: an mtr can keep it until commit (its memo).
//!
//! S is shared with other S holders and excluded by an X holder; X is
//! exclusive. A waiting X request holds back new S requests, so a steady
//! stream of readers cannot starve a writer (as with std's `RwLock`). The
//! latch is not reentrant. A thread asking again for a latch it holds X
//! would wait for itself: debug builds panic instead. A thread holding S
//! that asks for S again is not caught: it is granted at once, unless an X
//! request is queued, and then it waits forever, silently.
//!
//! **Page bytes without `unsafe`.** The bytes live in a `RwLock<Box<PageBuf>>`
//! that only ever sees `try_read`/`try_write`: `read` (for an S or X
//! holder) and `write` (for the X holder) return its guard for one access.
//! The latch protocol makes those tries uncontended (an X holder is alone;
//! S holders exclude every writer), so they never fail; one that would is a
//! protocol bug and panics instead of blocking or racing. The cost is one
//! uncontended atomic operation per access, in exchange for no `unsafe`
//! (no raw pointer into the frame whose validity rests on the latch).
//! Debug builds also check that the latch is held in a fitting mode.
//!
//! # Latch order
//!
//! Every latch below the engine locks has a [`Level`]. In debug builds,
//! `latch_acquired` and `latch_released` keep a per-thread stack of the
//! levels held, and acquiring a level below the highest one held panics,
//! naming both latches. Equal levels are allowed: the order within one
//! level (parent before child and left before right for pages of one tree)
//! is the tree code's to keep. Release builds compile the checker to
//! nothing. Acquisition is checked *before* blocking, so an order bug
//! panics instead of deadlocking.
//!
//! A page latch's level is its page's role, given by the caller at each
//! lock and unlock: `Level::Page` for B+tree pages, `Level::Undo` for
//! undo-log pages, `Level::TrxSys` for the transaction-system page and
//! `Level::Alloc` for the header page (the allocator).
//!
//! **Unreachable pages.** A page `Mtr::new_page` hands out is latched X
//! while the mtr holds the header page (the allocator, `Level::Alloc`) X.
//! Nothing links to it until the mtr commits, so no other thread can wait
//! for it or hold it: it can't be part of a latch cycle. The same holds for
//! a page `Mtr::free_page` latches to free it: the caller has made it
//! unreachable, and `free_page` checks that nobody else pins it (a waiter
//! pins first). Both are latched with `try_lock_x_unchecked`, which skips
//! the order check but still records the level, so that the release stays
//! balanced, and never waits (the mtr holds the allocator latch). The
//! test-only `try_lock_x` stays checked.
//!
//! **History logs.** Pushing onto and popping the history list latch the
//! first page of the log at the list's end after the transaction-system
//! page (`Level::Undo` after `Level::TrxSys`), with `lock_x_unchecked` or
//! `lock_s_unchecked`; see "History logs and the latch order" in
//! `crate::mtr` for why that can't deadlock.

use std::fmt;
use std::sync::{
    Condvar, Mutex, MutexGuard, PoisonError, RwLock, RwLockReadGuard, RwLockWriteGuard,
    TryLockError,
};

use crate::page::{PAGE_SIZE, PageBuf};

/// A latch's place in the latch order (spec §2), outermost first. The
/// schema lock, the purge mutex and the catalog mutex are engine or outer
/// locks and are not tracked; nor are leaf mutexes (the lock system's,
/// the transaction system's, the data file's).
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum Level {
    /// A clustered tree's latch.
    Tree = 30,
    /// A secondary index's latch, taken under its table's clustered tree.
    TreeSecondary = 31,
    /// The checkpoint gate.
    Gate = 40,
    /// A B+tree page's latch.
    Page = 50,
    /// An undo-log page's latch.
    Undo = 60,
    /// The transaction-system page's latch.
    TrxSys = 70,
    /// The allocator latch: the header page's. A page allocated or freed
    /// under it is latched unchecked (see "Unreachable pages" in the
    /// module docs).
    Alloc = 80,
    /// The buffer pool mutex.
    Pool = 90,
    /// The WAL append mutex.
    WalAppend = 100,
    /// The WAL file mutex.
    WalFile = 101,
}

impl fmt::Display for Level {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{self:?} {}", *self as u8)
    }
}

#[cfg(debug_assertions)]
thread_local! {
    /// The latches this thread holds, in acquisition order.
    static HELD: std::cell::RefCell<Vec<(Level, &'static str)>> =
        const { std::cell::RefCell::new(Vec::new()) };
}

#[cfg(test)]
thread_local! {
    /// This thread's `Level::Page` latch count (see `PageLatchCount`).
    static PAGE_LATCHES: std::cell::Cell<PageLatchCount> =
        const { std::cell::Cell::new(PageLatchCount { held: 0, peak: 0, overlaps: 0 }) };
}

/// Test aid: a thread's `Level::Page` latches.
#[cfg(test)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct PageLatchCount {
    /// Held (or waited for) now.
    pub(crate) held: usize,
    /// The most held at once since `reset_page_latch_peak`.
    pub(crate) peak: usize,
    /// Acquisitions made while at least one was already held, since
    /// `reset_page_latch_peak`: a latch-coupled descent makes one per
    /// level it latches below the first page.
    pub(crate) overlaps: usize,
}

/// Counts a `Level::Page` latch taken (`up`) or released by this thread.
#[inline]
fn count_page_latch(level: Level, up: bool) {
    #[cfg(test)]
    if level == Level::Page {
        PAGE_LATCHES.with(|c| {
            let mut n = c.get();
            if up {
                if n.held >= 1 {
                    n.overlaps += 1;
                }
                n.held += 1;
            } else {
                n.held = n.held.saturating_sub(1);
            }
            n.peak = n.peak.max(n.held);
            c.set(n);
        });
    }
    #[cfg(not(test))]
    let _ = (level, up);
}

/// Test aid: restarts this thread's page-latch peak from the number it
/// holds now, and its overlap count from 0.
#[cfg(test)]
pub(crate) fn reset_page_latch_peak() {
    PAGE_LATCHES.with(|c| {
        let n = c.get();
        c.set(PageLatchCount {
            held: n.held,
            peak: n.held,
            overlaps: 0,
        });
    });
}

/// Test aid: this thread's `Level::Page` latch count.
#[cfg(test)]
pub(crate) fn page_latches() -> PageLatchCount {
    PAGE_LATCHES.with(std::cell::Cell::get)
}

/// Records that this thread is about to acquire latch `name` at `level`.
/// Debug builds panic if a higher level is held (see the module docs).
#[inline]
pub(crate) fn latch_acquired(level: Level, name: &'static str) {
    count_page_latch(level, true);
    #[cfg(debug_assertions)]
    {
        let held = HELD.with(|h| {
            let mut h = h.borrow_mut();
            let top = h.iter().copied().max_by_key(|&(l, _)| l);
            match top {
                Some((hl, hn)) if level < hl => Some((hl, hn)),
                _ => {
                    h.push((level, name));
                    None
                }
            }
        });
        if let Some((held_level, held)) = held {
            panic!(
                "latch order violation: acquiring {name} ({level}) while holding {held} ({held_level})"
            );
        }
    }
    #[cfg(not(debug_assertions))]
    let _ = (level, name);
}

/// Records that this thread acquired latch `name` at `level`, without the
/// order check: only for a latch nobody else can hold or wait for (see
/// "Unreachable pages" in the module docs).
#[inline]
pub(crate) fn latch_acquired_unchecked(level: Level, name: &'static str) {
    count_page_latch(level, true);
    #[cfg(debug_assertions)]
    HELD.with(|h| h.borrow_mut().push((level, name)));
    #[cfg(not(debug_assertions))]
    let _ = (level, name);
}

/// Records that this thread released a latch at `level` (its most recent
/// one at that level).
#[inline]
pub(crate) fn latch_released(level: Level) {
    count_page_latch(level, false);
    #[cfg(debug_assertions)]
    HELD.with(|h| {
        let mut h = h.borrow_mut();
        match h.iter().rposition(|&(l, _)| l == level) {
            Some(i) => {
                h.remove(i);
            }
            None => debug_assert!(
                std::thread::panicking(),
                "released a {level} latch this thread does not hold"
            ),
        }
    });
    #[cfg(not(debug_assertions))]
    let _ = level;
}

/// Whether this thread holds a latch at `level`, by its record of held
/// latches. Only for `debug_assert!`: release builds keep no record and
/// always answer true, so a release-build caller learns nothing.
pub(crate) fn holds(level: Level) -> bool {
    #[cfg(debug_assertions)]
    {
        HELD.with(|h| h.borrow().iter().any(|&(l, _)| l == level))
    }
    #[cfg(not(debug_assertions))]
    {
        let _ = level;
        true
    }
}

/// One latch recorded in the checker for this value's life.
pub(crate) struct LevelHeld {
    level: Level,
}

impl LevelHeld {
    /// Records the acquisition (checked) of latch `name` at `level`. Take
    /// it just before the latch itself, and declare it before the latch's
    /// guard so it is released after it.
    pub(crate) fn acquire(level: Level, name: &'static str) -> LevelHeld {
        latch_acquired(level, name);
        LevelHeld { level }
    }
}

impl Drop for LevelHeld {
    fn drop(&mut self) {
        latch_released(self.level);
    }
}

/// A `Mutex` guard recorded in the latch-order checker.
pub(crate) struct OrderedGuard<'a, T> {
    /// `None` only inside `wait`.
    guard: Option<MutexGuard<'a, T>>,
    level: Level,
    name: &'static str,
}

impl<'a, T> OrderedGuard<'a, T> {
    /// Locks `m` (recovering from poison) as latch `name` at `level`.
    pub(crate) fn lock(m: &'a Mutex<T>, level: Level, name: &'static str) -> OrderedGuard<'a, T> {
        latch_acquired(level, name);
        OrderedGuard {
            guard: Some(m.lock().unwrap_or_else(PoisonError::into_inner)),
            level,
            name,
        }
    }

    /// Waits on `cv`, the mutex (and its checker entry) released meanwhile.
    pub(crate) fn wait(mut self, cv: &Condvar) -> OrderedGuard<'a, T> {
        let guard = self.guard.take().expect("held");
        let (level, name) = (self.level, self.name);
        drop(self); // a no-op: the guard is taken
        latch_released(level);
        let guard = cv.wait(guard).unwrap_or_else(PoisonError::into_inner);
        latch_acquired(level, name);
        OrderedGuard {
            guard: Some(guard),
            level,
            name,
        }
    }
}

impl<T> std::ops::Deref for OrderedGuard<'_, T> {
    type Target = T;

    fn deref(&self) -> &T {
        self.guard.as_ref().expect("held")
    }
}

impl<T> std::ops::DerefMut for OrderedGuard<'_, T> {
    fn deref_mut(&mut self) -> &mut T {
        self.guard.as_mut().expect("held")
    }
}

impl<T> Drop for OrderedGuard<'_, T> {
    fn drop(&mut self) {
        if let Some(g) = self.guard.take() {
            drop(g);
            latch_released(self.level);
        }
    }
}

#[derive(Default)]
struct LatchState {
    /// S holders.
    readers: usize,
    /// An X holder.
    writer: bool,
    /// Threads waiting for X: new S requests wait behind them.
    x_waiters: usize,
    /// Threads waiting for S. Only `unlock_x` can let them in, and it
    /// notifies only when this or `x_waiters` is non-zero (see "Wake-ups"
    /// on [`PageLatch`]).
    s_waiters: usize,
    /// The X holder's thread (debug builds): a thread asking again for a
    /// latch it holds X would wait for itself, so it panics instead.
    #[cfg(debug_assertions)]
    x_owner: Option<std::thread::ThreadId>,
}

impl LatchState {
    /// Debug builds: panics if this thread holds the latch X. Called with
    /// the request's checker entry (at `level`) made, which it takes back
    /// first.
    fn check_not_reentrant(&self, level: Level) {
        #[cfg(debug_assertions)]
        if self.x_owner == Some(std::thread::current().id()) {
            latch_released(level);
            panic!("page latch is not reentrant: this thread already holds it X");
        }
        #[cfg(not(debug_assertions))]
        let _ = level;
    }

    /// Debug builds: panics if this thread holds the latch X (no checker
    /// entry made for the request).
    fn check_not_reentrant_unrecorded(&self) {
        #[cfg(debug_assertions)]
        if self.x_owner == Some(std::thread::current().id()) {
            panic!("page latch is not reentrant: this thread already holds it X");
        }
    }

    /// Debug builds: records (`true`) or clears the X holder.
    fn set_x_owner(&mut self, held: bool) {
        #[cfg(debug_assertions)]
        {
            self.x_owner = held.then(|| std::thread::current().id());
        }
        #[cfg(not(debug_assertions))]
        let _ = held;
    }
}

/// A page's bytes behind an S/X latch; see the module docs.
///
/// # Wake-ups
///
/// A release notifies the condvar only when a waiter could now get in: an
/// uncontended release then costs no wake-up syscall (std's futex
/// `notify_all` makes one even when nobody waits). Waiters count
/// themselves in `s_waiters`/`x_waiters` under the state mutex before they
/// wait, and a release decides under the same mutex, so it sees every
/// waiter that is (or is about to be, atomically with the mutex release)
/// blocked in `cv.wait`. No wake-up is lost:
///
/// - An S waiter waits while `writer || x_waiters > 0`. `x_waiters` only
///   falls when an X waiter becomes the writer (there is no timeout or
///   give-up path, and the reentrancy panic comes before the count), so
///   only `writer` turning false lets an S waiter in, and that is
///   `unlock_x`, which notifies when `s_waiters > 0`.
/// - An X waiter waits while `writer || readers > 0`. That turns false
///   either in `unlock_x` (notifies when `x_waiters > 0`) or in the last
///   `unlock_s` (notifies when `readers == 0 && x_waiters > 0`).
/// - `try_lock_x` and `try_lock_x_unchecked` only ever acquire (or change
///   nothing on failure), which never makes a waiter's condition false, so
///   they notify nobody. The unchecked variants share `lock_*_held` and the
///   same unlocks.
/// - `notify_all`, not `notify_one`: several S waiters can all get in at
///   once, and a woken waiter that loses the race re-checks and waits
///   again; the winner's own release notifies it later.
/// - A waiter that panics while waiting cannot happen: the reentrancy
///   check runs before it counts itself, and a poisoned mutex is recovered
///   (`unwrap_or_else(PoisonError::into_inner)`) rather than unwinding.
pub(crate) struct PageLatch {
    state: Mutex<LatchState>,
    cv: Condvar,
    page: RwLock<Box<PageBuf>>,
    /// Threads now blocked waiting for this latch (S or X), for tests that
    /// must know a thread is waiting before they release.
    #[cfg(test)]
    waiters: std::sync::atomic::AtomicUsize,
}

/// The name a page latch at `level` reports to the checker.
fn name(level: Level) -> &'static str {
    match level {
        Level::Undo => "undo page latch",
        Level::TrxSys => "transaction-system page latch",
        Level::Alloc => "header page latch",
        _ => "page latch",
    }
}

impl PageLatch {
    /// A latch over an all-zero page.
    pub(crate) fn new() -> PageLatch {
        PageLatch {
            state: Mutex::new(LatchState::default()),
            cv: Condvar::new(),
            page: RwLock::new(Box::new([0u8; PAGE_SIZE])),
            #[cfg(test)]
            waiters: std::sync::atomic::AtomicUsize::new(0),
        }
    }

    /// Threads now blocked waiting for this latch.
    #[cfg(test)]
    pub(crate) fn waiters(&self) -> usize {
        self.waiters.load(std::sync::atomic::Ordering::SeqCst)
    }

    fn lock_state(&self) -> MutexGuard<'_, LatchState> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn wait<'s>(&self, g: MutexGuard<'s, LatchState>) -> MutexGuard<'s, LatchState> {
        #[cfg(test)]
        self.waiters
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        let g = self.cv.wait(g).unwrap_or_else(PoisonError::into_inner);
        #[cfg(test)]
        self.waiters
            .fetch_sub(1, std::sync::atomic::Ordering::SeqCst);
        g
    }

    /// Takes the latch shared, at `level` in the latch order, waiting while
    /// it is held or wanted X.
    pub(crate) fn lock_s(&self, level: Level) {
        latch_acquired(level, name(level));
        self.lock_s_held(level);
    }

    /// `lock_s` without the order check, for a page nobody else can latch
    /// (see "Unreachable pages" in the module docs). The level is still
    /// recorded, so `unlock_s` balances it.
    pub(crate) fn lock_s_unchecked(&self, level: Level) {
        latch_acquired_unchecked(level, name(level));
        self.lock_s_held(level);
    }

    /// `lock_s` once the checker entry is made.
    fn lock_s_held(&self, level: Level) {
        let mut s = self.lock_state();
        s.check_not_reentrant(level);
        if s.writer || s.x_waiters > 0 {
            s.s_waiters += 1;
            while s.writer || s.x_waiters > 0 {
                s = self.wait(s);
            }
            s.s_waiters -= 1;
        }
        s.readers += 1;
    }

    /// Takes the latch exclusively, at `level` in the latch order, waiting
    /// while anyone holds it.
    pub(crate) fn lock_x(&self, level: Level) {
        latch_acquired(level, name(level));
        self.lock_x_held(level);
    }

    /// `lock_x` without the order check, for a page nobody else can hold
    /// or wait for (see "Unreachable pages" in the module docs). The level
    /// is still recorded, so `unlock_x` balances it.
    pub(crate) fn lock_x_unchecked(&self, level: Level) {
        latch_acquired_unchecked(level, name(level));
        self.lock_x_held(level);
    }

    /// `lock_x` once the checker entry is made.
    fn lock_x_held(&self, level: Level) {
        let mut s = self.lock_state();
        s.check_not_reentrant(level);
        s.x_waiters += 1;
        while s.writer || s.readers > 0 {
            s = self.wait(s);
        }
        s.x_waiters -= 1;
        s.writer = true;
        s.set_x_owner(true);
    }

    /// Takes the latch exclusively if nobody holds it; never waits. The
    /// order check applies as for `lock_x`.
    #[cfg(test)]
    pub(crate) fn try_lock_x(&self, level: Level) -> bool {
        latch_acquired(level, name(level));
        let mut s = self.lock_state();
        if s.writer || s.readers > 0 {
            drop(s);
            latch_released(level);
            return false;
        }
        s.writer = true;
        s.set_x_owner(true);
        true
    }

    /// `try_lock_x` without the order check, for a page nobody else should
    /// hold (see "Unreachable pages" in the module docs): the caller holds
    /// the allocator latch and must not wait. The level is recorded on
    /// success, so `unlock_x` balances it.
    pub(crate) fn try_lock_x_unchecked(&self, level: Level) -> bool {
        let mut s = self.lock_state();
        s.check_not_reentrant_unrecorded();
        if s.writer || s.readers > 0 {
            return false;
        }
        s.writer = true;
        s.set_x_owner(true);
        drop(s);
        latch_acquired_unchecked(level, name(level));
        true
    }

    /// Releases an S hold taken by this thread at `level`.
    pub(crate) fn unlock_s(&self, level: Level) {
        let mut s = self.lock_state();
        debug_assert!(s.readers > 0, "unlock_s without S held");
        s.readers -= 1;
        // Only an X waiter can be waiting for the readers to leave (S
        // waiters wait for a writer); see "Wake-ups".
        let wake = s.readers == 0 && s.x_waiters > 0;
        drop(s);
        if wake {
            self.cv.notify_all();
        }
        latch_released(level);
    }

    /// Releases the X hold taken by this thread at `level`.
    pub(crate) fn unlock_x(&self, level: Level) {
        let mut s = self.lock_state();
        debug_assert!(s.writer, "unlock_x without X held");
        s.writer = false;
        s.set_x_owner(false);
        let wake = s.x_waiters > 0 || s.s_waiters > 0;
        drop(s);
        if wake {
            self.cv.notify_all();
        }
        latch_released(level);
    }

    /// The page bytes, for one access by a holder of S or X.
    pub(crate) fn read(&self) -> RwLockReadGuard<'_, Box<PageBuf>> {
        debug_assert!(
            {
                let s = self.lock_state();
                s.readers > 0 || s.writer
            },
            "page bytes read without the page latch"
        );
        match self.page.try_read() {
            Ok(g) => g,
            Err(TryLockError::Poisoned(e)) => e.into_inner(),
            Err(TryLockError::WouldBlock) => panic!("page bytes read while being written"),
        }
    }

    /// The page bytes, for one access by the X holder.
    pub(crate) fn write(&self) -> RwLockWriteGuard<'_, Box<PageBuf>> {
        debug_assert!(
            self.lock_state().writer,
            "page bytes written without the X latch"
        );
        match self.page.try_write() {
            Ok(g) => g,
            Err(TryLockError::Poisoned(e)) => e.into_inner(),
            Err(TryLockError::WouldBlock) => panic!("page bytes written while in use"),
        }
    }

    /// Takes S for the returned guard's life. A pool-direct guard is always
    /// checked at `Level::Page`, whatever role its page plays (header,
    /// undo, transaction system): levels by role are the mtr memo's.
    pub(crate) fn shared(&self) -> PageS<'_> {
        self.lock_s(Level::Page);
        let held = SHeld(self);
        PageS {
            bytes: self.read(),
            _held: held,
        }
    }

    /// Takes X for the returned guard's life, checked at `Level::Page` (see
    /// `shared`).
    pub(crate) fn exclusive(&self) -> PageX<'_> {
        self.lock_x(Level::Page);
        let held = XHeld(self);
        PageX {
            bytes: self.write(),
            _held: held,
        }
    }

    /// `shared`, unchecked: for the buffer pool's I/O on a frame nobody
    /// else can latch (being read in, or written out by eviction), which
    /// the thread may do with any latch held.
    pub(crate) fn shared_unchecked(&self) -> PageS<'_> {
        self.lock_s_unchecked(Level::Page);
        let held = SHeld(self);
        PageS {
            bytes: self.read(),
            _held: held,
        }
    }

    /// `exclusive`, unchecked (see `shared_unchecked`).
    pub(crate) fn exclusive_unchecked(&self) -> PageX<'_> {
        self.lock_x_unchecked(Level::Page);
        let held = XHeld(self);
        PageX {
            bytes: self.write(),
            _held: held,
        }
    }
}

/// An S hold, released on drop.
struct SHeld<'a>(&'a PageLatch);

impl Drop for SHeld<'_> {
    fn drop(&mut self) {
        self.0.unlock_s(Level::Page);
    }
}

/// An X hold, released on drop.
struct XHeld<'a>(&'a PageLatch);

impl Drop for XHeld<'_> {
    fn drop(&mut self) {
        self.0.unlock_x(Level::Page);
    }
}

/// A scoped S latch with access to the page bytes.
pub(crate) struct PageS<'a> {
    // Field order matters: the bytes' guard drops before the latch.
    bytes: RwLockReadGuard<'a, Box<PageBuf>>,
    _held: SHeld<'a>,
}

impl std::ops::Deref for PageS<'_> {
    type Target = PageBuf;

    fn deref(&self) -> &PageBuf {
        &self.bytes
    }
}

/// A scoped X latch with access to the page bytes.
pub(crate) struct PageX<'a> {
    // Field order matters: the bytes' guard drops before the latch.
    bytes: RwLockWriteGuard<'a, Box<PageBuf>>,
    _held: XHeld<'a>,
}

impl std::ops::Deref for PageX<'_> {
    type Target = PageBuf;

    fn deref(&self) -> &PageBuf {
        &self.bytes
    }
}

impl std::ops::DerefMut for PageX<'_> {
    fn deref_mut(&mut self) -> &mut PageBuf {
        &mut self.bytes
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::thread;
    use std::time::Duration;

    use crate::test_util::join_within;

    #[test]
    fn s_latches_share() {
        let latch = Arc::new(PageLatch::new());
        latch.lock_s(Level::Page);
        let other = {
            let latch = Arc::clone(&latch);
            thread::spawn(move || {
                // Granted while the main thread holds S.
                latch.lock_s(Level::Page);
                let b = latch.read()[0];
                latch.unlock_s(Level::Page);
                b
            })
        };
        assert_eq!(join_within(other), 0);
        latch.unlock_s(Level::Page);
    }

    #[test]
    fn x_excludes_s_and_x() {
        let latch = Arc::new(PageLatch::new());
        latch.lock_x(Level::Page);
        let spawn = |exclusive: bool, got: Arc<AtomicBool>| {
            let latch = Arc::clone(&latch);
            thread::spawn(move || {
                if exclusive {
                    latch.lock_x(Level::Page);
                } else {
                    latch.lock_s(Level::Page);
                }
                got.store(true, Ordering::SeqCst);
                let b = latch.read()[0];
                if exclusive {
                    latch.unlock_x(Level::Page);
                } else {
                    latch.unlock_s(Level::Page);
                }
                b
            })
        };
        let (s_got, x_got) = (
            Arc::new(AtomicBool::new(false)),
            Arc::new(AtomicBool::new(false)),
        );
        let s = spawn(false, Arc::clone(&s_got));
        let x = spawn(true, Arc::clone(&x_got));
        // Give them a chance to (wrongly) get in; exclusion keeps both out.
        thread::sleep(Duration::from_millis(50));
        assert!(!s_got.load(Ordering::SeqCst), "S granted under X");
        assert!(!x_got.load(Ordering::SeqCst), "X granted under X");
        latch.write()[0] = 7;
        latch.unlock_x(Level::Page);
        assert_eq!(join_within(s), 7, "S sees the X holder's change");
        assert_eq!(join_within(x), 7, "X sees the X holder's change");
    }

    /// While S is held and an X request waits, a new S request waits too:
    /// it is granted only after the X holder has had the latch and given it
    /// back, so a stream of readers can't starve a writer.
    #[test]
    fn queued_x_holds_back_new_s() {
        let latch = Arc::new(PageLatch::new());
        let log = Arc::new(Mutex::new(Vec::new()));
        latch.lock_s(Level::Page);
        let x = {
            let (latch, log) = (Arc::clone(&latch), Arc::clone(&log));
            thread::spawn(move || {
                latch.lock_x(Level::Page);
                log.lock().unwrap().push("X");
                latch.unlock_x(Level::Page);
            })
        };
        let deadline = std::time::Instant::now() + crate::test_util::GUARD;
        while latch.lock_state().x_waiters == 0 {
            assert!(std::time::Instant::now() < deadline, "X never queued");
            thread::sleep(Duration::from_millis(1));
        }
        let s = {
            let (latch, log) = (Arc::clone(&latch), Arc::clone(&log));
            thread::spawn(move || {
                latch.lock_s(Level::Page);
                log.lock().unwrap().push("S");
                latch.unlock_s(Level::Page);
            })
        };
        // Give the new S request a chance to (wrongly) get in beside ours.
        thread::sleep(Duration::from_millis(50));
        assert!(log.lock().unwrap().is_empty(), "S granted past a queued X");
        latch.unlock_s(Level::Page);
        join_within(x);
        join_within(s);
        assert_eq!(*log.lock().unwrap(), ["X", "S"], "X first, then the new S");
    }

    /// Blocks until `n` threads wait on `latch` (a guard, not an assertion
    /// of timing).
    fn await_waiters(latch: &PageLatch, n: usize) {
        let deadline = std::time::Instant::now() + crate::test_util::GUARD;
        while latch.waiters() < n {
            assert!(std::time::Instant::now() < deadline, "waiter never queued");
            thread::sleep(Duration::from_millis(1));
        }
    }

    /// Each release wakes the waiters it lets in: S waiters queued behind
    /// an X wake on `unlock_x`; an X waiter queued behind S wakes on the
    /// last `unlock_s` (not an earlier one); an X waiter queued behind X
    /// wakes on `unlock_x`. A missing notify leaves a thread asleep and
    /// fails the bounded join.
    #[test]
    fn releases_wake_queued_waiters() {
        // S waiters behind X.
        let latch = Arc::new(PageLatch::new());
        latch.lock_x(Level::Page);
        let readers: Vec<_> = (0..3)
            .map(|_| {
                let latch = Arc::clone(&latch);
                thread::spawn(move || {
                    latch.lock_s(Level::Page);
                    latch.unlock_s(Level::Page);
                })
            })
            .collect();
        await_waiters(&latch, 3);
        latch.unlock_x(Level::Page);
        for r in readers {
            join_within(r);
        }

        // X waiter behind two S holders: released by the last one.
        let s2 = {
            let latch = Arc::clone(&latch);
            let (tx, rx) = std::sync::mpsc::channel::<()>();
            let h = thread::spawn(move || {
                latch.lock_s(Level::Page);
                rx.recv().unwrap();
                latch.unlock_s(Level::Page);
            });
            (h, tx)
        };
        latch.lock_s(Level::Page);
        while latch.lock_state().readers < 2 {
            thread::sleep(Duration::from_millis(1));
        }
        let x = {
            let latch = Arc::clone(&latch);
            thread::spawn(move || {
                latch.lock_x(Level::Page);
                latch.unlock_x(Level::Page);
            })
        };
        await_waiters(&latch, 1);
        latch.unlock_s(Level::Page);
        s2.1.send(()).unwrap();
        join_within(s2.0);
        join_within(x);

        // X waiter behind X.
        latch.lock_x(Level::Page);
        let x = {
            let latch = Arc::clone(&latch);
            thread::spawn(move || {
                latch.lock_x(Level::Page);
                latch.unlock_x(Level::Page);
            })
        };
        await_waiters(&latch, 1);
        latch.unlock_x(Level::Page);
        join_within(x);
        let s = latch.lock_state();
        assert_eq!(
            (s.readers, s.writer, s.x_waiters, s.s_waiters),
            (0, false, 0, 0)
        );
    }

    #[test]
    fn try_lock_x_fails_when_held() {
        let latch = PageLatch::new();
        latch.lock_s(Level::Page);
        assert!(!latch.try_lock_x(Level::Page), "S held");
        latch.unlock_s(Level::Page);
        latch.lock_x(Level::Page);
        assert!(!latch.try_lock_x(Level::Page), "X held");
        latch.unlock_x(Level::Page);
        assert!(latch.try_lock_x(Level::Page), "free");
        latch.unlock_x(Level::Page);
    }

    #[cfg(debug_assertions)]
    #[test]
    #[should_panic(expected = "latch order violation")]
    fn latch_order_violation_panics_in_debug() {
        latch_acquired(Level::Pool, "pool mutex");
        latch_acquired(Level::Page, "page latch");
    }

    /// A latch nobody else can reach is taken unchecked under a higher
    /// level, still recorded: its release balances, and a checked latch at
    /// its level still trips while the higher one is held.
    #[cfg(debug_assertions)]
    #[test]
    fn unchecked_x_is_recorded_at_its_level() {
        let held = || HELD.with(|h| h.borrow().iter().map(|&(l, _)| l).collect::<Vec<_>>());
        latch_acquired(Level::Alloc, "header page latch");
        let latch = PageLatch::new();
        latch.lock_x_unchecked(Level::Page);
        assert_eq!(held(), [Level::Alloc, Level::Page]);
        let other = PageLatch::new();
        let tripped =
            std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| other.lock_x(Level::Page)))
                .is_err();
        assert!(tripped, "a checked Page latch under Alloc still trips");
        latch.unlock_x(Level::Page);
        latch_released(Level::Alloc);
        assert!(held().is_empty());
    }

    /// The reentrancy panic takes back the request's checker entry at the
    /// latch's own level (here `Undo`), not `Page`.
    #[cfg(debug_assertions)]
    #[test]
    #[should_panic(expected = "page latch is not reentrant")]
    fn reentrant_x_at_undo_level_panics() {
        let latch = PageLatch::new();
        latch.lock_x(Level::Undo);
        latch.lock_x(Level::Undo);
    }

    #[test]
    fn latch_order_allows_equal_levels() {
        latch_acquired(Level::Tree, "tree latch");
        latch_acquired(Level::Page, "page latch");
        latch_acquired(Level::Page, "page latch");
        latch_released(Level::Page);
        latch_released(Level::Page);
        // Once released, a higher level no longer constrains.
        latch_acquired(Level::Pool, "pool mutex");
        latch_released(Level::Pool);
        latch_acquired(Level::Page, "page latch");
        latch_released(Level::Page);
        latch_released(Level::Tree);
    }
}
