//! New rows that wait to be written together, as COPY FROM and INSERT of
//! many rows make them. Each has passed its checks; what is left
//! are the keys, the rows themselves and what follows from them.
use super::*;
use std::collections::BTreeSet;
use store::{Kept, Tid};

/// As many rows as PostgreSQL's COPY gathers.
pub const ROWS: usize = 1000;
/// INSERT first writes so many bytes of rows together.
const FIRST: usize = 1 << 20;
/// And never more than this, or what the store has room for if that is more.
const MOST: usize = 64 << 20;
/// How many rows are worth another thread.
const HELPED: usize = 10_000;

#[derive(Default)]
pub(in crate) struct Waiting {
    /// Each with the line it came from, and the values that it gets as they
    /// are stored.
    rows: Vec<(usize,Row,Option<Kept>)>,
    size: usize,
    /// The line of the row that could not be written.
    failed: Option<usize>,
    /// Whether a new row needs no more than the checks of its table, once
    /// known. Each flush forgets it.
    simple: Option<bool>,
    /// How often INSERT has written rows that waited.
    written: u32,
}

/// The keys of the waiting rows for one index, as it holds them: the encoded
/// key, its values and the row's position.
type Keys = Vec<(Vec<u8>,Row,usize)>;

impl Events {
    /// Whether new rows may wait for others: nothing looks at the table
    /// between them, and nobody asks for them one by one.
    pub fn gathers(&self, db: &Engine) -> Result<bool,SqlError> {
        if self.op != "INSERT" || self.route.is_some() || self.instead || self.partitioned() || self.projection.is_some()
            || self.conflict.is_some() || self.triggers.iter().any(|(t,_)| t.row && t.before) { return Ok(false); }
        let table = db.tables.get(&self.table).ok_or_else(no_transaction)?;
        // An exclusion constraint compares each row with those before it.
        Ok(!table.indexes.iter().any(|x| x.extra.access.is_some() && x.extra.options.exclude))
    }

    /// Whether rows go to partitions, where PostgreSQL gathers them too.
    pub fn scatters(&self) -> bool { self.partitioned() }

    /// `gathers` for INSERT, whose rows see those before them. `rows` has the
    /// columns of each row of VALUES, or once those that SELECT fills.
    pub fn gathers_selected(&self, db: &Engine, rows: &[Vec<Bound>]) -> Result<bool,SqlError> {
        if !self.gathers(db)? || !self.checks.is_empty() || rows.iter().any(|r| r.iter().any(|b| b.can_call())) { return Ok(false); }
        let table = db.tables.get(&self.table).ok_or_else(no_transaction)?;
        if table.columns.iter().any(|c| c.domain != 0) || table.generated.iter().any(|(_,b)| b.can_call())
            || table.indexes.iter().any(|x| x.routines()) { return Ok(false); }
        for rule in &table.rules {
            if let constraints::Test::Check(e) = &rule.test { if !literals::calls(e).is_empty() { return Ok(false); } }
        }
        // A duplicate key must not use up numbers of a sequence for the rows
        // after it, unless the numbers are the key.
        if !rows.iter().any(|r| r.iter().any(|b| numbers(b))) { return Ok(true); }
        for index in table.indexes.iter().filter(|x| x.unique()) {
            if !index.extra.expressions.is_empty() { return Ok(false); }
            for row in rows {
                if !index.keys.iter().any(|&i| row.get(i).map_or(false,|b| numbers(b))) { return Ok(false); }
            }
        }
        Ok(true)
    }

    /// The table whose rows are gathered.
    pub fn target<'a>(&self, db: &'a Engine) -> Result<&'a Table,SqlError> { db.tables.get(&self.table).ok_or_else(no_transaction) }

    /// Which columns of a new row somebody looks at before it is written.
    /// None if that can be the whole row. A column with the storage EXTERNAL
    /// takes what is packed already, as in PostgreSQL.
    pub fn unread(&self, db: &Engine) -> Result<Option<Vec<bool>>,SqlError> {
        let table = db.tables.get(&self.table).ok_or_else(no_transaction)?;
        if self.op != "INSERT" || self.keep.0 || self.keep.1 || self.projection.is_some() || self.triggers.iter().any(|(t,_)| t.row)
            || !self.simple(table) || !db.tx()?.gathers(table.oid) { return Ok(None); }
        let Some(mut read) = table.keying() else { return Ok(None); };
        for rule in &table.rules {
            let constraints::Test::Check(expr) = &rule.test else { continue; };
            // The first row comes to the error, if there is one.
            let Ok(test) = self.bounds.get(db,table,rule.oid,expr) else { return Ok(None); };
            if !query::mark_columns(&test,&mut read) { return Ok(None); }
        }
        Ok(Some(read))
    }

    /// How many rows, or bytes of them, INSERT writes together next. Each time
    /// it is eight times as many: rows for all parts of an index have it copied
    /// as a whole, however few they are, and an INSERT that fails early
    /// has not made many rows in vain.
    pub fn share(&self, db: &Engine) -> (usize,usize) {
        let times = 1usize << self.waiting.written.min(5).saturating_mul(3);
        let most = if times < 64 { MOST } else { db.tx().map_or(MOST,|tx| tx.waiting_room().max(MOST)) };
        (ROWS.saturating_mul(times),FIRST.saturating_mul(times).min(most))
    }

    /// Check a new row and keep it until as many rows or bytes wait as `share`
    /// says. False if it is dropped.
    pub fn gather(&mut self, db: &mut Engine, line: usize, size: usize, share: (usize,usize), new: query::Given) -> Result<bool,SqlError> {
        let (mut row,mut kept) = new;
        let simple = match self.waiting.simple {
            Some(known) => known,
            None => {
                let found = self.simple(db.tables.get(&self.table).ok_or_else(no_transaction)?);
                self.waiting.simple = Some(found);
                found
            }
        };
        let row = if simple {
            db.check_cancel()?;
            let table = db.tables.get(&self.table).ok_or_else(no_transaction)?;
            let checked = |row: Row| {
                let row = check_row(table,row,&self.visible)?;
                db.checks(table,&row,&self.visible,&self.bounds)?;
                Ok::<Row,SqlError>(row)
            };
            match kept.as_ref() {
                None => checked(row)?,
                Some(k) => match checked(row.clone()) {
                    Ok(row) => row,
                    // The message may show what isn't there.
                    Err(_) => {
                        k.restore(&mut row)?;
                        kept = None;
                        checked(row)?
                    }
                },
            }
        } else {
            if let Some(k) = kept.take() { k.restore(&mut row)?; }
            let mut new = Some(row);
            if self.before(db,&None,&mut new)? != Fate::Keep { return Ok(false); }
            new.ok_or_else(no_transaction)?
        };
        self.waiting.rows.push((line,row,kept));
        self.waiting.size = self.waiting.size.saturating_add(size);
        if self.waiting.rows.len() >= share.0 || self.waiting.size >= share.1 {
            self.flush(db)?;
            self.waiting.written = self.waiting.written.saturating_add(1);
        }
        Ok(true)
    }

    /// Whether `before` would only check a new row of the table: `gathers`
    /// has ruled out the triggers.
    pub(super) fn simple(&self, table: &Table) -> bool {
        self.checks.is_empty() && self.router.is_none() && table.generated.is_empty()
            && !table.columns.iter().any(|c| c.domain != 0 || matches!(c.ty.element().unwrap_or(c.ty),Type::Named(_)))
    }

    /// Whether `follow` would only count a new row.
    pub(super) fn idle(&self) -> bool {
        !self.keep.0 && !self.keep.1 && !self.foreign && self.projection.is_none() && !self.triggers.iter().any(|(t,_)| t.row)
    }

    /// Whether rows wait to be written.
    pub fn waits(&self) -> bool { !self.waiting.rows.is_empty() }

    /// The line of the waiting row that failed, if one did.
    pub fn failed(&self) -> Option<usize> { self.waiting.failed }

    /// Write the rows that wait.
    pub fn flush(&mut self, db: &mut Engine) -> Result<(),SqlError> {
        let rows = std::mem::take(&mut self.waiting.rows);
        self.waiting.size = 0;
        self.waiting.simple = None;
        if rows.is_empty() { return Ok(()); }
        db.check_cancel()?;
        let oid = db.tables.get(&self.table).ok_or_else(no_transaction)?.oid;
        if rows.len() == 1 || !db.tx()?.gathers(oid) {
            for (line,mut row,kept) in rows {
                if let Some(k) = kept { k.restore(&mut row)?; }
                self.waiting.failed = Some(line);
                self.at = self.apply(db,None,None,Some(row),&[],None)?;
            }
            self.waiting.failed = None;
            return Ok(());
        }
        let tids = match self.pressed(db,&rows)? { Some(tids) => tids, None => self.together(db,&rows)? };
        if self.idle() && !db.notes(oid)? {
            self.count = self.count.saturating_add(tids.len());
            self.at = tids.last().copied();
            return Ok(());
        }
        for ((line,row,_),tid) in rows.into_iter().zip(tids) {
            db.note_write(oid,None,Some(tid))?;
            self.waiting.failed = Some(line);
            self.follow(db,(None,Some(tid),None),false,None,Some(row),&[],None)?;
            self.at = Some(tid);
        }
        self.waiting.failed = None;
        Ok(())
    }

    /// Write many rows as one edit, if their keys are plain columns. None, with
    /// nothing written, if that can't be: `together` then comes to the error,
    /// or waits, at the right row.
    fn pressed(&self, db: &mut Engine, rows: &[(usize,Row,Option<Kept>)]) -> Result<Option<Vec<Tid>>,SqlError> {
        // Not for the few rows of a short statement, but for the last of many.
        if rows.len() < ROWS && self.waiting.written == 0 { return Ok(None); }
        let mut indexes = Vec::new();
        let wanted = (rows.len() / HELPED).min(db.settings.whole("max_parallel_workers_per_gather"));
        let limit = db.settings.whole("max_parallel_workers");
        let table = db.tables.get(&self.table).ok_or_else(no_transaction)?;
        for x in &table.indexes {
            if x.extra.access.is_some() || x.extra.predicate.is_some() || !x.extra.expressions.is_empty() || x.unique() != x.spec.unique { return Ok(None); }
            indexes.push(store::PlainIndex { index: x.oid,columns: x.keys.clone(),spec: x.spec.clone(),clash: (x.unique(),x.extra.options.nulls_equal) });
        }
        let (table,mut slot) = db.writer(&self.table)?;
        let tx = slot.as_mut().ok_or_else(no_transaction)?;
        let Some(press) = tx.press(table.oid,indexes)? else { return Ok(None); };
        let mut new: Vec<store::NewRow> = Vec::with_capacity(rows.len());
        for (_,row,kept) in rows { new.push((row,kept.as_ref())); }
        let crew = query::parallel::Crew::hired(wanted,limit);
        // Whatever is wrong with a row, `together` says it.
        let Some(bulk) = press.bulk(&new,crew.size()).unwrap_or(None) else { return Ok(None); };
        drop(crew);
        let names = bulk.names();
        if !tx.insert_bulk(bulk)? { return Ok(None); }
        db.counters.inserted_many(table.oid,i64::try_from(rows.len()).unwrap_or(0));
        Ok(Some(names))
    }

    /// Write rows and their keys together, or report the first row whose key
    /// is taken.
    fn together(&mut self, db: &mut Engine, rows: &[(usize,Row,Option<Kept>)]) -> Result<Vec<Tid>,SqlError> {
        let table = db.tables.get(&self.table).ok_or_else(no_transaction)?;
        // Before the transaction is borrowed, as for a single row.
        let mut keyed = Vec::with_capacity(rows.len());
        let mut broken = None;
        for (line,row,_) in rows {
            match table.keyed(db,row) {
                Ok(k) => keyed.push(k),
                // A duplicate in a row before this one comes first.
                Err(e) => { broken = Some((*line,e)); break; }
            }
        }
        let (table,mut slot) = db.writer(&self.table)?;
        let tx = slot.as_mut().ok_or_else(no_transaction)?;
        let mut found = Vec::new();
        if let Err((n,e)) = table.gathered_keys(tx,db,&keyed,&self.visible,&mut found) {
            self.waiting.failed = rows.get(n).map(|r| r.0);
            return Err(e);
        }
        if let Some((line,e)) = broken {
            self.waiting.failed = Some(line);
            return Err(e);
        }
        drop(keyed);
        let mut new: Vec<(&[Value],Option<&Kept>)> = Vec::with_capacity(rows.len());
        for (_,row,kept) in rows { new.push((row,kept.as_ref())); }
        let tids = tx.insert_kept(table.oid,&new)?;
        for (index,keys) in found {
            let mut pairs = Vec::with_capacity(keys.len());
            for (bytes,key,n) in keys { pairs.push((bytes,Arc::new(key),*tids.get(n).ok_or_else(no_transaction)?)); }
            tx.pair_many(table.oid,index,pairs)?;
        }
        db.counters.inserted_many(table.oid,i64::try_from(rows.len()).unwrap_or(0));
        Ok(tids)
    }
}

fn sequence(b: &Bound) -> bool { matches!(&b.kind,Kind::Call(name,_) if name == "nextval" || name == "#identity") }

/// Whether an expression takes a number from a sequence.
fn numbers(b: &Bound) -> bool { sequence(b) || b.children().iter().any(|c| numbers(c)) }

/// Whether an expression has nothing volatile but numbers of sequences.
/// PostgreSQL's COPY gathers rows only then.
pub(crate) fn settled(b: &Bound) -> bool {
    (sequence(b) || query::steady(b)) && b.children().iter().all(|c| settled(c))
}

/// What `Table::gathered_keys` has checked so far.
struct Checked<'a> {
    rows: &'a [index::Keyed<'a>],
    /// How many of them.
    done: usize,
    /// The unique keys of those rows, for each index.
    taken: Vec<BTreeSet<Vec<u8>>>,
}

impl Table {
    /// The keys of new rows for each index, once the unique ones are locked
    /// and nobody has them. An error comes with the position of its row.
    fn gathered_keys(&self, tx: &Txn, db: &Engine, rows: &[index::Keyed], visible: &Visibility, found: &mut Vec<(u32,Keys)>)
        -> Result<(),(usize,SqlError)> {
        let mut order: Vec<usize> = (0..self.indexes.len()).collect();
        order.sort_by_key(|&n| self.indexes.get(n).map_or(0,|x| x.oid));
        let mut wanted = Vec::new();
        let mut places = Vec::new();
        for (at,row) in rows.iter().enumerate() {
            // The order of `reserve_keys`.
            for &n in &order {
                let Some(index) = self.indexes.get(n).filter(|x| x.unique()) else { continue; };
                let Some(key) = row.key(n).filter(|k| index.distinct(k)) else { continue; };
                let bytes = index.spec.key(key).map_err(|e| (at,e))?;
                if let Some(lock) = tx.key_lock(index.oid,Arc::new(bytes)) {
                    wanted.push(lock);
                    places.push(at);
                }
            }
        }
        let mut checked = Checked { rows, done: 0, taken: Vec::new() };
        for index in &self.indexes {
            checked.taken.push(BTreeSet::new());
            found.push((index.oid,Vec::new()));
        }
        let mut next = 0usize;
        loop {
            next = tx.lock_free_keys(&wanted,next).map_err(|e| (checked.done,e))?;
            let (Some(lock),Some(&at)) = (wanted.get(next),places.get(next)) else { break; };
            self.check_gathered(tx,db,&mut checked,at,visible,found)?;
            tx.lock_key(lock).map_err(|e| (at,e))?;
            next = next.saturating_add(1);
        }
        self.check_gathered(tx,db,&mut checked,rows.len(),visible,found)
    }

    /// Check the rows before the `until`th, whose keys are locked.
    fn check_gathered(&self, tx: &Txn, db: &Engine, checked: &mut Checked, until: usize, visible: &Visibility, found: &mut Vec<(u32,Keys)>)
        -> Result<(),(usize,SqlError)> {
        let from = checked.done;
        if from >= until { return Ok(()); }
        let latest = tx.constraint_view(self.oid).map_err(|e| (from,e))?;
        let view = latest.as_ref().unwrap_or(tx);
        for (at,row) in checked.rows.iter().enumerate().take(until).skip(from) {
            for (n,((index,taken),(_,keys))) in self.indexes.iter().zip(checked.taken.iter_mut()).zip(found.iter_mut()).enumerate() {
                let Some(key) = row.key(n) else { continue; };
                if index.extra.access.is_some() {
                    for physical in index.physical(self,key).map_err(|e| (at,e))? {
                        keys.push((tx.encoded_key(index.oid,&physical).map_err(|e| (at,e))?,physical,at));
                    }
                    continue;
                }
                let bytes = tx.encoded_key(index.oid,key).map_err(|e| (at,e))?;
                if index.spec.unique && index.distinct(key)
                    && (view.has_key(index.oid,&bytes).map_err(|e| (at,e))? || !taken.insert(bytes.clone())) {
                    return Err((at,index.duplicate(self,key,db,false,visible)));
                }
                keys.push((bytes,key.clone(),at));
            }
        }
        checked.done = until;
        Ok(())
    }
}
