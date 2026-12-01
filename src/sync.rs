//! Locking that survives a panic on another thread. No GTK.

use std::sync::{Mutex, MutexGuard, PoisonError};

/// A lock that recovers the data from a poisoned mutex. Every value Remotini keeps behind a
/// mutex stays usable after a panic elsewhere, so poisoning is ignored everywhere.
pub trait LockExt<T: ?Sized> {
    fn locked(&self) -> MutexGuard<'_, T>;
}

impl<T: ?Sized> LockExt<T> for Mutex<T> {
    fn locked(&self) -> MutexGuard<'_, T> {
        self.lock().unwrap_or_else(PoisonError::into_inner)
    }
}
