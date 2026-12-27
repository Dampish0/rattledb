//! A value that many engines have in common until one of them changes it.
//!
//! Each session, and each call of a routine, has the definitions of the whole
//! database. A copy of its own takes time and memory for every table in it, and
//! most never change any.

use std::ops::{Deref, DerefMut};
use std::sync::Arc;

pub(super) struct Shared<T>(Arc<T>);

/// Make `to` the value that `from` is, if it isn't yet.
pub(super) fn follow<T>(to: &mut Arc<T>, from: &Arc<T>) {
    if !Arc::ptr_eq(to,from) { *to = from.clone(); }
}

impl<T> Shared<T> {
    pub(super) fn follow(&mut self, from: &Shared<T>) { follow(&mut self.0,&from.0); }
}

impl<T> Clone for Shared<T> {
    fn clone(&self) -> Self { Shared(self.0.clone()) }
}

impl<T: Default> Default for Shared<T> {
    fn default() -> Self { Shared(Arc::new(T::default())) }
}

impl<T> From<T> for Shared<T> {
    fn from(value: T) -> Self { Shared(Arc::new(value)) }
}

impl<T> Deref for Shared<T> {
    type Target = T;
    fn deref(&self) -> &T { &self.0 }
}

/// Changing it makes a copy first if anyone else has it too.
impl<T: Clone> DerefMut for Shared<T> {
    fn deref_mut(&mut self) -> &mut T { Arc::make_mut(&mut self.0) }
}
