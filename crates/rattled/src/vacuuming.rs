//! VACUUM beside writers. Like ANALYZE it reads each table from a snapshot,
//! holding no writer off. Only to free index pages that deletions emptied does
//! it take the writer's place, a few pages at a time and only if there are any.
//! See docs/store.md "VACUUM".

use super::Batch;
use crate::analyzing::{beside_writers, reading, step, store};
use engine::QueryResult;
use sql::{Maintain, Statement};
use std::sync::Arc;
use tls::Stream as TcpStream;
use types::SqlError;

/// Whether a VACUUM that begins now leaves the tables in their files, and can
/// commit table by table.
pub fn plain(batch: &Batch, spec: &Maintain) -> bool {
    beside_writers(batch) && !spec.full && !spec.options.iter().any(|o| o.name.eq_ignore_ascii_case("full"))
}

/// Free the pages that `place` tells of, letting others commit in between.
fn sweep(batch: &Batch, place: &::store::Emptied) -> Result<(), SqlError> {
    loop {
        let _lease = batch.shared.gate.enter(|| batch.check_cancel())?;
        if batch.standby() || batch.space.lock().offline { return Err(super::offline()); }
        if !batch.space.store.sweep_index(place)? { return Ok(()); }
    }
}

/// The whole of a VACUUM command that isn't FULL.
pub fn command(batch: &mut Batch, stream: &Arc<TcpStream>, statement: &Statement, spec: &Maintain)
    -> Result<QueryResult, SqlError> {
    let found = step(batch, stream, &reading()?, "SELECT", |db| db.vacuum_targets(spec))?;
    let (targets, mut result) = found.ok_or_else(|| SqlError::new("XX000", "VACUUM FULL beside writers".to_string()))?;
    let storing = sql::parse("ANALYZE")?.into_iter().next()
        .ok_or_else(|| SqlError::new("XX000", "no statement".to_string()))?;
    for target in &targets {
        batch.check_cancel()?;
        if target.temporary() {
            result.notices.extend(step(batch, stream, statement, "VACUUM", |db| db.vacuum_whole(spec, target))?);
            continue;
        }
        let read = step(batch, stream, &reading()?, "SELECT", |db| db.vacuum_read(spec, target))?;
        let Some((sample, emptied)) = read else { continue };
        for place in &emptied { sweep(batch, place)?; }
        result.notices.extend(store(batch, stream, &storing, |db| db.analyze_write(sample, false))?);
    }
    Ok(result)
}
