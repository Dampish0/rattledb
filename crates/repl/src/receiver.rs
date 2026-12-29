//! One reconnecting receiver. An unfinished range is in memory, or in a file
//! without a name if it is long. Feedback never counts a byte of it as flushed.
use super::*;
use ranges::PART;
use std::thread::{Builder, Scope, ScopedJoinHandle};
use transport::*;

/// A range that comes so many milliseconds after another one was waiting for
/// that.
const AT_ONCE: u64 = 20;

/// So many bytes of ranges may wait for the installation of the one before.
const MOST: u64 = 48 * 1024 * 1024;

fn identify(sock: &mut TcpStream) -> Result<(History, u64), SqlError> {
    let values = row(sock, "IDENTIFY_SYSTEM", 4)?;
    let id = values.first().and_then(|v| v.parse().ok()).ok_or_else(bad)?;
    let tli: u32 = values.get(1).and_then(|v| v.parse().ok()).ok_or_else(bad)?;
    let end = parse_lsn(values.get(2).ok_or_else(bad)?)?;
    if tli == 1 { return Ok((History { id, forks: Vec::new() }, end)); }
    let parts = row(sock, &format!("TIMELINE_HISTORY {}", tli), 2)?;
    let hex = parts.get(1).and_then(|s| s.strip_prefix("\\x")).ok_or_else(bad)?;
    let mut bytes = Vec::new();
    for pair in hex.as_bytes().chunks(2) {
        if pair.len() != 2 { return Err(bad()); }
        bytes.push(u8::from_str_radix(utf8(pair)?, 16).map_err(|_| bad())?);
    }
    let history = History::parse(id, utf8(&bytes)?)?;
    if history.timeline() != tli || history.forks.last().map_or(true, |(at, _)| *at > end) { return Err(bad()); }
    Ok((history, end))
}

fn reply(sock: &mut TcpStream, at: u64) -> Result<(), SqlError> {
    let mut body = vec![b'r'];
    for n in [at, at, at, now()] { body.extend_from_slice(&n.to_be_bytes()); }
    body.push(0);
    send(sock, b'd', &body)
}

fn receive(node: &Node, host: &dyn Host, address: &str, slot: Option<&str>, delay: &mut u64)
    -> Result<(), SqlError> {
    let mut sock = connect(address)?;
    let (history, primary) = identify(&mut sock)?;
    let s = node.lock()?;
    let mut at = s.meta.received.unwrap_or(s.end);
    if !history.follows(&s.meta.history, at) || at > primary {
        return Err(error("timeline or system identifier diverged; refusing upstream"));
    }
    drop(s);
    let prefix = match slot {
        Some(name) if slot_name(name) => format!("SLOT {} ", name),
        Some(_) => return Err(error("invalid slot name")),
        None => String::new(),
    };
    query(&mut sock, &format!("START_REPLICATION {}PHYSICAL {} TIMELINE {}", prefix, lsn(at), history.timeline()))?;
    if frame(&mut sock, 4096)? != (b'W', vec![0,0,0]) { return Err(bad()); }
    host.install(&history, &mut empty(node, at), false)?;
    eprintln!("streaming from {} at {} timeline {}", address, lsn(at), history.timeline());
    *delay = 50;
    let (host_shown, port_shown) = sock.peer_shown().map_err(io)?;
    // PostgreSQL shows the directory of a Unix socket.
    let host_shown = if sock.is_local() { address.rsplit_once(':').map_or(address, |a| a.0).to_string() } else { host_shown };
    node.lock()?.receiver = Some(Receiver { start: at, timeline: history.timeline(), slot: slot.map(str::to_string),
        host: host_shown, port: i32::from(port_shown), written: at, flushed: at,
        latest: primary, ..Receiver::default() });
    // A range that is still being installed has ended before this returns.
    let mut result = Ok(());
    std::thread::scope(|s| result = take_ranges(node, host, &history, &mut sock, at, s));
    result
}

/// A range that begins at `at`.
fn empty(node: &Node, at: u64) -> Range { Range::new(&format!("{}/krait.receive", node.dir), at) }

/// A range that another thread installs, and its end.
struct Running<'s> {
    end: u64,
    thread: ScopedJoinHandle<'s, Result<(), SqlError>>,
}

/// Wait for that one, and move `at` to its end.
fn finish(running: &mut Option<Running<'_>>, at: &mut u64) -> Result<(), SqlError> {
    let Some(range) = running.take() else { return Ok(()) };
    range.thread.join().unwrap_or_else(|_| Err(error("replication replay failed")))?;
    *at = range.end;
    Ok(())
}

/// Install a range that is complete, and make `range` an empty one after it.
fn install(node: &Node, host: &dyn Host, history: &History, range: &mut Range, behind: bool) -> Result<(), SqlError> {
    let mut all = std::mem::replace(range, empty(node, range.end()));
    all.finish()?;
    host.install(history, &mut all, behind)
}

/// Receive one range after the other from `at` on and install them in order.
/// While the primary has more, the next ones arrive during that, and are
/// installed as one: the disk is then synced less often.
fn take_ranges<'s, 'e>(node: &'e Node, host: &'e dyn Host, history: &'e History, sock: &mut TcpStream,
    mut at: u64, scope: &'s Scope<'s, 'e>) -> Result<(), SqlError> {
    // The range that arrives, where it begins, how far it has, and its end.
    let mut pending = empty(node, at);
    let mut from = at;
    let mut written = at;
    let mut target = at;
    // Where the primary's last range began, which may lie within this one.
    let mut last = at;
    let mut running: Option<Running<'_>> = None;
    // When a range had arrived that the primary had cut off, and whether this
    // one came at once after such a one.
    let mut full: Option<Instant> = None;
    let mut behind = false;
    while running.is_some() || node.standby() {
        let (tag, bytes) = frame(sock, CHUNK + 25)?;
        if tag != b'd' { return Err(bad()); }
        if running.as_ref().map_or(false, |r| r.thread.is_finished()) { finish(&mut running, &mut at)?; }
        let (kind, mut body) = bytes.split_first().ok_or_else(bad)?;
        if let Some(r) = node.unless(running.is_some())?.as_mut().and_then(|s| s.receiver.as_mut()) {
            let mut fields = body;
            if *kind == b'w' { long(&mut fields)?; }
            r.latest = long(&mut fields)?;
            r.sent = long(&mut fields)?;
            r.receipt = now();
        }
        match *kind {
            b'k' if body.len() == 17 => {
                finish(&mut running, &mut at)?;
                if written == target && from < written {
                    install(node, host, history, &mut pending, false)?;
                    at = written;
                    from = written;
                    last = written;
                }
                if long(&mut body)? < at { return Err(bad()); }
                node.level.store(true, Ordering::Release);
                long(&mut body)?;
                if body == [0] { continue; }
                if body != [1] { return Err(bad()); }
            }
            b'w' => {
                if long(&mut body)? != written { return Err(bad()); }
                let end = long(&mut body)?;
                long(&mut body)?;
                if written == target {
                    target = end;
                    behind = full.map_or(false, |t| t.elapsed() < Duration::from_millis(AT_ONCE));
                }
                if end != target || body.is_empty() || body.len() > chunk(written, end) { return Err(bad()); }
                pending.push(body)?;
                written = written.checked_add(body.len() as u64).ok_or_else(bad)?;
                if written == target {
                    let cut = written.saturating_sub(last) >= PART;
                    last = written;
                    node.level.store(!cut, Ordering::Release);
                    full = if cut { Some(Instant::now()) } else { None };
                    let size = written.saturating_sub(from);
                    if cut && behind && running.as_ref().map_or(false, |r| !r.thread.is_finished()) && size < MOST {
                        // The one before isn't done: take in more.
                    } else {
                        finish(&mut running, &mut at)?;
                        if cut && behind {
                            // The primary hears of this range with a later answer.
                            let mut range = std::mem::replace(&mut pending, empty(node, written));
                            range.finish()?;
                            let thread = Builder::new().spawn_scoped(scope, move || host.install(history, &mut range, true)).map_err(io)?;
                            running = Some(Running { end: written, thread });
                        } else {
                            install(node, host, history, &mut pending, cut)?;
                            at = written;
                        }
                        from = written;
                    }
                }
            }
            _ => return Err(bad()),
        }
        if let Some(r) = node.unless(running.is_some())?.as_mut().and_then(|s| s.receiver.as_mut()) {
            r.written = written;
            r.flushed = at;
        }
        reply(sock, at)?;
    }
    Ok(())
}

pub fn follow(node: &Node, host: &dyn Host, address: &str, slot: Option<&str>) {
    let mut delay = 50;
    while node.standby() {
        let result = receive(node, host, address, slot, &mut delay);
        if let Ok(mut s) = node.lock() { s.receiver = None; }
        if let Err(e) = result {
            if !node.standby() { break; }
            eprintln!("wal receiver: {} {} (retry in {} ms)", e.code, e.message, delay);
            std::thread::sleep(Duration::from_millis(delay));
            delay = delay.saturating_mul(2).min(5000);
        }
    }
}
