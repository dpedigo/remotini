//! Locking that survives a panic on another thread, and starting named threads. No GTK.

use std::sync::{Mutex, MutexGuard, PoisonError};
use std::thread::JoinHandle;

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

/// Runs `body` on a new thread called `name`. If the thread can't be started, this is logged and
/// `body` is dropped with what it holds.
pub fn spawn_thread(name: &str, body: impl FnOnce() + Send + 'static) -> Option<JoinHandle<()>> {
    std::thread::Builder::new()
        .name(name.to_owned())
        .spawn(body)
        .inspect_err(|error| tracing::warn!(%error, name, "could not start a thread"))
        .ok()
}
