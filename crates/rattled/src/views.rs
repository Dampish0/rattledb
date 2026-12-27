//! What a query needs of the published state, once more for each few
//! sessions. Every statement of a database would otherwise queue for the one
//! lock on what is published, and a thread that loses its processor while it
//! has that lock stops them all.
//!
//! A view only repeats what is published. It is made and cleared under that
//! lock, and it counts only as long as the turn is the one it was made in, so
//! a query never finds anything older than what the lock would have shown.
use crate::spaces::Root;
use crate::verdicts::Verdicts;
use engine::Effects;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use store::SnapshotGuard;

/// How many groups the sessions are divided into.
const SHELVES: usize = 32;

struct View {
    turn: u64,
    version: u64,
    cluster: u64,
    effects: Arc<Effects>,
    image: SnapshotGuard,
}

#[derive(Default)]
struct Held {
    /// The turn in which a query last looked for a view and found none.
    missed: u64,
    view: Option<View>,
}

#[derive(Default)]
struct Shelf {
    held: Mutex<Held>,
    /// Two groups don't share a cache line, nor two lines next to each other.
    _apart: [u64; 13],
}

impl Shelf {
    fn lock(&self) -> MutexGuard<'_, Held> { self.held.lock().unwrap_or_else(|e| e.into_inner()) }
}

pub(super) struct Views {
    shelves: Vec<Shelf>,
    /// Whether there may be a view, so that commits needn't look for them
    /// where nobody reads in between.
    filled: AtomicBool,
}

impl Views {
    pub(super) fn new() -> Views {
        let mut shelves = Vec::new();
        shelves.resize_with(SHELVES, Shelf::default);
        Views { shelves, filled: AtomicBool::new(false) }
    }

    fn shelf(&self, pid: u32) -> Option<&Shelf> { self.shelves.get(pid as usize % SHELVES) }

    /// The image for a query of `pid`, if there is a view of this turn, the
    /// session has its definitions, and they decided its verdicts.
    pub(super) fn find(&self, pid: u32, turn: u64, (version, cluster): (u64, u64), verdicts: &Verdicts) -> Option<SnapshotGuard> {
        let held = self.shelf(pid)?.lock();
        let view = held.view.as_ref()?;
        if view.turn != turn || view.version != version || view.cluster != cluster || !verdicts.by(&view.effects) { return None; }
        Some(view.image.clone())
    }

    /// The image, if there is a view of this turn with these definitions, for
    /// a statement that is known to only read.
    pub(super) fn image(&self, pid: u32, turn: u64, (version, cluster): (u64, u64)) -> Option<SnapshotGuard> {
        let held = self.shelf(pid)?.lock();
        let view = held.view.as_ref().filter(|v| v.turn == turn && v.version == version && v.cluster == cluster)?;
        Some(view.image.clone())
    }

    /// Make a view of `root` for the sessions beside `pid`, from the second
    /// time on that one of them asks in the same turn: where commits follow
    /// each other closely, it would be cleared before anyone used it.
    pub(super) fn keep(&self, pid: u32, root: &Root<'_>) {
        let (Some(shelf), Some(image)) = (self.shelf(pid), root.image.as_ref()) else { return; };
        let turn = root.turn();
        let mut held = shelf.lock();
        if held.missed != turn {
            held.missed = turn;
            return;
        }
        held.view = Some(View { turn, version: root.version, cluster: root.cluster, effects: root.effects.clone(), image: image.clone() });
        drop(held);
        self.filled.store(true, Ordering::Release);
    }

    /// Something else is published now, while the lock on it is still held.
    /// The views go at once, so that they don't keep the memory of an old image.
    pub(super) fn clear(&self) {
        if !self.filled.load(Ordering::Acquire) { return; }
        self.filled.store(false, Ordering::Release);
        for shelf in &self.shelves {
            let old = shelf.lock().view.take();
            drop(old);
        }
    }
}
