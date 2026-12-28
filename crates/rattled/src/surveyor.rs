//! The thread that learns how much room the pages of large tables have, for
//! inserts after a start.

use crate::spaces::Shared;
use std::io;
use std::sync::Arc;
use std::thread;
use std::time::Duration;

/// How often it looks whether a table waits for it.
const PAUSE_MS: u64 = 100;

/// It rests so many times as long as it has worked, which leaves statements
/// seven eighths of the disk.
const REST: u32 = 7;

pub fn start(shared: Arc<Shared>) -> io::Result<()> {
    thread::Builder::new().spawn(move || while !shared.autovacuum.stopped() {
        let done = shared.store.survey_wanted(&mut |took| {
            thread::sleep(took.saturating_mul(REST));
            !shared.autovacuum.stopped()
        });
        match done {
            // Its table was dropped.
            Err(e) if e.code == "42P01" => {}
            Err(e) => eprintln!("rattled: room in a table not looked for: {} {}", e.code, e.message),
            Ok(()) => {}
        }
        thread::sleep(Duration::from_millis(PAUSE_MS));
    })?;
    Ok(())
}
