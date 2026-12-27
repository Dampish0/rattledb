//! The thread that makes checkpoints, so that no statement has to wait for
//! one. A server that shuts down makes the last one itself. Also the command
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

/// CHECKPOINT outside of a transaction block. Inside, the transaction itself
/// may be the active writer, and the engine makes a fuzzy one.
pub fn command(batch: &mut Batch, stream: &Arc<TcpStream>) -> Result<engine::QueryResult, SqlError> {
    let done = step(batch, stream, &reading()?, "SELECT", |db| db.may_checkpoint())?;
    batch.checkpoint()?;
    Ok(done)
}
