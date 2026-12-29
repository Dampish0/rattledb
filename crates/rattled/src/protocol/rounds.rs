//! Reads by key for many sessions on one thread. To sleep until the next
//! message and to wake up for it costs a session's thread more than the read
//! itself. So where many sessions do nothing but the same read by key, one
//! after the other, they lend their connections to a reader, which goes round
//! them, takes what has come, looks for all the rows together and answers.
//! Meanwhile their own threads sleep, and nothing wakes them for a read.
//!
//! A session gets its connection back as soon as it is sent anything else, and
//! once a second in any case. All that a reader finds out it finds out as the
//! session itself would (`keyed`): each has its own plan, made under its own
//! rights and settings, which can't change while its thread sleeps. Whatever
//! may be special about a read is left for the session, message and all.
//!
//! That saves processor time, but the usual answer comes later. So it is an
//! option (`Sharing`). Even then there have to be many sessions that send a lot,
//! as otherwise their own threads cost no more, and each has to have shown that
//! it is one of them.
use super::*;
use super::keyed::{described, valued, wanted, Manner, BOUND, NOTHING, READY};
use crate::spaces::Space;
use engine::{Hit, Kept, Point};
use std::io::{Read, Write};
use std::sync::atomic::{AtomicU64, AtomicU8, AtomicUsize};
use std::sync::{Condvar, OnceLock};
use std::thread::Thread;
use std::time::Instant;
use wire::Codes;

/// For how long a session lends its connection at most, in microseconds. Then
/// it counts its reads where others see them, and may come back.
const RIDE: i64 = 1_000_000;
/// Who says nothing for this long sleeps better on its own thread. A silent
/// one costs a reader a look into its socket each round, and to give it back
/// costs as much as some reads. On a busy machine a client may well have to
/// wait for a processor for some milliseconds.
const SILENT: i64 = 50_000;
/// Reads follow each other if there is less than this between them.
const BRISK: i64 = 40_000;
/// After a pause of less than this it takes half as many again, since on a busy
/// machine a client may just not have got a processor. After a longer one all.
const PAUSE: i64 = 1_000_000;
/// For how long a reader puts up with few sessions, and how often it sees
/// whether they still send enough.
const FEW: i64 = 200_000;
/// How many reads all clients together have to send in a millisecond, for each
/// four processors, before their sessions lend their connections, and how many
/// so that they go on. With fewer a reader finds so little each time that it
/// looks that a thread for each session answers sooner, for not much more.
const MANY: i64 = 24;
const STILL: i64 = 12;
/// How long a reader sleeps at a time, in microseconds, and how late the system
/// may wake it up, in nanoseconds. Usually that is 50,000.
const NAP: u64 = 20;
const SLACK: &str = "1000";
/// How many reads in a row a session has to have done, at first and at most.
/// It is more each time that lending didn't pay, which is with fewer than
/// `WORTH` reads.
const FIRST: u32 = 8;
const LAST: u32 = 64;
const WORTH: i64 = 16;
/// A client isn't looked at before half the time has passed that it usually
/// takes to send the next read, or this many microseconds.
const SOON: i64 = 1000;
/// To how many sessions a reader listens before it answers. The more reads it
/// looks up at once the cheaper each is, but the first ones wait for the last,
/// and their clients could have sent the next meanwhile.
const HAND: usize = 8;
/// More than a Bind with a number, Describe, Execute and Sync take.
const ROOM: usize = 1024;
/// A reader with too much to do takes no more sessions than this while another
/// has fewer, and none takes more than `FULL`.
const ENOUGH: usize = 32;
const FULL: usize = 1024;

/// What a session lends.
pub(super) struct Seat {
    /// A second handle of the session's socket.
    socket: std::net::TcpStream,
    /// What has arrived and isn't answered: the first `have` bytes.
    input: Vec<u8>,
    have: usize,
    /// What the client hasn't taken yet.
    unsent: Vec<u8>,
    /// The statement: its name, and its plan with the definitions it rests on.
    name: String,
    p: Arc<Prepared>,
    kept: Arc<Kept>,
    of: (u64, u64),
    /// The type of the parameter, which is the whole key.
    oid: u32,
    pid: u32,
    space: Arc<Space>,
    stopped: Arc<AtomicBool>,
    pulse: Arc<AtomicU64>,
    /// When it was lent and when the last answer went out, in `ticks`, and what
    /// date that was.
    since: i64,
    last: i64,
    seen: i64,
    /// How long the client usually takes to send the next read after an answer.
    gap: i64,
    reads: i64,
    found: i64,
    leaves: bool,
    home: Arc<Home>,
}

/// Where a session waits for its seat.
struct Home {
    owner: Thread,
    seat: Mutex<Option<Box<Seat>>>,
}

/// One read that has arrived. Those with equal `kind` see the same image.
struct Asked {
    kind: (usize, (u64, u64), (u32, u32)),
    seat: usize,
    n: i64,
    describe: bool,
    binary: bool,
}

/// When sessions lend their connections: `--shared-reads`.
#[derive(Clone, Copy, PartialEq)]
pub(crate) enum Sharing {
    /// Never. That is the default, as clients that do nothing but wait for their
    /// answers get more of them from a thread for each session.
    Off,
    /// When that saves processor time: with many clients that send a lot.
    Cpu,
    /// With many clients, however little they send. For tests.
    Eager,
}

impl Sharing {
    pub(crate) fn named(name: &str) -> Option<Sharing> {
        match name { "off" => Some(Sharing::Off), "cpu" => Some(Sharing::Cpu), "eager" => Some(Sharing::Eager), _ => None }
    }

    /// Decide it for the whole server, before it lets anybody in.
    pub(crate) fn choose(self) { SHARING.store(self as u8, Ordering::Relaxed); }

    fn is(self) -> bool { SHARING.load(Ordering::Relaxed) == self as u8 }
}

static SHARING: AtomicU8 = AtomicU8::new(Sharing::Off as u8);

/// Microseconds on a clock that nobody sets, unlike the one that tells the
/// date. Those that others see are of that one.
fn ticks() -> i64 {
    static START: OnceLock<Instant> = OnceLock::new();
    i64::try_from(START.get_or_init(Instant::now).elapsed().as_micros()).unwrap_or(i64::MAX)
}

/// How long it is from `then` to `now`. If the clock was set back meanwhile,
/// nobody can say, and that counts as forever: so whoever waits for the time to
/// pass goes on, whichever way the clock has jumped.
fn passed(then: i64, now: i64) -> i64 { now.checked_sub(then).filter(|n| *n >= 0).unwrap_or(i64::MAX) }

/// Whether a client that got its answer `gone` microseconds ago, and usually
/// takes `gap` for the next read, can't have asked yet.
fn early(gone: i64, gap: i64) -> bool { gone < (gap / 2).min(SOON) }

/// Whether one that hasn't asked for `gone` microseconds, on a ride of `ridden`,
/// goes home.
fn over(gone: i64, ridden: i64) -> bool { gone > SILENT || ridden > RIDE }

/// How many seats all readers have.
static RIDERS: AtomicUsize = AtomicUsize::new(0);

#[derive(Default)]
struct Reader {
    /// Seats that it hasn't seen yet, and whether its thread runs.
    door: Mutex<(Vec<Box<Seat>>, bool)>,
    bell: Condvar,
    knocks: AtomicBool,
    riders: AtomicUsize,
    /// It has more to do than it gets done. See `Load`.
    busy: AtomicBool,
}

/// The readers of a server. Their threads start with the first who needs them.
pub(crate) struct Rounds { readers: Arc<Vec<Reader>> }

impl Default for Rounds {
    fn default() -> Rounds { Rounds { readers: Arc::new((0..tls::lookers().saturating_mul(2)).map(|_| Reader::default()).collect()) } }
}

impl Rounds {
    /// Hand over `seat`. It comes back at once if no reader has room.
    fn lend(&self, seat: Box<Seat>) -> Result<(), Box<Seat>> {
        // The more on one reader the cheaper, as long as it has time for them.
        let able = self.readers.iter().position(|r| r.riders() < if r.busy.load(Ordering::Relaxed) { ENOUGH } else { FULL });
        let Some(to) = able.or_else(|| emptiest(&self.readers)) else { return Err(seat); };
        let mut seats = vec![seat];
        give(&self.readers, to, &mut seats);
        match seats.pop() { Some(seat) => Err(seat), None => Ok(()) }
    }
}

/// The reader with the fewest seats.
fn emptiest(readers: &[Reader]) -> Option<usize> { (0..readers.len()).min_by_key(|at| readers.get(*at).map_or(FULL, Reader::riders)) }

/// Hand `seats` to the reader at `to`. They stay if it has no room or no thread.
fn give(readers: &Arc<Vec<Reader>>, to: usize, seats: &mut Vec<Box<Seat>>) {
    let Some(reader) = readers.get(to).filter(|r| r.riders().saturating_add(seats.len()) <= FULL) else { return; };
    let mut door = reader.door.lock().unwrap_or_else(|e| e.into_inner());
    if !door.1 {
        let all = readers.clone();
        if thread::Builder::new().name("reader".to_string()).spawn(move || run(&all, to)).is_err() { return; }
        door.1 = true;
    }
    reader.riders.fetch_add(seats.len(), Ordering::Relaxed);
    RIDERS.fetch_add(seats.len(), Ordering::Relaxed);
    door.0.append(seats);
    reader.knocks.store(true, Ordering::Release);
    drop(door);
    reader.bell.notify_one();
}

/// The thread of the reader at `own`.
fn run(readers: &Arc<Vec<Reader>>, own: usize) { if let Some(reader) = readers.get(own) { reader.run(readers); } }

impl Seat {
    fn point(&self) -> Option<&Point> { self.kept.point() }

    /// Take what has arrived. None if that is nothing, or if the session has
    /// to look at it itself: then the seat leaves.
    fn hear(&mut self, at: usize, now: i64) -> Option<Asked> {
        let gone = passed(self.last, now);
        if early(gone, self.gap) { return None; }
        let got = match self.socket.read(&mut self.input) {
            Ok(n) if n != 0 => n,
            Err(e) if matches!(e.kind(), io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted) => {
                self.leaves = over(gone, passed(self.since, now));
                return None;
            }
            // It finds the same once more: the end, or what is wrong.
            _ => { self.leaves = true; return None; }
        };
        self.have = got;
        self.gap = self.gap.saturating_mul(7).saturating_add(gone.min(SILENT)) / 8;
        let asked = self.read(at);
        self.leaves = asked.is_none();
        asked
    }

    /// The read that has arrived, if it is just one of the usual form.
    fn read(&self, at: usize) -> Option<Asked> {
        let bytes = self.input.get(..self.have)?;
        let asked = wire::single(bytes)?;
        let point = self.point()?;
        if asked.length != bytes.len() || !asked.sync || asked.statement != self.name || self.stopped.load(Ordering::Acquire) { return None; }
        let columns = point.columns().as_ref()?.len();
        if asked.results.count() > 1 && asked.results.count() != columns { return None; }
        Some(Asked {
            kind: (Arc::as_ptr(&self.space).addr(), self.of, point.place()), seat: at, n: wanted(self.oid, &asked, "")?.n,
            describe: asked.describe, binary: asked.results.uniform()?,
        })
    }

    /// Append the answer to `asked`, and say whether there was a row. After
    /// None the session has to answer.
    fn answer(&self, asked: &Asked, image: &store::SnapshotGuard, sight: Option<&store::Sight>, out: &mut Vec<u8>) -> Option<bool> {
        let point = self.point()?;
        let results = Codes::all(asked.binary);
        let lead = if asked.describe { point.head(asked.binary).get_or_init(|| described(point, &results)).as_slice() } else { &[] };
        let how = Manner { point, columns: point.columns().as_ref()?.as_slice(), image, lead: [BOUND, lead], results };
        let found = how.show(asked.n, sight, out);
        if !found {
            if !matches!(point.read(image, &[valued(self.oid, asked.n)?]), Hit::Nothing) { return None; }
            how.begin(out);
            out.extend_from_slice(NOTHING);
        }
        out.extend_from_slice(READY);
        Some(found)
    }

    /// Send `out`. What the client doesn't take at once is for the session,
    /// which can wait for it.
    fn send(&mut self, out: &[u8]) {
        let sent = self.socket.write(out).unwrap_or(0);
        if sent < out.len() {
            self.unsent.extend_from_slice(out.get(sent..).unwrap_or(&[]));
            self.leaves = true;
        }
    }

    fn go_home(self: Box<Self>) {
        let home = self.home.clone();
        *home.seat.lock().unwrap_or_else(|e| e.into_inner()) = Some(self);
        home.owner.unpark();
    }
}

impl Reader {
    fn riders(&self) -> usize { self.riders.load(Ordering::Relaxed) }

    /// `n` seats are no longer here.
    fn part(&self, n: usize) {
        self.riders.fetch_sub(n, Ordering::Relaxed);
        RIDERS.fetch_sub(n, Ordering::Relaxed);
    }

    /// With too much to do, leave some seats to the reader that has the fewest.
    fn share(&self, readers: &Arc<Vec<Reader>>, seats: &mut Vec<Box<Seat>>) {
        let Some(to) = emptiest(readers) else { return; };
        let theirs = readers.get(to).map_or(FULL, Reader::riders);
        let many = seats.len().saturating_sub(theirs) / 2;
        if seats.len() <= ENOUGH || many < 4 { return; }
        let mut some = seats.split_off(seats.len().saturating_sub(many));
        give(readers, to, &mut some);
        if some.is_empty() { self.part(many); } else { seats.append(&mut some); }
    }

    fn run(&self, readers: &Arc<Vec<Reader>>) {
        let mut seats: Vec<Box<Seat>> = Vec::new();
        let mut asked: Vec<Asked> = Vec::new();
        let mut out = Vec::new();
        let (mut few, mut load) = (None, Load::default());
        // How many reads there were since when.
        let mut lately = (0usize, None);
        wake_in_time();
        loop {
            // Who comes to an empty reader is given the time for others to follow.
            if seats.is_empty() { (few, lately) = (None, (0, None)); }
            self.admit(&mut seats);
            // Without a date every session does its reads itself.
            let date = engine::micros().ok();
            let mut now = ticks();
            let (mut from, mut heard) = (0usize, 0usize);
            while from < seats.len() && date.is_some() {
                asked.clear();
                for (at, seat) in seats.iter_mut().enumerate().skip(from).take(HAND) { asked.extend(seat.hear(at, now)); }
                from = from.saturating_add(HAND);
                if asked.is_empty() { continue; }
                heard = heard.saturating_add(asked.len());
                asked.sort_unstable_by_key(|a| a.kind);
                let mut rest = asked.as_slice();
                while let Some(first) = rest.first() {
                    let alike = rest.iter().take_while(|a| a.kind == first.kind).count().max(1);
                    let (these, others) = rest.split_at_checked(alike).unwrap_or((rest, &[]));
                    answer(these, &mut seats, &mut out, now, date.unwrap_or(0));
                    rest = others;
                }
                now = ticks();
            }
            // So few that each would do better on its own?
            few = if RIDERS.load(Ordering::Relaxed) >= tls::lookers().saturating_mul(8) { None } else { few.or(Some(now)) };
            lately.0 = lately.0.saturating_add(heard);
            let span = passed(*lately.1.get_or_insert(now), now);
            let slow = span > FEW && !Sharing::Eager.is() && !sends_enough(lately.0, span, seats.len(), RIDERS.load(Ordering::Relaxed), tls::lookers());
            if span > FEW { lately = (0, Some(now)); }
            let all = date.is_none() || slow || few.is_some_and(|since| passed(since, now) > FEW);
            let mut at = 0;
            while let Some(seat) = seats.get(at) {
                if seat.leaves || all {
                    seats.swap_remove(at).go_home();
                    self.part(1);
                } else { at = at.saturating_add(1); }
            }
            if heard == 0 { thread::sleep(Duration::from_micros(NAP)); }
            if let Some(busy) = load.look(now) {
                self.busy.store(busy, Ordering::Relaxed);
                if busy { self.share(readers, &mut seats); }
            }
        }
    }

    /// Take in who has come, and wait for somebody if there is nobody.
    fn admit(&self, seats: &mut Vec<Box<Seat>>) {
        if !seats.is_empty() && !self.knocks.load(Ordering::Acquire) { return; }
        let mut door = self.door.lock().unwrap_or_else(|e| e.into_inner());
        while seats.is_empty() && door.0.is_empty() { door = self.bell.wait(door).unwrap_or_else(|e| e.into_inner()); }
        self.knocks.store(false, Ordering::Relaxed);
        seats.append(&mut door.0);
    }
}

/// Whether `reads` in `span` microseconds from `seats` of all `riders` are as
/// many as `STILL` asks for from all, with four processors for each of `lookers`.
fn sends_enough(reads: usize, span: i64, seats: usize, riders: usize, lookers: usize) -> bool {
    let wide = |n: usize| i64::try_from(n).unwrap_or(i64::MAX);
    wide(reads).saturating_mul(1000).saturating_mul(wide(riders)) >= span.saturating_mul(STILL).saturating_mul(wide(lookers)).saturating_mul(wide(seats))
}

/// Ask the system to end this thread's naps when they are over. If it doesn't
/// want to, they take longer, that is all.
fn wake_in_time() {
    let Ok(own) = std::fs::read_link("/proc/thread-self") else { return; };
    if let Some(id) = own.file_name() { let _ = std::fs::write(std::path::Path::new("/proc").join(id).join("timerslack_ns"), SLACK); }
}

/// How much of the time a reader has run, and wanted to run but had no
/// processor, both in nanoseconds since its thread began.
#[derive(Default)]
struct Load {
    at: i64,
    ran: u64,
    waited: u64,
}

impl Load {
    /// Whether it had too much to do lately, or too small a share of the
    /// processors. Then some of its sessions should go to another one. None
    /// if it is too early to tell, or if the system doesn't.
    fn look(&mut self, now: i64) -> Option<bool> {
        let span = u64::try_from(passed(self.at, now)).ok()?;
        if span < 200_000 { return None; }
        let told = std::fs::read_to_string("/proc/thread-self/schedstat").unwrap_or_default();
        let mut numbers = told.split_ascii_whitespace().map(|n| n.parse::<u64>());
        let (Some(Ok(ran)), Some(Ok(waited))) = (numbers.next(), numbers.next()) else { self.at = now; return None; };
        let busy = overdone(span, ran.saturating_sub(self.ran), waited.saturating_sub(self.waited));
        // The first look has nothing to compare with.
        let known = self.at != 0;
        *self = Load { at: now, ran, waited };
        if known { Some(busy) } else { None }
    }
}

/// See `Load::look`: what a thread did for `span` microseconds.
fn overdone(span: u64, ran: u64, waited: u64) -> bool {
    let share = |ns: u64| (ns / 10).checked_div(span).unwrap_or(0);
    share(ran) > 85 || share(waited) > 25
}

/// Answer reads of one kind. All of them had arrived before this looks for
/// locks and for the newest image.
fn answer(these: &[Asked], seats: &mut [Box<Seat>], out: &mut Vec<u8>, now: i64, date: i64) {
    let first = these.first().and_then(|a| Some((a, seats.get(a.seat)?)));
    let image = first.and_then(|(a, seat)| seat.space.newest(seat.pid, a.kind.1, a.kind.2.0));
    let sights = match (&image, first.and_then(|(_, seat)| seat.point())) {
        (Some(image), Some(point)) if these.len() > 1 => point.sights(image, &mut these.iter().map(|a| a.n)),
        _ => Vec::new(),
    };
    for (i, asked) in these.iter().enumerate() {
        let Some(seat) = seats.get_mut(asked.seat) else { continue; };
        out.clear();
        let Some(found) = image.as_ref().and_then(|image| seat.answer(asked, image, sights.get(i), out)) else { seat.leaves = true; continue; };
        seat.have = 0;
        seat.reads = seat.reads.saturating_add(1);
        seat.found = seat.found.saturating_add(i64::from(found));
        (seat.last, seat.seen) = (now, date);
        seat.pulse.store(date.max(0) as u64, Ordering::Relaxed);
        seat.send(out);
    }
}

/// Whether a session has shown that it does one read after the other.
pub(super) struct Habit {
    /// How many there were, how many it takes, and when the last one was.
    seen: std::cell::Cell<(u32, u32, i64)>,
    /// The usual time from one to the next, in microseconds.
    gap: std::cell::Cell<i64>,
    seat: std::cell::Cell<Option<Box<Seat>>>,
}

impl Default for Habit {
    fn default() -> Habit { Habit { seen: std::cell::Cell::new((0, FIRST, 0)), gap: std::cell::Cell::new(PAUSE), seat: Default::default() } }
}

impl Habit {
    /// There was a read at `now`, by the same statement as before if `same`.
    pub(super) fn add(&self, same: bool, now: i64) {
        let (n, need, last) = self.seen.get();
        let gap = passed(last, now);
        let n = match gap {
            gap if !same || gap >= PAUSE => 0,
            gap if gap >= BRISK => n / 2,
            _ => n.saturating_add(1),
        };
        self.seen.set((n, need, now));
        // Over many, as a few may follow each other fast by chance.
        self.gap.set(self.gap.get().saturating_mul(31).saturating_add(gap.min(PAUSE)) / 32);
    }

    /// Whether there were enough, and `lively` clients that send as fast as
    /// this one are worth a reader.
    fn is(&self, lively: usize, lookers: usize) -> bool {
        let (n, need, _) = self.seen.get();
        let wide = |n: usize| i64::try_from(n).unwrap_or(i64::MAX);
        n >= need && (Sharing::Eager.is() || self.gap.get().saturating_mul(MANY).saturating_mul(wide(lookers)) <= wide(lively).saturating_mul(1000))
    }

    /// `reads` were done on a reader within `span` microseconds.
    fn paid(&self, reads: i64, span: i64) {
        if let Some(gap) = span.checked_div(reads).filter(|_| reads >= WORTH) { self.gap.set(gap); }
        let need = self.seen.get().1;
        self.seen.set((0, if reads < WORTH { need.saturating_mul(2).min(LAST) } else { FIRST }, 0));
    }

    /// Give up the second handle of the socket.
    pub(super) fn slim(&self) { self.seat.set(None); }
}

impl Session<'_> {
    /// Lend the connection to a reader while the client only sends the read
    /// that it has sent last, if that is worth it.
    pub(super) fn ride(&mut self, stream: &mut Arc<TcpStream>) -> Response {
        if Sharing::Off.is() || !tls::crowded() || !self.tally.habit.is(tls::lively(), tls::lookers()) { return Ok(()); }
        let Some(seat) = self.seat(socket(stream)?) else { self.tally.habit.paid(0, 0); return Ok(()); };
        let home = seat.home.clone();
        socket(stream)?.lend(true)?;
        let mut seat = match self.registry.rounds.lend(seat) {
            Err(seat) => { self.tally.habit.paid(0, 0); seat }
            Ok(()) => loop {
                if let Some(seat) = home.seat.lock().unwrap_or_else(|e| e.into_inner()).take() { break seat; }
                thread::park();
            },
        };
        let stream = socket(stream)?;
        stream.lend(false)?;
        self.land();
        self.tally.rode(seat.reads, seat.found, seat.seen, seat.of, seat.point().map(Point::place));
        seat.p.ran(u64::try_from(seat.reads).unwrap_or(0));
        self.land();
        self.tally.habit.paid(seat.reads, passed(seat.since, seat.last));
        if !seat.unsent.is_empty() { stream.flush_batch(&mut seat.unsent, false)?; }
        stream.put_back(seat.input.get(..seat.have).unwrap_or(&[]));
        self.tally.habit.seat.set(Some(seat));
        Ok(())
    }

    /// The seat for the statement that ran last, if nothing is special about
    /// it, the session or the connection.
    fn seat(&self, stream: &TcpStream) -> Option<Box<Seat>> {
        if self.skip || self.batch.status != b'I' || self.batch.implicit_block || self.batch.listened || self.lookout.is_some()
            || !stream.lendable() || self.batch.settings.patience(false).ok()?.is_some() { return None; }
        let (name, p) = self.statements.iter().find(|(_, p)| Arc::as_ptr(p).addr() == self.tally.said())?;
        let (of, kept) = {
            let slot = p.plan.lock().unwrap_or_else(|e| e.into_inner());
            let (footing, kept) = slot.as_ref()?;
            if !self.batch.settled(footing) { return None; }
            // A thread that serves many mustn't wait for the disk.
            if self.batch.newest(footing, kept.point()?.table())?.is_live() { return None; }
            (footing.definitions(), kept.clone())
        };
        let point = kept.point()?;
        let (Some(0), [oid]) = (point.whole(), p.desc.parameters.as_slice()) else { return None; };
        p.check_columns(point.columns()).ok()?;
        let (oid, now) = (*oid, ticks());
        let (socket, input, home) = match self.tally.habit.seat.take() {
            Some(old) => { let old = *old; (old.socket, old.input, old.home) }
            None => (stream.watcher().ok()?, vec![0; ROOM], Arc::new(Home { owner: thread::current(), seat: Mutex::new(None) })),
        };
        Some(Box::new(Seat {
            socket, input, have: 0, unsent: Vec::new(), name: name.clone(), p: p.clone(), kept, of, oid, pid: self.batch.settings.pid,
            space: self.batch.home(), stopped: self.stopped.clone(), pulse: self.tally.pulse(), since: now, last: now, seen: 0, gap: 0, reads: 0, found: 0, leaves: false, home,
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_reader_is_busy_if_it_runs_or_waits_for_most_of_the_time() {
        assert!(!overdone(200_000, 0, 0) && !overdone(200_000, 100_000_000, 20_000_000));
        assert!(overdone(200_000, 190_000_000, 0) && overdone(200_000, 50_000_000, 100_000_000));
        assert!(!overdone(0, 5, 5));
    }

    #[test]
    fn clients_that_send_little_go_home() {
        // 64 on two readers, 32 reads in a millisecond, then 8.
        assert!(sends_enough(3200, 200_000, 32, 64, 2) && !sends_enough(800, 200_000, 32, 64, 2));
        assert!(!sends_enough(0, 200_000, 64, 64, 2) && sends_enough(0, 200_000, 0, 0, 2));
    }

    #[test]
    fn a_session_has_to_show_that_it_reads_one_after_the_other() {
        let habit = Habit::default();
        habit.gap.set(100);
        let at = |n: i64| PAUSE.saturating_mul(10).saturating_add(n);
        for n in 0..=i64::from(FIRST) { habit.gap.set(100); assert!(!habit.is(64, 2)); habit.add(true, at(n)); }
        assert!(habit.is(64, 2));
        // A pause or another statement, and it begins again.
        habit.add(true, at(100 + BRISK));
        assert!(habit.seen.get().0 < FIRST);
        habit.add(true, at(200 + BRISK + PAUSE));
        assert!(habit.seen.get().0 == 0);
        for n in 0..i64::from(FIRST) { habit.add(true, at(300 + BRISK + PAUSE + n)); }
        assert!(habit.seen.get().0 == FIRST);
        habit.add(false, at(400 + BRISK + PAUSE));
        assert!(habit.seen.get().0 == 0);
        // It takes more each time that it didn't pay, up to a limit.
        for _ in 0..40 { habit.paid(0, 0); }
        for n in 0..=i64::from(LAST) { assert!(!habit.is(usize::MAX, 1)); habit.add(true, at(5_000_000 + n)); }
        assert!(habit.is(usize::MAX, 1));
        habit.paid(WORTH, WORTH);
        for n in 0..=i64::from(FIRST) { habit.add(true, at(8_000_000 + n)); }
        assert!(habit.seen.get().0 == FIRST);
    }

    #[test]
    fn clients_that_send_little_keep_their_threads() {
        let habit = Habit::default();
        let mut now = PAUSE;
        // 64 clients that send every 10 ms, two of them at once now and then.
        for n in 0..2000 { now += if n % 9 < 2 { 100 } else { 10_000 }; habit.add(true, now); assert!(!habit.is(64, 2)); }
        // And that send every 0.5 ms.
        for _ in 0..400 { now += 500; habit.add(true, now); }
        assert!(habit.is(64, 2) && !habit.is(16, 2));
    }

    #[test]
    fn a_clock_that_jumps_holds_nobody_up() {
        const HOUR: i64 = 3_600_000_000;
        assert!(passed(5, 9) == 4 && passed(9, 9) == 0 && passed(9, 5) == i64::MAX && passed(i64::MAX, i64::MIN) == i64::MAX);
        let start = HOUR.saturating_mul(2);
        for to in [start.saturating_sub(HOUR), start.saturating_add(HOUR), i64::MIN, i64::MAX] {
            // A reader looks at once into the socket of whoever waits, and one that is empty goes home.
            let gone = passed(start, to);
            assert!(!early(gone, i64::MAX) && over(gone, 0) && over(0, gone));
            // Those who are few, or send little, go home as well.
            assert!(gone > FEW && !sends_enough(1000, gone, 64, 64, 2));
            // It goes on seeing how much it has to do.
            let mut load = Load { at: start, ran: 0, waited: 0 };
            load.look(to);
            assert!(load.at == to);
            // A session has to show once more that it reads one after the other, and then can.
            let habit = Habit::default();
            for n in 0..400 { habit.add(true, start.saturating_add(n * 50).saturating_sub(20_000)); }
            assert!(habit.is(64, 2));
            habit.add(true, to);
            assert!(habit.seen.get().0 == 0 && !habit.is(64, 2));
            if to.unsigned_abs() > u64::MAX / 4 { continue; }
            for n in 1..400 { habit.add(true, to.saturating_add(n * 50)); }
            assert!(habit.is(64, 2));
        }
        // And the clock of the readers never does.
        let first = ticks();
        assert!(first >= 0 && passed(first, ticks()) < HOUR);
    }
}
