//! VACUUM beside writers. Like ANALYZE it reads each table from a snapshot,
//! holding no writer off. Only to free index pages that deletions emptied does
//! it take the writer's place, a few pages at a time and only if there are any.
//! VACUUM FULL keeps others off the one table that it writes anew.
//! See docs/store.md "VACUUM".

use super::Batch;
use crate::analyzing::{beside_writers, reading, step, store};
use engine::QueryResult;
use sql::{Maintain, Statement};
use std::sync::Arc;
use tls::Stream as TcpStream;
use types::SqlError;

/// Free the pages that `place` tells of, letting others commit in between.
fn sweep(batch: &Batch, place: &::store::Emptied) -> Result<(), SqlError> {
    loop {
        let _lease = batch.shared.gate.enter(|| batch.check_cancel())?;
        if batch.standby() || batch.space.lock().offline { return Err(super::offline()); }
        if !batch.space.store.sweep_index(place)? { return Ok(()); }
    }
}

/// Write one table anew for VACUUM FULL, in a transaction of its own that
/// starts over like any statement: with the database to itself, and in the
/// end under the lease, if it can't run beside others.
fn rewrite(batch: &mut Batch, stream: &Arc<TcpStream>, spec: &Maintain, target: &engine::AnalyzeTarget) -> Result<(), SqlError> {
    let statement = target.rewriting();
    let (mut leased, mut reruns) = (false, 0u32);
    let done = loop {
        if let Err(e) = batch.note_statement(&statement, stream, "VACUUM", Some("read committed")) { break Err(e); }
        let db = match batch.acquire() { Ok(db) => db, Err(e) => break Err(e) };
        let done = db.vacuum_full(spec, target);
        db.clear_probe();
        if done.is_ok() || leased || !db.snapshot_denied() { break done; }
        drop(db.error_notices());
        if db.outdated() && reruns < 64 {
            reruns = reruns.saturating_add(1);
            db.again();
            batch.rerun();
        } else { leased = batch.force_lease(); }
    };
    let finished = batch.finish(done.is_ok(), Some(stream));
    done?;
    finished.map(|_| ())
}

/// The whole of a VACUUM command.
pub fn command(batch: &mut Batch, stream: &Arc<TcpStream>, statement: &Statement, spec: &Maintain)
    -> Result<QueryResult, SqlError> {
    let engine::VacuumTargets { full, all: targets, mut result } = step(batch, stream, &reading()?, "SELECT", |db| db.vacuum_targets(spec))?;
    let storing = sql::parse("ANALYZE")?.into_iter().next()
        .ok_or_else(|| SqlError::new("XX000", "no statement".to_string()))?;
    for target in &targets {
        batch.check_cancel()?;
        if target.temporary() {
            result.notices.extend(step(batch, stream, statement, "VACUUM", |db| db.vacuum_whole(spec, target))?);
            continue;
        }
        if full { rewrite(batch, stream, spec, target)?; }
        let read = step(batch, stream, &reading()?, "SELECT", |db| db.vacuum_read(spec, target))?;
        let Some((sample, emptied)) = read else { continue };
        for place in &emptied { sweep(batch, place)?; }
        result.notices.extend(store(batch, stream, &storing, |db| db.analyze_write(sample, false))?);
    }
    Ok(result)
}
