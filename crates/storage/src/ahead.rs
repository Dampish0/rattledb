//! Reads a relation from one end to the other while the data doesn't fit into
//! memory. Several threads get what comes next, and the caller sees the pages
//! in order. They stay out of the pool, so that a scan pushes nobody out of it,
//! and are kept only where there is room anyway.
//!
//! **The disk sees one reader that goes from front to back.** The threads
//! announce their parts in turn and read them in turn, and only unpack, check
//! and pack side by side. A cloud disk gave six threads that each read their own
//! part 221 MB/s, and 268 this way.
//!
//! **The caller sees what it would have seen in the pool.** A page that is
//! there when its turn comes is taken from there, and one that was written since
//! its bytes were read goes through the pool as well.

use std::collections::BTreeMap;
use std::sync::{Arc, Condvar, Mutex};
use std::thread;
use types::SqlError;
use crate::changes::Noted;
use crate::{internal, loader, BufferPool, DataFiles, Page, PAGE_SIZE};

/// A thread reads so many pages at once, 1 MB. What all of them have announced
/// is what the disk works on, so there are more than have to unpack.
const RUN: u32 = 128;
const READERS: u32 = 8;
/// So many runs are ready or on their way at most, 16 MB.
const AHEAD: u32 = 2 * READERS;
/// So many pages that are kept are rather read again than left out between two
/// that aren't.
const GAP: usize = 32;
/// It isn't worth threads for less, 8 MB.
const LEAST: u32 = 1024;
/// So many scans have threads at a time.
const SCANS: usize = 2;

struct Run {
    pages: Vec<u8>,
    /// Those that are fit for use.
    sound: Vec<bool>,
    noted: Noted,
}

struct Line {
    /// The next run that nobody reads yet, and the one the caller is at.
    next: u32,
    seen: u32,
    end: u32,
    ready: BTreeMap<u32, Option<Run>>,
    /// Whose turn it is to announce, and to read.
    turns: [u32; 2],
}

const ANNOUNCE: usize = 0;
const READ: usize = 1;

struct Shared { line: Mutex<Line>, moved: Condvar }

/// The pages from `first` on, from what is kept or else from the file. None
/// if the caller has stopped or the file can't be read.
fn fetch(shared: &Shared, own: u32, files: &DataFiles, rel: u32, first: u32, count: u32) -> Option<Run> {
    let noted = files.note(rel, first, count);
    let kept = files.kept();
    let mut pages = vec![0; (count as usize).saturating_mul(PAGE_SIZE)];
    let mut sound = Vec::new();
    for (n, own) in (first..).zip(pages.chunks_exact_mut(PAGE_SIZE)) {
        sound.push(<&mut Page>::try_from(own).map_or(false, |own| kept.get((rel, n), own, false)));
    }
    let gaps = missing(&sound);
    if !shared.turn(ANNOUNCE, own) { return None; }
    for &(from, some) in &gaps { files.announce(rel, first.saturating_add(from as u32), some as u32); }
    shared.pass(ANNOUNCE, own);
    if !shared.turn(READ, own) { return None; }
    let mut read = Vec::with_capacity(gaps.len());
    for &(from, some) in &gaps { read.push(files.read_run(rel, first.saturating_add(from as u32), some as u32, kept.roomy())); }
    // Also after an error, or the others would wait for ever.
    shared.pass(READ, own);
    for (&(from, _), bytes) in gaps.iter().zip(read) {
        let first = first.saturating_add(from as u32);
        let bytes = bytes.ok()?;
        let own = pages.chunks_exact_mut(PAGE_SIZE).zip(&mut sound).skip(from);
        for ((n, (own, sound)), new) in (first..).zip(own).zip(bytes.chunks_exact(PAGE_SIZE)) {
            if *sound { continue; }
            let Ok(new) = <&Page>::try_from(new) else { continue; };
            if files.check(rel, n, new).is_err() { continue; }
            own.copy_from_slice(new);
            *sound = true;
        }
        loader::keep(files, rel, first, &bytes, &noted);
    }
    Some(Run { pages, sound, noted })
}

/// Where to read, and how much each time, to get all pages that aren't here.
fn missing(here: &[bool]) -> Vec<(usize, usize)> {
    let mut reads: Vec<(usize, usize)> = Vec::new();
    for (i, here) in here.iter().enumerate() {
        if *here { continue; }
        match reads.last_mut() {
            Some((from, some)) if i.saturating_sub(from.saturating_add(*some)) < GAP => *some = i.saturating_sub(*from).saturating_add(1),
            _ => reads.push((i, 1)),
        }
    }
    reads
}

fn count(pages: u32, run: u32) -> u32 { pages.saturating_sub(run.saturating_mul(RUN)).min(RUN) }

impl Shared {
    /// What one of the threads does until nothing is left or the caller stops.
    fn work(&self, files: &DataFiles, rel: u32, pages: u32) {
        let Ok(mut line) = self.line.lock() else { return; };
        loop {
            if line.next >= line.end { return; }
            if line.next >= line.seen.saturating_add(AHEAD) {
                line = match self.moved.wait(line) { Ok(line) => line, Err(_) => return };
                continue;
            }
            let own = line.next;
            line.next = own.saturating_add(1);
            drop(line);
            let run = fetch(self, own, files, rel, own.saturating_mul(RUN), count(pages, own));
            line = match self.line.lock() { Ok(line) => line, Err(_) => return };
            line.ready.insert(own, run);
            self.moved.notify_all();
        }
    }

    /// Wait until all runs before this one have taken the step. False if the
    /// caller has stopped.
    fn turn(&self, step: usize, own: u32) -> bool {
        let Ok(mut line) = self.line.lock() else { return false; };
        loop {
            if line.end == 0 { return false; }
            if line.turns.get(step) == Some(&own) { return true; }
            line = match self.moved.wait(line) { Ok(line) => line, Err(_) => return false };
        }
    }

    fn pass(&self, step: usize, own: u32) {
        if let Ok(mut line) = self.line.lock() {
            if let Some(turn) = line.turns.get_mut(step) { *turn = own.saturating_add(1); }
        }
        self.moved.notify_all();
    }

    /// The caller is at this run now.
    fn take(&self, own: u32) -> Result<Option<Run>, SqlError> {
        let mut line = self.line.lock().map_err(|_| internal())?;
        line.seen = own;
        self.moved.notify_all();
        loop {
            if let Some(run) = line.ready.remove(&own) { return Ok(run); }
            line = self.moved.wait(line).map_err(|_| internal())?;
        }
    }

    fn stop(&self) {
        if let Ok(mut line) = self.line.lock() { line.end = 0; }
        self.moved.notify_all();
    }
}

impl BufferPool {
    /// Visit the first `pages` pages of a relation in order, if that is worth
    /// threads. Returns whether it was.
    pub(crate) fn each_ahead(&self, rel: u32, pages: u32, visit: &mut dyn FnMut(u32, &Page) -> Result<(), SqlError>) -> Result<bool, SqlError> {
        if pages < LEAST || !self.files().kept().on() { return Ok(false); }
        if self.scan_begins() >= SCANS {
            self.scan_ends();
            return Ok(false);
        }
        let shared = Arc::new(Shared { line: Mutex::new(Line { next: 0, seen: 0, end: pages.div_ceil(RUN), ready: BTreeMap::new(), turns: [0; 2] }), moved: Condvar::new() });
        let mut readers = Vec::new();
        for _ in 0..READERS {
            let (own, files) = (shared.clone(), self.files().clone());
            if let Ok(reader) = thread::Builder::new().spawn(move || own.work(&files, rel, pages)) { readers.push(reader); }
        }
        let some = !readers.is_empty();
        let done = if some { self.visit_runs(&shared, rel, pages, visit) } else { Ok(()) };
        shared.stop();
        for reader in readers { let _ = reader.join(); }
        self.scan_ends();
        done.map(|()| some)
    }

    fn visit_runs(&self, shared: &Shared, rel: u32, pages: u32, visit: &mut dyn FnMut(u32, &Page) -> Result<(), SqlError>) -> Result<(), SqlError> {
        for own in 0..pages.div_ceil(RUN) {
            let run = shared.take(own)?;
            let first = own.saturating_mul(RUN);
            let end = first.saturating_add(count(pages, own));
            let mut edits = None;
            let mut present = Vec::new();
            for n in first..end {
                // In this order. A page that was changed is in the pool until
                // it is written, and that is noted before it leaves.
                let now = self.edits();
                if edits != Some(now) {
                    edits = Some(now);
                    present = self.present(rel, n, end);
                }
                let i = n.saturating_sub(first) as usize;
                let fit = run.as_ref().filter(|run| run.sound.get(i) == Some(&true) && present.binary_search(&n).is_err()
                    && self.files().unchanged(&run.noted, rel, n));
                let own = fit.and_then(|run| run.pages.chunks_exact(PAGE_SIZE).nth(i)).and_then(|p| <&Page>::try_from(p).ok());
                match own {
                    Some(p) => visit(n, p)?,
                    // This also says what is wrong with a page.
                    None => { let p = *self.pin_read(rel, n)?.page()?; visit(n, &p)?; }
                }
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{heap_page, page, WalFlush};

    struct Durable;
    impl WalFlush for Durable { fn flush_to(&self, _: u64) -> Result<(), SqlError> { Ok(()) } }

    #[test]
    fn reads_what_is_missing() {
        assert!(missing(&[]).is_empty() && missing(&[true; 9]).is_empty());
        assert!(missing(&[false; 9]) == [(0, 9)]);
        let mut here = vec![true; 256];
        for n in [3, 4, 30, 100, 255] { here[n] = false; }
        assert!(missing(&here) == [(3, 28), (100, 1), (255, 1)]);
    }

    /// The caller sees each page once, in order, and as it is at that moment,
    /// though it changes pages ahead of itself and others leave the pool.
    #[test]
    fn sees_what_the_pool_would_have() {
        let files = Arc::new(DataFiles::open(&crate::scratch("ahead")).unwrap());
        files.create(1).unwrap();
        const PAGES: u32 = 3000;
        files.extend_by(1, PAGES).unwrap();
        let mut image = [0; PAGE_SIZE];
        heap_page::init(&mut image);
        for n in 0..PAGES {
            page::set_lsn(&mut image, u64::from(n) + 1);
            files.write_page(1, n, &image).unwrap();
        }
        let pool = BufferPool::new(files.clone(), 40, Arc::new(Durable)).unwrap();
        assert!(!pool.each_ahead(1, PAGES, &mut |_, _| panic!("nothing is kept")).unwrap());
        files.kept().set_limit(1 << 20);
        assert!(!pool.each_ahead(1, 10, &mut |_, _| panic!("too few")).unwrap());
        let mut model: Vec<u64> = (0..PAGES).map(|n| u64::from(n) + 1).collect();
        let mut stamp = 10_000;
        for turn in 0..4u32 {
            // Some are changed in the pool only.
            for n in 100..130 {
                stamp += 1;
                page::set_lsn(pool.pin_write(1, n * 7).unwrap().page_mut().unwrap(), stamp);
                model[n as usize * 7] = stamp;
            }
            let mut next = 0;
            let model = &mut model;
            assert!(pool.each_ahead(1, PAGES, &mut |n, p| {
                assert!(n == next && page::lsn(p) == model[n as usize]);
                next += 1;
                // The scan goes on without what is kept.
                if turn == 2 && n == 900 { files.kept().set_limit(0); }
                if turn == 2 && n == 2100 { files.kept().set_limit(1 << 20); }
                for step in [1, 2 + n % 50, 63, 700 * turn] {
                    let other = n + step;
                    if step == 0 || other >= PAGES || n % 3 != 0 { continue; }
                    stamp += 1;
                    page::set_lsn(pool.pin_write(1, other).unwrap().page_mut().unwrap(), stamp);
                    model[other as usize] = stamp;
                }
                Ok(())
            }).unwrap());
            assert!(next == PAGES);
        }
        pool.flush_all().unwrap();
        for n in 0..PAGES { assert!(page::lsn(&files.read_page(1, n).unwrap()) == model[n as usize]); }
        // It ends early, and a page that can't be read is an error in its turn.
        let mut seen = 0;
        let stopped = pool.each_ahead(1, PAGES, &mut |_, _| { seen += 1; if seen == 500 { Err(internal()) } else { Ok(()) } });
        assert!(stopped == Err(internal()) && seen == 500);
        let mut bad = image;
        page::set_checksum(&mut bad);
        bad[4000] ^= 1;
        pool.discard_relation(1).unwrap();
        crate::Lane::new(files.clone()).write_run(1, 2000, &bad).unwrap();
        let mut seen = 0;
        let failed = pool.each_ahead(1, PAGES, &mut |_, _| { seen += 1; Ok(()) });
        assert!(failed.err().unwrap().code == "XX001" && seen == 2000 && pool.scan_begins() == 0);
    }
}
