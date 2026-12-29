//! The thread that makes checkpoints, so that no statement has to wait for
//! one, and those that prepare the log's next segment and sync it behind a
//! load. A server that shuts down makes the last one itself. Also the command
//! CHECKPOINT, which runs beside the writers and so can come between two.

use crate::analyzing::{reading, step};
use crate::batch::Batch;
use crate::spaces::Shared;
use std::io;
use std::sync::Arc;
use std::thread;
use std::time::Duration;
use tls::Stream as TcpStream;
use types::SqlError;

/// How often it looks whether one is due.
const PAUSE_MS: u64 = 50;

/// How often the other one looks how far the log has come.
const LOG_PAUSE_MS: u64 = 10;

pub fn start(shared: Arc<Shared>) -> io::Result<()> {
    let synced = shared.clone();
    thread::Builder::new().spawn(move || loop {
        // Commits find out for themselves if the log takes no more.
        if synced.store.follow_log().is_err() { thread::sleep(Duration::from_secs(1)); }
    })?;
    let log = shared.clone();
    thread::Builder::new().spawn(move || loop {
        let pause = match log.store.reserve_log() {
            Ok(true) => continue,
            Ok(false) => LOG_PAUSE_MS,
            // A full disk, or a log that takes no more. Commits find out
            // for themselves whether they have the room they need.
            Err(_) => 1000,
        };
        thread::sleep(Duration::from_millis(pause));
    })?;
    thread::Builder::new().spawn(move || loop {
        let tended = shared.store.tend().and_then(|done| if done { shared.node.tidy(&shared.store) } else { Ok(()) });
        if let Err(e) = tended {
            // The store takes no more writers after most of these.
            eprintln!("rattled: checkpoint failed: {} {}", e.code, e.message);
            thread::sleep(Duration::from_secs(1));
        }
        if let Err(e) = shared.show_late() {
            eprintln!("rattled: log not shown: {} {}", e.code, e.message);
        }
        thread::sleep(Duration::from_millis(PAUSE_MS));
    })?;
    Ok(())
}

/// CHECKPOINT outside of a transaction block. Inside, the transaction itself
/// may be the active writer, and the engine makes a fuzzy one.
pub fn command(batch: &mut Batch, stream: &Arc<TcpStream>) -> Result<engine::QueryResult, SqlError> {
    let done = step(batch, stream, &reading()?, "SELECT", |db| db.may_checkpoint())?;
    batch.checkpoint()?;
    Ok(done)
}
