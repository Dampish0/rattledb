//! A lock around something that a session may never use, such as its cursors.
//!
//! Every statement and transaction has to ask whether there is any of it to
//! mark, end or roll back. As long as nobody has taken the lock there is
//! none, which one look at a flag tells.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{LockResult, Mutex, MutexGuard};

#[derive(Default)]
pub(super) struct Seldom<T> {
    used: AtomicBool,
    state: Mutex<T>,
}

impl<T> Seldom<T> {
    /// The value is no longer the default one from here on, as far as others can tell.
    pub fn lock(&self) -> LockResult<MutexGuard<'_, T>> {
        if !self.used.load(Ordering::Relaxed) { self.used.store(true, Ordering::Release); }
        self.state.lock()
    }

    /// Whether the value is still the default one, since nobody has had the lock.
    pub fn unused(&self) -> bool { !self.used.load(Ordering::Acquire) }

    /// Make it the default one again, for one who has it alone.
    pub fn reset(&mut self) where T: Default {
        if self.unused() { return; }
        *self.state.get_mut().unwrap_or_else(|e| e.into_inner()) = T::default();
        self.state.clear_poison();
        self.used.store(false, Ordering::Release);
    }
}
