//! The thread that makes checkpoints, so that no statement has to wait for
//! one. A server that shuts down makes the last one itself.

use crate::spaces::Shared;
use std::io;
use std::sync::Arc;
use std::thread;
use std::time::Duration;

/// How often it looks whether one is due.
const PAUSE_MS: u64 = 50;

pub fn start(shared: Arc<Shared>) -> io::Result<()> {
    thread::Builder::new().spawn(move || loop {
        if let Err(e) = shared.store.tend() {
            // The store takes no more writers after most of these.
            eprintln!("rattled: checkpoint failed: {} {}", e.code, e.message);
            thread::sleep(Duration::from_secs(1));
        }
        thread::sleep(Duration::from_millis(PAUSE_MS));
    })?;
    Ok(())
}
