//! Has other threads prepare the pieces of a long job that one thread then
//! finishes in their order, as COPY FROM does with its data. What the caller
//! sees is the same as if it had done all of it alone, a piece at a time.
use super::*;
use std::collections::VecDeque;
use std::sync::{Condvar, Mutex, MutexGuard};

/// The most bytes that wait to be prepared or finished. A piece that is
/// larger goes by itself.
const AHEAD: usize = 4 << 20;
/// So many small pieces can wait even for one thread.
const LINED: usize = 64;

/// What the threads hand each other.
struct Line<J,M> {
    /// Pieces that nobody has begun, each with its number.
    waiting: VecDeque<(usize,J)>,
    made: BTreeMap<usize,M>,
    closed: bool,
}

struct Desk<J,M> {
    line: Mutex<Line<J,M>>,
    /// There is a piece to prepare, or never will be another.
    more: Condvar,
    /// A piece is prepared.
    done: Condvar,
}

impl<J,M> Desk<J,M> {
    fn line(&self) -> MutexGuard<'_,Line<J,M>> { self.line.lock().unwrap_or_else(|e| e.into_inner()) }

    /// Prepares pieces until the desk is closed.
    fn help(&self, make: &(dyn Fn(J) -> M + Sync)) {
        let mut line = self.line();
        while !line.closed {
            let Some((n,job)) = line.waiting.pop_front() else {
                line = match self.more.wait(line) { Ok(l) => l, Err(e) => e.into_inner() };
                continue;
            };
            drop(line);
            let made = make(job);
            line = self.line();
            line.made.insert(n,made);
            self.done.notify_one();
        }
    }

    fn put(&self, n: usize, job: J) {
        self.line().waiting.push_back((n,job));
        self.more.notify_one();
    }

    /// The `n`th piece, prepared here if nobody has begun it. While another
    /// thread is still at it, this one prepares those after it.
    fn get(&self, n: usize, make: &(dyn Fn(J) -> M + Sync)) -> M {
        let mut line = self.line();
        loop {
            if let Some(made) = line.made.remove(&n) { return made; }
            if let Some((m,job)) = line.waiting.pop_front() {
                drop(line);
                let made = make(job);
                if m == n { return made; }
                line = self.line();
                line.made.insert(m,made);
                continue;
            }
            line = match self.done.wait(line) { Ok(l) => l, Err(e) => e.into_inner() };
        }
    }

    fn close(&self) {
        self.line().closed = true;
        self.more.notify_all();
    }

    /// Reads pieces ahead of those it finishes, at least `most` at a time if
    /// they are small, and more while a long `take` would leave the threads
    /// without any.
    fn drive<E>(&self, most: usize, next: &mut dyn FnMut() -> Result<Option<(J,usize)>,E>, make: &(dyn Fn(J) -> M + Sync),
        take: &mut dyn FnMut(M) -> Result<(),E>) -> Result<(),E> {
        let mut sizes: VecDeque<usize> = VecDeque::new();
        let (mut taken,mut held) = (0usize,0usize);
        let mut failed = None;
        let mut ended = false;
        loop {
            while !ended && sizes.len() < most.max(LINED) && (held < AHEAD || sizes.is_empty()) {
                match next() {
                    Ok(Some((job,size))) => {
                        self.put(taken.saturating_add(sizes.len()),job);
                        sizes.push_back(size);
                        held = held.saturating_add(size);
                    }
                    Ok(None) => ended = true,
                    // The pieces before it come first.
                    Err(e) => { failed = Some(e); ended = true; }
                }
            }
            let Some(size) = sizes.pop_front() else { break; };
            held = held.saturating_sub(size);
            let made = self.get(taken,make);
            taken = taken.saturating_add(1);
            take(made)?;
        }
        match failed { Some(e) => Err(e), None => Ok(()) }
    }
}

/// Has `helpers` threads `make` something of each piece that `next` gives
/// with its size, and `take`s them in order in this thread, up to the first
/// error. Without helpers this thread does both.
pub fn ahead<J: Send,M: Send,E>(helpers: usize, next: &mut dyn FnMut() -> Result<Option<(J,usize)>,E>, make: &(dyn Fn(J) -> M + Sync),
    take: &mut dyn FnMut(M) -> Result<(),E>) -> Result<(),E> {
    if helpers == 0 {
        while let Some((job,_)) = next()? { take(make(job))?; }
        return Ok(());
    }
    let desk = Desk { line: Mutex::new(Line { waiting: VecDeque::new(),made: BTreeMap::new(),closed: false }),more: Condvar::new(),done: Condvar::new() };
    let desk = &desk;
    let mut result = Ok(());
    std::thread::scope(|s| {
        for _ in 0..helpers {
            // Without a thread, the others and this one do its part.
            let _ = std::thread::Builder::new().stack_size(functions_user::SESSION_STACK).spawn_scoped(s,move || desk.help(make));
        }
        result = desk.drive(helpers.saturating_mul(2).saturating_add(2),next,make,take);
        desk.close();
    });
    result
}
