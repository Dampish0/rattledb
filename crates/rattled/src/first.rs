//! The first image of a database, for which all of its rows are read: at
//! start, after a promotion, and of a database copied from a large one.
//!
//! A small database gets it before anyone is let in. A large one is served at
//! once, by the way that there is without an image (docs/mvcc.md), while a
//! thread in the background reads it, a few pages each time that it has the
//! installer lease. In between others commit. What they change is kept until
//! the image takes it in, which it does for the last time under the lease it
//! is published with. `store::First` says why nothing is missed.
use crate::admission::Lease;
use crate::spaces::{image_or_none, Shared, Space};
use std::collections::VecDeque;
use std::io;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::thread;
use std::time::{Duration, Instant};
use store::{Changes, Csn, First, Piece, Repeated};
use types::SqlError;

/// How many commits a database goes on without a snapshot when it could not
/// get one that reads the store.
const AGROUND: u64 = 64;

/// A database with more bytes than this gets its image in the background.
pub(super) const AT_ONCE: u64 = 32 << 20;
/// Up to this size one thread reads it as fast as several.
const SMALL: u64 = 2 << 20;
/// So much is copied before others get the lease, or for so long.
const SLICE: usize = 4 << 20;
const SLICE_MS: u64 = 5;
/// Whoever had to wait longer than this for the lease keeps it as long as the
/// wait was: beside statements that take seconds, 5 ms between two of them
/// would never lead to an image.
const LONG_MS: u64 = 40;
/// The most that is copied then, and the part of the budget that it may be.
const LONG_SLICE: usize = 1 << 30;
const PART: usize = 4;
/// How long a slice waits for a moment without anyone at the gate before it
/// queues up like the others.
const POLITE_MS: u32 = 20;
/// How often relations that were made or replaced meanwhile are read again
/// before the rest is read under the lease.
const ROUNDS: u32 = 4;
/// How often it begins anew after a transaction that can't list its changes.
/// The last time it keeps the lease until it is done.
const TURNS: u32 = 4;
/// How long a transaction block waits for the image at most.
pub(super) const PATIENCE_MS: u64 = 60_000;
/// The most threads that make leaves.
const HELPERS: usize = 8;

/// An image is being made: what has been committed since it began.
pub(super) struct Making {
    /// Its number: whoever makes one notices if another took its place.
    turn: u64,
    /// The last commit seen here.
    csn: Csn,
    changes: Vec<Changes>,
    /// Before those: what the log changed that a standby repeated.
    repeated: Repeated,
    size: usize,
    /// Some changes aren't here, so it has to begin anew.
    lost: bool,
}

impl Making {
    fn new(turn: u64, csn: Csn) -> Making { Making { turn, csn, changes: Vec::new(), repeated: Repeated::default(), size: 0, lost: false } }

    /// Commit `csn` made these changes, which may take `most` bytes in all.
    pub(super) fn follow(&mut self, csn: Csn, changes: Option<Changes>, most: usize) {
        self.lost |= self.csn.checked_add(1) != Some(csn);
        self.csn = csn;
        match changes {
            Some(changes) if !self.lost => {
                self.size = self.size.saturating_add(changes.size());
                self.lost = self.size > most;
                self.changes.push(changes);
            }
            _ => self.lost = true,
        }
        if self.lost { self.changes = Vec::new(); }
    }

    /// The same on a standby, for log that is published as `csn`.
    pub(super) fn repeat(&mut self, csn: Csn, changes: Repeated, most: usize) {
        self.lost |= self.csn.checked_add(1) != Some(csn) || !self.changes.is_empty();
        self.csn = csn;
        if !self.lost {
            self.repeated.add(changes);
            self.lost = self.repeated.size() > most;
        }
        if self.lost { self.repeated = Repeated::default(); }
    }
}

/// Databases that wait for an image.
#[derive(Default)]
pub(super) struct Queue {
    waiting: Mutex<VecDeque<u32>>,
    more: Condvar,
    stopping: AtomicBool,
    turns: AtomicU64,
}

impl Queue {
    fn lock(&self) -> MutexGuard<'_, VecDeque<u32>> { self.waiting.lock().unwrap_or_else(|e| e.into_inner()) }

    /// An image begins that commit `csn` is the last before.
    fn making(&self, csn: Csn) -> Making { Making::new(self.turns.fetch_add(1, Ordering::Relaxed), csn) }

    fn add(&self, oid: u32) {
        let mut waiting = self.lock();
        if !waiting.contains(&oid) { waiting.push_back(oid); }
        drop(waiting);
        self.more.notify_one();
    }

    fn next(&self) -> u32 {
        let mut waiting = self.lock();
        loop {
            if let Some(oid) = waiting.pop_front() { return oid; }
            waiting = self.more.wait(waiting).unwrap_or_else(|e| e.into_inner());
        }
    }

    /// Give up what is being made, since the server stops.
    pub(super) fn stop(&self) { self.stopping.store(true, Ordering::Release); }

    fn check(&self) -> Result<(), SqlError> {
        if self.stopping.load(Ordering::Acquire) { Err(stopped()) } else { Ok(()) }
    }
}

fn stopped() -> SqlError { SqlError::new("57P01", "the server is stopping".to_string()) }

fn helpers() -> usize { thread::available_parallelism().map_or(1, |n| n.get()).saturating_sub(1).min(HELPERS) }

/// Make the images that wait, and those that will.
pub fn start(shared: Arc<Shared>) -> io::Result<()> {
    thread::Builder::new().stack_size(engine::SESSION_STACK).spawn(move || loop {
        let oid = shared.making.next();
        // Whoever loads the database lists it before giving back the lease.
        let Ok(lease) = shared.gate.enter(|| shared.making.check()) else { continue };
        let found = shared.all().into_iter().find(|s| s.oid == oid);
        drop(lease);
        let Some(space) = found else { continue };
        if let Err(e) = shared.beside(&space) {
            // Its commits try again from now on, as after any image that failed.
            let mut root = space.lock();
            root.making = None;
            root.queued = false;
            let csn = root.csn;
            root.attempted(&None, csn, true, space.budget.limit());
            let quiet = root.offline || matches!(e.code, "57P01" | "53200");
            drop(root);
            if !quiet { eprintln!("rattled: snapshot image disabled: {} {}", e.code, e.message); }
        }
    })?;
    Ok(())
}

impl Shared {
    /// Give a database without an image its first one, or have it made in the
    /// background if that takes long. Runs under the installer lease, or
    /// before anyone is let in.
    pub(super) fn first_image(&self, space: &Space) -> Result<(), SqlError> {
        if space.store.volume()? <= AT_ONCE { return self.alone(space); }
        let mut root = space.lock();
        // On a standby it begins later (`calm`), and nobody waits until then.
        if self.node.standby() {
            if std::mem::replace(&mut root.queued,true) { return Ok(()); }
        } else { root.making = Some(self.making.making(root.csn)); }
        drop(root);
        self.making.add(space.oid);
        Ok(())
    }

    /// Give every database without an image its first one after `pg_promote()`.
    /// A large one doesn't keep the client that promotes waiting, nor
    /// the first that writes to another database. Runs under the lease.
    pub(super) fn first_images(&self) {
        for space in self.all() {
            let root = space.lock();
            let has = root.image.is_some() || root.making.is_some() || root.offline;
            drop(root);
            if has || space.budget.total() == 0 { continue; }
            if let Err(e) = self.first_image(&space) {
                eprintln!("rattled: database {} offline: {} {}", space.oid, e.code, e.message);
                space.lock().offline = true;
            }
        }
    }

    /// Finish the image of a database now if it waits for one. Runs under the
    /// installer lease.
    pub(super) fn image_now(&self, space: &Space) -> Result<(), SqlError> {
        if space.lock().making.is_some() { self.alone(space) } else { Ok(()) }
    }

    /// Make an image while the lease keeps everyone else out.
    fn alone(&self, space: &Space) -> Result<(), SqlError> {
        self.divide(space);
        let csn = space.lock().csn;
        let first = if space.store.volume()? <= SMALL { None } else { First::new(&space.store, &space.budget, csn)? };
        let first = match first {
            Some(mut first) => match self.read(space, &mut first, true) {
                Ok(()) => Some(first),
                Err(e) if e.code == "53200" => return self.reveal_first(space, None, false),
                Err(e) => return Err(e),
            },
            None => None,
        };
        self.reveal_first(space, first, true)
    }

    /// Make an image while others work.
    fn beside(&self, space: &Space) -> Result<(), SqlError> {
        self.calm(|| self.making.check())?;
        for turn in 1..=TURNS {
            let lease = self.enter(|| self.making.check())?;
            let mut root = space.lock();
            if root.offline { return Err(crate::batch::offline()); }
            if !std::mem::replace(&mut root.queued,false) && root.making.is_none() || root.image.is_some() { return Ok(()); }
            let csn = root.csn;
            let making = self.making.making(csn);
            let own = making.turn;
            root.making = Some(making);
            drop(root);
            self.take_notes()?;
            if turn == TURNS { return self.alone(space); }
            self.divide(space);
            let Some(mut first) = First::new(&space.store, &space.budget, csn)? else {
                return self.reveal_first(space, None, false);
            };
            drop(lease);
            let mut whole = true;
            for _ in 0..ROUNDS {
                self.read(space, &mut first, false)?;
                whole = self.catch_up(space, &mut first, own, false)?;
                if !whole || first.left(&space.store)? <= SMALL { break; }
            }
            if !whole { continue; }
            let _lease = self.enter(|| self.making.check())?;
            if space.lock().offline { return Err(crate::batch::offline()); }
            if self.catch_up(space, &mut first, own, true)? { return self.reveal_first(space, Some(first), true); }
        }
        Ok(())
    }

    /// Let a transaction block have its first rows when the image is there.
    /// Without one it would keep everyone else out once it has written, until
    /// it ends, however long its client takes for that. So does a change of definitions that is private with an
    /// image: without one it locks them all, and behind it everybody would
    /// wait for the blocks that have read by then. A single statement that
    /// changes many rows waits as well. Others don't (`Batch::patience`). It
    /// takes `most` ms at most.
    pub(super) fn await_first<F: Fn() -> Result<(), SqlError>>(&self, space: &Space, most: u64, check: F) -> Result<(), SqlError> {
        for _ in 0..most {
            if !space.is_unready() { break; }
            check()?;
            self.making.check()?;
            thread::sleep(Duration::from_millis(1));
        }
        Ok(())
    }

    /// Have the image of turn `own` take in what was committed so far. False
    /// if that isn't all there.
    fn catch_up(&self, space: &Space, first: &mut First, own: u64, alone: bool) -> Result<bool, SqlError> {
        // Pages are read again for it, which no log may change meanwhile.
        let _lease = if alone || !self.node.standby() { None } else { Some(self.slice(space)?) };
        let mut root = space.lock();
        // Commits come here when they are in the log. The image is only shown
        // when they are on disk.
        let csn = root.newest_csn();
        let Some(making) = root.making.as_mut() else { return Ok(false) };
        if making.turn != own || making.lost || making.csn != csn { return Ok(false); }
        making.size = 0;
        let changes = std::mem::take(&mut making.changes);
        let repeated = std::mem::take(&mut making.repeated);
        drop(root);
        first.repeat(&space.store, &repeated)?;
        for one in changes { if !first.follow(one)? { return Ok(false); } }
        Ok(true)
    }

    /// Read what the image doesn't have. `alone` says that the caller has the
    /// lease; otherwise it is taken for some pages at a time.
    fn read(&self, space: &Space, first: &mut First, alone: bool) -> Result<(), SqlError> {
        let mut reader = first.reader(&space.store)?;
        let mut ready: VecDeque<Piece> = VecDeque::new();
        engine::ahead(helpers(), &mut || {
            self.making.check()?;
            if ready.is_empty() {
                let asked = Instant::try_now().map_err(clock)?;
                let _lease = if alone { None } else { Some(self.slice(space)?) };
                let waited = asked.elapsed();
                let long = waited > Duration::from_millis(LONG_MS);
                let time = if long { waited } else { Duration::from_millis(SLICE_MS) };
                let most = if long { (space.budget.limit() / PART).clamp(SLICE,LONG_SLICE) } else { SLICE };
                let start = Instant::try_now().map_err(clock)?;
                let mut size = 0usize;
                while let Some(piece) = reader.read()? {
                    size = size.saturating_add(piece.size());
                    ready.push_back(piece);
                    if alone || size >= most || start.elapsed() >= time { break; }
                }
            }
            // Enough of them wait for each thread to have the next at hand.
            Ok(ready.pop_front().map(|piece| { let size = piece.size() / HELPERS; (piece, size) }))
        }, &|piece: Piece| piece.make(), &mut |made| first.take(made?))
    }

    /// The lease for a moment. Whoever wants to commit goes first, but not for
    /// ever.
    fn slice(&self, space: &Space) -> Result<Lease<'_>, SqlError> {
        let mut lease = None;
        for _ in 0..POLITE_MS {
            lease = self.gate.try_enter();
            if lease.is_some() { break; }
            thread::sleep(Duration::from_millis(1));
        }
        let lease = match lease { Some(lease) => lease, None => self.gate.enter_next(|| self.making.check())? };
        self.show_log()?;
        if space.lock().offline { return Err(crate::batch::offline()); }
        Ok(lease)
    }

    /// Publish the image that `first` leads to, or one read from the store
    /// without it if this is an `attempt`, or else a snapshot that reads the
    /// store. Runs under the lease.
    fn reveal_first(&self, space: &Space, first: Option<First>, attempt: bool) -> Result<(), SqlError> {
        let (mut db, csn, version) = {
            let root = space.lock();
            (root.schema.session(space.store.clone(), self.node.clone()), root.csn, root.version)
        };
        let mut image = None;
        if attempt {
            let first = first.map(|first| first.finish(&space.store)).transpose()?;
            db.begin_batch()?;
            image = image_or_none(db.candidate(first.as_ref(), &space.budget, csn, version));
            db.end_batch(true)?;
        }
        if image.is_none() {
            // A database that is too large gets a snapshot that reads the
            // store. Nobody has written privately without an image.
            image = self.live(space, &mut db, csn, version)?;
        }
        if let Some(view) = &mut image { view.seal(self.store.durable()?)?; }
        let mut root = space.lock();
        root.making = None;
        root.attempted(&image, csn, true, space.budget.limit());
        root.image = image;
        space.locks.publish(root.image.clone());
        drop(root);
        self.take_notes()
    }

    fn live(&self, space: &Space, db: &mut engine::Engine, csn: Csn, version: u64) -> Result<Option<store::SnapshotGuard>, SqlError> {
        db.begin_batch()?;
        let image = image_or_none(db.candidate_live(&space.budget, csn, version));
        db.end_batch(true)?;
        Ok(image)
    }

    /// Publish a snapshot that reads the store in a database that has none at
    /// all. Runs under the lease, after a drain, while no session has private
    /// changes in the database and none can begin any.
    pub(super) fn go_live(&self, space: &Space) -> Result<(), SqlError> {
        let (mut db, csn, version) = {
            let root = space.lock();
            if root.offline || root.making.is_some() || !root.is_vacant() { return Ok(()); }
            (root.schema.session(space.store.clone(), self.node.clone()), root.csn, root.version)
        };
        let mut image = self.live(space, &mut db, csn, version)?;
        if let Some(view) = &mut image { view.seal(self.store.durable()?)?; }
        let mut root = space.lock();
        if image.is_none() { root.aground = csn.saturating_add(AGROUND); return Ok(()); }
        root.attempted(&image, csn, true, space.budget.limit());
        root.image = image;
        space.locks.publish(root.image.clone());
        Ok(())
    }
}

fn clock<E>(_: E) -> SqlError { SqlError::new("58000", "clock unavailable".to_string()) }

#[cfg(test)]
mod tests {
    use super::*;

    /// A commit that nobody told of, or that can't list its changes, is noticed.
    #[test]
    fn gaps_are_noticed() {
        let mut making = Making::new(1, 4);
        assert!(!making.lost);
        making.follow(5, None, 100);
        assert!(making.lost && making.csn == 5);
        let mut making = Making::new(1, 4);
        making.follow(6, None, 100);
        assert!(making.lost && making.csn == 6);
    }
}
