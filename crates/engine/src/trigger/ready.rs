//! New rows that another thread has made ready to be written, for tables
//! where a row needs nothing but its columns' types and plain keys. Whatever
//! goes wrong with one of them leaves nothing written: the caller then does
//! the same rows one by one and comes to the error, if there is one.
use super::*;
use bind::Kind;
use store::Tid;

/// How a table's rows are made ready, for use in any thread.
pub struct Maker {
    /// The type modifier of each column, and whether it is a small integer
    /// and not null.
    columns: Vec<(Option<usize>,bool,bool)>,
    /// The column of each field of the data.
    slots: Vec<usize>,
    /// A row with the defaults of the other columns.
    empty: Row,
    keys: Vec<Plain>,
    /// How the store takes whole pages of them, if it does.
    layer: Option<store::Layer>,
    /// See `Table::plain`.
    plain: Vec<bool>,
}

/// An index of whole columns that has every row.
#[derive(PartialEq)]
struct Plain {
    oid: u32,
    columns: Vec<usize>,
    spec: btree::Spec,
    /// Whether two rows with equal keys, or with NULL in them, clash.
    clash: (bool,bool),
}

/// Encoded rows, on their way to the store.
enum Rows {
    /// As they are made. They can still go either way.
    Flat(store::Flat),
    /// For a private set, or for pages that have others, too.
    Each(Vec<Arc<Vec<u8>>>),
    /// As pages of their own, with the pairs of their keys.
    Laid(store::Slab),
}

/// Rows and their keys as the store holds them.
pub struct Ready {
    rows: Rows,
    /// For each index of the table, in its order. None for laid rows.
    keys: Vec<Keys>,
}

struct Keys {
    oid: u32,
    /// How many columns a key has.
    width: usize,
    /// While the rows are flat: the encoded keys, and the values of them all.
    flat: store::FlatKeys,
    values: Vec<Value>,
    /// The encoded key of each row, its values, and the same bytes for its
    /// lock if it must be the only one of its kind.
    all: Vec<(Vec<u8>,Arc<Row>,Option<Arc<Vec<u8>>>)>,
}

impl Keys {
    fn of(index: &Plain) -> Keys {
        Keys { oid: index.oid,width: index.columns.len(),flat: Default::default(),values: Vec::new(),all: Vec::new() }
    }

    /// These keys one by one, for rows that aren't flat any more.
    fn each(&self) -> Keys {
        let mut values = self.values.iter();
        let mut all = Vec::with_capacity(self.all.len());
        for (bytes,alone) in self.flat.each() {
            let key: Row = values.by_ref().take(self.width).cloned().collect();
            let lock = if alone { Some(Arc::new(bytes.to_vec())) } else { None };
            all.push((bytes.to_vec(),Arc::new(key),lock));
        }
        Keys { oid: self.oid,width: self.width,flat: Default::default(),values: Vec::new(),all }
    }
}

impl Ready {
    /// How many rows there are.
    pub fn count(&self) -> usize {
        match &self.rows { Rows::Flat(rows) => rows.count(),Rows::Each(rows) => rows.len(),Rows::Laid(slab) => slab.count() }
    }

    /// Whether they gain nothing from being written with others.
    pub fn whole(&self) -> bool { matches!(self.rows,Rows::Laid(_)) }

    /// Adds the rows after these, made by the same `Maker`, or gives them back
    /// if they have to be written by themselves.
    pub fn append(&mut self, mut next: Ready) -> Option<Ready> {
        match (&mut self.rows,&mut next.rows) {
            (Rows::Each(rows),Rows::Each(more)) => rows.append(more),
            (Rows::Flat(rows),Rows::Flat(more)) => rows.append(std::mem::take(more)),
            _ => return Some(next),
        }
        for (keys,more) in self.keys.iter_mut().zip(next.keys) {
            keys.all.extend(more.all);
            keys.flat.append(more.flat);
            keys.values.extend(more.values);
        }
        None
    }
}

impl Maker {
    /// How to make rows of this table, if the table itself needs no more.
    /// Its triggers and policies are for the caller to look at.
    pub fn of(table: &Table, slots: &[usize], defaults: &[Option<Bound>]) -> Result<Option<Maker>,SqlError> {
        if table.rules.iter().any(|r| matches!(r.test,constraints::Test::Check(_))) { return Ok(None); }
        let mut empty = vec![Value::Null; table.columns.len()];
        if defaults.len() != empty.len() { return Ok(None); }
        for (slot,default) in empty.iter_mut().zip(defaults) {
            match default.as_ref().map(|b| &b.kind) {
                None => {}
                Some(Kind::Const(value)) => *slot = value.clone(),
                Some(_) => return Ok(None),
            }
        }
        let mut keys = Vec::new();
        for x in &table.indexes {
            if x.extra.access.is_some() || x.extra.predicate.is_some() || !x.extra.expressions.is_empty() { return Ok(None); }
            // One that has an owner but isn't unique itself isn't an ordinary index.
            if x.unique() != x.spec.unique { return Ok(None); }
            keys.push(Plain { oid: x.oid,columns: x.keys.clone(),spec: x.spec.clone(),clash: (x.unique(),x.extra.options.nulls_equal) });
        }
        let columns = table.columns.iter().map(|c| (c.max_length,c.small,c.not_null)).collect();
        Ok(Some(Maker { columns,slots: slots.to_vec(),empty,keys,layer: None,plain: table.plain() }))
    }

    pub fn start(&self) -> Ready {
        Ready { rows: Rows::Flat(store::Flat::of(&self.plain)),keys: self.keys.iter().map(Keys::of).collect() }
    }

    /// Has long runs of rows become pages in the threads that make them.
    pub fn lay_by(&mut self, layer: Option<store::Layer>) { self.layer = layer; }

    /// Whether rows of a private set are made. They may be needed again.
    pub fn copies(&self) -> bool { self.layer.is_none() }

    /// The last step before rows can be written, for this thread to do.
    pub fn finish(&self, ready: Ready) -> Ready {
        let Ready { rows,mut keys } = ready;
        let rows = match rows { Rows::Flat(rows) => rows,rows => return Ready { rows,keys } };
        let rows = match &self.layer {
            Some(layer) => match layer.lay(rows,keys.iter_mut().map(|k| std::mem::take(&mut k.flat)).collect()) {
                Ok(slab) => return Ready { rows: Rows::Laid(slab),keys: Vec::new() },
                Err((rows,flat)) => {
                    for (keys,flat) in keys.iter_mut().zip(flat) { keys.flat = flat; }
                    rows
                }
            },
            None => rows,
        };
        Ready { rows: Rows::Each(rows.each()),keys: keys.iter().map(Keys::each).collect() }
    }

    /// The same for rows that stay as they are.
    pub fn finished(&self, ready: &Ready) -> Option<Ready> {
        let Rows::Flat(rows) = &ready.rows else { return None; };
        Some(Ready { rows: Rows::Each(rows.each()),keys: ready.keys.iter().map(Keys::each).collect() })
    }

    /// Whether the other one makes the same of every row.
    pub fn same(&self, other: &Maker) -> bool {
        let empty = |m: &Maker| store::unstamped_row(&m.empty).ok();
        self.columns == other.columns && self.slots == other.slots && self.keys == other.keys
            && empty(self).is_some_and(|row| empty(other) == Some(row))
    }

    /// Adds a row, given the data's fields. False if something is wrong with
    /// it, and then `ready` is of no more use.
    pub fn add(&self, ready: &mut Ready, fields: Vec<Option<Value>>) -> bool { self.added(ready,fields).unwrap_or(false) }

    fn added(&self, ready: &mut Ready, fields: Vec<Option<Value>>) -> Result<bool,SqlError> {
        let mut row = self.empty.clone();
        if fields.len() != self.slots.len() { return Ok(false); }
        for (&i,value) in self.slots.iter().zip(fields) {
            let (Some(slot),Some(value)) = (row.get_mut(i),value) else { return Ok(false); };
            *slot = value;
        }
        // As `check_row`.
        for (&(modifier,small,needed),value) in self.columns.iter().zip(row.iter_mut()) {
            apply_modifier(value,modifier)?;
            if small && matches!(value,Value::Int4(n) if i16::try_from(*n).is_err()) || needed && value.is_null() { return Ok(false); }
        }
        for (index,keys) in self.keys.iter().zip(ready.keys.iter_mut()) {
            let from = keys.values.len();
            for &i in &index.columns {
                let Some(value) = row.get(i) else { return Ok(false); };
                keys.values.push(value.clone());
            }
            let key = keys.values.get(from..).unwrap_or_default();
            let alone = index.clash.0 && (index.clash.1 || !key.iter().any(Value::is_null));
            keys.flat.add(&index.spec,key,alone)?;
        }
        let Rows::Flat(rows) = &mut ready.rows else { return Ok(false); };
        rows.add(&row)?;
        Ok(true)
    }
}

impl Events {
    /// How to make new rows ready in another thread, if they need no more
    /// than that. `slots` are the columns that they have a field for, and
    /// `defaults` stand for the others. The answer holds as long as nothing
    /// but these rows is written.
    pub fn maker(&self, db: &Engine, slots: &[usize], defaults: &[Option<Bound>]) -> Result<Option<Maker>,SqlError> {
        let table = db.tables.get(&self.table).ok_or_else(no_transaction)?;
        if !self.simple(table) || !self.idle() || !db.tx()?.gathers(table.oid) || db.notes(table.oid)? { return Ok(None); }
        Maker::of(table,slots,defaults)
    }

    /// How the store takes a load of about `size` bytes as whole pages.
    pub fn layer(&self, db: &Engine, size: usize) -> Result<Option<store::Layer>,SqlError> {
        let table = db.tables.get(&self.table).ok_or_else(no_transaction)?;
        // The order of `Maker::of`.
        let indexes: Vec<_> = table.indexes.iter().map(|x| (x.oid,x.keys.clone())).collect();
        db.tx()?.layer(table.oid,size,&indexes)
    }

    /// Writes rows that are ready, as `flush` writes those that wait. False
    /// if they have to be written one by one, and nothing has happened yet
    /// except that keys may be locked, as they will be then.
    pub fn write_ready(&mut self, db: &mut Engine, ready: Ready) -> Result<bool,SqlError> {
        if self.waits() || ready.count() < 2 { return Ok(false); }
        db.check_cancel()?;
        let oid = db.tables.get(&self.table).ok_or_else(no_transaction)?.oid;
        if db.notes(oid)? || !db.tx()?.gathers(oid) { return Ok(false); }
        let (table,mut slot) = db.writer(&self.table)?;
        let tx = slot.as_mut().ok_or_else(no_transaction)?;
        if !ready.whole() { tx.settle_pairs()?; }
        if !table.keys_free(tx,&ready).unwrap_or(false) { return Ok(false); }
        let count = ready.count();
        let tids: Vec<Tid> = match ready.rows {
            Rows::Flat(rows) => tx.insert_encoded(oid,rows.each())?,
            Rows::Each(rows) => tx.insert_encoded(oid,rows)?,
            Rows::Laid(slab) => tx.take_slab(slab)?,
        };
        for keys in ready.keys {
            let mut pairs = Vec::with_capacity(count);
            for ((bytes,key,_),tid) in keys.all.into_iter().zip(&tids) { pairs.push((bytes,key,*tid)); }
            tx.pair_many(oid,keys.oid,pairs)?;
        }
        db.counters.inserted_many(oid,i64::try_from(count).unwrap_or(0));
        self.count = self.count.saturating_add(count);
        self.at = tids.last().copied();
        Ok(true)
    }
}

impl Table {
    /// Locks the unique keys of new rows, and says whether nobody has any of
    /// them. It stops at the first key that another transaction has locked,
    /// before it takes those of later rows: see `Txn::lock_free_keys`.
    fn keys_free(&self, tx: &Txn, ready: &Ready) -> Result<bool,SqlError> {
        // The one transaction that writes past private sets has no such locks.
        if let Rows::Laid(slab) = &ready.rows { return tx.slab_fits(slab); }
        let mut order: Vec<&Keys> = ready.keys.iter().filter(|k| k.all.iter().any(|(_,_,alone)| alone.is_some())).collect();
        if order.is_empty() { return Ok(true); }
        // The order of `reserve_keys`.
        order.sort_by_key(|k| k.oid);
        let mut wanted = Vec::with_capacity(ready.count().saturating_mul(order.len()));
        for at in 0..ready.count() {
            for keys in &order {
                let Some((_,_,Some(bytes))) = keys.all.get(at) else { continue; };
                if let Some(lock) = tx.key_lock(keys.oid,bytes.clone()) { wanted.push(lock); }
            }
        }
        if tx.lock_free_keys(&wanted,0)? < wanted.len() { return Ok(false); }
        let latest = tx.constraint_view(self.oid)?;
        let view = latest.as_ref().unwrap_or(tx);
        for keys in order {
            let mut mine: Vec<&[u8]> = keys.all.iter().filter(|(_,_,alone)| alone.is_some()).map(|(bytes,_,_)| bytes.as_slice()).collect();
            // Most data comes in the order of a key.
            mine.sort();
            if mine.windows(2).any(|w| matches!(w,[a,b] if a == b)) || !view.lacks_keys(keys.oid,&mine)? { return Ok(false); }
        }
        Ok(true)
    }
}
