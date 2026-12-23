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
//! latch is not reentrant: a thread holding S that asks for S again can
//! wait forever behind a queued X request.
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
//! **Fresh pages.** A page `Mtr::new_page` hands out is latched X while the
//! mtr holds the header page (the allocator) X. Nothing links to it until
//! the mtr commits, so no other thread can wait for it or hold it: it can't
//! be part of a latch cycle, and the checker must not reject it. Today
//! that holds only because every page, the header included, is at
//! `Level::Page`. Once Task 7 puts the header at `Level::Alloc` (80), a
//! fresh page (`Level::Page`, 50) latched under it would trip the checker:
//! it then needs an unchecked (or "fresh") acquisition that still pushes its
//! level on success, so that its release stays balanced. The same goes for
//! any out-of-order `try_lock_x`: it stays checked, and an unchecked
//! variant must likewise push on success.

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
    /// A page latch.
    Page = 50,
    /// Undo-log pages (Task 6).
    #[allow(dead_code)]
    Undo = 60,
    /// The transaction-system page latch (Task 7).
    #[allow(dead_code)]
    TrxSys = 70,
    /// The allocator latch (Task 7). A fresh page latched under it needs
    /// an unchecked acquisition then (see "Fresh pages" in the module docs).
    #[allow(dead_code)]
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

/// Records that this thread is about to acquire latch `name` at `level`.
/// Debug builds panic if a higher level is held (see the module docs).
#[inline]
pub(crate) fn latch_acquired(level: Level, name: &'static str) {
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

/// Records that this thread released a latch at `level` (its most recent
/// one at that level).
#[inline]
pub(crate) fn latch_released(level: Level) {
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
    /// The X holder's thread (debug builds): a thread asking again for a
    /// latch it holds X would wait for itself, so it panics instead.
    #[cfg(debug_assertions)]
    x_owner: Option<std::thread::ThreadId>,
}

impl LatchState {
    /// Debug builds: panics if this thread holds the latch X. Called with
    /// the request's checker entry made, which it takes back first.
    fn check_not_reentrant(&self) {
        #[cfg(debug_assertions)]
        if self.x_owner == Some(std::thread::current().id()) {
            latch_released(Level::Page);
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
pub(crate) struct PageLatch {
    state: Mutex<LatchState>,
    cv: Condvar,
    page: RwLock<Box<PageBuf>>,
}

/// The name page latches report to the checker.
const PAGE: &str = "page latch";

impl PageLatch {
    /// A latch over an all-zero page.
    pub(crate) fn new() -> PageLatch {
        PageLatch {
            state: Mutex::new(LatchState::default()),
            cv: Condvar::new(),
            page: RwLock::new(Box::new([0u8; PAGE_SIZE])),
        }
    }

    fn lock_state(&self) -> MutexGuard<'_, LatchState> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn wait<'s>(&self, g: MutexGuard<'s, LatchState>) -> MutexGuard<'s, LatchState> {
        self.cv.wait(g).unwrap_or_else(PoisonError::into_inner)
    }

    /// Takes the latch shared, waiting while it is held or wanted X.
    pub(crate) fn lock_s(&self) {
        latch_acquired(Level::Page, PAGE);
        let mut s = self.lock_state();
        s.check_not_reentrant();
        while s.writer || s.x_waiters > 0 {
            s = self.wait(s);
        }
        s.readers += 1;
    }

    /// Takes the latch exclusively, waiting while anyone holds it.
    pub(crate) fn lock_x(&self) {
        latch_acquired(Level::Page, PAGE);
        let mut s = self.lock_state();
        s.check_not_reentrant();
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
    // First used outside tests by the mtr memo (Task 5).
    #[cfg_attr(not(test), allow(dead_code))]
    pub(crate) fn try_lock_x(&self) -> bool {
        latch_acquired(Level::Page, PAGE);
        let mut s = self.lock_state();
        if s.writer || s.readers > 0 {
            drop(s);
            latch_released(Level::Page);
            return false;
        }
        s.writer = true;
        s.set_x_owner(true);
        true
    }

    /// Releases an S hold taken by this thread.
    pub(crate) fn unlock_s(&self) {
        let mut s = self.lock_state();
        debug_assert!(s.readers > 0, "unlock_s without S held");
        s.readers -= 1;
        let last = s.readers == 0;
        drop(s);
        if last {
            self.cv.notify_all();
        }
        latch_released(Level::Page);
    }

    /// Releases the X hold taken by this thread.
    pub(crate) fn unlock_x(&self) {
        let mut s = self.lock_state();
        debug_assert!(s.writer, "unlock_x without X held");
        s.writer = false;
        s.set_x_owner(false);
        drop(s);
        self.cv.notify_all();
        latch_released(Level::Page);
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

    /// Takes S for the returned guard's life.
    pub(crate) fn shared(&self) -> PageS<'_> {
        self.lock_s();
        let held = SHeld(self);
        PageS {
            bytes: self.read(),
            _held: held,
        }
    }

    /// Takes X for the returned guard's life.
    pub(crate) fn exclusive(&self) -> PageX<'_> {
        self.lock_x();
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
        self.0.unlock_s();
    }
}

/// An X hold, released on drop.
struct XHeld<'a>(&'a PageLatch);

impl Drop for XHeld<'_> {
    fn drop(&mut self) {
        self.0.unlock_x();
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
        latch.lock_s();
        let other = {
            let latch = Arc::clone(&latch);
            thread::spawn(move || {
                // Granted while the main thread holds S.
                latch.lock_s();
                let b = latch.read()[0];
                latch.unlock_s();
                b
            })
        };
        assert_eq!(join_within(other), 0);
        latch.unlock_s();
    }

    #[test]
    fn x_excludes_s_and_x() {
        let latch = Arc::new(PageLatch::new());
        latch.lock_x();
        let spawn = |exclusive: bool, got: Arc<AtomicBool>| {
            let latch = Arc::clone(&latch);
            thread::spawn(move || {
                if exclusive {
                    latch.lock_x();
                } else {
                    latch.lock_s();
                }
                got.store(true, Ordering::SeqCst);
                let b = latch.read()[0];
                if exclusive {
                    latch.unlock_x();
                } else {
                    latch.unlock_s();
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
        latch.unlock_x();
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
        latch.lock_s();
        let x = {
            let (latch, log) = (Arc::clone(&latch), Arc::clone(&log));
            thread::spawn(move || {
                latch.lock_x();
                log.lock().unwrap().push("X");
                latch.unlock_x();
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
                latch.lock_s();
                log.lock().unwrap().push("S");
                latch.unlock_s();
            })
        };
        // Give the new S request a chance to (wrongly) get in beside ours.
        thread::sleep(Duration::from_millis(50));
        assert!(log.lock().unwrap().is_empty(), "S granted past a queued X");
        latch.unlock_s();
        join_within(x);
        join_within(s);
        assert_eq!(*log.lock().unwrap(), ["X", "S"], "X first, then the new S");
    }

    #[test]
    fn try_lock_x_fails_when_held() {
        let latch = PageLatch::new();
        latch.lock_s();
        assert!(!latch.try_lock_x(), "S held");
        latch.unlock_s();
        latch.lock_x();
        assert!(!latch.try_lock_x(), "X held");
        latch.unlock_x();
        assert!(latch.try_lock_x(), "free");
        latch.unlock_x();
    }

    #[cfg(debug_assertions)]
    #[test]
    #[should_panic(expected = "latch order violation")]
    fn latch_order_violation_panics_in_debug() {
        latch_acquired(Level::Pool, "pool mutex");
        latch_acquired(Level::Page, "page latch");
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
