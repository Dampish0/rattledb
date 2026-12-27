//! One installer at a time. Waiters queue in order, each with its own
//! condition variable; removing the head always passes the wakeup on.
//!
//! A free gate goes to whoever asks first, even past the queue: a thread
//! that is already running takes it at once, while a waiter first has to be
//! scheduled, and leaving the gate idle for that long at every handoff would
//! limit all commits. `PASSES` bounds how often the head can be overtaken.
use std::collections::BTreeMap;
use std::sync::{Arc, Condvar, Mutex};
use std::time::Duration;
use types::SqlError;

/// So many times others may go before the first waiter; then it is its turn.
const PASSES: u32 = 16;

#[derive(Default)]
struct Line {
    next: u64,
    busy: bool,
    /// How often the first waiter was overtaken.
    passed: u32,
    queue: BTreeMap<u64, Arc<Condvar>>,
}

impl Line {
    /// The bell of whoever may go in now, to be rung once the line is free.
    fn next_bell(&self) -> Option<Arc<Condvar>> {
        if self.busy { return None; }
        self.queue.iter().next().map(|(_, bell)| bell.clone())
    }

    fn wake(&self) {
        if let Some(bell) = self.next_bell() { bell.notify_one(); }
    }

    /// Whether somebody who isn't queued may go in now.
    fn open(&self) -> bool { !self.busy && (self.queue.is_empty() || self.passed < PASSES) }

    /// Lets the waiter with this ticket in, if it is first and the gate is free.
    fn admit(&mut self, ticket: u64) -> bool {
        if self.busy || self.queue.keys().next() != Some(&ticket) { return false; }
        self.queue.remove(&ticket);
        self.passed = 0;
        true
    }

    fn remove(&mut self, ticket: u64) {
        self.queue.remove(&ticket);
        self.wake();
    }
}

#[derive(Default)]
pub struct Gate(Mutex<Line>, Arc<store::running::Running>);
pub struct Lease<'a>(&'a Gate);

impl Gate {
    pub fn new(running: Arc<store::running::Running>) -> Gate { Gate(Mutex::default(), running) }

    /// Enter only if nobody is in or waits.
    pub fn try_enter(&self) -> Option<Lease<'_>> {
        let mut line = self.0.lock().unwrap_or_else(|e| e.into_inner());
        if line.busy || !line.queue.is_empty() { return None; }
        line.busy = true;
        Some(Lease(self))
    }

    /// Whether nobody is in or waits. That can change at any time.
    pub fn idle(&self) -> bool {
        let line = self.0.lock().unwrap_or_else(|e| e.into_inner());
        !line.busy && line.queue.is_empty()
    }

    pub fn enter(&self, check: impl Fn() -> Result<(), SqlError>) -> Result<Lease<'_>, SqlError> { self.join(check,false) }

    /// The same, but nobody goes past the queue as long as this one is in it.
    /// For work that would hardly get on otherwise, beside statements that
    /// each take long.
    pub fn enter_next(&self, check: impl Fn() -> Result<(), SqlError>) -> Result<Lease<'_>, SqlError> { self.join(check,true) }

    fn join(&self, check: impl Fn() -> Result<(), SqlError>, next: bool) -> Result<Lease<'_>, SqlError> {
        let mut line = self.0.lock().unwrap_or_else(|e| e.into_inner());
        if line.open() {
            if !line.queue.is_empty() { line.passed = line.passed.saturating_add(1); }
        } else {
            let ticket = line.next;
            line.next = ticket.checked_add(1)
                .ok_or_else(|| SqlError::new("54000", "admission ticket exhausted".to_string()))?;
            let bell = Arc::new(Condvar::new());
            line.queue.insert(ticket, bell.clone());
            loop {
                if next { line.passed = PASSES; }
                let (guard, _) = bell.wait_timeout(line, Duration::from_millis(10))
                    .unwrap_or_else(|e| e.into_inner());
                line = guard;
                if line.admit(ticket) { break; }
                drop(line);
                let result = check();
                line = self.0.lock().unwrap_or_else(|e| e.into_inner());
                if let Err(e) = result {
                    line.remove(ticket);
                    return Err(e);
                }
                if line.admit(ticket) { break; }
            }
        }
        line.busy = true;
        Ok(Lease(self))
    }
}

impl Drop for Lease<'_> {
    fn drop(&mut self) {
        self.0.1.installed();
        let mut line = self.0.0.lock().unwrap_or_else(|e| e.into_inner());
        line.busy = false;
        let bell = line.next_bell();
        drop(line);
        if let Some(bell) = bell { bell.notify_one(); }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn try_enter_leaves_the_queue_alone() {
        let gate = Gate::default();
        let held = gate.try_enter();
        assert!(held.is_some());
        assert!(gate.try_enter().is_none() && !gate.idle());
        drop(held);
        assert!(gate.idle());
        assert!(gate.enter(|| Ok(())).is_ok());
        assert!(gate.try_enter().is_some());
    }

    #[test]
    fn the_first_waiter_is_overtaken_only_so_often() {
        let mut line = Line::default();
        assert!(line.open());
        line.queue.insert(0, Arc::new(Condvar::new()));
        line.queue.insert(1, Arc::new(Condvar::new()));
        assert!(line.open());
        line.passed = PASSES;
        assert!(!line.open());
        assert!(!line.admit(1));
        line.busy = true;
        assert!(!line.admit(0));
        line.busy = false;
        assert!(line.admit(0));
        assert!(line.passed == 0 && line.open());
    }

    #[test]
    fn nobody_overtakes_who_must_be_next() {
        let gate = Gate::default();
        let held = gate.try_enter();
        std::thread::scope(|s| {
            let next = s.spawn(|| { let lease = gate.enter_next(|| Ok(())); lease.is_ok() });
            while gate.0.lock().unwrap_or_else(|e| e.into_inner()).queue.is_empty() { std::thread::yield_now(); }
            assert!(!gate.0.lock().unwrap_or_else(|e| e.into_inner()).open());
            drop(held);
            assert!(next.join().unwrap_or(false));
        });
        assert!(gate.try_enter().is_some());
    }

    #[test]
    fn remove_only_our_ticket() {
        let mut line = Line::default();
        for n in 0..4 { line.queue.insert(n, Arc::new(Condvar::new())); }
        for n in [2,0,3] { line.remove(n); }
        assert!(line.queue.keys().copied().collect::<Vec<_>>() == vec![1]);
        line.remove(1);
        assert!(line.queue.is_empty());
    }
}
