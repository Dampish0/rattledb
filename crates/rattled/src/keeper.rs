//! The thread that lets pages stay in memory that nobody else needs, once the
//! data doesn't fit into it.

use crate::spaces::Shared;
use std::io;
use std::sync::Arc;
use std::thread;

pub fn start(shared: Arc<Shared>) -> io::Result<()> {
    thread::Builder::new().spawn(move || while !shared.autovacuum.stopped() {
        match shared.store.tend_pages() {
            Some(rest) => thread::sleep(rest),
            None => return,
        }
    })?;
    Ok(())
}
