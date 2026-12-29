//! A single heap relation. Share one Heap between sessions. Writers serialize
//! on its hints mutex. The buffer pool protects individual pages for readers.

use std::sync::{Arc, Mutex};
use types::SqlError;
use crate::free_space::{FreeSpace, FULL};
use crate::{heap_page, internal, page, BufferPool, Page, PageOp, WriteGuard};

pub type Tid = (u32, u16);

/// Append (relation, block, operation) and return its strictly increasing
/// end LSN. WAL durability is handled separately by WalFlush.
pub type Append<'a> = dyn FnMut(u32, u32, &PageOp) -> Result<u64, SqlError> + 'a;

/// Logs the changes of one edit.
pub trait EditLog {
    /// A page must be logged whole before it changes. If a record of it as
    /// it was at `lsn` is at hand, append that and return its end. Otherwise
    /// append nothing, and `change` gets the whole page as it will be.
    fn image(&mut self, _n: u32, _lsn: u64) -> Result<Option<u64>, SqlError> { Ok(None) }

    /// Log an operation. This also has the affected slot and the page before
    /// the edit, even when the operation is a full image. A move visits the
    /// old page, then the new one.
    fn change(&mut self, tid: Tid, before: &Page, op: &PageOp) -> Result<u64, SqlError>;
}

/// Whoever has no record at hand needs only a function.
impl<F> EditLog for F
where F: FnMut(Tid, &Page, &PageOp) -> Result<u64, SqlError> {
    fn change(&mut self, tid: Tid, before: &Page, op: &PageOp) -> Result<u64, SqlError> { self(tid, before, op) }
}

/// Keeps a receipt of each record.
struct Receipts<'a, 'b> {
    rel: u32,
    append: &'a mut Append<'b>,
    all: Vec<LoggedOp>,
}

impl EditLog for Receipts<'_, '_> {
    fn change(&mut self, tid: Tid, _before: &Page, op: &PageOp) -> Result<u64, SqlError> {
        let lsn = (self.append)(self.rel, tid.0, op)?;
        self.all.push(LoggedOp { rel: self.rel, page_no: tid.0, op: op.clone(), lsn });
        Ok(lsn)
    }
}

/// The tuples of one new page.
pub type Part<'a> = &'a [&'a [u8]];

/// Logs the pages that a run of inserts fills.
pub trait RunLog {
    /// A page that existed: its number, how many slots it had, which of
    /// them the run took and the page's new image.
    fn filled(&mut self, n: u32, slots: u16, used: &[u16], op: &PageOp) -> Result<u64, SqlError>;

    /// New pages, numbered from `first` on. Makes each with
    /// `heap_page::filled`, logs its image, and returns both in order, the
    /// page and the end of its record.
    fn added(&mut self, first: u32, parts: &[Part<'_>]) -> Result<Vec<(Box<Page>, u64)>, SqlError>;
}

/// Receipt for a record already appended by the caller.
#[derive(Clone, Debug, PartialEq)]
pub struct LoggedOp {
    pub rel: u32,
    pub page_no: u32,
    pub op: PageOp,
    pub lsn: u64,
}

pub struct Heap {
    pool: Arc<BufferPool>,
    rel: u32,
    hints: Mutex<Hints>,
}

/// An insert that finds no room looks at the pages of a file up to this size
/// before it extends it. A larger one is surveyed in the background, in runs of
/// so many pages.
const SWEEP: u32 = 64;

/// A run of inserts takes a page with this much room or a new one. What is
/// smaller is left to single inserts, since a run logs whole pages.
const RUN_ROOM: usize = page::PAGE_SIZE / 4;

/// More rows deleted from one page are logged as the page: one record for each
/// would take longer to write.
const SINGLE: usize = 40;

/// About what a record has beside its row.
const ABOUT: usize = 50;

/// How many new pages a run logs before it puts them into the pool. They
/// are in memory twice that long.
const ADDED: usize = 512;

struct Hints {
    last: Option<u32>,
    free: FreeSpace,
    /// The room of the pages below this is known. That of a page that an edit
    /// changed is known whether below it or not.
    surveyed: u32,
    /// The background was asked for a survey, and hasn't finished it.
    asked: bool,
    tip: Option<Tip>,
}

/// The page that got the last row, if all of its slots have one. The next
/// row goes after them, and what then is left follows from what there was,
/// so that nobody has to go over all rows of the page for each new one. This
/// holds while the page has the LSN, as every change gives it another one.
#[derive(Clone, Copy)]
struct Tip {
    n: u32,
    lsn: u64,
    slots: u16,
    /// What `heap_page::capacity` says.
    room: usize,
}

impl Hints {
    fn remember(&mut self, n: u32, space: Option<usize>) {
        let room = space.unwrap_or(0).min(heap_page::MAX_TUPLE_SIZE);
        self.free.set(n, u16::try_from(room).unwrap_or(0).max(FULL));
        // New pages at the end leave nothing to survey.
        if self.surveyed == n { self.surveyed = n.saturating_add(1); }
    }
}

/// What a page can still take.
fn room(p: &Page) -> Result<Option<usize>, SqlError> {
    match page::header(p)?.page_type {
        page::FREE => Ok(Some(heap_page::MAX_TUPLE_SIZE)),
        page::HEAP => heap_page::capacity(p),
        _ => Ok(None),
    }
}

/// Do what an operation says to a page whose layout has been checked, as it
/// is for each page in the pool (`DataFiles::read_page`, `ops::redo`).
fn act(p: &mut Page, op: &PageOp) -> Result<(), SqlError> {
    match op {
        PageOp::Init { .. } => heap_page::init(p),
        PageOp::Insert { slot, tuple } => {
            heap_page::insert_at(p, *slot, tuple)?.ok_or_else(internal)?;
        }
        PageOp::Update { slot, tuple } => if !heap_page::replace(p, *slot, tuple)? { return Err(internal()); },
        PageOp::Delete { slot } => heap_page::remove(p, *slot)?,
        PageOp::Compact => heap_page::compact(p)?,
        _ => return Err(internal()),
    }
    Ok(())
}

/// A pinned page and what will be done to it. Nothing happens to the page
/// before all of that is logged, so a failed append leaves it as it was. In a
/// move, both pages stay pinned through all appends.
struct Change<'a> {
    guard: WriteGuard<'a>,
    n: u32,
    /// The page as it will be. None if `ops` are done to the page itself once
    /// they are logged, which must be certain to work then: a row goes where
    /// there is room for it, takes the place of one that isn't shorter, or
    /// is taken away.
    next: Option<Box<Page>>,
    ops: Vec<PageOp>,
    /// Where the last record ends.
    lsn: u64,
    /// The page's room may be another one afterwards.
    resized: bool,
    /// What the page was, if `ops` is one row after its last.
    tip: Option<Tip>,
}

impl Change<'_> {
    /// The page as planned so far.
    fn page(&self) -> Result<&Page, SqlError> {
        match &self.next { Some(p) => Ok(p), None => self.guard.page() }
    }

    /// The same to change it.
    fn copy(&mut self) -> Result<&mut Page, SqlError> {
        if self.next.is_none() {
            let mut p = Box::new(*self.guard.page()?);
            for op in &self.ops { act(&mut p, op)?; }
            self.next = Some(p);
        }
        self.next.as_deref_mut().ok_or_else(internal)
    }

    fn plan(&mut self, op: PageOp) -> Result<(), SqlError> {
        if let Some(p) = &mut self.next { act(p, &op)?; }
        self.ops.push(op);
        Ok(())
    }

    /// Log what is planned. `end` is where the edit's last record ended.
    fn log(&mut self, heap: &Heap, slot: u16, log: &mut dyn EditLog, end: &mut u64) -> Result<(), SqlError> {
        self.lsn = page::lsn(self.guard.page()?);
        if heap.pool.needs_image(self.guard.page()?) {
            match log.image(self.n, self.lsn)? {
                Some(lsn) => self.advance(lsn, end)?,
                None => {
                    let image = PageOp::FullImage(Box::new(*self.copy()?));
                    self.ops.clear();
                    self.ops.push(image);
                }
            }
        }
        let ops = std::mem::take(&mut self.ops);
        for op in &ops {
            let lsn = log.change((self.n, slot), self.guard.page()?, op)?;
            self.advance(lsn, end)?;
        }
        self.ops = ops;
        Ok(())
    }

    fn advance(&mut self, lsn: u64, end: &mut u64) -> Result<(), SqlError> {
        if lsn <= self.lsn || lsn <= *end {
            return Err(SqlError::new("XX000", "WAL position did not advance".to_string()));
        }
        self.lsn = lsn;
        *end = lsn;
        Ok(())
    }

    fn publish(mut self, hints: &mut Hints) -> Result<(), SqlError> {
        if let Some(mut next) = self.next.take() {
            page::set_lsn(&mut next, self.lsn);
            hints.remember(self.n, heap_page::capacity(&next)?);
            self.guard.replace(next);
            return Ok(());
        }
        let p = self.guard.page_mut()?;
        for op in &self.ops { act(p, op)?; }
        page::set_lsn(p, self.lsn);
        if !self.resized { return Ok(()); }
        let [PageOp::Insert { slot, tuple }] = self.ops.as_slice() else {
            hints.remember(self.n, heap_page::capacity(p)?);
            return Ok(());
        };
        // Adding up what the rows take is most of the work here.
        let (space, slots) = match self.tip {
            Some(tip) => (heap_page::after(tip.room, tuple.len()), slot.checked_add(1)),
            None => heap_page::survey(p)?,
        };
        hints.remember(self.n, space);
        hints.tip = match (space, slots) {
            (Some(room), Some(slots)) => Some(Tip { n: self.n, lsn: self.lsn, slots, room }),
            _ => None,
        };
        Ok(())
    }
}

fn absent() -> SqlError {
    SqlError::new("02000", "heap tuple not found".to_string())
}

impl Heap {
    /// The relation must already have been created or opened in pool.files().
    pub fn new(pool: Arc<BufferPool>, rel: u32) -> Heap {
        Heap { pool, rel, hints: Mutex::new(Hints { last: None, free: FreeSpace::new(), surveyed: 0, asked: false, tip: None }) }
    }

    fn change(&self, n: u32) -> Result<Change<'_>, SqlError> {
        let guard = self.pool.pin_write(self.rel, n)?;
        Ok(Change { guard, n, next: None, ops: Vec::new(), lsn: 0, resized: true, tip: None })
    }

    fn existing(&self, tid: Tid) -> Result<Change<'_>, SqlError> {
        if tid.0 >= self.pool.files().num_pages(self.rel)? {
            return Err(absent());
        }
        let c = self.change(tid.0)?;
        let p = c.page()?;
        if page::header(p)?.page_type == page::FREE || heap_page::get(p, tid.1)?.is_none() {
            return Err(absent());
        }
        Ok(c)
    }

    /// Check the hint against the actual page. Pack only if it will make
    /// enough room, to avoid logging a change to an unsuitable page.
    fn try_insert(&self, n: u32, bytes: &[u8], hints: &mut Hints)
        -> Result<Option<(Change<'_>, u16)>, SqlError> {
        let mut c = self.change(n)?;
        if let Some(tip) = hints.tip {
            if tip.n == n && tip.lsn == page::lsn(c.page()?) {
                if let Some(slot) = heap_page::tail(c.page()?, tip.slots, bytes.len())? {
                    c.plan(PageOp::Insert { slot, tuple: bytes.to_vec() })?;
                    c.tip = Some(tip);
                    return Ok(Some((c, slot)));
                }
            }
        }
        if page::header(c.page()?)?.page_type == page::FREE {
            c.copy()?;
            c.plan(PageOp::Init { page_type: page::HEAP })?;
        }
        let slot = match heap_page::vacancy(c.page()?, bytes.len())? {
            Some(slot) => slot,
            None => {
                let space = heap_page::capacity(c.page()?)?;
                if !space.map_or(false, |size| size >= bytes.len()) {
                    hints.remember(n, space);
                    return Ok(None);
                }
                c.copy()?;
                c.plan(PageOp::Compact)?;
                heap_page::vacancy(c.page()?, bytes.len())?.ok_or_else(internal)?
            }
        };
        c.plan(PageOp::Insert { slot, tuple: bytes.to_vec() })?;
        Ok(Some((c, slot)))
    }

    /// Read a page and note its room. A page that fails its checksum takes
    /// nothing: the scan that reads it reports it.
    fn look(&self, n: u32, hints: &mut Hints) -> Result<usize, SqlError> {
        let found = self.pool.pin_read(self.rel, n).and_then(|g| room(g.page()?));
        let space = match found {
            Ok(space) => space,
            Err(e) if e.code == "XX001" => None,
            Err(e) => return Err(e),
        };
        hints.remember(n, space);
        Ok(space.unwrap_or(0))
    }

    /// The next page to look at before the file grows. None in a large file,
    /// where all writers would wait for the disk behind this one: there it asks
    /// for a survey, and until that is through the file may grow though older
    /// pages have room.
    fn unknown(&self, end: u32, hints: &mut Hints) -> Option<u32> {
        let n = hints.surveyed;
        if n >= end { return None; }
        if end > SWEEP {
            if !hints.asked { self.pool.want_survey(self.rel); }
            hints.asked = true;
            return None;
        }
        hints.surveyed = n.saturating_add(1);
        Some(n)
    }

    /// The last page used, the last of the file, then the lowest page known
    /// to have room. After a restart nothing is known, see `unknown`.
    fn place(&self, bytes: &[u8], hints: &mut Hints, skip: Option<u32>)
        -> Result<(Change<'_>, u16), SqlError> {
        let files = self.pool.files();
        let end = files.num_pages(self.rel)?;
        let tail = end.checked_sub(1).filter(|&n| Some(n) != hints.last);
        for n in [hints.last, tail] {
            if let Some(n) = n.filter(|&n| Some(n) != skip) {
                if let Some(found) = self.try_insert(n, bytes, hints)? {
                    return Ok(found);
                }
            }
        }
        let need = u16::try_from(bytes.len()).map_err(|_| internal())?;
        let mut from = 0;
        while let Some(n) = hints.free.first(need, from) {
            if n >= end { break; }
            if Some(n) != skip {
                if let Some(found) = self.try_insert(n, bytes, hints)? {
                    return Ok(found);
                }
            }
            from = n.saturating_add(1);
        }
        while let Some(n) = self.unknown(end, hints) {
            // The caller holds the skipped page, and notes its room itself.
            if Some(n) == skip { continue; }
            if self.look(n, hints)? >= bytes.len() {
                if let Some(found) = self.try_insert(n, bytes, hints)? {
                    return Ok(found);
                }
            }
        }
        let n = files.extend(self.rel)?;
        self.try_insert(n, bytes, hints)?.ok_or_else(internal)
    }

    /// Learn the room of the next page that wasn't looked at since the heap
    /// was opened. VACUUM asks until there is none, which is the answer.
    /// Nothing is written, and others can write to the heap in between.
    pub fn survey(&self) -> Result<bool, SqlError> {
        let end = self.pool.files().num_pages(self.rel)?;
        // The hints are locked before a pin, as in an edit.
        let mut hints = self.hints.lock().map_err(|_| internal())?;
        let n = hints.surveyed;
        if n >= end { return Ok(false); }
        self.look(n, &mut hints)?;
        hints.surveyed = n.saturating_add(1);
        Ok(true)
    }

    /// The same in the background, for the next run of pages, while others
    /// write to the heap. Reads them past the pool and without a lock. A page
    /// in the pool may be newer, but whoever changed it noted its room, and
    /// that stays. False if nothing is left.
    pub fn survey_run(&self) -> Result<bool, SqlError> {
        let files = self.pool.files();
        let (first, end, read) = {
            let mut hints = self.hints.lock().map_err(|_| internal())?;
            let pages = files.num_pages(self.rel)?;
            let first = hints.surveyed;
            if first >= pages { hints.asked = false; return Ok(false); }
            let end = first.saturating_add(SWEEP).min(pages);
            (first, end, (first..end).any(|n| !hints.free.known(n)))
        };
        let mut found = Vec::new();
        if read {
            let bytes = files.read_run(self.rel, first, end.saturating_sub(first), false)?;
            let mut p = Box::new([0; page::PAGE_SIZE]);
            for (n, image) in (first..end).zip(bytes.chunks_exact(page::PAGE_SIZE)) {
                p.copy_from_slice(image);
                // One that is damaged takes nothing, as in `look`.
                found.push((n, files.check(self.rel, n, &p).and_then(|_| room(&p)).unwrap_or(None)));
            }
        }
        let mut hints = self.hints.lock().map_err(|_| internal())?;
        for (n, space) in found {
            if !hints.free.known(n) { hints.remember(n, space); }
        }
        hints.surveyed = hints.surveyed.max(end);
        Ok(true)
    }

    /// Note a page's room again after something else than this heap changed
    /// it. If the page can't be read, whoever wants its room finds out.
    pub fn relearn(&self, n: u32) {
        if let Ok(mut hints) = self.hints.lock() {
            let _ = self.look(n, &mut hints);
        }
    }

    /// A page with at least `need` bytes of room for a run, in the order in
    /// which `place` looks. It is formatted, packed and checked. None if the
    /// file has to grow.
    fn open_page(&self, need: usize, hints: &mut Hints) -> Result<Option<Change<'_>>, SqlError> {
        let files = self.pool.files();
        let end = files.num_pages(self.rel)?;
        let mut tried = None;
        for n in [hints.last, end.checked_sub(1)] {
            let Some(n) = n.filter(|&n| Some(n) != tried) else { continue; };
            tried = Some(n);
            if let Some(c) = self.with_room(n, need, hints)? { return Ok(Some(c)); }
        }
        let most = u16::try_from(need).map_err(|_| internal())?;
        let mut from = 0;
        while let Some(n) = hints.free.first(most, from) {
            if n >= end { break; }
            if let Some(c) = self.with_room(n, need, hints)? { return Ok(Some(c)); }
            from = n.saturating_add(1);
        }
        while let Some(n) = self.unknown(end, hints) {
            if self.look(n, hints)? >= need {
                if let Some(c) = self.with_room(n, need, hints)? { return Ok(Some(c)); }
            }
        }
        Ok(None)
    }

    /// Put the first of these tuples into new pages at the end of the file.
    /// Returns how many, which is all but in a very long run.
    fn add_pages(&self, rows: &[&[u8]], hints: &mut Hints, log: &mut dyn RunLog, tids: &mut Vec<Tid>)
        -> Result<usize, SqlError> {
        let mut parts: Vec<Part<'_>> = Vec::new();
        let mut left = rows;
        while !left.is_empty() && parts.len() < ADDED {
            let (part, rest) = left.split_at_checked(heap_page::fitting(left)).ok_or_else(internal)?;
            if part.is_empty() { return Err(internal()); }
            parts.push(part);
            left = rest;
        }
        self.add_parts(&parts, hints, log, tids)?;
        Ok(rows.len().saturating_sub(left.len()))
    }

    fn add_parts(&self, parts: &[Part<'_>], hints: &mut Hints, log: &mut dyn RunLog, tids: &mut Vec<Tid>)
        -> Result<(), SqlError> {
        let first = self.pool.files().extend_by(self.rel, u32::try_from(parts.len()).map_err(|_| internal())?)?;
        let pages = log.added(first, parts)?;
        if pages.len() != parts.len() { return Err(internal()); }
        self.put_made(first, pages, hints)?;
        for (n, part) in (first..).zip(parts) {
            for slot in 0..part.len() { tids.push((n, u16::try_from(slot).map_err(|_| internal())?)); }
        }
        Ok(())
    }

    /// Hand new pages, logged up to where each says, to the pool.
    fn put_made(&self, first: u32, pages: Vec<(Box<Page>, u64)>, hints: &mut Hints) -> Result<(), SqlError> {
        let mut n = first;
        for (mut image, lsn) in pages {
            if lsn == 0 { return Err(internal()); }
            page::set_lsn(&mut image, lsn);
            hints.remember(n, heap_page::capacity(&image)?);
            self.pool.put_new(self.rel, n, image)?;
            hints.last = Some(n);
            n = n.saturating_add(1);
        }
        Ok(())
    }

    /// The number that the next new page gets, if a run of `size` bytes may go
    /// into new pages only: the pages there are have little room for it. None
    /// also if `survey` hasn't looked at all of them.
    pub fn tail(&self, size: usize) -> Result<Option<u32>, SqlError> {
        let end = self.pool.files().num_pages(self.rel)?;
        let hints = self.hints.lock().map_err(|_| internal())?;
        if hints.surveyed < end { return Ok(None); }
        let need = u16::try_from(RUN_ROOM).map_err(|_| internal())?;
        let mut from = 0;
        let mut spare = 0usize;
        while let Some(n) = hints.free.first(need, from).filter(|n| *n < end) {
            spare = spare.saturating_add(RUN_ROOM);
            if spare > size / 16 { return Ok(None); }
            from = n.saturating_add(1);
        }
        Ok(Some(end))
    }

    /// Insert tuples into new pages, each of which gets one of `parts`. Where
    /// they went, in their order.
    pub fn append_run(&self, parts: &[Part<'_>], log: &mut dyn RunLog) -> Result<Vec<Tid>, SqlError> {
        let mut hints = self.hints.lock().map_err(|_| internal())?;
        let mut tids = Vec::new();
        self.add_parts(parts, &mut hints, log, &mut tids)?;
        Ok(tids)
    }

    /// Put `count` pages at the end of the file that somebody has made and
    /// `log` logs, once it hears the number of the first. Returns that.
    pub fn append_made(&self, count: usize, log: &mut dyn FnMut(u32) -> Result<Vec<(Box<Page>, u64)>, SqlError>)
        -> Result<u32, SqlError> {
        let mut hints = self.hints.lock().map_err(|_| internal())?;
        let first = self.pool.files().extend_by(self.rel, u32::try_from(count).map_err(|_| internal())?)?;
        let pages = log(first)?;
        if pages.len() != count { return Err(internal()); }
        self.put_made(first, pages, &mut hints)?;
        Ok(first)
    }

    fn with_room(&self, n: u32, need: usize, hints: &mut Hints) -> Result<Option<Change<'_>>, SqlError> {
        let mut c = self.change(n)?;
        let space = room(c.page()?)?;
        if !space.map_or(false, |size| size >= need) {
            hints.remember(n, space);
            return Ok(None);
        }
        let next = c.copy()?;
        if page::header(next)?.page_type == page::FREE {
            heap_page::init(next);
        } else {
            // Checks the page too.
            heap_page::compact(next)?;
        }
        Ok(Some(c))
    }

    /// Insert many tuples, none longer than a page takes, page by page. Each
    /// page is logged once, as an image. Where they went, in their order.
    pub fn insert_run(&self, rows: &[&[u8]], log: &mut dyn RunLog) -> Result<Vec<Tid>, SqlError> {
        for row in rows { heap_page::check_size(row.len())?; }
        let mut hints = self.hints.lock().map_err(|_| internal())?;
        let mut tids = Vec::with_capacity(rows.len());
        let mut left = rows;
        while let Some(first) = left.first() {
            let Some(mut c) = self.open_page(first.len().max(RUN_ROOM), &mut hints)? else {
                let count = self.add_pages(left, &mut hints, log, &mut tids)?;
                left = left.get(count..).ok_or_else(internal)?;
                continue;
            };
            let slots = heap_page::slots(c.page()?)?;
            let taken = heap_page::fill(c.copy()?, left)?;
            if taken.is_empty() { return Err(internal()); }
            let reused = taken.iter().take_while(|slot| **slot < slots).count();
            let reused = taken.get(..reused).ok_or_else(internal)?;
            let old = page::lsn(c.guard.page()?);
            let lsn = log.filled(c.n, slots, reused, &PageOp::FullImage(Box::new(*c.page()?)))?;
            if lsn <= old {
                return Err(SqlError::new("XX000", "WAL position did not advance".to_string()));
            }
            c.lsn = lsn;
            let n = c.n;
            c.publish(&mut hints)?;
            hints.last = Some(n);
            for slot in &taken { tids.push((n, *slot)); }
            left = left.get(taken.len()..).ok_or_else(internal)?;
        }
        Ok(tids)
    }

    /// Append while pinned and publish the stamped image before returning.
    pub fn insert(&self, bytes: &[u8], append: &mut Append<'_>)
        -> Result<(Tid, Vec<LoggedOp>), SqlError> {
        self.receipted(None, Some(bytes), append)
    }

    pub fn get(&self, tid: Tid) -> Result<Option<Vec<u8>>, SqlError> {
        if tid.0 >= self.pool.files().num_pages(self.rel)? {
            return Ok(None);
        }
        let guard = self.pool.pin_read(self.rel, tid.0)?;
        let p = guard.page()?;
        if page::header(p)?.page_type == page::FREE {
            return Ok(None);
        }
        Ok(heap_page::get(p, tid.1)?.map(|row| row.to_vec()))
    }

    /// Try the original slot first. A move requires two available frames.
    pub fn update(&self, tid: Tid, bytes: &[u8], append: &mut Append<'_>)
        -> Result<(Tid, Vec<LoggedOp>), SqlError> {
        self.receipted(Some(tid), Some(bytes), append)
    }

    pub fn delete(&self, tid: Tid, append: &mut Append<'_>) -> Result<Vec<LoggedOp>, SqlError> {
        Ok(self.receipted(Some(tid), None, append)?.1)
    }

    fn receipted(&self, target: Option<Tid>, value: Option<&[u8]>, append: &mut Append<'_>)
        -> Result<(Tid, Vec<LoggedOp>), SqlError> {
        let mut log = Receipts { rel: self.rel, append, all: Vec::new() };
        let tid = self.edit(target, value, &mut log)?;
        Ok((tid, log.all))
    }

    /// Delete rows of one page. `log` gets the page as it was and what to
    /// write about it, once, and returns where the last record ends.
    pub fn delete_run(&self, n: u32, slots: &[u16], log: &mut dyn FnMut(&Page, &[PageOp]) -> Result<u64, SqlError>)
        -> Result<(), SqlError> {
        let first = match slots.first() { Some(slot) => *slot, None => return Ok(()) };
        let mut hints = self.hints.lock().map_err(|_| internal())?;
        let mut c = self.existing((n, first))?;
        heap_page::delete_all(c.copy()?, slots)?;
        let before = c.guard.page()?;
        let ops: Vec<PageOp> = if slots.len() > SINGLE || self.pool.needs_image(before) {
            vec![PageOp::FullImage(Box::new(*c.page()?))]
        } else {
            slots.iter().map(|slot| PageOp::Delete { slot: *slot }).collect()
        };
        let last = log(before, &ops)?;
        if last <= page::lsn(before) {
            return Err(SqlError::new("XX000", "WAL position did not advance".to_string()));
        }
        c.lsn = last;
        c.publish(&mut hints)
    }

    /// Which of these rows of one page have to leave it when all get new bytes.
    pub fn crowded(&self, n: u32, rows: &[(u16, &[u8])]) -> Result<Vec<bool>, SqlError> {
        if n >= self.pool.files().num_pages(self.rel)? { return Err(absent()); }
        let guard = self.pool.pin_read(self.rel, n)?;
        let p = guard.page()?;
        if page::header(p)?.page_type == page::FREE { return Err(absent()); }
        heap_page::crowded(p, rows)
    }

    /// Give rows of one page new bytes, as far as it can hold them, and take
    /// out those that get none. `log` gets the page as it was, which rows those
    /// are and what to write about it, once, and returns where the last record
    /// ends. The rows that go come first, then the others in their order. Taken
    /// back in the reverse of that, each finds room; in another one it may not.
    /// Returns which it took.
    pub fn renew_run(&self, n: u32, rows: &[(u16, Option<&[u8]>)], log: &mut dyn FnMut(&Page, &[bool], &[PageOp]) -> Result<u64, SqlError>)
        -> Result<Vec<bool>, SqlError> {
        let first = match rows.first() { Some(row) => row.0, None => return Ok(Vec::new()) };
        let mut hints = self.hints.lock().map_err(|_| internal())?;
        let mut c = self.existing((n, first))?;
        let before = c.guard.page()?;
        let (mut next, taken) = heap_page::renewed(before, rows)?;
        if !taken.contains(&true) { return Ok(taken); }
        let mut ops: Vec<PageOp> = Vec::new();
        let new = rows.iter().zip(&taken).filter(|(_, taken)| **taken).map(|(row, _)| row);
        let size = new.clone().fold(0usize, |n, row| n.saturating_add(row.1.map_or(0, <[u8]>::len)).saturating_add(ABOUT));
        if size < page::PAGE_SIZE / 2 && !self.pool.needs_image(before) {
            // Done one by one, the page is laid out in another way, and one
            // of them may have no room before a later one gets shorter.
            let mut p = Box::new(*before);
            let mut fits = true;
            for (slot, _) in new.clone().filter(|row| row.1.is_none()) {
                heap_page::delete(&mut p, *slot)?;
                ops.push(PageOp::Delete { slot: *slot });
            }
            for (slot, bytes) in new {
                let Some(bytes) = bytes else { continue; };
                fits = heap_page::replace(&mut p, *slot, bytes)?;
                if !fits { break; }
                ops.push(PageOp::Update { slot: *slot, tuple: bytes.to_vec() });
            }
            if fits { next = p; } else { ops.clear(); }
        }
        if ops.is_empty() { ops.push(PageOp::FullImage(Box::new(*next))); }
        let last = log(before, &taken, &ops)?;
        if last <= page::lsn(before) {
            return Err(SqlError::new("XX000", "WAL position did not advance".to_string()));
        }
        c.lsn = last;
        c.next = Some(next);
        c.publish(&mut hints)?;
        Ok(taken)
    }

    /// Like insert (no old TID), delete (no new bytes) or update, for a log
    /// that wants the before-image. Delete returns the vacated TID.
    pub fn edit(&self, target: Option<Tid>, value: Option<&[u8]>, log: &mut dyn EditLog) -> Result<Tid, SqlError> {
        if let Some(bytes) = value {
            heap_page::check_size(bytes.len())?;
        }
        let mut hints = self.hints.lock().map_err(|_| internal())?;
        let mut end = 0;
        let Some(tid) = target else {
            let (mut c, slot) = self.place(value.ok_or_else(internal)?, &mut hints, None)?;
            c.log(self, slot, log, &mut end)?;
            let n = c.n;
            c.publish(&mut hints)?;
            hints.last = Some(n);
            return Ok((n, slot));
        };
        let mut old = self.existing(tid)?;
        let Some(bytes) = value else {
            old.plan(PageOp::Delete { slot: tid.1 })?;
            old.log(self, tid.1, log, &mut end)?;
            old.publish(&mut hints)?;
            return Ok(tid);
        };
        let len = heap_page::get(old.page()?, tid.1)?.ok_or_else(absent)?.len();
        let fits = if bytes.len() <= len {
            old.resized = bytes.len() < len;
            true
        } else {
            // It gets longer only by packing the page.
            heap_page::update_in_place(old.copy()?, tid.1, bytes)?
        };
        if fits {
            // A copy has it already.
            old.ops.push(PageOp::Update { slot: tid.1, tuple: bytes.to_vec() });
            old.log(self, tid.1, log, &mut end)?;
            old.publish(&mut hints)?;
            return Ok(tid);
        }
        old.next = None;
        let (mut new, slot) = self.place(bytes, &mut hints, Some(tid.0))?;
        old.plan(PageOp::Delete { slot: tid.1 })?;
        old.log(self, tid.1, log, &mut end)?;
        new.log(self, slot, log, &mut end)?;
        old.publish(&mut hints)?;
        let n = new.n;
        new.publish(&mut hints)?;
        hints.last = Some(n);
        Ok((n, slot))
    }

    /// How many pages the file has.
    pub fn pages(&self) -> Result<u32, SqlError> { self.pool.files().num_pages(self.rel) }

    /// A copy of a page, if the file has it.
    pub fn page(&self, n: u32) -> Result<Option<Box<Page>>, SqlError> {
        if n >= self.pages()? { return Ok(None); }
        Ok(Some(Box::new(*self.pool.pin_read(self.rel, n)?.page()?)))
    }

    /// Give `visit` the first `pages` pages in order, each as it is at some
    /// time since the call, if that is worth threads that read ahead. Returns
    /// whether it was. No page is pinned during a visit.
    pub fn each_page(&self, pages: u32, visit: &mut dyn FnMut(u32, &Page) -> Result<(), SqlError>) -> Result<bool, SqlError> {
        self.pool.each_ahead(self.rel, pages, visit)
    }

    /// Visit rows in TID order. Release each pin before calling engine code.
    /// This is a page-by-page scan. M2's engine lock provides statement isolation.
    pub fn scan<F>(&self, mut row: F) -> Result<(), SqlError>
    where F: FnMut(Tid, &[u8]) -> Result<(), SqlError> {
        let mut each = |n: u32, p: &Page| {
            if page::header(p)?.page_type != page::HEAP { return Ok(()); }
            heap_page::visit(p, |slot, bytes| row((n, slot), bytes))
        };
        let pages = self.pool.files().num_pages(self.rel)?;
        if self.pool.each_ahead(self.rel, pages, &mut each)? { return Ok(()); }
        for n in 0..pages {
            let p = *self.pool.pin_read(self.rel, n)?.page()?;
            each(n, &p)?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::thread;
    use crate::{apply, DataFiles, WalFlush, PAGE_SIZE};

    struct TestWal(Mutex<u64>);

    impl TestWal {
        fn append(&self) -> Result<u64, SqlError> {
            let mut last = self.0.lock().map_err(|_| internal())?;
            *last += 1;
            Ok(*last)
        }
    }

    impl WalFlush for TestWal {
        fn flush_to(&self, lsn: u64) -> Result<(), SqlError> {
            assert!(lsn <= *self.0.lock().unwrap());
            Ok(())
        }
    }

    fn open(path: &str, create: bool, wal: Arc<TestWal>) -> Heap {
        let files = Arc::new(DataFiles::open(path).unwrap());
        if create {
            files.create(7).unwrap();
        } else {
            files.open_relation(7).unwrap();
        }
        Heap::new(Arc::new(BufferPool::new(files, 4, wal).unwrap()), 7)
    }

    /// What is known of the last page is what a look at all of its rows says,
    /// and a row takes the lowest slot that is free, whatever came before.
    #[test]
    fn tip_as_surveyed() {
        let wal = Arc::new(TestWal(Mutex::new(0)));
        let heap = open(&crate::scratch("tip"), true, wal.clone());
        let mut log = |_: u32, _: u32, _: &PageOp| wal.append();
        let mut rows: std::collections::BTreeMap<Tid, Vec<u8>> = Default::default();
        let (mut n, mut tips) = (11u32, 0);
        for i in 0..6000u32 {
            n = n.wrapping_mul(1_103_515_245).wrapping_add(12_345);
            let (what, len) = ((n >> 16) % 20, (n >> 20) as usize % 60 + if i % 500 == 0 { 3000 } else { 1 });
            let bytes = vec![i as u8; len];
            let at = rows.keys().nth((n >> 18) as usize % rows.len().max(1)).copied();
            match at {
                // Long runs of inserts, then some of everything.
                Some(tid) if i / 300 % 2 == 1 && what < 6 => {
                    heap.delete(tid, &mut log).unwrap();
                    rows.remove(&tid);
                }
                Some(tid) if i / 300 % 2 == 1 && what < 12 => {
                    let (to, _) = heap.update(tid, &bytes, &mut log).unwrap();
                    rows.remove(&tid);
                    assert!(rows.insert(to, bytes).is_none());
                }
                _ => {
                    let (tid, _) = heap.insert(&bytes, &mut log).unwrap();
                    assert!((0..tid.1).all(|slot| rows.contains_key(&(tid.0, slot))));
                    assert!(rows.insert(tid, bytes).is_none());
                }
            }
            if i % 1000 == 999 { heap.pool.set_redo_lsn(*wal.0.lock().unwrap()); }
            let Some(tip) = heap.hints.lock().unwrap().tip else { continue };
            let guard = heap.pool.pin_read(7, tip.n).unwrap();
            let p = guard.page().unwrap();
            if page::lsn(p) != tip.lsn { continue; }
            tips += 1;
            assert!(heap_page::survey(p) == Ok((Some(tip.room), Some(tip.slots))));
        }
        assert!(tips > 1000);
        for (tid, bytes) in &rows { assert!(heap.get(*tid) == Ok(Some(bytes.clone()))); }
    }

    #[test]
    fn move_replay_and_failed_append() {
        let wal = Arc::new(TestWal(Mutex::new(0)));
        let heap = open(&crate::scratch("move"), true, wal.clone());
        let mut log = |_: u32, _: u32, _: &PageOp| wal.append();
        let (a, mut records) = heap.insert(b"a", &mut log).unwrap();
        assert!(matches!(records.first().map(|r| &r.op), Some(PageOp::FullImage(_))));
        let (b, ops) = heap.insert(&[2; 6000], &mut log).unwrap();
        records.extend(ops);
        let (same, ops) = heap.update(a, b"abc", &mut log).unwrap();
        assert!(same == a);
        records.extend(ops);
        let mut calls = 0;
        assert!(heap.update(a, &[1; 4000], &mut |_, _, _| {
            calls += 1;
            if calls == 2 { Err(internal()) } else { wal.append() }
        }).is_err());
        assert!(calls == 2);
        assert!(heap.get(a) == Ok(Some(b"abc".to_vec())));
        let (moved, ops) = heap.update(a, &[1; 4000], &mut log).unwrap();
        assert!(moved.0 != a.0 && heap.get(a) == Ok(None));
        assert!(heap.get(moved) == Ok(Some(vec![1; 4000])));
        records.extend(ops);
        records.extend(heap.delete(b, &mut log).unwrap());
        let (reuse, ops) = heap.insert(&[3; 7000], &mut log).unwrap();
        assert!(reuse == a && ops.iter().any(|r| r.op == PageOp::Compact));
        records.extend(ops);
        heap.pool.set_redo_lsn(*wal.0.lock().unwrap());
        let ops = heap.delete(moved, &mut log).unwrap();
        assert!(matches!(ops.first().map(|r| &r.op), Some(PageOp::FullImage(_))));
        records.extend(ops);
        for n in 0..2 {
            let mut p = [0; PAGE_SIZE];
            for record in &records {
                if record.page_no == n {
                    assert!(apply(&mut p, &record.op, record.lsn).is_ok());
                }
            }
            let guard = heap.pool.pin_read(7, n).unwrap();
            assert!(guard.page().unwrap() == &p);
        }
    }

    /// Keeps the records of a run.
    struct Noted { wal: Arc<TestWal>, all: Vec<(u32, u16, Vec<u16>, PageOp, u64)> }

    impl RunLog for Noted {
        fn filled(&mut self, n: u32, slots: u16, used: &[u16], op: &PageOp) -> Result<u64, SqlError> {
            let lsn = self.wal.append()?;
            self.all.push((n, slots, used.to_vec(), op.clone(), lsn));
            Ok(lsn)
        }

        fn added(&mut self, first: u32, parts: &[Part<'_>]) -> Result<Vec<(Box<Page>, u64)>, SqlError> {
            let mut pages = Vec::new();
            for (n, part) in (first..).zip(parts) {
                let image = heap_page::filled(part)?;
                let lsn = self.filled(n, 0, &[], &PageOp::FullImage(image.clone()))?;
                pages.push((image, lsn));
            }
            Ok(pages)
        }
    }

    #[test]
    fn runs_fill_pages() {
        let wal = Arc::new(TestWal(Mutex::new(0)));
        let heap = open(&crate::scratch("runs"), true, wal.clone());
        let (one, _) = heap.insert(b"one", &mut |_, _, _| wal.append()).unwrap();
        let rows: Vec<Vec<u8>> = (0..1000u32).map(|i| {
            let mut row = i.to_le_bytes().to_vec();
            row.resize(4 + i as usize % 90, 1);
            row
        }).collect();
        let shown: Vec<&[u8]> = rows.iter().map(|r| r.as_slice()).collect();
        let mut noted = Noted { wal: wal.clone(), all: Vec::new() };
        let tids = heap.insert_run(&shown, &mut noted).unwrap();
        let log = noted.all;
        assert!(log.iter().all(|(_, _, used, _, _)| used.is_empty()));
        assert!(tids.len() == 1000 && tids.first() == Some(&(0, 1)));
        assert!(tids.windows(2).all(|w| matches!(w, [a, b] if a < b)));
        for (tid, row) in tids.iter().zip(&rows) { assert!(heap.get(*tid) == Ok(Some(row.clone()))); }
        // One record for each page, which gives the same page.
        let pages = heap.pool.files().num_pages(7).unwrap();
        assert!(log.len() == pages as usize);
        heap.pool.flush_all().unwrap();
        for (n, slots, _, op, lsn) in &log {
            let mut p = [0; PAGE_SIZE];
            assert!(apply(&mut p, op, *lsn).is_ok());
            page::set_checksum(&mut p);
            assert!(*heap.pool.files().read_page(7, *n).unwrap() == p);
            assert!(apply(&mut p, &PageOp::Vacate { slots: *slots, used: Vec::new() }, lsn + 1).is_ok());
            assert!(heap_page::slots(&p) == Ok(if *n == 0 { 1 } else { 0 }));
        }
        assert!(heap.get(one) == Ok(Some(b"one".to_vec())));
        // Room that deletes left is used again.
        for tid in tids.iter().filter(|t| t.0 == 1) { heap.delete(*tid, &mut |_, _, _| wal.append()).unwrap(); }
        let rows: Vec<&[u8]> = vec![&[5; 5000], &[6; 5000]];
        let mut noted = Noted { wal: wal.clone(), all: Vec::new() };
        let again = heap.insert_run(&rows, &mut noted).unwrap();
        assert!(again.contains(&(1, 0)));
        assert!(noted.all.iter().any(|(n, _, used, _, _)| *n == 1 && *used == vec![0]));
        let long = [0; 9000];
        assert!(heap.insert_run(&[&long[..]], &mut noted).is_err());
    }

    #[test]
    fn new_pages_need_no_survey() {
        let wal = Arc::new(TestWal(Mutex::new(0)));
        let path = crate::scratch("new_pages");
        let heap = open(&path, true, wal.clone());
        let rows: Vec<&[u8]> = vec![&[5; 3000]; 40];
        let mut noted = Noted { wal: wal.clone(), all: Vec::new() };
        heap.insert_run(&rows, &mut noted).unwrap();
        assert!(!heap.survey().unwrap());
        heap.pool.flush_all().unwrap();
        drop(heap);
        // After pages that nobody has looked at, they have to wait for that.
        let again = open(&path, false, wal.clone());
        let known = again.pool.files().num_pages(7).unwrap();
        again.append_run(&[&rows[..2]], &mut noted).unwrap();
        for _ in 0..known { assert!(again.survey().unwrap()); }
        while again.survey().unwrap() {}
        assert!(again.hints.lock().unwrap().surveyed == again.pool.files().num_pages(7).unwrap());
    }

    #[test]
    fn shared_heap() {
        let wal = Arc::new(TestWal(Mutex::new(0)));
        let heap = Arc::new(open(&crate::scratch("threads"), true, wal.clone()));
        let mut threads = Vec::new();
        for worker in 0..4u32 {
            let h = heap.clone();
            let log = wal.clone();
            let thread = thread::Builder::new().stack_size(8 * 1024 * 1024).spawn(move || {
                for i in 0..2000 {
                    let bytes = (worker * 2000 + i).to_le_bytes();
                    h.insert(&bytes, &mut |_, _, _| log.append()).unwrap();
                }
            }).unwrap();
            threads.push(thread);
        }
        for thread in threads {
            assert!(thread.join().is_ok());
        }
        let mut ids = Vec::new();
        let mut previous = None;
        heap.scan(|tid, row| {
            assert!(previous < Some(tid));
            previous = Some(tid);
            let mut id = [0; 4];
            assert!(row.len() == 4);
            id.copy_from_slice(row);
            ids.push(u32::from_le_bytes(id));
            Ok(())
        }).unwrap();
        ids.sort();
        assert!(ids.len() == 8000);
        for (i, &id) in ids.iter().enumerate() {
            assert!(id as usize == i);
        }
    }

    #[test]
    fn restart() {
        let path = crate::scratch("restart");
        let wal = Arc::new(TestWal(Mutex::new(0)));
        let heap = open(&path, true, wal.clone());
        let mut expected = Vec::new();
        for i in 0..15u8 {
            let row = vec![i; 5000];
            let (tid, _) = heap.insert(&row, &mut |_, _, _| wal.append()).unwrap();
            expected.push((tid, row));
        }
        heap.pool.flush_all().unwrap();
        heap.pool.files().sync(7).unwrap();
        drop(heap);
        let reopened = open(&path, false, wal);
        let mut rows = Vec::new();
        reopened.scan(|tid, bytes| {
            rows.push((tid, bytes.to_vec()));
            Ok(())
        }).unwrap();
        assert!(expected == rows);
    }

    #[test]
    fn room_is_found_again() {
        let path = crate::scratch("room");
        let wal = Arc::new(TestWal(Mutex::new(0)));
        let heap = open(&path, true, wal.clone());
        let mut tids = Vec::new();
        for i in 0..120u8 {
            let (tid, _) = heap.insert(&[i; 4000], &mut |_, _, _| wal.append()).unwrap();
            tids.push(tid);
        }
        let pages = heap.pool.files().num_pages(7).unwrap();
        for &tid in tids.iter().take(90) {
            heap.delete(tid, &mut |_, _, _| wal.append()).unwrap();
        }
        heap.pool.flush_all().unwrap();
        heap.pool.files().sync(7).unwrap();
        drop(heap);
        // Nothing is remembered, and a file of this size is looked at at once.
        let reopened = open(&path, false, wal.clone());
        for i in 0..90u8 {
            reopened.insert(&[i; 4000], &mut |_, _, _| wal.append()).unwrap();
        }
        assert!(pages <= SWEEP && reopened.pool.files().num_pages(7).unwrap() == pages);
        assert!(reopened.pool.wanted_survey().is_none());
        for &tid in tids.iter().skip(90) {
            reopened.delete(tid, &mut |_, _, _| wal.append()).unwrap();
        }
        drop(reopened);
        let surveyed = open(&path, false, wal.clone());
        for _ in 0..pages { assert!(surveyed.survey().unwrap()); }
        assert!(!surveyed.survey().unwrap());
        // Something else empties a page that is known to be full.
        let (tid, _) = surveyed.insert(&[1; 4000], &mut |_, _, _| wal.append()).unwrap();
        surveyed.insert(&[1; 4000], &mut |_, _, _| wal.append()).unwrap();
        heap_page::init(surveyed.pool.pin_write(7, tid.0).unwrap().page_mut().unwrap());
        surveyed.relearn(tid.0);
        assert!(surveyed.hints.lock().unwrap().free.first(8000, 0) == Some(tid.0));
    }

    /// A large file isn't read by whoever inserts. It grows until the
    /// background has looked at it, and then the room from before the restart
    /// is used again.
    #[test]
    fn room_of_a_large_file() {
        let path = crate::scratch("large_room");
        let wal = Arc::new(TestWal(Mutex::new(0)));
        let heap = open(&path, true, wal.clone());
        let add = |heap: &Heap, i: u32| heap.insert(&[i as u8; 4000], &mut |_, _, _| wal.append()).unwrap().0;
        let tids: Vec<Tid> = (0..400).map(|i| add(&heap, i)).collect();
        for &tid in tids.iter().take(300) { heap.delete(tid, &mut |_, _, _| wal.append()).unwrap(); }
        let size = |heap: &Heap| heap.pool.files().num_pages(7).unwrap();
        assert!(size(&heap) == 200);
        heap.pool.flush_all().unwrap();
        drop(heap);
        // A damaged page has no room, and is nobody's error here.
        let mut file = std::fs::OpenOptions::new().write(true).open(format!("{}/base/7", path)).unwrap();
        std::io::Seek::seek(&mut file, std::io::SeekFrom::Start(9 * page::PAGE_SIZE as u64 + 5000)).unwrap();
        std::io::Write::write_all(&mut file, &[0xa5; 100]).unwrap();
        drop(file);
        let heap = open(&path, false, wal.clone());
        for i in 0..10 { add(&heap, i); }
        assert!(size(&heap) == 205);
        assert!(heap.pool.present(7, 0, 199).is_empty());
        // Asked for once, however many rows come.
        assert!(heap.pool.wanted_survey() == Some(7) && heap.pool.wanted_survey().is_none());
        // What an edit noted meanwhile is newer than the file: page 20 is full.
        for slot in 0..2 {
            let mut c = heap.change(20).unwrap();
            if slot == 0 { heap_page::init(c.copy().unwrap()); }
            c.plan(PageOp::Insert { slot, tuple: vec![1; 4000] }).unwrap();
            c.lsn = wal.append().unwrap();
            c.publish(&mut heap.hints.lock().unwrap()).unwrap();
        }
        let mut runs = 0;
        while heap.survey_run().unwrap() { runs += 1; }
        assert!(runs == 4 && heap.pool.present(7, 0, 199) == vec![20]);
        {
            let hints = heap.hints.lock().unwrap();
            assert!(hints.surveyed == 205 && !hints.asked);
            assert!(hints.free.first(4000, 9) == Some(10) && hints.free.first(4000, 20) == Some(21));
        }
        // 150 pages were empty: without the damaged and the full one, 148.
        for i in 0..296 { assert!(add(&heap, i).0 < 150); }
        assert!(size(&heap) == 205);
        // From then on nothing is asked for while the file grows.
        for i in 0..20 { add(&heap, i); }
        assert!(size(&heap) == 215 && heap.pool.wanted_survey().is_none());
        assert!(!heap.survey_run().unwrap());
        // A page that was added in vain is found.
        let failed = heap.insert(&[1; 4000], &mut |_, _, _| Err(internal()));
        assert!(failed.is_err() && size(&heap) == 216);
        assert!(heap.survey_run().unwrap() && !heap.survey_run().unwrap());
        assert!(heap.hints.lock().unwrap().free.first(8000, 0) == Some(215));
        // Without the file the survey ends.
        heap.pool.discard_relation(7).unwrap();
        heap.pool.files().drop_relation(7).unwrap();
        assert!(heap.survey_run().is_err());
    }

    /// Has a record of each page at hand, and fails after `left` records.
    struct AtHand { wal: Arc<TestWal>, left: usize, images: Vec<(u32, u64)>, ops: Vec<(u32, PageOp, u64)> }

    impl EditLog for AtHand {
        fn image(&mut self, n: u32, lsn: u64) -> Result<Option<u64>, SqlError> {
            self.images.push((n, lsn));
            if self.left == 0 { return Err(internal()); }
            self.left -= 1;
            self.wal.append().map(Some)
        }

        fn change(&mut self, tid: Tid, _: &Page, op: &PageOp) -> Result<u64, SqlError> {
            if self.left == 0 { return Err(internal()); }
            self.left -= 1;
            let lsn = self.wal.append()?;
            self.ops.push((tid.0, op.clone(), lsn));
            Ok(lsn)
        }
    }

    /// With a record of the page as it was, only the change is logged, and
    /// that once. Whatever fails, the page stays as it was.
    #[test]
    fn records_at_hand() {
        let wal = Arc::new(TestWal(Mutex::new(0)));
        let heap = open(&crate::scratch("at_hand"), true, wal.clone());
        let (a, _) = heap.insert(&[1; 100], &mut |_, _, _| wal.append()).unwrap();
        let (b, _) = heap.insert(&[2; 100], &mut |_, _, _| wal.append()).unwrap();
        let page = || *heap.pool.pin_read(7, 0).unwrap().page().unwrap();
        let edits: [(Option<Tid>, Option<&[u8]>); 5] = [(Some(a), Some(&[3; 100])), (Some(a), Some(&[4; 50])),
            (Some(b), Some(&[5; 300])), (None, Some(&[6; 80])), (Some(b), None)];
        for (target, value) in edits {
            let redo = *wal.0.lock().unwrap();
            heap.pool.set_redo_lsn(redo);
            let before = page();
            for left in 0..2 {
                let mut log = AtHand { wal: wal.clone(), left, images: Vec::new(), ops: Vec::new() };
                assert!(heap.edit(target, value, &mut log).is_err());
                assert!(page() == before && log.images == vec![(0, page::lsn(&before))]);
            }
            let mut log = AtHand { wal: wal.clone(), left: 9, images: Vec::new(), ops: Vec::new() };
            heap.edit(target, value, &mut log).unwrap();
            assert!(log.images.len() == 1 && !log.ops.is_empty());
            // Replay has the page from the record, and does the change.
            let mut p = before;
            for (n, op, lsn) in &log.ops {
                assert!(*n == 0 && !matches!(op, PageOp::FullImage(_)));
                assert!(apply(&mut p, op, *lsn).is_ok());
            }
            assert!(page() == p);
            // From now on nobody asks for one.
            let mut log = AtHand { wal: wal.clone(), left: 9, images: Vec::new(), ops: Vec::new() };
            heap.edit(Some(a), Some(&[7; 50]), &mut log).unwrap();
            assert!(log.images.is_empty() && log.ops.len() == 1);
        }
    }

    /// Changes in place, moves and new rows in any order: the rows are those
    /// of a map, and replay makes the same pages.
    #[test]
    fn edits_like_replay() {
        let wal = Arc::new(TestWal(Mutex::new(0)));
        let heap = open(&crate::scratch("edits"), true, wal.clone());
        let mut log = |_: u32, _: u32, _: &PageOp| wal.append();
        let mut model = std::collections::BTreeMap::new();
        let mut copies: std::collections::BTreeMap<u32, Box<Page>> = std::collections::BTreeMap::new();
        let mut seed = 5u32;
        let mut draw = |n: usize| { seed = seed.wrapping_mul(1664525).wrapping_add(1013904223); (seed >> 8) as usize % n };
        for round in 0..3000usize {
            let value = vec![(round % 251) as u8; 1 + draw(if round % 50 == 0 { 3000 } else { 200 })];
            let chosen = if model.is_empty() { None } else { model.keys().nth(draw(model.len())).copied() };
            let ops = match (draw(5), chosen) {
                (0, Some(tid)) => { model.remove(&tid); heap.delete(tid, &mut log).unwrap() }
                (1 | 2, Some(tid)) => {
                    let old: Vec<u8> = model.remove(&tid).unwrap();
                    // Half of them have the same length.
                    let value = if draw(2) == 0 { vec![(round % 249) as u8; old.len()] } else { value };
                    let (to, ops) = heap.update(tid, &value, &mut log).unwrap();
                    model.insert(to, value);
                    ops
                }
                _ => { let (tid, ops) = heap.insert(&value, &mut log).unwrap(); assert!(model.insert(tid, value).is_none()); ops }
            };
            // Replay makes the same pages, byte by byte. (One that comes back
            // from the file later has its checksum too.)
            for r in &ops {
                let p: &mut Box<Page> = copies.entry(r.page_no).or_insert_with(|| Box::new([0; PAGE_SIZE]));
                assert!(apply(p, &r.op, r.lsn).is_ok());
            }
            for r in &ops {
                let guard = heap.pool.pin_read(7, r.page_no).unwrap();
                assert!(copies.get(&r.page_no).map(|p| &**p) == Some(guard.page().unwrap()));
            }
        }
        for (tid, value) in &model { assert!(heap.get(*tid) == Ok(Some(value.clone()))); }
        assert!(copies.len() > 4 && copies.len() == heap.pool.files().num_pages(7).unwrap() as usize);
    }
}
