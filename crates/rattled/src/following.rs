//! Images on a standby. They follow the log that it repeats, as those of a
//! primary follow its commits, so statements read there beside each other and
//! beside the installation of more log, and a promotion takes the images over.
//!
//! The store notes what the log changed (`store::Repeated`). After a range the
//! images take that in under the installer lease, all of it as one step. While
//! more log is waiting, that happens only now and then: a page that changes in
//! every range is then looked at once. Until then the position that the standby
//! says it has repeated stays where it was, and whoever takes the lease, and
//! would so see the store itself, has the images follow first.
use crate::first::AT_ONCE;
use crate::spaces::{advance, image_or_none, Shared, Space};
use engine::Engine;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};
use store::{Csn, First, Repeated, SnapshotGuard};
use types::SqlError;

/// While the standby is behind, its images follow no more often than this.
const PAUSE_MS: u64 = 1000;
/// Then they take at most this part of the time.
const SHARE: u32 = 5;
/// How long the first image of a large database waits for the standby to have
/// all that the primary has. Until then the disk and the processor are busy.
const PATIENCE_MS: u64 = 10_000;

/// How long the images rest after they took `took` to follow.
fn pause(took: Duration) -> Duration { Duration::from_millis(PAUSE_MS).max(took.saturating_mul(SHARE)) }

/// Log that was repeated and isn't shown.
#[derive(Default)]
pub(super) struct Hidden {
    some: AtomicBool,
    more: Mutex<More>,
}

#[derive(Default)]
struct More {
    /// Whether it may have changed definitions.
    defined: bool,
    /// When the images followed last, and how long that took.
    last: Option<(Instant,Duration)>,
}

impl Hidden {
    fn lock(&self) -> MutexGuard<'_, More> { self.more.lock().unwrap_or_else(|e| e.into_inner()) }
}

impl Shared {
    /// A range was repeated. The caller has the lease.
    pub(super) fn repeated(&self, defined: bool, behind: bool) -> Result<(), SqlError> {
        let mut more = self.hidden.lock();
        more.defined |= defined;
        self.hidden.some.store(true,Ordering::Release);
        let wait = behind && more.last.map_or(false,|(at,took)| at.elapsed() < pause(took));
        drop(more);
        if wait { Ok(()) } else { self.show_log() }
    }

    /// Show what was held back if the standby has heard of no more log since.
    /// For a thread that calls this again and again.
    pub(super) fn show_late(&self) -> Result<(), SqlError> {
        if !self.hidden.some.load(Ordering::Acquire) { return Ok(()); }
        if self.hidden.lock().last.map_or(false,|(at,took)| at.elapsed() < pause(took)) { return Ok(()); }
        match self.gate.try_enter() { Some(_lease) => self.show_log(), None => Ok(()) }
    }

    /// Have definitions and images follow all log that was repeated. The
    /// caller has the lease. A database that can't follow is offline, and the
    /// first error is returned when the others are done.
    pub(super) fn show_log(&self) -> Result<(), SqlError> {
        if !self.hidden.some.swap(false,Ordering::AcqRel) { return Ok(()); }
        let begun = Instant::now();
        let defined = std::mem::take(&mut self.hidden.lock().defined);
        let shown = self.follow_all(defined);
        // Positions follow the rows, so that whoever waits for one finds them.
        self.node.shown(&self.store)?;
        self.hidden.lock().last = Some((begun,begun.elapsed()));
        shown
    }

    pub(super) fn follow_all(&self, defined: bool) -> Result<(), SqlError> {
        let mut changes = self.store.noted()?;
        let mut failed = None;
        for space in self.all() {
            let own = changes.remove(&space.oid).unwrap_or_default();
            if let Err(e) = self.follow(&space,own,defined) {
                space.lock().offline = true;
                failed.get_or_insert(e);
            }
        }
        if defined {
            let list = self.root.lock().schema.databases();
            if let Err(e) = self.sync(&list,false).and_then(|()| self.restore_prepared()) { failed.get_or_insert(e); }
        }
        self.take_notes()?;
        failed.map_or(Ok(()),Err)
    }

    /// Have the store note what images need, if there are any.
    pub(super) fn take_notes(&self) -> Result<(), SqlError> {
        if !self.node.standby() { return Ok(()); }
        self.store.note(self.all().iter().any(|space| { let root = space.lock(); root.image.is_some() || root.making.is_some() }))
    }

    /// Bring one database to where the store is. With `defined`, its
    /// definitions are read again, too.
    fn follow(&self, space: &Space, changes: Repeated, defined: bool) -> Result<(), SqlError> {
        if changes.is_empty() && !defined {
            // The store takes no notes for a database without an image. A
            // transaction that has none has to notice that others have committed.
            let mut root = space.lock();
            if root.image.is_none() && root.making.is_none() { root.csn = advance(root.csn)?; }
            return Ok(());
        }
        let mut db = space.lock().schema.session(space.store.clone(),self.node.clone());
        let new = if defined {
            db.reload()?;
            let schema = db.schema();
            let effects = Arc::new(schema.effects());
            Some((schema,effects))
        } else { None };
        let mut root = space.lock();
        let csn = advance(root.csn)?;
        let version = if defined { advance(root.version)? } else { root.version };
        let prior = root.image.clone();
        drop(root);
        let had = prior.is_some();
        let image = match prior {
            Some(prior) => {
                self.divide(space);
                image_or_none(self.next_image(space,prior,&changes,csn,version,db,defined))
            }
            None => None,
        };
        root = space.lock();
        root.csn = csn;
        if let Some(making) = &mut root.making { making.repeat(csn,changes,space.budget.limit() / 4); }
        if let Some((schema,effects)) = new {
            root.version = version;
            root.breaks = version;
            root.schema = schema;
            root.effects = effects;
            root.offline = false;
        }
        if had { root.attempted(&image,csn,false,space.budget.limit()); }
        root.image = image;
        space.locks.publish(root.image.clone());
        let lacks = root.image.is_none() && root.making.is_none() && csn >= root.retry && !root.offline;
        drop(root);
        if lacks && space.budget.total() != 0 { self.first_image(space)?; }
        Ok(())
    }

    /// The image that follows `prior`, or None if it is better read anew.
    fn next_image(&self, space: &Space, prior: SnapshotGuard, changes: &Repeated, csn: Csn, version: u64, mut db: Engine, defined: bool)
        -> Result<Option<SnapshotGuard>, SqlError> {
        let built = (|| {
            let Some(mut first) = First::after(&prior,&space.budget) else { return Ok(None) };
            first.repeat(&space.store,changes)?;
            if !defined {
                match first.next(&space.store,csn,version)? {
                    Ok(image) => return Ok(Some(image)),
                    Err(rest) => first = rest,
                }
            }
            first.renew(&space.store)?;
            // All others would wait while that much is read.
            if first.left(&space.store)? > AT_ONCE { return Ok(None); }
            let first = first.finish(&space.store)?;
            db.begin_batch()?;
            let image = db.candidate(Some(&first),&space.budget,csn,version);
            db.end_batch(true)?;
            image
        })();
        let mut image = match built {
            // No room: that is no error.
            Err(e) if e.code == "53200" => None,
            built => built?,
        };
        if let Some(view) = &mut image { view.seal(self.store.position()?)?; }
        Ok(image)
    }

    /// Wait until the standby has what the primary has, but not for ever.
    pub(super) fn calm<F: Fn() -> Result<(), SqlError>>(&self, check: F) -> Result<(), SqlError> {
        let begun = Instant::now();
        while self.node.standby() && !self.node.level() && begun.elapsed() < Duration::from_millis(PATIENCE_MS) {
            check()?;
            std::thread::sleep(Duration::from_millis(10));
        }
        Ok(())
    }
}
