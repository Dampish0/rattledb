//! What a standby has promised to keep. It repeats a range of log while that
//! is still on its way to the disk, but no page may reach its file with a
//! change that the log could lose, or that a restart would cut off because
//! the promise (`received` in krait.replication) doesn't cover it. So the
//! buffer pool asks here before it writes a page.
use crate::{corrupt, offline};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use storage::WalFlush;
use types::SqlError;
use wal::Wal;

#[derive(Default)]
struct Steps {
    /// The log is with the writer up to here, though perhaps not on disk.
    logged: u64,
    failed: bool,
}

pub(crate) struct Gate {
    /// Up to here a restart keeps the log. All of it on a primary.
    kept: AtomicU64,
    steps: Mutex<Steps>,
    moved: Condvar,
}

impl Gate {
    /// `received` is None on a primary, where nothing is ever cut off.
    pub fn new(received: Option<u64>) -> Gate {
        Gate { kept: AtomicU64::new(received.unwrap_or(u64::MAX)), steps: Mutex::default(), moved: Condvar::new() }
    }

    fn lock(&self) -> MutexGuard<'_, Steps> { self.steps.lock().unwrap_or_else(|e| e.into_inner()) }

    /// The log is kept up to `lsn` from now on.
    pub fn keep(&self, lsn: u64) {
        let steps = self.lock();
        self.kept.store(lsn, Ordering::Release);
        drop(steps);
        self.moved.notify_all();
    }

    pub fn logged(&self, lsn: u64) {
        self.lock().logged = lsn;
        self.moved.notify_all();
    }

    /// The log couldn't be written. Nobody may wait for it any more.
    pub fn fail(&self) {
        self.lock().failed = true;
        self.moved.notify_all();
    }

    /// Wait until a page with this LSN may go to its file.
    pub fn pass(&self, lsn: u64) -> Result<(), SqlError> {
        if lsn <= self.kept.load(Ordering::Acquire) { return Ok(()); }
        let mut steps = self.lock();
        while lsn > self.kept.load(Ordering::Acquire) {
            if steps.failed { return Err(offline()); }
            steps = self.moved.wait(steps).map_err(|_| corrupt())?;
        }
        Ok(())
    }

    /// Wait until the writer has the log up to `lsn`.
    pub fn await_logged(&self, lsn: u64) -> Result<(), SqlError> {
        let mut steps = self.lock();
        while steps.logged < lsn {
            if steps.failed { return Err(offline()); }
            steps = self.moved.wait(steps).map_err(|_| corrupt())?;
        }
        Ok(())
    }
}

/// Stands between the buffer pool and the files.
pub(crate) struct Barrier(pub Arc<Wal>, pub Arc<Gate>);

impl WalFlush for Barrier {
    fn flush_to(&self, lsn: u64) -> Result<(), SqlError> {
        self.1.pass(lsn)?;
        self.0.flush_to(lsn)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[test]
    fn waits_for_the_promise_or_the_failure() {
        let gate = Arc::new(Gate::new(Some(100)));
        assert!(gate.pass(100).is_ok());
        let other = gate.clone();
        let page = std::thread::spawn(move || other.pass(150));
        let other = gate.clone();
        let undo = std::thread::spawn(move || other.await_logged(150));
        std::thread::sleep(Duration::from_millis(20));
        assert!(!page.is_finished() && !undo.is_finished());
        gate.logged(200);
        assert!(undo.join().unwrap().is_ok());
        gate.keep(149);
        std::thread::sleep(Duration::from_millis(20));
        assert!(!page.is_finished());
        gate.keep(200);
        assert!(page.join().unwrap().is_ok());
        let other = gate.clone();
        let page = std::thread::spawn(move || other.pass(201));
        std::thread::sleep(Duration::from_millis(20));
        gate.fail();
        assert!(page.join().unwrap().is_err());
        assert!(gate.pass(200).is_ok() && gate.await_logged(201).is_err());
        assert!(Gate::new(None).pass(u64::MAX).is_ok());
    }
}
