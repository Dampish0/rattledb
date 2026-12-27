//! Has other threads prepare pieces of a job while the caller still waits for
//! the rest of it, as COPY FROM does for its client's data. `ahead` is for a
//! job that is all there. The threads live only as long as they have work:
//! a client that sends nothing keeps none of those that the server allows.
use super::*;
use query::parallel::Crew;
use std::collections::VecDeque;
use std::sync::{Arc, Mutex, MutexGuard};
use std::sync::atomic::{AtomicUsize, Ordering as Memory};
use std::thread::JoinHandle;

type Make<J,M> = Box<dyn Fn(J) -> Option<M> + Send + Sync>;

struct Line<J,M> {
    /// Pieces that nobody has begun, each with its number.
    waiting: VecDeque<(usize,J)>,
    made: BTreeMap<usize,M>,
    /// How many threads there are.
    busy: usize,
}

struct Bench<J,M> {
    line: Mutex<Line<J,M>>,
    make: Make<J,M>,
}

impl<J,M> Bench<J,M> {
    fn line(&self) -> MutexGuard<'_,Line<J,M>> { self.line.lock().unwrap_or_else(|e| e.into_inner()) }

    fn work(&self) {
        let mut line = self.line();
        while let Some((n,job)) = line.waiting.pop_front() {
            drop(line);
            let made = (self.make)(job);
            line = self.line();
            if let Some(made) = made { line.made.insert(n,made); }
        }
        line.busy = line.busy.saturating_sub(1);
    }
}

/// The most bytes of the data of one statement that are kept prepared, and of
/// all that the server runs.
const MOST: usize = 128 << 20;
const ALL: usize = 256 << 20;

/// The bytes that all statements keep prepared.
static HELD: AtomicUsize = AtomicUsize::new(0);

/// A statement's part of them, given back at the end.
#[derive(Default)]
pub struct Held(usize);

impl Held {
    /// Whether there is room for so many more, which are then taken.
    pub fn more(&mut self, size: usize) -> bool {
        let own = self.0.saturating_add(size);
        if own > MOST { return false; }
        if HELD.fetch_add(size,Memory::Relaxed).saturating_add(size) > ALL {
            HELD.fetch_sub(size,Memory::Relaxed);
            return false;
        }
        self.0 = own;
        true
    }
}

impl Drop for Held {
    fn drop(&mut self) { HELD.fetch_sub(self.0,Memory::Relaxed); }
}

/// What is prepared so far.
pub struct Early<J: Send + 'static,M: Send + 'static> {
    bench: Arc<Bench<J,M>>,
    threads: Vec<JoinHandle<()>>,
    /// The most threads of this job, and of all of the server's.
    few: usize,
    limit: usize,
}

impl<J: Send + 'static,M: Send + 'static> Early<J,M> {
    fn new(make: Make<J,M>, few: usize, limit: usize) -> Early<J,M> {
        let line = Mutex::new(Line { waiting: VecDeque::new(),made: BTreeMap::new(),busy: 0 });
        Early { bench: Arc::new(Bench { line,make }),threads: Vec::new(),few,limit }
    }

    /// How many pieces nobody has begun.
    pub fn waiting(&self) -> usize { self.bench.line().waiting.len() }

    /// Has the `n`th piece prepared, if a thread gets to it.
    pub fn put(&mut self, n: usize, job: J) {
        let mut line = self.bench.line();
        line.waiting.push_back((n,job));
        if line.busy >= self.few { return; }
        let crew = Crew::hired(1,self.limit);
        if crew.size() == 0 { return; }
        line.busy = line.busy.saturating_add(1);
        drop(line);
        let bench = self.bench.clone();
        let begun = std::thread::Builder::new().stack_size(functions_user::SESSION_STACK).spawn(move || {
            bench.work();
            drop(crew);
        });
        self.threads.retain(|t| !t.is_finished());
        match begun {
            Ok(thread) => self.threads.push(thread),
            Err(_) => { let mut line = self.bench.line(); line.busy = line.busy.saturating_sub(1); }
        }
    }

    /// What there is once every thread is done with its piece, by number. The
    /// pieces that nobody has begun stay undone.
    pub fn finish(mut self) -> BTreeMap<usize,M> {
        self.bench.line().waiting.clear();
        for thread in std::mem::take(&mut self.threads) { let _ = thread.join(); }
        std::mem::take(&mut self.bench.line().made)
    }
}

impl<J: Send + 'static,M: Send + 'static> Drop for Early<J,M> {
    /// The threads end by themselves, soon.
    fn drop(&mut self) { self.bench.line().waiting.clear(); }
}

impl Engine {
    /// A bench for a long statement of this session.
    pub fn early<J: Send + 'static,M: Send + 'static>(&self, make: Make<J,M>) -> Early<J,M> {
        Early::new(make,self.settings.whole("max_parallel_workers_per_gather"),self.settings.whole("max_parallel_workers"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn what_is_held_has_an_end() {
        let (mut one,mut two,mut three) = (Held::default(),Held::default(),Held::default());
        assert!(one.more(MOST / 2) && one.more(MOST / 2) && !one.more(1));
        assert!(two.more(MOST) && !three.more(1));
        drop(one);
        assert!(three.more(MOST));
    }

    #[test]
    fn whatever_was_begun_is_there() {
        for few in 0..4 {
            let make: Make<usize,usize> = Box::new(|n: usize| if n % 7 == 3 { None } else { Some(n * 2) });
            let mut early = Early::new(make,few,1000);
            for n in 0..500 { early.put(n,n); }
            while few != 0 && early.waiting() > 100 { std::thread::yield_now(); }
            let made = early.finish();
            assert!(made.iter().all(|(n,m)| *m == n * 2 && n % 7 != 3));
            assert!(if few == 0 { made.is_empty() } else { made.len() >= 340 });
        }
    }
}
