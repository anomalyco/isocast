//! Locks for state a panic can leave half-updated.
//!
//! Ordinary locks in the engine and daemon recover from poisoning so a panic
//! contained on one thread does not make every other thread touching the same
//! lock panic too, and failed housekeeping cannot end a recording whose data
//! is intact. The few locks whose state must not be used once a mutation was
//! cut short (the engine's and daemon's control state, the program's routes,
//! the scene thread's input and output) are a [`Critical`] instead. It wraps
//! `std::sync::Mutex` (avoiding `parking_lot`'s yield-based contention path on
//! Darwin) and always recovers `std`'s poison flag so `broken` is the sole
//! transaction-poison signal. Its [`Critical::lock`] is a transaction: if a
//! panic unwinds while the guard is held, the state is marked broken, and the
//! owner finalizes recordings through its emergency path. A [`Critical::read`]
//! guard can't change the state, so a panic under it breaks nothing.
use std::ops::{Deref, DerefMut};
use std::sync::atomic::{AtomicBool, Ordering};
pub use std::sync::{Condvar, WaitTimeoutResult};
use std::sync::{Mutex, MutexGuard, PoisonError, TryLockError};
use std::time::Duration;

/// A mutex whose state counts as broken when a panic unwinds through a
/// mutable guard (see the module documentation).
pub struct Critical<T: ?Sized> {
    broken: AtomicBool,
    lock: Mutex<T>,
}

impl<T> Critical<T> {
    pub const fn new(value: T) -> Self {
        Self {
            broken: AtomicBool::new(false),
            lock: Mutex::new(value),
        }
    }
}

impl<T: Default> Default for Critical<T> {
    fn default() -> Self {
        Self::new(T::default())
    }
}

impl<T: ?Sized> Critical<T> {
    fn try_acquire(&self) -> Option<MutexGuard<'_, T>> {
        match self.lock.try_lock() {
            Ok(guard) => Some(guard),
            Err(TryLockError::Poisoned(err)) => Some(err.into_inner()),
            Err(TryLockError::WouldBlock) => None,
        }
    }

    /// Lock to change the state: a panic before the guard is dropped marks
    /// the state broken.
    pub fn lock(&self) -> Transaction<'_, T> {
        Transaction {
            panicking: std::thread::panicking(),
            guard: Some(self.lock.lock().unwrap_or_else(PoisonError::into_inner)),
            broken: &self.broken,
        }
    }

    /// [`Self::lock`] without waiting: `None` while another thread holds it.
    pub fn try_lock(&self) -> Option<Transaction<'_, T>> {
        Some(Transaction {
            panicking: std::thread::panicking(),
            guard: Some(self.try_acquire()?),
            broken: &self.broken,
        })
    }

    /// Lock only to look: a panic under this guard leaves the state intact.
    pub fn read(&self) -> Read<'_, T> {
        Read(self.lock.lock().unwrap_or_else(PoisonError::into_inner))
    }

    /// Read without waiting or marking state broken if the reader panics.
    pub fn try_read(&self) -> Option<Read<'_, T>> {
        self.try_acquire().map(Read)
    }

    /// Whether a panic cut a transaction short, so the state may be
    /// inconsistent and recordings must be finalized by the emergency path.
    pub fn is_broken(&self) -> bool {
        self.broken.load(Ordering::SeqCst)
    }
}

/// Mutable access to a [`Critical`]'s state.
pub struct Transaction<'a, T: ?Sized> {
    guard: Option<MutexGuard<'a, T>>,
    broken: &'a AtomicBool,
    /// Already unwinding when locked (a destructor during a panic): like
    /// std's poisoning, only a panic that starts under the guard counts.
    panicking: bool,
}

impl<T> Transaction<'_, T> {
    /// Wait on `condvar`, unlocked meanwhile.
    pub fn wait(&mut self, condvar: &Condvar) {
        let guard = self.guard.take().expect("transaction guard is held");
        self.guard = Some(condvar.wait(guard).unwrap_or_else(PoisonError::into_inner));
    }

    /// [`Self::wait`] for at most `timeout`.
    pub fn wait_for(&mut self, condvar: &Condvar, timeout: Duration) -> WaitTimeoutResult {
        let guard = self.guard.take().expect("transaction guard is held");
        let (guard, result) = condvar
            .wait_timeout(guard, timeout)
            .unwrap_or_else(PoisonError::into_inner);
        self.guard = Some(guard);
        result
    }

    /// Wait on `condvar` while `condition` holds, for at most `timeout`.
    pub fn wait_while_for(
        &mut self,
        condvar: &Condvar,
        timeout: Duration,
        mut condition: impl FnMut(&mut T) -> bool,
    ) -> WaitTimeoutResult {
        // Mark `broken` before `wait_timeout_while` drops the moved guard on
        // unwind, so no waiter can lock the state and observe it unbroken.
        struct UnwindMark<'a> {
            broken: &'a AtomicBool,
            armed: bool,
        }
        impl Drop for UnwindMark<'_> {
            fn drop(&mut self) {
                if self.armed {
                    self.broken.store(true, Ordering::SeqCst);
                }
            }
        }
        let guard = self.guard.take().expect("transaction guard is held");
        let broken = self.broken;
        let arm = !self.panicking;
        let (guard, result) = condvar
            .wait_timeout_while(guard, timeout, |value| {
                let mut mark = UnwindMark { broken, armed: arm };
                let keep = condition(value);
                mark.armed = false;
                keep
            })
            .unwrap_or_else(PoisonError::into_inner);
        self.guard = Some(guard);
        result
    }
}

impl<T: ?Sized> Deref for Transaction<'_, T> {
    type Target = T;
    fn deref(&self) -> &T {
        self.guard.as_deref().expect("transaction guard is held")
    }
}

impl<T: ?Sized> DerefMut for Transaction<'_, T> {
    fn deref_mut(&mut self) -> &mut T {
        self.guard
            .as_deref_mut()
            .expect("transaction guard is held")
    }
}

impl<T: ?Sized> Drop for Transaction<'_, T> {
    fn drop(&mut self) {
        if !self.panicking && (std::thread::panicking() || self.guard.is_none()) {
            self.broken.store(true, Ordering::SeqCst);
        }
    }
}

/// Shared access to a [`Critical`]'s state.
pub struct Read<'a, T: ?Sized>(MutexGuard<'a, T>);

impl<T: ?Sized> Deref for Read<'_, T> {
    type Target = T;
    fn deref(&self) -> &T {
        &self.0
    }
}

#[cfg(test)]
mod monitor_read_tests {
    use std::sync::Arc;
    use std::time::{Duration, Instant};

    use super::{Condvar, Critical};

    #[test]
    fn try_read_is_nonblocking_and_cannot_poison_recording_state() {
        let state = Critical::new(7);
        let held = state.read();
        assert!(state.try_read().is_none());
        drop(held);
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _read = state.try_read().unwrap();
            panic!("monitor read failed");
        }));
        assert!(result.is_err());
        assert!(!state.is_broken());
        assert_eq!(*state.read(), 7);
        assert_eq!(*state.try_read().unwrap(), 7);
        assert_eq!(*state.try_lock().unwrap(), 7);
    }

    #[test]
    fn wait_for_and_wait_while_for_timeout_and_wake() {
        let pair = Arc::new((Critical::new(0u32), Condvar::new()));
        let mut tx = pair.0.lock();
        let deadline = Instant::now() + Duration::from_millis(500);
        while !tx.wait_for(&pair.1, Duration::from_millis(5)).timed_out() {
            assert!(Instant::now() < deadline, "wait_for never timed out");
        }
        assert!(
            tx.wait_while_for(&pair.1, Duration::from_millis(5), |v| *v == 0)
                .timed_out()
        );

        let waker = pair.clone();
        let handle = std::thread::spawn(move || {
            *waker.0.lock() = 1;
            waker.1.notify_all();
        });
        let res = tx.wait_while_for(&pair.1, Duration::from_secs(5), |v| *v == 0);
        assert!(!res.timed_out());
        assert_eq!(*tx, 1);
        handle.join().unwrap();

        let waker = pair.clone();
        let handle = std::thread::spawn(move || {
            *waker.0.lock() = 2;
            waker.1.notify_all();
        });
        while *tx < 2 {
            assert!(!tx.wait_for(&pair.1, Duration::from_secs(5)).timed_out());
        }
        drop(tx);
        handle.join().unwrap();
        assert!(!pair.0.is_broken());
    }

    #[test]
    fn panic_in_wait_while_for_condition_marks_broken() {
        let state = Critical::new(1u32);
        let cv = Condvar::new();
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let mut tx = state.lock();
            *tx = 2;
            let _ = tx.wait_while_for(&cv, Duration::from_secs(1), |_| panic!("bad predicate"));
        }));
        assert!(result.is_err());
        assert!(state.is_broken());
        assert_eq!(*state.read(), 2);
        assert_eq!(*state.try_lock().unwrap(), 2);
    }
}
