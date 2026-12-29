//! Fills memory that is free with pages from the files, while the data doesn't
//! fit into it. Whoever misses a page reads just that one and goes on. A few
//! threads then load what lies around it in long reads, as far as those who
//! wait for the disk allow (`pace`). Nothing that is here already has to leave
//! for what they load, and with no free room they stop.

use std::collections::{BTreeMap, VecDeque};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::thread;
use std::time::{Duration, Instant};
use types::SqlError;
use crate::changes::Noted;
use crate::pace::{Pace, Plan, Seen, Sum};
use crate::{internal, page, DataFiles, Page, PAGE_SIZE};

/// A thread loads so many neighbours at once, 1 MB, and fewer while commits
/// wait for the log: a read that has begun is in the way of their sync.
const RUN: u32 = 128;
const PIECE: u32 = 32;

/// So many places to load are remembered. The next is always the newest.
const WISHES: usize = 4096;

/// Less than this wasn't the disk but the system's cache, or no wait at all.
const DISK: Duration = Duration::from_micros(40);

/// How long a loader waits at most for a moment without a commit that waits.
const PATIENCE: Duration = Duration::from_millis(50);
const PAUSE: Duration = Duration::from_micros(500);

/// A run that came as fast as this was in the system's memory, and that was
/// work. A loader works a quarter of its time at most, and else waits for the
/// disk or rests, for the sake of the processors.
const QUICK: Duration = Duration::from_millis(1);
const REST: u32 = 3;

/// For so long a plan is in force before it is judged, and before that what
/// the last one began comes to its end. Longer where the disk's queue is: then
/// so many times what somebody waits.
const STRETCH: Duration = Duration::from_millis(250);
const SETTLE: Duration = Duration::from_millis(50);
const STRETCHED: u32 = 4;
const SETTLED: u32 = 3;
const LONGEST: Duration = Duration::from_secs(2);
/// How often the free memory is looked at, and how often while nothing is kept.
const LOOK: Duration = Duration::from_millis(500);
const IDLE: Duration = Duration::from_secs(1);

/// How often and how long somebody has waited.
#[derive(Default)]
struct Meter { count: AtomicU64, us: AtomicU64, squares: AtomicU64 }

impl Meter {
    fn note(&self, took: Duration) {
        if took < DISK { return; }
        let us = took.as_micros() as u64;
        self.us.fetch_add(us, Ordering::Relaxed);
        self.squares.fetch_add(us.saturating_mul(us), Ordering::Relaxed);
        self.count.fetch_add(1, Ordering::Relaxed);
    }

    fn read(&self) -> Sum { Sum { count: self.count.load(Ordering::Relaxed), us: self.us.load(Ordering::Relaxed), squares: self.squares.load(Ordering::Relaxed) } }
}

/// Those who wait for the log to be on disk.
#[derive(Default)]
pub struct Waits { going: AtomicUsize, meter: Meter }

/// One of them, until it is dropped.
pub struct Waiting<'a> { waits: &'a Waits, begun: Instant }

impl Waits {
    pub fn begin(&self) -> Waiting<'_> {
        self.going.fetch_add(1, Ordering::Relaxed);
        Waiting { waits: self, begun: Instant::now() }
    }

    fn some(&self) -> bool { self.going.load(Ordering::Relaxed) > 0 }
}

impl Drop for Waiting<'_> {
    fn drop(&mut self) {
        self.waits.going.fetch_sub(1, Ordering::Relaxed);
        self.waits.meter.note(self.begun.elapsed());
    }
}

/// Which runs of pages to load, and which had their turn.
#[derive(Default)]
struct Wishes {
    todo: VecDeque<(u32, u32)>,
    /// A bit for each run of a file that was wished for.
    known: BTreeMap<u32, Vec<u64>>,
}

impl Wishes {
    fn bit(&mut self, rel: u32, run: u32) -> Option<(&mut u64, u64)> {
        let words = self.known.entry(rel).or_default();
        let at = (run / 64) as usize;
        if at >= words.len() { words.resize(at.saturating_add(1), 0); }
        Some((words.get_mut(at)?, 1 << (run % 64)))
    }

    fn add(&mut self, rel: u32, run: u32) {
        match self.bit(rel, run) {
            Some((word, bit)) if *word & bit == 0 => *word |= bit,
            _ => return,
        }
        self.todo.push_back((rel, run));
        if self.todo.len() <= WISHES { return; }
        if let Some((rel, run)) = self.todo.pop_front() {
            if let Some((word, bit)) = self.bit(rel, run) { *word &= !bit; }
        }
    }
}

struct State {
    pace: Pace,
    looked: Option<Instant>,
    /// What had been seen when the plan came into force.
    since: Option<Seen>,
    /// How long somebody waited of late.
    wait: Duration,
}

pub(crate) struct Loader {
    files: Arc<DataFiles>,
    misses: Meter,
    waits: Waits,
    wishes: Mutex<Wishes>,
    /// The plan.
    loaders: AtomicUsize,
    around: AtomicBool,
    running: AtomicUsize,
    state: Mutex<State>,
}

/// So many bytes may be kept, and whether the system's cache should give up
/// what is.
pub struct Room { pub bytes: usize, pub alone: bool }

impl Loader {
    pub fn new(files: Arc<DataFiles>) -> Loader {
        Loader { files, misses: Meter::default(), waits: Waits::default(), wishes: Mutex::default(), loaders: AtomicUsize::new(0),
            around: AtomicBool::new(false), running: AtomicUsize::new(0),
            state: Mutex::new(State { pace: Pace::new(), looked: None, since: None, wait: Duration::ZERO }) }
    }

    pub fn waits(&self) -> &Waits { &self.waits }

    fn wishes(&self) -> MutexGuard<'_, Wishes> { self.wishes.lock().unwrap_or_else(|e| e.into_inner()) }

    /// A page that the pool lacks.
    pub fn read(&self, rel: u32, n: u32) -> Result<Box<Page>, SqlError> {
        let kept = self.files.kept();
        if !kept.on() { return self.files.read_page(rel, n); }
        let mut p = Box::new([0; PAGE_SIZE]);
        if kept.get((rel, n), &mut p, true) { return Ok(p); }
        let begun = Instant::now();
        let around = self.around.load(Ordering::Relaxed) && kept.roomy();
        let p = if around { self.with_neighbours(rel, n)? } else { self.files.read_to_keep(rel, n)? };
        let took = begun.elapsed();
        self.misses.note(took);
        if !around && took >= DISK && kept.roomy() { self.wishes().add(rel, n / RUN); }
        Ok(p)
    }

    fn with_neighbours(&self, rel: u32, n: u32) -> Result<Box<Page>, SqlError> {
        let first = n.saturating_sub(n % PIECE);
        let count = self.files.num_pages(rel)?.saturating_sub(first).min(PIECE);
        if n.saturating_sub(first) >= count { return self.files.read_to_keep(rel, n); }
        let noted = self.files.note(rel, first, count);
        let bytes = self.files.read_run(rel, first, count, true)?;
        let own = bytes.chunks_exact(PAGE_SIZE).nth(n.saturating_sub(first) as usize).ok_or_else(internal)?;
        let p: Box<Page> = Box::new(<Page>::try_from(own).map_err(|_| internal())?);
        self.files.check(rel, n, &p)?;
        keep(&self.files, rel, first, &bytes, &noted);
        Ok(p)
    }

    /// Do what is due, and say when to come back. For a thread of its own.
    /// `room` hears how much is kept and how large the files are.
    pub fn tend(me: &Arc<Loader>, room: &dyn Fn(usize, u64) -> Room) -> Duration {
        let kept = me.files.kept();
        let Ok(mut s) = me.state.lock() else { return IDLE; };
        if s.looked.map_or(true, |t| t.elapsed() >= LOOK) {
            s.looked = Some(Instant::now());
            let (held, _) = kept.size();
            let now = room(held, me.files.total());
            let less = (now.bytes != 0 || kept.on()) && kept.set_limit(now.bytes);
            me.files.set_alone(now.alone && kept.on());
            let mut wishes = me.wishes();
            // What was loaded may be gone, and files may be.
            if less { *wishes = Wishes::default(); }
            wishes.known.retain(|rel, _| me.files.num_pages(*rel).is_ok());
        }
        let quiet = me.wishes().todo.is_empty() && me.running.load(Ordering::Relaxed) == 0 && !me.around.load(Ordering::Relaxed);
        if !kept.on() || !kept.roomy() || quiet {
            me.follow(Plan::default());
            s.since = None;
            s.pace.pause();
            return if kept.on() { LOOK } else { IDLE };
        }
        let now = Seen { misses: me.misses.read(), syncs: me.waits.meter.read() };
        match s.since.take() {
            None => {
                s.since = Some(now);
                s.wait.saturating_mul(STRETCHED).clamp(STRETCH, LONGEST)
            }
            Some(before) => {
                let seen = now.since(before);
                s.wait = Duration::from_micros(seen.misses.mean().max(seen.syncs.mean()));
                let plan = s.pace.step(seen);
                me.follow(plan);
                Loader::hire(me);
                s.wait.saturating_mul(SETTLED).clamp(SETTLE, LONGEST)
            }
        }
    }

    fn follow(&self, plan: Plan) {
        self.loaders.store(plan.loaders, Ordering::Relaxed);
        self.around.store(plan.around, Ordering::Relaxed);
    }

    /// Have as many threads as the plan says, if there is something to do.
    fn hire(me: &Arc<Loader>) {
        let some = me.wishes().todo.len().min(me.loaders.load(Ordering::Relaxed));
        while me.running.load(Ordering::Relaxed) < some {
            me.running.fetch_add(1, Ordering::Relaxed);
            let own = me.clone();
            let began = thread::Builder::new().spawn(move || {
                while own.running.load(Ordering::Relaxed) <= own.loaders.load(Ordering::Relaxed) && own.files.kept().roomy() {
                    let Some((rel, run)) = own.wishes().todo.pop_back() else { break; };
                    // Dropped, or damaged. Whoever needs the page is told.
                    let _ = own.load(rel, run);
                }
                own.running.fetch_sub(1, Ordering::Relaxed);
            });
            if began.is_err() { me.running.fetch_sub(1, Ordering::Relaxed); return; }
        }
    }

    fn load(&self, rel: u32, run: u32) -> Result<(), SqlError> {
        let mut first = run.saturating_mul(RUN);
        let end = self.files.num_pages(rel)?.min(first.saturating_add(RUN));
        while first < end {
            let begun = Instant::now();
            let writing = self.waits.some();
            while self.waits.some() && begun.elapsed() < PATIENCE { thread::sleep(PAUSE); }
            let count = end.saturating_sub(first).min(if writing { PIECE } else { RUN });
            let noted = self.files.note(rel, first, count);
            let begun = Instant::now();
            let bytes = self.files.read_run(rel, first, count, true)?;
            let read = begun.elapsed();
            let waited = if read < QUICK { Duration::ZERO } else { read };
            keep(&self.files, rel, first, &bytes, &noted);
            let worked = begun.elapsed().saturating_sub(waited);
            thread::sleep(worked.saturating_mul(REST).saturating_sub(waited));
            first = first.saturating_add(count);
        }
        Ok(())
    }
}

/// Keep what is fit for it of pages that were read from `first` on, after
/// `noted`. A page that isn't is left to whoever asks for it.
pub(crate) fn keep(files: &DataFiles, rel: u32, first: u32, bytes: &[u8], noted: &Noted) {
    let kept = files.kept();
    let mut n = first;
    for bytes in bytes.chunks_exact(PAGE_SIZE) {
        let at = n;
        n = n.saturating_add(1);
        let Ok(p) = <&Page>::try_from(bytes) else { continue; };
        // Nothing was ever written there.
        if page::lsn(p) == 0 || !kept.roomy() || kept.has((rel, at)) || !files.unchanged(noted, rel, at) { continue; }
        if files.check(rel, at, p).is_ok() { kept.put_spare((rel, at), p, &|| files.unchanged(noted, rel, at)); }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{heap_page, BufferPool, WalFlush};

    struct Durable;
    impl WalFlush for Durable { fn flush_to(&self, _: u64) -> Result<(), SqlError> { Ok(()) } }

    fn image(lsn: u64) -> Page {
        let mut p = [0; PAGE_SIZE];
        heap_page::init(&mut p);
        page::set_lsn(&mut p, lsn);
        p
    }

    fn some(name: &str, pages: u32) -> Arc<DataFiles> {
        let files = Arc::new(DataFiles::open(&crate::scratch(name)).unwrap());
        files.create(1).unwrap();
        files.extend_by(1, pages).unwrap();
        for n in 0..pages { files.write_page(1, n, &image(u64::from(n) + 1)).unwrap(); }
        files
    }

    #[test]
    fn wishes_are_remembered_once() {
        let mut w = Wishes::default();
        for run in 0..WISHES as u32 { w.add(1, run); w.add(1, run); }
        assert!(w.todo.len() == WISHES);
        w.add(2, 70);
        // The oldest had to go and may come again.
        assert!(w.todo.len() == WISHES && w.todo.front() == Some(&(1, 1)) && w.todo.back() == Some(&(2, 70)));
        w.add(1, 0);
        assert!(w.todo.back() == Some(&(1, 0)));
        w.todo.clear();
        w.add(1, 5);
        assert!(w.todo.is_empty());
    }

    /// A page that is changed while others load it is never seen as it was.
    #[test]
    fn what_is_kept_is_what_the_file_has() {
        const PAGES: u32 = 300;
        let files = some("kept", PAGES);
        let pool = Arc::new(BufferPool::new(files.clone(), 8, Arc::new(Durable)).unwrap());
        pool.tend(&|_, total| { assert!(total == u64::from(PAGES) * PAGE_SIZE as u64); Room { bytes: 2 << 20, alone: true } });
        assert!(files.kept().on());
        let stop = Arc::new(AtomicBool::new(false));
        let mut threads = Vec::new();
        for i in 0..3u32 {
            let (files, stop) = (files.clone(), stop.clone());
            threads.push(thread::spawn(move || {
                let loader = Loader::new(files.clone());
                let mut run = i;
                while !stop.load(Ordering::Relaxed) {
                    loader.load(1, run % 3).unwrap();
                    // Give the next one something to do.
                    if run % 7 == 0 { files.kept().set_limit(0); files.kept().set_limit(2 << 20); }
                    run += 1;
                }
            }));
        }
        let mut writers = Vec::new();
        for i in 0..4u32 {
            let pool = pool.clone();
            writers.push(thread::spawn(move || {
                let mut last: BTreeMap<u32, u64> = (0..PAGES).map(|n| (n, u64::from(n) + 1)).collect();
                for round in 0..6000u32 {
                    let n = (round.wrapping_mul(2654435761) >> 8) % (PAGES / 4) * 4 + i;
                    let mut g = pool.pin_write(1, n).unwrap();
                    assert!(Some(&page::lsn(g.page().unwrap())) == last.get(&n));
                    if round % 3 == 0 {
                        page::set_lsn(g.page_mut().unwrap(), u64::from(round) + 1000);
                        last.insert(n, u64::from(round) + 1000);
                    }
                }
            }));
        }
        for t in writers { t.join().unwrap(); }
        stop.store(true, Ordering::Relaxed);
        for t in threads { t.join().unwrap(); }
        pool.flush_all().unwrap();
        // Now each page that is kept is the file's.
        let mut p = [0; PAGE_SIZE];
        for n in 0..PAGES {
            if files.kept().get((1, n), &mut p, true) { assert!(page::lsn(&p) == page::lsn(&files.read_page(1, n).unwrap())); }
        }
        pool.discard_relation(1).unwrap();
        files.drop_relation(1).unwrap();
        assert!(files.kept().size().1 == 0);
    }

    /// Misses are followed by their neighbours, until there is no room.
    #[test]
    fn neighbours_are_loaded() {
        let files = some("neighbours", 1000);
        let pool = BufferPool::new(files.clone(), 8, Arc::new(Durable)).unwrap();
        let mut limit = 64 << 20;
        for round in 0..400 {
            pool.tend(&|_, _| Room { bytes: limit, alone: false });
            // As if the disk had been asked.
            if round < 100 { pool.loader().wishes().add(1, round % 5); }
            thread::sleep(Duration::from_millis(5));
            if files.kept().size().1 >= 5 * RUN as usize { break; }
        }
        assert!(files.kept().size().1 >= 5 * RUN as usize);
        for n in 0..5 * RUN { assert!(page::lsn(pool.pin_read(1, n).unwrap().page().unwrap()) == u64::from(n) + 1); }
        // Nothing was read around the misses that weren't.
        assert!(pool.loader().misses.read().count <= 40);
        limit = 0;
        thread::sleep(LOOK);
        assert!(pool.tend(&|_, _| Room { bytes: limit, alone: false }) == IDLE);
        assert!(files.kept().size() == (0, 0) && pool.loader().wishes().todo.is_empty());
        assert!(page::lsn(pool.pin_read(1, 7).unwrap().page().unwrap()) == 8);
    }

    /// The page that was asked for is checked, its neighbours aren't in the way.
    #[test]
    fn with_a_damaged_neighbour() {
        let files = some("damaged", 40);
        files.kept().set_limit(4 << 20);
        let mut bad = image(3);
        page::set_checksum(&mut bad);
        bad[5000] ^= 1;
        let mut lane = crate::Lane::new(files.clone());
        lane.write_run(1, 35, &bad).unwrap();
        let loader = Loader::new(files.clone());
        assert!(page::lsn(&loader.with_neighbours(1, 33).unwrap()) == 34);
        assert!((32..40).all(|n| files.kept().has((1, n)) == (n != 35)));
        assert!(loader.with_neighbours(1, 35).is_err() && loader.read(1, 35).is_err());
        assert!(loader.with_neighbours(1, 40).is_err());
    }
}
