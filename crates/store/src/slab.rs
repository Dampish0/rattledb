//! Rows of a long load as whole pages, log records and leaves of the image,
//! made by any thread while the one that writes is busy with those before
//! them. Where the pages will be isn't known then. Each slab numbers its own
//! from zero, and is given their places when it goes in.
use super::*;
use crate::bytes::Bytes;
use crate::leaves::{cut, Cut, Fresh, Loose, RowEntry};
use crate::run::Records;
use crate::slab_pairs::{FlatKeys, Order, Pairs};
use crate::txn::heap;
use storage::{heap_page, ops, Page};
use types::Value;
use wal::PageFrame;

/// How many pages go in under one hold of the state lock.
const PAGES: usize = 128;
/// Fewer rows than this rather fill the pages that are there.
const LEAST: usize = 1000;

/// Encoded rows, one after the other, without a writer yet.
#[derive(Default)]
pub struct Flat {
    bytes: Vec<u8>,
    /// Where each row ends.
    ends: Vec<usize>,
    /// The columns whose long values aren't packed (`Txn::keep_plain`).
    plain: Vec<bool>,
}

impl Flat {
    /// Rows for a table with these columns whose long values aren't packed.
    pub fn of(plain: &[bool]) -> Flat { Flat { plain: plain.to_vec(), ..Flat::default() } }

    /// How many rows there are.
    pub fn count(&self) -> usize { self.ends.len() }

    /// Add a row. After an error the rows are of no more use.
    pub fn add(&mut self, row: &[Value]) -> Result<(), SqlError> {
        self.bytes = codec::add_unstamped(std::mem::take(&mut self.bytes), row, &self.plain)?;
        self.ends.push(self.bytes.len());
        Ok(())
    }

    /// Add the rows after these.
    pub fn append(&mut self, next: Flat) {
        if self.ends.is_empty() { *self = next; return; }
        let from = self.bytes.len();
        self.bytes.extend_from_slice(&next.bytes);
        self.ends.extend(next.ends.iter().map(|end| end.saturating_add(from)));
    }

    /// Each row by itself, for `Txn::insert_encoded`.
    pub fn each(&self) -> Vec<Arc<Vec<u8>>> { self.rows().map(|(_, row)| Arc::new(row.to_vec())).collect() }

    /// The rows, each with where it starts.
    fn rows(&self) -> impl Iterator<Item=(usize, &[u8])> + '_ {
        let mut from = 0usize;
        self.ends.iter().map(move |&end| {
            let at = std::mem::replace(&mut from, end);
            (at, self.bytes.get(at..end).unwrap_or(&[]))
        })
    }
}

/// How the writer on the serialized path wants slabs for a table.
#[derive(Clone)]
pub struct Layer {
    rel: u32,
    phys: u32,
    /// Whether the log gets its pages packed.
    packs: bool,
    xmin: u32,
    indexes: Arc<Vec<Order>>,
}

/// New rows of a table, ready to go in.
pub struct Slab {
    layer: Layer,
    /// How many rows each page has.
    counts: Vec<usize>,
    pages: Vec<(Box<Page>, PageFrame)>,
    leaves: Vec<Cut<RowEntry>>,
    pairs: Vec<Pairs>,
    count: usize,
    size: usize,
}

/// An entry that is one already.
pub(crate) struct Whole(pub(crate) RowEntry);

impl Loose for Whole {
    type Entry = RowEntry;
    fn entry(self) -> RowEntry { self.0 }
}

impl Layer {
    /// Make a slab of these rows and their keys for each index, in the order
    /// that the layer was asked for. They come back if they have to go in
    /// another way.
    pub fn lay(&self, mut rows: Flat, keys: Vec<FlatKeys>) -> Result<Slab, (Flat, Vec<FlatKeys>)> {
        if rows.count() < LEAST || keys.len() != self.indexes.len() { return Err((rows, keys)); }
        let (counts, pages) = match self.pages(&mut rows) { Ok(Some(made)) => made, _ => return Err((rows, keys)) };
        let mut places: Vec<Tid> = Vec::with_capacity(rows.count());
        for (n, held) in (0u32..).zip(&counts) {
            for slot in (0u16..).take(*held) { places.push((n, slot)); }
        }
        let mut pairs = Vec::with_capacity(keys.len());
        for (order, keys) in self.indexes.iter().zip(&keys) {
            if let Ok(made) = order.pairs(keys, &places) { pairs.push(made); }
        }
        if pairs.len() != keys.len() { return Err((rows, keys)); }
        drop(keys);
        let Flat { bytes, ends, .. } = rows;
        let (count, size) = (ends.len(), bytes.len());
        // The leaves copy their rows from here, so that they share no memory.
        let all = Arc::new(bytes);
        let mut new = Vec::with_capacity(count);
        let mut from = 0usize;
        for (place, end) in places.into_iter().zip(ends) {
            let part = Bytes::part(all.clone(), from, end.saturating_sub(from));
            // The image numbers it.
            new.push(Whole((place, (0, 0, part))));
            from = end;
        }
        Ok(Slab { layer: self.clone(), counts, pages, leaves: cut(new), pairs, count, size })
    }

    /// The pages, with how many rows each has. None if one is too long.
    fn pages(&self, rows: &mut Flat) -> Result<Option<(Vec<usize>, Vec<(Box<Page>, PageFrame)>)>, SqlError> {
        let mut from = 0usize;
        for &end in &rows.ends {
            if end.saturating_sub(from) > heap_page::MAX_TUPLE_SIZE { return Ok(None); }
            codec::mark_writer(rows.bytes.get_mut(from..end).ok_or_else(corrupt)?, self.xmin)?;
            from = end;
        }
        let refs: Vec<&[u8]> = rows.rows().map(|r| r.1).collect();
        let (mut counts, mut pages) = (Vec::new(), Vec::new());
        let mut left = refs.as_slice();
        let to = crate::images::Target { file: self.phys, packs: self.packs };
        let mut n = 0u32;
        while !left.is_empty() {
            let count = heap_page::fitting(left);
            let (part, rest) = left.split_at_checked(count).filter(|p| !p.0.is_empty()).ok_or_else(corrupt)?;
            let image = heap_page::filled(part)?;
            let frame = to.frame(n, ops::IMAGE, &image)?;
            counts.push(count);
            pages.push((image, frame));
            left = rest;
            n = n.checked_add(1).ok_or_else(corrupt)?;
        }
        Ok(Some((counts, pages)))
    }
}

impl Slab {
    /// How many rows there are.
    pub fn count(&self) -> usize { self.count }
}

impl Txn {
    /// How to make slabs for a load of about `size` bytes into this table and
    /// its indexes, each with the columns of its keys. None on the private
    /// path, and if the table's pages have room for much of it.
    pub fn layer(&self, rel: u32, size: usize, indexes: &[(u32, Vec<usize>)]) -> Result<Option<Layer>, SqlError> {
        if self.private.enabled || self.snapshot.is_some() || self.owner.is_none() || !self.gathers(rel) { return Ok(None); }
        let db = self.shared()?;
        let (phys, table) = {
            let s = db.lock()?;
            let phys = self.resolve(&s, rel)?;
            // Slabs don't have the numbers that new rows get beside fills.
            if phys == SYSTEM || s.last_fill(phys) != 0 { return Ok(None); }
            (phys, heap(&s, phys)?)
        };
        if crate::prebuilt::tail(&db, phys, &table, size)?.is_none() { return Ok(None); }
        let mut orders = Vec::with_capacity(indexes.len());
        for (index, columns) in indexes {
            let (phys, tree) = self.tree(*index)?;
            orders.push(Order::new(*index, phys, tree.specification().clone(), columns.clone()));
        }
        Ok(Some(Layer { rel, phys, packs: db.packs(), xmin: self.row_xid()?, indexes: Arc::new(orders) }))
    }

    /// Whether no index has one of the slab's keys that it may not have twice.
    pub fn slab_fits(&self, slab: &Slab) -> Result<bool, SqlError> {
        for (order, pairs) in slab.layer.indexes.iter().zip(&slab.pairs) {
            if !self.pairs_fit(order, pairs)? { return Ok(false); }
        }
        Ok(true)
    }

    /// Put a slab that fits into its table and the indexes. Where its rows
    /// went, in their order.
    pub fn append_slab(&mut self, slab: Slab) -> Result<Vec<Tid>, SqlError> {
        let tids = self.take_slab(slab)?;
        self.settle_pairs()?;
        Ok(tids)
    }

    /// The same, but pairs that come in no order may wait for those of later
    /// slabs. Nothing can use their indexes before `settle_pairs`.
    pub fn take_slab(&mut self, slab: Slab) -> Result<Vec<Tid>, SqlError> {
        let Slab { layer, counts, pages, mut leaves, pairs, count, size } = slab;
        if layer.xmin != self.row_xid()? { return Err(corrupt()); }
        let db = self.shared()?;
        // The number that each page gets.
        let mut places: Vec<u32> = Vec::with_capacity(pages.len());
        let mut pages = pages.into_iter();
        loop {
            let mut some: Vec<_> = pages.by_ref().take(PAGES).collect();
            if some.is_empty() { break; }
            let many = some.len();
            let mut s = db.lock()?;
            if self.resolve(&s, layer.rel)? != layer.phys { return Err(corrupt()); }
            let table = heap(&s, layer.phys)?;
            let mut records = Records { tx: self, db: &db, state: &mut s, phys: layer.phys, logged: false };
            let result = table.append_made(many, &mut |first| {
                let mut out = Vec::with_capacity(many);
                for (n, (image, mut frame)) in (first..).zip(std::mem::take(&mut some)) {
                    frame.renumber(n)?;
                    out.push((image, records.page(n, &frame)?));
                }
                Ok(out)
            });
            let logged = records.logged;
            s.active = Some((self.xid, self.last));
            if result.is_err() && logged { self.failed = true; }
            places.extend((result?..).take(many));
        }
        let mut tids = Vec::with_capacity(count);
        for (n, held) in places.iter().zip(&counts) {
            for slot in (0u16..).take(*held) { tids.push((*n, slot)); }
        }
        if tids.len() != count { return Err(corrupt()); }
        for row in leaves.iter_mut().flat_map(|part| Arc::make_mut(&mut part.items)) {
            row.0.0 = *places.get(row.0.0 as usize).ok_or_else(corrupt)?;
        }
        if self.journal.limit != 0 { self.journal.load(layer.rel, Fresh { rows: leaves, pairs: Vec::new() }, count, size); }
        for (order, made) in layer.indexes.iter().zip(pairs) { self.hold_pairs(order, &places, made)?; }
        Ok(tids)
    }
}
