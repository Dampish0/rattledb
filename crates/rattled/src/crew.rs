//! The threads that serve connections. A login runs on a small stack, and only a client that has
//! logged in gets a thread with a large one. A thread that is done waits a moment for the next
//! connection, since starting one costs more than the whole login does.

use super::*;
use login::Policy;
use slots::Arrival;
use std::collections::VecDeque;
use std::sync::{Condvar, MutexGuard};
use std::time::{Duration, Instant};

/// How many threads of a crew wait at most, and for how long. Each still has the memory that its
/// last connection used, so it's few and not long.
const RESTING: usize = 8;
const REST_SECS: u64 = 2;

/// One client, on its way through both crews.
pub struct Connection {
    pub stream: Arc<TcpStream>,
    /// A second handle of the socket, with which others end the session.
    pub control: std::net::TcpStream,
    pub pid: u32,
    pub policy: Arc<Policy>,
    /// Its place among those that are logging in, until it has.
    pub arrival: Option<Arrival>,
    pub login: Option<Login>,
}

/// What all connections share.
pub struct House {
    pub engine: Arc<Shared>,
    pub sessions: Arc<Registry>,
    pub security: Arc<Security>,
    pub slots: Arc<Slots>,
    pub server: Vec<(&'static str, String)>,
    /// The threads for clients that have logged in.
    pub crew: Arc<Crew>,
}

#[derive(Default)]
struct Line {
    waiting: VecDeque<Connection>,
    /// Threads that wait for a connection. Never fewer than connections wait.
    resting: usize,
}

pub struct Crew {
    line: Mutex<Line>,
    bell: Condvar,
    stack: usize,
}

impl Crew {
    pub fn new(stack: usize) -> Arc<Crew> {
        Arc::new(Crew { line: Mutex::new(Line::default()), bell: Condvar::new(), stack })
    }

    fn line(&self) -> MutexGuard<'_, Line> { self.line.lock().unwrap_or_else(|e| e.into_inner()) }

    /// Have a thread serve the connection: one that rests, or a new one.
    pub fn serve(crew: &Arc<Crew>, house: &Arc<House>, connection: Connection) {
        {
            let mut line = crew.line();
            if line.resting > line.waiting.len() {
                line.waiting.push_back(connection);
                drop(line);
                crew.bell.notify_one();
                return;
            }
        }
        let (own, house) = (Arc::clone(crew), Arc::clone(house));
        let started = thread::Builder::new().stack_size(crew.stack).spawn(move || {
            attend(&house, connection);
            while let Some(next) = own.rest() { attend(&house, next); }
        });
        if let Err(error) = started {
            eprintln!("rattled: can't start session: {}", error);
        }
    }

    /// Wait for the next connection. None if the thread should end.
    fn rest(&self) -> Option<Connection> {
        let start = Instant::try_now().ok()?;
        let mut line = self.line();
        if line.resting >= RESTING { return None; }
        line.resting = line.resting.saturating_add(1);
        loop {
            let next = line.waiting.pop_front();
            let left = Duration::from_secs(REST_SECS).saturating_sub(start.elapsed());
            if next.is_some() || left.is_zero() {
                line.resting = line.resting.saturating_sub(1);
                return next;
            }
            line = match self.bell.wait_timeout(line, left) { Ok((line, _)) => line, Err(e) => e.into_inner().0 };
        }
    }
}

/// Take the connection as far as this thread's stack allows: through its login, or through its session.
/// A disconnect or a failed write ends just this one.
fn attend(house: &Arc<House>, mut c: Connection) {
    if let Some(login) = c.login.take() {
        let _ = super::serve(&mut c.stream, login, c.control, c.pid, &house.engine, &c.policy, &house.sessions, &house.slots,
            &house.security, &house.server);
        if let Some(s) = Arc::get_mut(&mut c.stream) { s.close_notify(); }
        return;
    }
    if let Ok(Some(login)) = greet(&mut c.stream, &house.engine, &c.policy, &house.sessions, &house.security) {
        c.arrival = None;
        c.login = Some(login);
        Crew::serve(&house.crew, house, c);
        return;
    }
    if let Some(s) = Arc::get_mut(&mut c.stream) {
        if c.arrival.as_ref().map_or(false, |a| a.evicted()) { let _ = fatal(s, "53300", slots::TOO_MANY); }
        s.close_notify();
    }
}
