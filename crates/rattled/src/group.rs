//! Commits of several sessions, installed by one of them. While somebody holds
//! the installer lease, the sessions of a database that only changed a few rows
//! put their engines in a line. The first one waits at the gate for all. Then
//! it installs what each has prepared, makes one image that shows all of them,
//! and brings them to disk together (`settle`). So the lease goes from session
//! to session once for a group and not for each commit, and what the commits
//! have in common is copied once.
//!
//! Each remains a transaction of its own, with its own records in the log. One
//! that fails doesn't harm the others. The order in the line is the order of
//! the commits.
use crate::admission::Lease;
use crate::settle::{Commit, Installed};
use crate::spaces::{advance, Shared, Space};
use engine::Engine;
use std::collections::VecDeque;
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::time::Duration;
use store::{locks, ssi::WriteSet, Csn, Draft};
use types::SqlError;

/// A transaction with more changes than this commits alone: the others in its
/// group would only wait for it.
pub(super) const LITTLE: usize = 256;
/// The most in one group. The first ones wait for the last.
const MOST: usize = 32;
/// After how many milliseconds a waiting session looks whether it was cancelled.
const POLL_MS: u64 = 10;

/// A transaction that is ready to be installed.
pub(super) struct Order {
    // It is large, and moves from hand to hand under the lease.
    pub(super) db: Box<Engine>,
    /// The session, whose locks go when the commit is in the log.
    pub(super) pid: u32,
    /// The definitions that it is bound to (see `Published`).
    pub(super) version: u64,
    pub(super) cluster: u64,
    /// Its serializable transaction, and what that writes.
    pub(super) ssi: Option<(u64, WriteSet)>,
}

/// What became of it.
pub(super) struct Reply {
    pub(super) db: Box<Engine>,
    pub(super) version: u64,
    pub(super) cluster: u64,
    /// The end of the log before it was installed.
    pub(super) begin: u64,
    /// See `Engine::take_sequence_lsn`.
    pub(super) covered: u64,
    /// The session need not end its serializable transaction any more.
    pub(super) resolved: bool,
    /// Its private transaction. Freeing that is left to the session.
    pub(super) spent: Option<store::Txn>,
    /// The end of the log that it is on disk with. None if nothing has been
    /// done, because it has to be committed alone.
    pub(super) result: Option<Result<u64, SqlError>>,
}

impl Order {
    fn reply(self) -> (Reply, Option<(u64, WriteSet)>) {
        (Reply { db: self.db, version: self.version, cluster: self.cluster, begin: 0, covered: 0, resolved: false,
            spent: None, result: None }, self.ssi)
    }
}

impl Reply {
    fn roll_back(&mut self, e: SqlError) {
        self.result = Some(Err(self.db.end_batch(false).err().unwrap_or(e)));
    }
}

#[derive(Default)]
struct Slip {
    /// Until somebody installs it or it is withdrawn.
    order: Option<Order>,
    /// It is this session's turn to wait at the gate.
    first: bool,
    reply: Option<Reply>,
}

/// One session's place in the line.
#[derive(Default)]
struct Seat {
    slip: Mutex<Slip>,
    bell: Condvar,
}

impl Seat {
    fn lock(&self) -> MutexGuard<'_, Slip> { self.slip.lock().unwrap_or_else(|e| e.into_inner()) }

    fn lead(&self) {
        self.lock().first = true;
        self.bell.notify_one();
    }

    fn answer(&self, reply: Reply) {
        self.lock().reply = Some(reply);
        self.bell.notify_one();
    }
}

#[derive(Default)]
struct Queue {
    waiting: VecDeque<Arc<Seat>>,
    /// Somebody waits at the gate for them. If nobody does, nobody waits here.
    led: bool,
}

impl Queue {
    /// Whoever was first is no longer: the next one in line is.
    fn pass(&mut self) {
        self.led = !self.waiting.is_empty();
        if let Some(next) = self.waiting.front() { next.lead(); }
    }
}

/// The line of one database.
#[derive(Default)]
pub(super) struct Line(Mutex<Queue>);

impl Line {
    fn lock(&self) -> MutexGuard<'_, Queue> { self.0.lock().unwrap_or_else(|e| e.into_inner()) }

    fn join(&self, order: Order) -> Arc<Seat> {
        let seat = Arc::new(Seat::default());
        let mut queue = self.lock();
        let first = !std::mem::replace(&mut queue.led, true);
        *seat.lock() = Slip { order: Some(order), first, reply: None };
        queue.waiting.push_back(seat.clone());
        seat
    }

    /// Leave the line, unless somebody installs the order already.
    fn leave(&self, seat: &Arc<Seat>) -> Option<Order> {
        let mut queue = self.lock();
        let at = queue.waiting.iter().position(|s| Arc::ptr_eq(s, seat))?;
        queue.waiting.remove(at);
        let mut slip = seat.lock();
        if std::mem::take(&mut slip.first) { queue.pass(); }
        slip.order.take()
    }

    /// The next group. Whoever is first after it can go to the gate already.
    fn take(&self) -> Vec<(Arc<Seat>, Order)> {
        let mut queue = self.lock();
        let mut group = Vec::new();
        while group.len() < MOST {
            let Some(seat) = queue.waiting.pop_front() else { break; };
            let order = {
                let mut slip = seat.lock();
                slip.first = false;
                slip.order.take()
            };
            if let Some(order) = order { group.push((seat, order)); }
        }
        queue.pass();
        group
    }
}

/// Commits that are being installed under the lease.
struct Group<'a> {
    space: &'a Space,
    /// None once it is of no use. Nothing more is installed then.
    draft: Option<Draft>,
    /// The number of the last commit.
    csn: Csn,
    commits: Vec<Commit>,
}

impl Group<'_> {
    /// Install one and log its commit.
    fn add(&mut self, order: Order) -> Reply {
        let pid = order.pid;
        let (mut reply, ssi) = order.reply();
        if self.draft.is_none() { return reply; }
        let id = ssi.as_ref().map(|(id, _)| *id);
        let (csn, changes) = match self.install(&mut reply, ssi) {
            Ok(made) => made,
            Err(e) => { reply.roll_back(e); self.fence(&reply); return reply; }
        };
        let xid = reply.db.commit_later();
        // A failure has already rolled it back.
        if let Err(e) = reply.db.end_batch(true) {
            reply.result = Some(Err(e));
            self.fence(&reply);
            return reply;
        }
        self.csn = csn;
        self.commits.push(Commit { csn, xid, pid, ssi: id });
        reply.resolved = id.is_some();
        // Set for good when the group is on disk.
        reply.result = Some(Ok(0));
        // It is committed, whether or not an image can show it.
        if let Some(Err(e)) = self.draft.as_mut().map(|draft| draft.add(changes)) {
            disabled(&e);
            self.draft = None;
        }
        reply
    }

    fn install(&self, reply: &mut Reply, ssi: Option<(u64, WriteSet)>) -> Result<(Csn, store::Changes), SqlError> {
        let root = self.space.lock();
        if root.offline { return Err(crate::batch::offline()); }
        if reply.version < root.breaks { return Err(locks::stale()); }
        let moved = reply.version != root.version || reply.cluster != root.cluster;
        (reply.version, reply.cluster) = (root.version, root.cluster);
        drop(root);
        let csn = advance(self.csn)?;
        if let Some((id, writes)) = ssi {
            self.space.locks.ssi.stage_commit_at(id, writes, Some(csn)).map_err(|e| { reply.resolved = true; e })?;
        }
        reply.begin = self.space.store.position()?;
        reply.spent = reply.db.install(None)?;
        if moved { reply.db.rebind(&self.space.lock().schema); }
        reply.covered = reply.db.take_sequence_lsn();
        Ok((csn, reply.db.take_changes()?))
    }

    /// After such an error only recovery can tell what the store holds.
    fn fence(&self, reply: &Reply) {
        if let Some(Err(e)) = &reply.result {
            if matches!(e.code, "08007" | "58030" | "55000" | "XX001") { self.space.lock().offline = true; }
        }
    }
}

fn disabled(e: &SqlError) {
    // Too little memory is no fault, and the next image is tried later.
    if e.code != "53200" { eprintln!("rattled: snapshot image disabled: {} {}", e.code, e.message); }
}

impl Shared {
    /// Commit this transaction, together with others that wait for the same.
    pub(super) fn together(&self, space: &Space, order: Order, check: impl Fn() -> Result<(), SqlError>) -> Reply {
        let seat = space.line.join(order);
        loop {
            let mut slip = seat.lock();
            if let Some(reply) = slip.reply.take() { return reply; }
            if !slip.first {
                let (guard, late) = seat.bell.wait_timeout(slip, Duration::from_millis(POLL_MS)).unwrap_or_else(|e| e.into_inner());
                drop(guard);
                if !late.timed_out() { continue; }
                let Err(e) = check() else { continue; };
                // Too late if it is being installed: then it is committed.
                if let Some(order) = space.line.leave(&seat) { return refuse(order, e); }
                continue;
            }
            drop(slip);
            match self.gate.enter(&check) {
                Ok(lease) => self.commit_group(space, lease),
                Err(e) => if let Some(order) = space.line.leave(&seat) { return refuse(order, e); },
            }
        }
    }

    fn commit_group(&self, space: &Space, lease: Lease<'_>) {
        let orders = space.line.take();
        self.divide(space);
        let root = space.lock();
        let (csn, prior) = root.newest();
        let version = root.version;
        drop(root);
        // Without an image, or with one of older definitions, each goes alone.
        // So it does if memory is short: that way can wait for older images to
        // go and try again.
        let roomy = space.budget.spills() || space.budget.live() <= space.budget.limit() / 2;
        let prior = prior.filter(|p| roomy && p.changes().schema == version && !self.node.standby());
        let draft = prior.and_then(|p| Draft::new(&p, &space.budget));
        let mut group = Group { space, draft, csn, commits: Vec::new() };
        let mut done = Vec::new();
        for (seat, order) in orders {
            let reply = group.add(order);
            done.push((seat, reply));
        }
        let Group { draft, csn, commits, .. } = group;
        let settled = match commits.last() {
            Some(last) => {
                let xid = last.xid;
                self.settle_group(space, lease, draft, commits, xid, csn, version)
            }
            None => { drop(lease); Ok(0) }
        };
        for (seat, mut reply) in done {
            if let Some(Ok(_)) = &reply.result { reply.result = Some(settled.clone()); }
            seat.answer(reply);
        }
    }

    /// Make the image, give the lease back, and wait for the disk.
    fn settle_group(&self, space: &Space, lease: Lease<'_>, draft: Option<Draft>, commits: Vec<Commit>, xid: u64, csn: Csn,
        version: u64) -> Result<u64, SqlError> {
        let end = match space.store.position() {
            Ok(end) => end,
            Err(e) => { for s in self.all() { s.lock().offline = true; } return Err(e); }
        };
        let image = draft.and_then(|draft| draft.finish(&space.store, xid, csn, version, end).map_err(|e| disabled(&e)).ok());
        let shown = image.is_some();
        let mut root = space.lock();
        root.attempted(&image, csn, false, space.budget.limit());
        let owners: Vec<u32> = commits.iter().map(|commit| commit.pid).collect();
        space.queue(&mut root, Installed { lsn: end, csn, commits, image });
        drop(root);
        // Without an image, nobody may install before this is published.
        let lease = if shown { drop(lease); None } else { Some(lease) };
        // The sessions of the group wait here and can't use their locks.
        if shown { for pid in owners { space.locks.end_early(pid); } }
        let settled = self.settle(space, end);
        drop(lease);
        settled.map(|_| end)
    }
}

/// Roll back an order that nobody has taken.
fn refuse(order: Order, e: SqlError) -> Reply {
    let (mut reply, _) = order.reply();
    reply.roll_back(e);
    reply
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A line in which these many wait, without orders.
    fn line(n: usize) -> (Line, Vec<Arc<Seat>>) {
        let line = Line::default();
        let seats: Vec<Arc<Seat>> = (0..n).map(|_| Arc::new(Seat::default())).collect();
        {
            let mut queue = line.lock();
            queue.waiting.extend(seats.iter().cloned());
            queue.pass();
        }
        (line, seats)
    }

    fn first(seats: &[Arc<Seat>]) -> Vec<bool> { seats.iter().map(|s| s.lock().first).collect() }

    #[test]
    fn whoever_leaves_passes_the_lead_on() {
        let (line, seats) = line(3);
        assert!(first(&seats) == vec![true, false, false]);
        // One in the middle changes nothing.
        assert!(seats.get(1).and_then(|s| line.leave(s)).is_none() && first(&seats) == vec![true, false, false]);
        assert!(seats.first().and_then(|s| line.leave(s)).is_none() && first(&seats) == vec![false, false, true]);
        assert!(line.lock().led);
        assert!(seats.get(2).and_then(|s| line.leave(s)).is_none());
        assert!(!line.lock().led && line.lock().waiting.is_empty());
        // Not in the line any more: nothing happens.
        assert!(seats.get(2).and_then(|s| line.leave(s)).is_none() && !line.lock().led);
    }

    #[test]
    fn a_group_leaves_the_line_to_the_next() {
        let (line, seats) = line(2);
        assert!(line.take().is_empty());
        assert!(!line.lock().led && line.lock().waiting.is_empty() && first(&seats) == vec![false, false]);
    }
}
