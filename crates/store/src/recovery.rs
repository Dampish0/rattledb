//! Normal abort and restart use the same idempotent slot restoration.
//! A system PageRedo can survive without its following CLR, so restoring
//! a slot also has to work when the slot already has its original value.
use crate::{codec::Input, corrupt, FIRST_REL};
use std::collections::{BTreeSet, HashMap};
use storage::{apply, heap_page, page, DataFiles, Page, PageOp, Tid, PAGE_SIZE};
use types::SqlError;
use wal::{Body, Kind, Record, RecoveryHandler, View};

pub(crate) fn page_record(rel: u32, page_no: u32, op: &PageOp) -> Kind {
    let row = match op { PageOp::Insert { tuple, .. } | PageOp::Update { tuple, .. } => tuple.len(), _ => 0 };
    let mut payload = Vec::with_capacity(row.saturating_add(8));
    op.encode(&mut payload);
    Kind::PageRedo { rel, page_no, payload }
}

/// Tag zero is a nontransactional reservation. Tags one and two describe
/// a formerly vacant and a formerly occupied slot respectively. Tag five
/// describes a page before a run of inserts (3, 4 and 6 are crate::index's).
pub(crate) fn allocation(rel: u32) -> Kind {
    let mut payload = vec![0];
    payload.extend_from_slice(&rel.to_le_bytes());
    Kind::Logical { payload }
}

pub(crate) struct Before {
    pub rel: u32,
    pub tid: Tid,
    slots: u16,
    row: Option<Vec<u8>>,
    /// Of a run, which `tid` gives the page of: the vacant slots it took.
    run: Option<Vec<u16>>,
}

impl Before {
    /// A page with `slots` slots before a run took `used` of them and more.
    pub fn run(rel: u32, block: u32, slots: u16, used: &[u16]) -> Before {
        Before { rel, tid: (block, 0), slots, row: None, run: Some(used.to_vec()) }
    }

    pub fn capture(rel: u32, tid: Tid, p: &Page) -> Result<Before, SqlError> {
        let slots = heap_page::slots(p)?;
        let row = if tid.1 < slots { heap_page::get(p, tid.1)?.map(|r| r.to_vec()) } else { None };
        Ok(Before { rel, tid, slots, row, run: None })
    }

    /// The tuple that was there.
    pub fn row(&self) -> Option<&[u8]> { self.row.as_deref() }

    pub fn logical(&self) -> Kind {
        if let Some(used) = &self.run {
            let mut payload = vec![5];
            payload.extend_from_slice(&self.rel.to_le_bytes());
            payload.extend_from_slice(&self.tid.0.to_le_bytes());
            payload.extend_from_slice(&self.slots.to_le_bytes());
            for slot in used { payload.extend_from_slice(&slot.to_le_bytes()); }
            return Kind::Logical { payload };
        }
        let mut payload = Vec::with_capacity(self.row.as_ref().map_or(0, |r| r.len()).saturating_add(13));
        payload.push(if self.row.is_some() { 2 } else { 1 });
        payload.extend_from_slice(&self.rel.to_le_bytes());
        payload.extend_from_slice(&self.tid.0.to_le_bytes());
        payload.extend_from_slice(&self.tid.1.to_le_bytes());
        payload.extend_from_slice(&self.slots.to_le_bytes());
        if let Some(row) = &self.row {
            payload.extend_from_slice(row);
        }
        Kind::Logical { payload }
    }

    fn decode(record: &Record) -> Result<Before, SqlError> {
        if let Kind::Logical { payload } = &record.kind {
            let mut input = Input(payload);
            let tag = input.byte()?;
            let rel = input.word()?;
            let block = input.word()?;
            if tag == 5 {
                let slots = input.short()?;
                let mut used = Vec::new();
                while !input.0.is_empty() { used.push(input.short()?); }
                return Ok(Before::run(rel, block, slots, &used));
            }
            let tid = (block, input.short()?);
            let slots = input.short()?;
            let row = match tag {
                1 if input.0.is_empty() => None,
                2 if input.0.len() <= heap_page::MAX_TUPLE_SIZE => Some(input.0.to_vec()),
                _ => return Err(corrupt()),
            };
            return Ok(Before { rel, tid, slots, row, run: None });
        }
        Err(corrupt())
    }

    /// The page `p` as undoing this leaves it.
    pub fn inverse(&self, p: &Page) -> Result<PageOp, SqlError> {
        let mut copy = Box::new(*p);
        match &self.run {
            Some(used) => heap_page::vacate(&mut copy, self.slots, used)?,
            None => heap_page::restore(&mut copy, self.tid.1, self.slots, self.row.as_deref())?,
        }
        Ok(PageOp::FullImage(copy))
    }

    /// The same without the page at hand. It's enough for the log too, unless
    /// the page has to be logged whole.
    pub fn blind(&self) -> PageOp {
        match &self.run {
            Some(used) => PageOp::Vacate { slots: self.slots, used: used.clone() },
            None => PageOp::Restore { slot: self.tid.1, slots: self.slots, tuple: self.row.clone() },
        }
    }
}

/// A page that restart has in memory.
struct Held {
    page: Box<Page>,
    /// The page's LSN in its file. One with another is written back, and one
    /// that wasn't read for it (`None`) too.
    stored: Option<u64>,
    /// When it was last asked for, in the order of all requests.
    used: u64,
}

/// Applies the log to the data files, with the pages of late in memory: a
/// long log changes the same pages again and again, in no order. They may
/// reach the files late and in any order, because WAL is durable before it is
/// read, the recovery writer forces each CLR group first, and until the
/// next checkpoint another restart starts from the same place.
pub(crate) struct Restart<'a> {
    files: &'a DataFiles,
    present: &'a mut BTreeSet<u32>,
    pub replica: bool,
    held: HashMap<(u32, u32), Held>,
    /// How many pages may be in memory.
    most: usize,
    clock: u64,
    pub inverses: Vec<Vec<u8>>,
    pub next_rel: u32,
}

impl<'a> Restart<'a> {
    pub fn new(files: &'a DataFiles, present: &'a mut BTreeSet<u32>, most: usize) -> Restart<'a> {
        Restart { files, present, replica: false, held: HashMap::new(), most, clock: 0,
            inverses: Vec::new(), next_rel: FIRST_REL }
    }

    /// Bring every page to its file, and forget them all.
    pub fn flush(&mut self) -> Result<(), SqlError> { self.retire(u64::MAX) }

    /// Do that with the pages that nobody asked for since `until`, in the
    /// order of the files.
    fn retire(&mut self, until: u64) -> Result<(), SqlError> {
        let mut old: Vec<(u32, u32)> = self.held.iter().filter(|(_, h)| h.used <= until).map(|(key, _)| *key).collect();
        old.sort_unstable();
        for key in old {
            let held = self.held.remove(&key).ok_or_else(corrupt)?;
            if Some(page::lsn(&held.page)) != held.stored {
                self.files.write_page(key.0, key.1, &held.page)?;
            }
        }
        Ok(())
    }

    /// Make room by giving up the half that was used least recently. Doing
    /// that seldom and for many pages keeps the cost of each one small.
    fn make_room(&mut self) -> Result<(), SqlError> {
        if self.held.len() < self.most { return Ok(()); }
        let mut used: Vec<u64> = self.held.values().map(|h| h.used).collect();
        used.sort();
        match used.get(used.len() / 2) {
            Some(until) => self.retire(*until),
            None => Ok(()),
        }
    }

    /// A page to change. An `image` replaces it as a whole, so then its file
    /// isn't read: should the page there be newer, the records after the image
    /// bring it back to that state.
    fn page(&mut self, rel: u32, n: u32, image: bool) -> Result<&mut Page, SqlError> {
        self.clock = self.clock.saturating_add(1);
        if !self.held.contains_key(&(rel, n)) {
            self.make_room()?;
            let pages = self.files.num_pages(rel)?;
            if n >= pages {
                if !image { return Err(corrupt()); }
                // Builds reserve block zero and publish it last. Splits can
                // also leave unreachable, unwritten allocations behind.
                for _ in pages..=n { self.files.extend(rel)?; }
            }
            let page = if image { Box::new([0; PAGE_SIZE]) } else { self.files.read_page(rel, n)? };
            let stored = if image { None } else { Some(page::lsn(&page)) };
            self.held.insert((rel, n), Held { page, stored, used: 0 });
        }
        let held = self.held.get_mut(&(rel, n)).ok_or_else(corrupt)?;
        held.used = self.clock;
        Ok(held.page.as_mut())
    }
}

impl RecoveryHandler for Restart<'_> {
    fn redo(&mut self, lsn: u64, record: &View<'_>) -> Result<(), SqlError> {
        match &record.body {
            Body::PageRedo { rel, page_no, payload } if self.present.contains(rel) => {
                if let Some((&43, bytes)) = payload.split_first() {
                    if crate::index::relation(bytes)? != *rel { return Err(corrupt()); }
                    if !self.replica { self.inverses.push(bytes.to_vec()); }
                    return Ok(());
                }
                if matches!(payload.first(), Some(32..=42 | 44..=47)) {
                    let p = self.page(*rel, *page_no, btree::is_image(payload))?;
                    return btree::redo(p, payload, lsn);
                }
                let p = self.page(*rel, *page_no, storage::is_image(payload))?;
                storage::redo(p, payload, lsn)?;
            }
            Body::Logical { payload } if record.xid == 0 => {
                let mut input = Input(payload);
                if input.byte()? != 0 || input.0.len() != 4 {
                    return Err(corrupt());
                }
                let rel = input.word()?;
                if rel < FIRST_REL { return Err(corrupt()); }
                self.next_rel = self.next_rel.max(rel.checked_add(1).ok_or_else(corrupt)?);
                // A primary creates files outside WAL after forcing the reservation.
                // A standby may only have that reservation on disk after a crash.
                if self.replica && self.present.insert(rel) {
                    self.files.create(rel)?;
                }
            }
            _ => {}
        }
        Ok(())
    }

    fn compensation_redo(&mut self, record: &Record) -> Result<Option<Kind>, SqlError> {
        if let Kind::Logical { payload } = &record.kind {
            if matches!(payload.first(), Some(3 | 4 | 6)) {
                let rel = crate::index::relation(payload)?;
                self.inverses.push(payload.clone());
                let mut redo = vec![43];
                redo.extend_from_slice(payload);
                return Ok(Some(Kind::PageRedo { rel, page_no: 0, payload: redo }));
            }
        }
        let b = Before::decode(record)?;
        // A logical-only prefix may name an unwritten reservation. Every
        // changed page has a covering image since the retained undo boundary.
        if !self.present.contains(&b.rel) || b.tid.0 >= self.files.num_pages(b.rel)? {
            if b.row.is_some() && self.present.contains(&b.rel) {
                return Err(corrupt());
            }
            return Ok(None);
        }
        let (rel, block) = (b.rel, b.tid.0);
        Ok(Some(page_record(rel, block, &b.blind())))
    }

    fn undo(&mut self, _: u64, _: &Record) -> Result<(), SqlError> {
        Err(corrupt())
    }

    fn compensate(&mut self, clr: u64, _: u64, record: &Record) -> Result<(), SqlError> {
        if let Kind::Logical { payload } = &record.kind {
            if matches!(payload.first(), Some(3 | 4 | 6)) { return Ok(()); }
        }
        let b = Before::decode(record)?;
        if self.present.contains(&b.rel) && b.tid.0 < self.files.num_pages(b.rel)? {
            let p = self.page(b.rel, b.tid.0, false)?;
            if page::lsn(p) < clr {
                apply(p, &b.blind(), clr)?;
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn redo(r: &mut Restart<'_>, lsn: u64, n: u32, op: &PageOp) {
        let bytes = Record::new(0, 0, page_record(20000, n, op)).encode().unwrap();
        r.redo(lsn, &View::decode(&bytes).unwrap()).unwrap();
    }

    /// More pages than fit, changed in turns: each gets all of its changes,
    /// whether they came from memory or from the file.
    #[test]
    fn pages_come_and_go() {
        let dir = crate::tests::scratch("restart_pages");
        let files = DataFiles::open(&dir).unwrap();
        files.create(20000).unwrap();
        let mut present = BTreeSet::from([20000]);
        for most in [1, 2, 3, 7, 100] {
            let mut r = Restart::new(&files, &mut present, most);
            let mut lsn = 1000 * most as u64;
            for n in (0..10u32).rev() {
                lsn += 1;
                redo(&mut r, lsn, n, &PageOp::FullImage(heap_page::single(0, &[&[1]]).unwrap()));
            }
            for turn in 1..=5u16 {
                for n in [0, 5, 0, 9, 3, 0, 8] {
                    lsn += 1;
                    let tuple = vec![turn as u8, n as u8, lsn as u8];
                    redo(&mut r, lsn, n, &PageOp::Update { slot: 0, tuple });
                    assert!(r.held.len() <= most);
                }
            }
            r.flush().unwrap();
            assert!(r.held.is_empty());
            for (n, back) in [(8, 0), (0, 1), (3, 2), (9, 3), (5, 5)] {
                let p = files.read_page(20000, n).unwrap();
                assert!(page::lsn(&p) == lsn - back);
                assert!(heap_page::get(&p, 0).unwrap() == Some(&[5, n as u8, (lsn - back) as u8][..]));
            }
            assert!(heap_page::get(&files.read_page(20000, 7).unwrap(), 0).unwrap() == Some(&[1][..]));
        }
    }
}
