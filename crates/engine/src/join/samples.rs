//! How many rows of a table have the same key, and how many it has.
//!
//! Nothing in the schema says it for a column that isn't unique: a post has
//! three replies, a label a thousand issues. But it decides whether an index
//! finds a few rows for each row of another table or a good part of all. So a
//! few rows, spread over the table, tell how often the index has their keys.
//! A key with many rows is met more often, which the mean of the inverse sets
//! right: a table has as many keys as its rows times that mean.
use super::*;
use crate::index::Index;

/// How many rows are looked at, how many have to be found for an answer, and
/// at how many places of a page.
const PLACES: usize = 16;
const ENOUGH: usize = 4;
const SLOTS: u16 = 8;

/// How many entries are counted for each, and for the first if all have more.
const SHORT: usize = 128;
const LONG: usize = 16_384;

/// What was found out about an index, for a table of `rows` rows.
#[derive(Clone)]
pub(crate) struct Sample {
    rows: usize,
    /// How many rows have the same first column, the same two, and so on.
    repeats: Vec<f64>,
}

/// How many rows of `table` have the same values in the first column of
/// `index`, in the first two and so on, up to `depth`. The session keeps that
/// until the table has twice or half the rows.
pub(super) fn repeats(db: &Engine, table: &Table, index: &Index, depth: usize) -> Result<Option<Vec<f64>>,SqlError> {
    let tx = db.tx()?;
    let Some(rows) = size(db,table)? else { return Ok(None); };
    // The rows that a serializable transaction reads this way would count.
    if rows < MANY || depth == 0 || tx.ssi_session().is_some() { return Ok(None); }
    let kept = db.samples.lock().map_err(|_| no_transaction())?.get(&index.oid).cloned();
    if let Some(s) = kept.filter(|s| s.repeats.len() >= depth && s.rows / 2 <= rows && rows / 2 <= s.rows) { return Ok(Some(s.repeats)); }
    let keep: Vec<bool> = (0..table.columns.len()).map(|n| index.keys.contains(&n)).collect();
    let pages = u32::try_from(tx.relation_bytes(table.oid)? / 8192).unwrap_or(0);
    let mut getter = tx.getter(table.oid)?;
    let mut keys: Vec<Row> = Vec::new();
    for n in 0..PLACES as u32 {
        let page = (u64::from(pages) * u64::from(n) / PLACES as u64) as u32;
        for slot in 1..=SLOTS {
            let mut row = Vec::new();
            if !getter.read((page,slot),&keep,&mut row)? { continue; }
            table.complete(&mut row);
            let key: Row = index.keys.iter().take(depth).map_while(|i| row.get(*i).cloned()).collect();
            if key.len() == depth && !key.iter().any(Value::is_null) { keys.push(key); }
            break;
        }
    }
    let count = |key: &[Value],most: usize| -> Result<usize,SqlError> {
        let mut count = 0usize;
        tx.range(index.oid,btree::Bound::Included(key),btree::Bound::Included(key),btree::Direction::Forward,|_,_| {
            count = count.saturating_add(1);
            Ok(count < most)
        })?;
        Ok(count)
    };
    let mut repeats = Vec::with_capacity(depth);
    for length in 1..=depth {
        db.check_cancel()?;
        let (mut found,mut inverse,mut least) = (0usize,0f64,SHORT);
        for key in &keys {
            let n = count(key.get(..length).unwrap_or_default(),SHORT)?;
            // A partial index may lack the row.
            if n == 0 { continue; }
            found = found.saturating_add(1);
            inverse += 1.0 / n as f64;
            least = least.min(n);
        }
        if found < ENOUGH { return Ok(None); }
        let mean = found as f64 / inverse;
        let first = keys.first().and_then(|k| k.get(..length));
        repeats.push(match first.filter(|_| least >= SHORT) { Some(key) => mean.max(count(key,LONG)? as f64),None => mean });
    }
    db.samples.lock().map_err(|_| no_transaction())?.insert(index.oid,Sample { rows,repeats: repeats.clone() });
    Ok(Some(repeats))
}

/// How many pages are looked at for the size of a table, and after how many
/// empty places in a row one is taken to end.
const SPOTS: u32 = 4;
const GAP: u16 = 8;

/// About how many rows `table` has. An image in memory knows it. A server that
/// has just started has none yet, nor has one whose database is larger than
/// the memory for it. Then the size of the file tells, and the rows on a few
/// of its pages, which the session keeps until the file is twice or half as
/// large. None for tables of the catalog and where a read would count.
pub(crate) fn size(db: &Engine, table: &Table) -> Result<Option<usize>,SqlError> {
    let tx = db.tx()?;
    if let Some(rows) = tx.about(table.oid) { return Ok(Some(rows)); }
    if table.oid < FIRST_USER || tx.ssi_session().is_some() { return Ok(None); }
    let pages = usize::try_from(tx.relation_bytes(table.oid)? / 8192).unwrap_or(0);
    if pages == 0 { return Ok(None); }
    let kept = db.samples.lock().map_err(|_| no_transaction())?.get(&table.oid).cloned();
    let known = kept.filter(|s| s.rows / 2 <= pages && pages / 2 <= s.rows).and_then(|s| s.repeats.first().copied());
    let each = match known {
        Some(each) => each,
        None => {
            let keep = vec![false; table.columns.len()];
            let mut getter = tx.getter(table.oid)?;
            let (mut found,mut row) = (0usize,Vec::new());
            for n in 0..SPOTS {
                let page = u32::try_from(pages as u64 * u64::from(n) / u64::from(SPOTS)).unwrap_or(0);
                let mut empty = 0u16;
                for slot in 1..=u16::MAX {
                    if getter.read((page,slot),&keep,&mut row)? { found = found.saturating_add(1); empty = 0; continue; }
                    empty = empty.saturating_add(1);
                    if empty >= GAP { break; }
                }
            }
            let each = found as f64 / f64::from(SPOTS);
            db.samples.lock().map_err(|_| no_transaction())?.insert(table.oid,Sample { rows: pages,repeats: vec![each] });
            each
        }
    };
    Ok(Some((pages as f64 * each) as usize))
}

/// Whether more than a third of the rows of `table` seem to have the values
/// `key` in the first columns of `index`: so many are read sooner by reading
/// all, which several threads can do.
pub(crate) fn common(db: &Engine, table: &Table, index: &Index, key: &[Value]) -> Result<bool,SqlError> {
    let tx = db.tx()?;
    let columns = index.keys.get(..key.len()).unwrap_or_default();
    if columns.is_empty() { return Ok(false); }
    let keep: Vec<bool> = (0..table.columns.len()).map(|n| columns.contains(&n)).collect();
    let pages = u32::try_from(tx.relation_bytes(table.oid)? / 8192).unwrap_or(0);
    let mut getter = tx.getter(table.oid)?;
    let (mut found,mut same) = (0usize,0usize);
    for n in 0..TESTED as u32 {
        let page = (u64::from(pages) * u64::from(n) / TESTED as u64) as u32;
        let first = (n % u32::from(SLOTS)) as u16;
        for i in 0..SLOTS {
            let slot = (first.saturating_add(i) % SLOTS).saturating_add(1);
            let mut row = Vec::new();
            if !getter.read((page,slot),&keep,&mut row)? { continue; }
            table.complete(&mut row);
            found = found.saturating_add(1);
            if columns.iter().zip(key).all(|(n,v)| row.get(*n) == Some(v)) { same = same.saturating_add(1); }
            break;
        }
    }
    Ok(found >= TESTED / 2 && same.saturating_mul(3) > found)
}

/// How many rows `share` tests, and the least part that they can tell of.
const TESTED: usize = 64;
pub(super) const LEAST: f64 = 0.5 / TESTED as f64;

/// Which part of the rows of `table` probably passes all of `terms`, and which
/// those that `told` marks. A guess goes by what a condition looks like, but a
/// tenant can have half of the rows or none. So some rows, spread over the
/// table, are tested. None if that can't be done.
pub(super) fn share(engine: &Execution, table: &Table, terms: &[Bound], told: &[bool]) -> Result<Option<(f64,f64)>,SqlError> {
    let db = engine.engine;
    let tx = db.tx()?;
    if terms.is_empty() || terms.len() != told.len() || tx.ssi_session().is_some() || !terms.iter().all(|t| quiet(t) && db.portable(t)) { return Ok(None); }
    let mut keep = vec![false; table.columns.len()];
    for t in terms { if !query::mark_columns(t,&mut keep) { return Ok(None); } }
    let pages = u32::try_from(tx.relation_bytes(table.oid)? / 8192).unwrap_or(0);
    let mut getter = tx.getter(table.oid)?;
    let (mut found,mut all,mut among) = (0usize,0usize,0usize);
    // A small table has several of them on each page. The first rows of a page
    // don't tell about the others: a table is often written kind by kind.
    let each = size(db,table)?.unwrap_or(0).checked_div(pages as usize).unwrap_or(0);
    let turns = TESTED.checked_div(pages as usize).unwrap_or(1).max(1);
    for n in 0..TESTED as u32 {
        let page = (u64::from(pages) * u64::from(n) / TESTED as u64) as u32;
        // Not always the first of a page: rows are often written in a pattern.
        let first = (n % u32::from(SLOTS)) as u16;
        let turn = (n as usize).checked_rem(turns).unwrap_or(0);
        let from = if turns == 1 { 0 } else { each.saturating_sub(usize::from(SLOTS)).saturating_mul(turn).checked_div(turns).unwrap_or(0) };
        let from = u16::try_from(from).unwrap_or(0);
        for i in 0..SLOTS {
            let slot = (first.saturating_add(i) % SLOTS).saturating_add(from).saturating_add(1);
            let mut row = Vec::new();
            if !getter.read((page,slot),&keep,&mut row)? { continue; }
            table.complete(&mut row);
            found = found.saturating_add(1);
            let (mut every,mut some) = (true,true);
            for (t,told) in terms.iter().zip(told) {
                if matches!(holds(engine,t,&row,&[]),Ok(true)) { continue; }
                every = false;
                if *told { some = false; }
            }
            if every { all = all.saturating_add(1); }
            if some { among = among.saturating_add(1); }
            break;
        }
    }
    if found < TESTED / 2 { return Ok(None); }
    Ok(Some((all as f64 / found as f64,among as f64 / found as f64)))
}
