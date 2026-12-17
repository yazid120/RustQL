//! The two table-level locks of 5a, both waited on with a timeout.
//!
//! - `SchemaLock`: every transaction that touches a table holds it shared
//!   until it ends; DDL takes it exclusive, which waits for every other open
//!   transaction. A waiting exclusive request blocks new shared requests
//!   from other sessions, so a stream of readers can't starve DDL.
//! - `WriteLock`: held by the one transaction allowed to write, from its
//!   first write statement to its end.
//!
//! Owners are session ids. A wait longer than the timeout fails with
//! ERROR 1205. Lock order: schema lock, then write lock, then everything
//! else (see the plan's Global Constraints); neither is taken while holding
//! the catalog mutex or a tree latch.

use std::collections::BTreeSet;
use std::sync::{Condvar, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use crate::error::{Error, Result};

/// ERROR 1205, the error of every lock wait that runs out.
pub(crate) fn lock_wait_timeout() -> Error {
    Error::sql(
        1205,
        "Lock wait timeout exceeded; try restarting transaction",
    )
}

/// Waits on `cv` while `blocked` holds, for at most `timeout` in all.
/// Returns the guard once `blocked` is false, or `None` on timeout.
fn wait_while<'a, T>(
    cv: &Condvar,
    mut guard: MutexGuard<'a, T>,
    timeout: Duration,
    mut blocked: impl FnMut(&T) -> bool,
) -> std::result::Result<MutexGuard<'a, T>, MutexGuard<'a, T>> {
    // A timeout too large for `Instant` means "wait forever".
    let deadline = Instant::now().checked_add(timeout);
    while blocked(&guard) {
        let left = match deadline {
            Some(d) => match d.checked_duration_since(Instant::now()) {
                Some(left) if !left.is_zero() => left,
                _ => return Err(guard),
            },
            None => Duration::from_secs(3600),
        };
        guard = cv
            .wait_timeout(guard, left)
            .unwrap_or_else(PoisonError::into_inner)
            .0;
    }
    Ok(guard)
}

#[derive(Default)]
struct SchemaState {
    /// Sessions holding the lock shared.
    shared: BTreeSet<u64>,
    /// The session holding it exclusive.
    exclusive: Option<u64>,
    /// Sessions waiting for it exclusive.
    waiting: Vec<u64>,
}

/// A shared/exclusive lock on the whole schema (see the module docs).
#[derive(Default)]
pub(crate) struct SchemaLock {
    state: Mutex<SchemaState>,
    cv: Condvar,
}

impl SchemaLock {
    fn lock_state(&self) -> MutexGuard<'_, SchemaState> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Takes the lock shared for `owner`, waiting while another session
    /// holds it exclusive or waits to.
    pub(crate) fn lock_shared(&self, owner: u64, timeout: Duration) -> Result<()> {
        let guard = self.lock_state();
        let blocked = |s: &SchemaState| {
            s.exclusive.is_some_and(|x| x != owner) || s.waiting.iter().any(|&w| w != owner)
        };
        match wait_while(&self.cv, guard, timeout, blocked) {
            Ok(mut s) => {
                s.shared.insert(owner);
                Ok(())
            }
            Err(_) => Err(lock_wait_timeout()),
        }
    }

    /// Takes the lock exclusive for `owner` (which must not hold it
    /// shared), waiting while any other session holds it.
    pub(crate) fn lock_exclusive(&self, owner: u64, timeout: Duration) -> Result<()> {
        let mut guard = self.lock_state();
        debug_assert!(!guard.shared.contains(&owner), "upgrading a shared lock");
        guard.waiting.push(owner);
        let blocked = |s: &SchemaState| {
            s.exclusive.is_some_and(|x| x != owner) || s.shared.iter().any(|&o| o != owner)
        };
        let (mut s, r) = match wait_while(&self.cv, guard, timeout, blocked) {
            Ok(mut s) => {
                s.exclusive = Some(owner);
                (s, Ok(()))
            }
            Err(s) => (s, Err(lock_wait_timeout())),
        };
        if let Some(i) = s.waiting.iter().position(|&w| w == owner) {
            s.waiting.swap_remove(i);
        }
        drop(s);
        // Shared requests held back by this waiter may proceed now.
        self.cv.notify_all();
        r
    }

    /// Releases `owner`'s shared hold, if it has one.
    pub(crate) fn unlock_shared(&self, owner: u64) {
        let removed = self.lock_state().shared.remove(&owner);
        if removed {
            self.cv.notify_all();
        }
    }

    /// Releases `owner`'s exclusive hold, if it has it.
    pub(crate) fn unlock_exclusive(&self, owner: u64) {
        let mut s = self.lock_state();
        if s.exclusive == Some(owner) {
            s.exclusive = None;
            drop(s);
            self.cv.notify_all();
        }
    }
}

/// The single write lock (see the module docs). Re-entrant for its holder.
#[derive(Default)]
pub(crate) struct WriteLock {
    holder: Mutex<Option<u64>>,
    cv: Condvar,
}

impl WriteLock {
    fn lock_holder(&self) -> MutexGuard<'_, Option<u64>> {
        self.holder.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Takes the lock for `owner`, waiting while another session holds it.
    pub(crate) fn lock(&self, owner: u64, timeout: Duration) -> Result<()> {
        let guard = self.lock_holder();
        let blocked = |h: &Option<u64>| h.is_some_and(|x| x != owner);
        match wait_while(&self.cv, guard, timeout, blocked) {
            Ok(mut h) => {
                *h = Some(owner);
                Ok(())
            }
            Err(_) => Err(lock_wait_timeout()),
        }
    }

    /// Takes the lock for `owner` if nobody else holds it, without waiting.
    #[allow(dead_code)] // Purge after commit uses it (Task 6).
    pub(crate) fn try_lock(&self, owner: u64) -> bool {
        let mut h = self.lock_holder();
        match *h {
            Some(x) => x == owner,
            None => {
                *h = Some(owner);
                true
            }
        }
    }

    /// Releases the lock if `owner` holds it.
    pub(crate) fn unlock(&self, owner: u64) {
        let mut h = self.lock_holder();
        if *h == Some(owner) {
            *h = None;
            drop(h);
            self.cv.notify_all();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::thread;

    const SHORT: Duration = Duration::from_millis(100);
    const LONG: Duration = Duration::from_secs(5);

    #[test]
    fn write_lock_excludes_and_times_out() {
        let w = WriteLock::default();
        w.lock(1, SHORT).unwrap();
        // Re-entrant for the holder.
        w.lock(1, SHORT).unwrap();
        assert!(w.try_lock(1));
        assert!(!w.try_lock(2));
        let t0 = Instant::now();
        assert_eq!(
            w.lock(2, SHORT).unwrap_err().to_string(),
            lock_wait_timeout().to_string()
        );
        assert!(t0.elapsed() >= Duration::from_millis(80));
        // Unlocking by a non-holder does nothing.
        w.unlock(2);
        assert!(!w.try_lock(2));
        w.unlock(1);
        assert!(w.try_lock(2));
        w.unlock(2);
    }

    #[test]
    fn write_lock_waiter_wakes_on_unlock() {
        let w = WriteLock::default();
        w.lock(1, SHORT).unwrap();
        let done = AtomicBool::new(false);
        thread::scope(|s| {
            let h = s.spawn(|| {
                let r = w.lock(2, LONG);
                done.store(true, Ordering::SeqCst);
                r
            });
            thread::sleep(Duration::from_millis(200));
            assert!(!done.load(Ordering::SeqCst));
            w.unlock(1);
            h.join().unwrap().unwrap();
        });
        assert!(!w.try_lock(1));
    }

    #[test]
    fn schema_shared_holders_coexist_and_block_exclusive() {
        let l = SchemaLock::default();
        l.lock_shared(1, SHORT).unwrap();
        l.lock_shared(2, SHORT).unwrap();
        assert!(l.lock_exclusive(3, SHORT).is_err());
        l.unlock_shared(1);
        assert!(l.lock_exclusive(3, SHORT).is_err());
        l.unlock_shared(2);
        l.lock_exclusive(3, SHORT).unwrap();
        assert!(l.lock_shared(1, SHORT).is_err());
        assert!(l.lock_exclusive(4, SHORT).is_err());
        l.unlock_exclusive(3);
        l.lock_shared(1, SHORT).unwrap();
        l.unlock_shared(1);
    }

    #[test]
    fn exclusive_waiter_holds_back_new_readers() {
        let l = SchemaLock::default();
        l.lock_shared(1, SHORT).unwrap();
        let waiting = AtomicBool::new(false);
        thread::scope(|s| {
            let ddl = s.spawn(|| {
                waiting.store(true, Ordering::SeqCst);
                l.lock_exclusive(2, LONG)
            });
            while !waiting.load(Ordering::SeqCst) {
                thread::yield_now();
            }
            thread::sleep(Duration::from_millis(200));
            // A new reader waits behind the DDL instead of overtaking it.
            assert!(l.lock_shared(3, SHORT).is_err());
            l.unlock_shared(1);
            ddl.join().unwrap().unwrap();
        });
        l.unlock_exclusive(2);
        l.lock_shared(3, SHORT).unwrap();
    }

    #[test]
    fn timed_out_exclusive_waiter_lets_readers_in() {
        let l = SchemaLock::default();
        l.lock_shared(1, SHORT).unwrap();
        assert!(l.lock_exclusive(2, SHORT).is_err());
        l.lock_shared(3, SHORT).unwrap();
    }
}
