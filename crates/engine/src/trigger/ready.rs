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
}

/// An index of whole columns that has every row.
struct Plain {
    oid: u32,
    columns: Vec<usize>,
    spec: btree::Spec,
    /// Whether two rows with equal keys, or with NULL in them, clash.
    clash: (bool,bool),
}

/// Rows and their keys as the store holds them.
#[derive(Default)]
pub struct Ready {
    rows: Vec<Arc<Vec<u8>>>,
    /// For each index of the table, in its order.
    keys: Vec<Keys>,
}

struct Keys {
    oid: u32,
    /// The encoded key of each row, its values, and the same bytes for its
    /// lock if it must be the only one of its kind.
    all: Vec<(Vec<u8>,Arc<Row>,Option<Arc<Vec<u8>>>)>,
}

impl Ready {
    /// How many rows there are.
    pub fn count(&self) -> usize { self.rows.len() }

    /// Adds the rows after these, made by the same `Maker`.
    pub fn append(&mut self, mut next: Ready) {
        if self.rows.is_empty() { *self = next; return; }
        self.rows.append(&mut next.rows);
        for (keys,more) in self.keys.iter_mut().zip(next.keys) { keys.all.extend(more.all); }
    }
}

impl Maker {
    pub fn start(&self) -> Ready {
        Ready { rows: Vec::new(),keys: self.keys.iter().map(|k| Keys { oid: k.oid,all: Vec::new() }).collect() }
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
            let mut key = Vec::with_capacity(index.columns.len());
            for &i in &index.columns {
                let Some(value) = row.get(i) else { return Ok(false); };
                key.push(value.clone());
            }
            let alone = index.clash.0 && (index.clash.1 || !key.iter().any(Value::is_null));
            let bytes = index.spec.key(&key)?;
            let lock = if alone { Some(Arc::new(bytes.clone())) } else { None };
            keys.all.push((bytes,Arc::new(key),lock));
        }
        ready.rows.push(Arc::new(store::unstamped_row(&row)?));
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
        if !self.simple(table) || !self.idle() || !db.tx()?.gathers(table.oid) || db.notes(table.oid)?
            || table.rules.iter().any(|r| matches!(r.test,constraints::Test::Check(_))) { return Ok(None); }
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
        Ok(Some(Maker { columns,slots: slots.to_vec(),empty,keys }))
    }

    /// Writes rows that are ready, as `flush` writes those that wait. False
    /// if they have to be written one by one, and nothing has happened yet
    /// except that keys may be locked, as they will be then.
    pub fn write_ready(&mut self, db: &mut Engine, ready: Ready) -> Result<bool,SqlError> {
        if self.waits() || ready.rows.len() < 2 { return Ok(false); }
        db.check_cancel()?;
        let oid = db.tables.get(&self.table).ok_or_else(no_transaction)?.oid;
        if db.notes(oid)? || !db.tx()?.gathers(oid) { return Ok(false); }
        let (table,mut slot) = db.writer(&self.table)?;
        let tx = slot.as_mut().ok_or_else(no_transaction)?;
        if !table.keys_free(tx,&ready).unwrap_or(false) { return Ok(false); }
        let count = ready.rows.len();
        let tids: Vec<Tid> = tx.insert_encoded(oid,ready.rows)?;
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
        let mut order: Vec<&Keys> = ready.keys.iter().filter(|k| k.all.iter().any(|(_,_,alone)| alone.is_some())).collect();
        if order.is_empty() { return Ok(true); }
        // The order of `reserve_keys`.
        order.sort_by_key(|k| k.oid);
        let mut wanted = Vec::with_capacity(ready.rows.len().saturating_mul(order.len()));
        for at in 0..ready.rows.len() {
            for keys in &order {
                let Some((_,_,Some(bytes))) = keys.all.get(at) else { continue; };
                if let Some(lock) = tx.key_lock(keys.oid,bytes.clone()) { wanted.push(lock); }
            }
        }
        if tx.lock_free_keys(&wanted,0)? < wanted.len() { return Ok(false); }
        let latest = tx.constraint_view(self.oid)?;
        let view = latest.as_ref().unwrap_or(tx);
        for keys in order {
            let mut mine: Vec<&Vec<u8>> = keys.all.iter().filter(|(_,_,alone)| alone.is_some()).map(|(bytes,_,_)| bytes).collect();
            // Most data comes in the order of a key.
            mine.sort();
            if mine.windows(2).any(|w| matches!(w,[a,b] if a == b)) || !view.lacks_keys(keys.oid,&mine)? { return Ok(false); }
        }
        Ok(true)
    }
}
