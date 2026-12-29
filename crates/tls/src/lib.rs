//! TLS 1.3 for PostgreSQL. No PSK, early data or client authentication.
use std::io::{self, Read, Write};
use std::net::{IpAddr, SocketAddr, TcpStream};
use std::os::fd::{AsRawFd, OwnedFd};
use std::os::unix::net::UnixStream;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::OnceLock;
use std::time::{Duration, Instant};
use crypto::{Hash, Secret, Aead, PrivateKey, Transcript};

mod connect;
pub use connect::connect;
mod codec;
mod record;
mod hello;
mod handshake;
mod cert;
mod proxy;
use codec::*;
use record::*;
pub use proxy::Proxy;
pub use cert::{Identity, Verify};

type T<Ty> = Result<Ty, u8>;
const UNEXPECTED: u8 = 10;
const MAC: u8 = 20;
const OVERFLOW: u8 = 22;
const FAILURE: u8 = 40;
const BAD_CERT: u8 = 42;
const EXPIRED: u8 = 45;
const INVALID: u8 = 47;
const UNKNOWN_CA: u8 = 48;
const DECODE: u8 = 50;
const DECRYPT: u8 = 51;
const VERSION: u8 = 70;
const INTERNAL: u8 = 80;
const MISSING: u8 = 109;
const UNSUPPORTED: u8 = 110;
const ALPN: u8 = 120;
// Local transport failure or peer alert. Don't answer an alert with an alert.
const CLOSED: u8 = 255;

pub const CIPHERS: &str = "TLS_CHACHA20_POLY1305_SHA256:TLS_AES_128_GCM_SHA256:TLS_AES_256_GCM_SHA384";
const SUITES: [u16;3] = [0x1303,0x1301,0x1302];

pub fn cipher(id: u16) -> &'static str {
    match id {
        0x1303 => "TLS_CHACHA20_POLY1305_SHA256",
        0x1301 => "TLS_AES_128_GCM_SHA256",
        0x1302 => "TLS_AES_256_GCM_SHA384",
        _ => "",
    }
}

fn hash(id: u16) -> Hash {
    if id == 0x1302 { Hash::Sha384 } else { Hash::Sha256 }
}

/// Client handshake policy actually completed. Server-side and plaintext
/// streams have no client verification mode, even with a PROXY SSL flag.
#[derive(Clone, Copy, PartialEq)]
pub enum Verification {
    Require,
    Ca,
    Full,
    Pin,
}

/// Whether the peer has closed the connection.
pub fn closed(raw: &TcpStream) -> io::Result<bool> {
    raw.set_nonblocking(true)?;
    let result = raw.peek(&mut [0u8]);
    raw.set_nonblocking(false)?;
    match result {
        Ok(n) => Ok(n == 0),
        Err(e) if matches!(e.kind(), io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted) => Ok(false),
        Err(e) => Err(e),
    }
}

/// Ownership of a socket never changes at the PostgreSQL upgrade boundary.
/// Keep the record buffers empty until TLS is actually negotiated.
pub struct Stream {
    /// It may be a Unix socket, which is read and written in the same way.
    raw: TcpStream,
    local: bool,
    peer: Option<SocketAddr>,
    pub encrypted: bool,
    verification: Option<Verification>,
    pub sni: Option<String>,
    pub suite: u16,
    pub endpoint: Option<Vec<u8>>,
    rx: Option<Traffic>,
    tx: Option<Traffic>,
    input: Vec<u8>,
    pos: usize,
    /// Where the socket writes what is read ahead. It stays as long as it is,
    /// so it isn't filled with zeros for every read.
    room: Vec<u8>,
    output: Vec<u8>,
    pending: Vec<u8>,
    prefix: Vec<u8>,
    budget: Option<(Instant,Duration)>,
    done: bool,
    failed: bool,
    eof: bool,
    /// Whether to read more plaintext than was asked for.
    ahead: bool,
    /// The read timeout that `quiet` has set on the socket. The other reads
    /// go on when it ends them.
    standing: Option<Duration>,
    /// How often in a row `glimpse` found nothing, and how many times it is
    /// still left out because of that.
    missed: u32,
    skips: u32,
    /// Counts the stream while its peer keeps sending.
    lively: Option<Lively>,
}

/// How many streams look for their next message without sleeping.
static LOOKING: AtomicUsize = AtomicUsize::new(0);

/// How many streams have had a message lately. It changes only as one falls
/// silent or speaks up again, so all can read it for every message.
static LIVELY: AtomicUsize = AtomicUsize::new(0);

/// A stream that is counted in `LIVELY` for as long as this exists.
struct Lively;

impl Lively {
    fn new() -> Lively {
        LIVELY.fetch_add(1,Ordering::Relaxed);
        Lively
    }
}

impl Drop for Lively {
    fn drop(&mut self) { LIVELY.fetch_sub(1,Ordering::Relaxed); }
}

/// For how long one looks at most, in microseconds. To sleep and wake up again
/// takes about as long.
const GLIMPSE: u64 = 50;

/// How many streams may look at a time: a quarter of the processors, but one
/// at least.
pub fn lookers() -> usize {
    static MOST: OnceLock<usize> = OnceLock::new();
    *MOST.get_or_init(|| std::thread::available_parallelism().map_or(1, |n| n.get()).checked_div(4).unwrap_or(1).max(1))
}

/// Whether more than about four clients for each processor keep sending. Then
/// a processor has better things to do than to look for the next message: what
/// one stream saves by not sleeping, the others wait for. With fewer clients
/// looking pays, even where they are more than the processors: on eight, it
/// did at 32 clients and no longer at 64.
pub fn crowded() -> bool { lively() > lookers().saturating_mul(16) }

/// How many clients keep sending: whose streams have had a message within the
/// time that `quiet` waits.
pub fn lively() -> usize { LIVELY.load(Ordering::Relaxed) }

impl Stream {
    pub fn new(raw: TcpStream) -> Self {
        Self { raw, local:false, peer:None, encrypted:false, verification:None, sni:None, suite:0, endpoint:None,
            rx:None, tx:None, input:Vec::new(), pos:0, room:Vec::new(), output:Vec::new(),
            pending:Vec::new(), prefix:Vec::new(), budget:None, done:false, failed:false, eof:false, ahead:false, standing:None, missed:0, skips:0, lively:None }
    }

    /// The same over a Unix socket, which never needs TLS.
    pub fn local(raw: UnixStream) -> Self {
        let mut stream = Stream::new(TcpStream::from(OwnedFd::from(raw)));
        stream.local = true;
        stream
    }

    /// Whether the peer is at a Unix socket. It has no address and no port then.
    pub fn is_local(&self) -> bool { self.local }

    /// The number of the user at the other end of a Unix socket, as the system
    /// noted it when the peer connected.
    pub fn owner(&self) -> io::Result<u32> {
        const SOL_SOCKET: u32 = 1;
        const SO_PEERCRED: u32 = 17;
        if !self.local { return Err(io::Error::from(io::ErrorKind::Unsupported)); }
        // The process, the user and the group, four bytes each.
        let (mut told, mut size) = ([0u8; 128], [128, 0, 0, 0]);
        let answer = std::os::linux::getsockopt_peercred(self.raw.as_raw_fd().cast_unsigned(), SOL_SOCKET, SO_PEERCRED, &mut told, &mut size);
        match told.get(4..8).and_then(|user| <[u8; 4]>::try_from(user).ok()) {
            Some(user) if answer == 0 && size == [12, 0, 0, 0] => Ok(u32::from_le_bytes(user)),
            _ => Err(io::Error::other("the system doesn't say who the peer is")),
        }
    }

    /// Probe a queued connection without consuming a byte or changing
    /// the blocking mode across an I/O operation. The session owns the socket.
    pub fn disconnected(&self) -> io::Result<bool> {
        // A client that sent more before it left still gets that done.
        if self.ahead && !self.done && self.pos < self.input.len() { return Ok(false); }
        closed(&self.raw)
    }

    /// Read what the client sent in one go from now on, not message by
    /// message. Only once it's settled whether the connection is encrypted:
    /// nothing sent before a handshake may count as part of the session.
    pub fn read_ahead(&mut self) { self.ahead = true; }

    /// Whether nothing of the stream is in here but the socket itself, so that
    /// others can read and write by a second handle of it.
    pub fn lendable(&self) -> bool { !self.done && self.ahead && !self.failed && !self.eof && self.pos >= self.input.len() }

    /// Others use the socket from now on, and don't want to wait for it, or no
    /// longer do. All handles of a socket share this.
    pub fn lend(&self, away: bool) -> io::Result<()> { self.raw.set_nonblocking(away) }

    /// They have read this, and it is still to be answered.
    pub fn put_back(&mut self, bytes: &[u8]) {
        if self.pos >= self.input.len() { self.pos = 0; self.input.clear(); }
        self.input.extend_from_slice(bytes);
    }

    /// A second handle of the socket, only to watch with `closed` while the
    /// stream is in use elsewhere.
    pub fn watcher(&self) -> io::Result<TcpStream> { self.raw.try_clone() }

    /// Wait for the peer's next byte without consuming it. False means
    /// that it stayed silent for this long. Reads block as before afterwards.
    pub fn wait(&mut self, limit: Duration) -> io::Result<bool> {
        if self.pos < self.input.len() || self.eof || self.failed { return Ok(true); }
        let start = Instant::try_now()?;
        loop {
            let left = limit.saturating_sub(Instant::try_now()?.duration_since(start)).max(Duration::from_millis(1));
            self.raw.set_read_timeout(Some(left))?;
            let result = self.raw.peek(&mut [0u8]);
            self.set_read_timeout(None)?;
            match result {
                Ok(_) => return Ok(true),
                Err(e) if matches!(e.kind(), io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut) => {
                    if Instant::try_now()?.duration_since(start) >= limit { return Ok(false); }
                }
                Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                Err(e) => return Err(e),
            }
        }
    }

    /// Wait for more from the peer. True means that it said nothing for this
    /// long; the reads after that wait without end. The timeout stays on the
    /// socket from one call to the next, so asking before every message costs
    /// no system call, or one with TLS.
    pub fn quiet(&mut self, limit: Duration) -> io::Result<bool> {
        if self.pos < self.input.len() || self.eof || self.failed || !self.done && !self.ahead { return Ok(false); }
        if self.standing != Some(limit) {
            self.raw.set_read_timeout(Some(limit))?;
            self.standing = Some(limit);
        }
        if !self.done && self.glimpse()? { return Ok(false); }
        loop {
            let result = if self.done { self.raw.peek(&mut [0u8]).map(|_| true) } else { self.gather() };
            match result {
                Ok(_) => {
                    if self.lively.is_none() { self.lively = Some(Lively::new()); }
                    return Ok(false);
                }
                Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                Err(e) if matches!(e.kind(), io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut) => {
                    self.lively = None;
                    self.set_read_timeout(None)?;
                    return Ok(true);
                }
                Err(e) => return Err(e),
            }
        }
    }

    /// Look for the peer's next message for a moment instead of sleeping at
    /// once, and say whether anything came (or the peer left). A client that
    /// has just got its answer often sends the next statement before a
    /// sleeping thread would be back on a processor, all the more so in a
    /// virtual machine. Only a few streams do so at a time, they let other
    /// threads go first, and one whose client takes its time soon stops trying.
    fn glimpse(&mut self) -> io::Result<bool> {
        if crowded() { return Ok(false); }
        if self.skips > 0 { self.skips = self.skips.saturating_sub(1); return Ok(false); }
        // Most find that enough do, and needn't write what all of them share.
        if LOOKING.load(Ordering::Relaxed) >= lookers() { return Ok(false); }
        if LOOKING.fetch_add(1,Ordering::Relaxed) >= lookers() {
            LOOKING.fetch_sub(1,Ordering::Relaxed);
            return Ok(false);
        }
        let found = self.look(Duration::from_micros(GLIMPSE));
        LOOKING.fetch_sub(1,Ordering::Relaxed);
        if matches!(found, Ok(true)) { self.missed = 0; } else {
            self.missed = self.missed.saturating_add(1).min(10);
            self.skips = 1u32.checked_shl(self.missed).unwrap_or(1);
        }
        found
    }

    fn look(&mut self, span: Duration) -> io::Result<bool> {
        self.raw.set_nonblocking(true)?;
        let start = Instant::now();
        let found = loop {
            match self.gather() {
                Ok(_) => break Ok(true),
                Err(e) if matches!(e.kind(), io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted) => {}
                Err(e) => break Err(e),
            }
            if start.elapsed() >= span { break Ok(false); }
            std::thread::yield_now();
        };
        self.raw.set_nonblocking(false)?;
        found
    }

    /// Whether something that has arrived is still to be read.
    pub fn buffered(&self) -> bool { self.pos < self.input.len() || self.eof || self.failed }

    /// Give back the buffers that hold nothing.
    pub fn slim(&mut self) {
        if self.pos >= self.input.len() {
            self.pos = 0;
            self.input = Vec::new();
        }
        self.room = Vec::new();
        if self.output.is_empty() { self.output = Vec::new(); }
        if self.pending.is_empty() { self.pending = Vec::new(); }
    }

    pub fn verification(&self) -> Option<Verification> { self.verification }

    pub fn verified(&self) -> bool {
        matches!(self.verification, Some(Verification::Ca | Verification::Full | Verification::Pin))
    }

    pub fn peer_addr(&self) -> io::Result<SocketAddr> {
        match self.peer { Some(p) => Ok(p), None => self.raw.peer_addr() }
    }

    /// The peer's address and port as others are shown them: nothing and 0 for
    /// a Unix socket.
    pub fn peer_shown(&self) -> io::Result<(String, u16)> {
        if self.local { return Ok((String::new(), 0)); }
        self.peer_addr().map(|peer| (peer.ip().to_string(), peer.port()))
    }

    /// The same of this end.
    pub fn own_shown(&self) -> io::Result<(String, u16)> {
        if self.local { return Ok((String::new(), 0)); }
        self.raw.local_addr().map(|own| (own.ip().to_string(), own.port()))
    }

    pub fn set_nodelay(&self, yes: bool) -> io::Result<()> { if self.local { Ok(()) } else { self.raw.set_nodelay(yes) } }
    pub fn set_read_timeout(&mut self, d: Option<Duration>) -> io::Result<()> {
        self.standing = None;
        self.raw.set_read_timeout(d)
    }

    /// Take the timeout that `quiet` leaves off the socket again, for one who
    /// waits on another handle of it.
    pub fn steady(&mut self) -> io::Result<()> {
        if self.standing.is_some() { self.set_read_timeout(None)?; }
        Ok(())
    }
    pub fn set_write_timeout(&self, d: Option<Duration>) -> io::Result<()> { self.raw.set_write_timeout(d) }

    pub fn deadline(&mut self, timeout: Option<Duration>) -> io::Result<()> {
        self.budget = match timeout { Some(t) => Some((Instant::try_now()?,t)), None => None };
        Ok(())
    }

    pub fn accept(&mut self, id: &Identity, prefix: &[u8]) -> io::Result<()> {
        if self.done || self.failed || self.ahead { return Err(invalid()); }
        self.prefix.extend_from_slice(prefix);
        match self.server(id, !prefix.is_empty()) {
            Ok(()) => { self.done = true; self.encrypted = true; Ok(()) }
            Err(e) => Err(self.fail(e)),
        }
    }

    /// The caller has explicitly requested TLS. A refusal is terminal.
    pub fn upgrade(&mut self, host: &str, verify: &Verify) -> io::Result<()> {
        if self.done || self.failed { return Err(invalid()); }
        self.raw.write_all(&[0,0,0,8,4,210,22,47])?;
        let mut reply = [0u8];
        self.raw.read_exact(&mut reply)?;
        if reply != [b'S'] { self.failed = true; return Err(invalid()); }
        match self.client(host, verify) {
            Ok(()) => {
                self.verification = Some(verify.mode());
                self.done = true;
                self.encrypted = true;
                Ok(())
            }
            Err(e) => Err(self.fail(e)),
        }
    }

    pub fn close_notify(&mut self) {
        if self.done && !self.failed {
            let _ = self.send(21, &[1,0]);
            self.failed = true;
        }
    }
}

fn invalid() -> io::Error { io::Error::from(io::ErrorKind::InvalidData) }
