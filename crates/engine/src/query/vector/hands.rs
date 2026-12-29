//! The threads that help with a [`Sweep`]. Each takes the next twig of the
//! table until none is left, so that nobody waits for one that has the slower
//! processor. A thread that is done rests a moment, since starting one takes
//! about as long as reading a hundred thousand rows.
//!
//! A sweep reads nothing but packed columns and owns all that it needs, so a
//! thread has no engine, evaluates nothing and can't fail but for memory.
use super::*;
use columns::sweep::{Sweep, Swept};
use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Condvar, MutexGuard};
use std::time::{Duration, Instant};
use store::{Hints, Twigs};

/// How many threads rest at most, and for how long.
const RESTING: usize = 16;
const REST_SECS: u64 = 2;

/// So many twigs that can't be swept are few enough, or one of so many.
const FEW: usize = 2;
const SHARE: usize = 4;

/// A task as the line knows it. No proof can be made of a static that names
/// the type of a snapshot.
trait Shared: Send + Sync {
    fn help(&self);
    /// Tells it from the others in the line.
    fn place(&self) -> usize;
}

#[derive(Default)]
struct Line {
    waiting: VecDeque<Arc<dyn Shared>>,
    resting: usize,
}

static LINE: Mutex<Line> = Mutex::new(Line { waiting: VecDeque::new(),resting: 0 });
static BELL: Condvar = Condvar::new();

fn line() -> MutexGuard<'static,Line> { LINE.lock().unwrap_or_else(|e| e.into_inner()) }

/// What one thread has found.
pub(super) struct Part {
    swept: Swept,
    /// The twigs that somebody has to read in another way.
    left: Vec<usize>,
    rows: usize,
    /// Counts the bytes of `swept` for as long as it is there.
    meter: memory::Meter,
}

impl Part {
    /// What it found, how many rows it read, and what counts the bytes, after
    /// adding what it left to `left`.
    pub(super) fn apart(self, left: &mut Vec<usize>) -> (Swept,usize,memory::Meter) {
        left.extend(self.left);
        (self.swept,self.rows,self.meter)
    }
}

/// Who works on a task.
#[derive(Default)]
struct Seats {
    closed: bool,
    running: usize,
    /// Goes before the task is over. A transaction can change its rows only
    /// once nobody else has a hold on them, and a thread may let go of the
    /// task itself long after that.
    twigs: Option<Arc<Twigs>>,
    meters: Vec<memory::Meter>,
    parts: Vec<Part>,
}

pub(super) struct Task {
    sweep: Sweep,
    wanted: Vec<usize>,
    next: AtomicUsize,
    declined: AtomicUsize,
    /// Nobody needs the rest: it was cancelled, or has to go another way.
    over: AtomicBool,
    seats: Mutex<Seats>,
    done: Condvar,
}

/// A seat that is given back however its thread ends.
struct Seat<'a>(&'a Task);

impl Drop for Seat<'_> {
    fn drop(&mut self) {
        let mut seats = self.0.seats();
        seats.running = seats.running.saturating_sub(1);
        drop(seats);
        self.0.done.notify_one();
    }
}

impl Task {
    fn seats(&self) -> MutexGuard<'_,Seats> { self.seats.lock().unwrap_or_else(|e| e.into_inner()) }

    /// Sweeps one twig after the other. None if it was in vain.
    fn work(&self, twigs: &Twigs, meter: memory::Meter, check: &dyn Fn() -> Result<(),SqlError>) -> Result<Option<Part>,SqlError> {
        let mut part = Part { swept: self.sweep.begin(),left: Vec::new(),rows: 0,meter };
        let (mut hints,mut held) = (Hints::default(),0usize);
        let all = twigs.len();
        loop {
            check()?;
            if self.over.load(Ordering::Relaxed) { return Ok(None); }
            let n = self.next.fetch_add(1,Ordering::Relaxed);
            if n >= all { return Ok(Some(part)); }
            let whole = twigs.whole(n,&self.wanted,&mut hints);
            let Some((whole,needs)) = whole.and_then(|w| self.sweep.needs(&part.swept,&w.columns).map(|n| (w,n))) else {
                part.left.push(n);
                let before = self.declined.fetch_add(1,Ordering::Relaxed);
                if before >= FEW.max(all / SHARE) { self.over.store(true,Ordering::Relaxed); }
                continue;
            };
            if needs > held {
                // Whoever goes the other way needs less, or says what is wrong.
                if part.meter.add(needs.saturating_sub(held)).is_err() { self.over.store(true,Ordering::Relaxed); return Ok(None); }
                held = needs;
            }
            self.sweep.add(&mut part.swept,&whole.columns,whole.rows);
            part.rows = part.rows.saturating_add(whole.rows);
        }
    }
}

impl Shared for Task {
    fn place(&self) -> usize { std::ptr::from_ref(self).addr() }

    /// What a helper does, unless the others are done already.
    fn help(&self) {
        let (twigs,meter) = {
            let mut seats = self.seats();
            if seats.closed { return; }
            let Some(twigs) = seats.twigs.clone() else { return; };
            let Some(meter) = seats.meters.pop() else { return; };
            seats.running = seats.running.saturating_add(1);
            (twigs,meter)
        };
        let seat = Seat(self);
        let found = self.work(&twigs,meter,&|| Ok(()));
        drop(twigs);
        match found {
            Ok(Some(part)) => self.seats().parts.push(part),
            _ => self.over.store(true,Ordering::Relaxed),
        }
        drop(seat);
    }
}

/// Sweeps the twigs with up to `helpers` threads besides this one. None if
/// the table has to be read in another way.
pub(super) fn all(engine: &Execution, sweep: Sweep, twigs: Twigs, wanted: &[usize], helpers: usize) -> Result<Option<(Sweep,Vec<Part>)>,SqlError> {
    let db = engine.engine;
    let mut meters = db.memory.divide(helpers.saturating_add(1));
    let own = meters.pop().unwrap_or_default();
    let count = twigs.len();
    let twigs = Arc::new(twigs);
    let task = Arc::new(Task { sweep,wanted: wanted.to_vec(),next: AtomicUsize::new(0),declined: AtomicUsize::new(0),over: AtomicBool::new(false),
        seats: Mutex::new(Seats { meters,twigs: Some(twigs.clone()),..Seats::default() }),done: Condvar::new() });
    let helpers = helpers.min(count.saturating_sub(1));
    if helpers != 0 { call(&task,helpers); }
    let mine = task.work(&twigs,own,&|| db.check_cancel());
    if !matches!(mine,Ok(Some(_))) { task.over.store(true,Ordering::Relaxed); }
    if helpers != 0 {
        let place = task.place();
        line().waiting.retain(|t| t.place() != place);
    }
    let mut seats = task.seats();
    seats.closed = true;
    while seats.running != 0 { seats = task.done.wait(seats).unwrap_or_else(|e| e.into_inner()); }
    let mut parts = std::mem::take(&mut seats.parts);
    seats.twigs = None;
    drop(seats);
    let Some(mine) = mine? else { return Ok(None); };
    if task.over.load(Ordering::Relaxed) { return Ok(None); }
    parts.push(mine);
    Ok(Some((task.sweep.clone(),parts)))
}

/// Has so many threads help with the task as soon as they can.
fn call(task: &Arc<Task>, count: usize) {
    let fresh = {
        let mut line = line();
        let resting = line.resting.saturating_sub(line.waiting.len()).min(count);
        for _ in 0..resting {
            let shared: Arc<dyn Shared> = task.clone();
            line.waiting.push_back(shared);
        }
        count.saturating_sub(resting)
    };
    // Each that wakes up wakes the next one, so that this one can begin.
    if fresh != count { BELL.notify_one(); }
    for _ in 0..fresh {
        let own = task.clone();
        // Without them it just takes longer.
        let _ = std::thread::Builder::new().spawn(move || {
            own.help();
            drop(own);
            while let Some(next) = rest() { next.help(); }
        });
    }
}

/// Waits for the next task. None if the thread should end.
fn rest() -> Option<Arc<dyn Shared>> {
    let start = Instant::try_now().ok()?;
    let mut held = line();
    if held.resting >= RESTING { return None; }
    held.resting = held.resting.saturating_add(1);
    loop {
        let next = held.waiting.pop_front();
        let left = Duration::from_secs(REST_SECS).saturating_sub(start.elapsed());
        if next.is_some() || left.is_zero() {
            held.resting = held.resting.saturating_sub(1);
            let more = !held.waiting.is_empty();
            drop(held);
            if more { BELL.notify_one(); }
            return next;
        }
        held = match BELL.wait_timeout(held,left) { Ok((held,_)) => held, Err(e) => e.into_inner().0 };
    }
}
