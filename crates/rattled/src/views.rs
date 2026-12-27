//! What a statement needs of the published state, once more for each few
//! sessions. Every statement of a database would otherwise queue for the one
//! lock on what is published, and a thread that loses its processor while it
//! has that lock stops them all.
//!
//! A view only repeats what is published. It is made and cleared under that
//! lock, and it counts only as long as the turn is the one it was made in, so
//! a statement never finds anything older than what the lock would have shown.
use crate::spaces::{Published, Root};
use crate::verdicts::Verdicts;
use engine::Effects;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use store::SnapshotGuard;

/// How many groups the sessions are divided into. Each commit makes the views
/// anew, so more of them would cost it more than they save the others.
const SHELVES: usize = 8;

/// For how many turns a view is made anew after somebody has looked for one.
const TURNS: usize = 4;

pub(super) struct View {
    turn: u64,
    version: u64,
    cluster: u64,
    effects: Arc<Effects>,
    /// Counted here once more, so that sessions of different groups don't all
    /// write the one count of the image.
    image: Arc<SnapshotGuard>,
}

impl View {
    fn new(root: &Published, turn: u64) -> Option<View> {
        if root.offline { return None; }
        let image = Arc::new(root.image.clone()?);
        Some(View { turn, version: root.version, cluster: root.cluster, effects: root.effects.clone(), image })
    }

    fn is(&self, turn: u64, (version, cluster): (u64, u64)) -> bool {
        self.turn == turn && self.version == version && self.cluster == cluster
    }
}

#[derive(Default)]
struct Shelf {
    view: Mutex<Option<View>>,
    /// For how many more turns there will be a view.
    wanted: AtomicUsize,
    /// Whether there may be one, so that commits needn't look for it where
    /// nobody reads in between.
    filled: AtomicBool,
    /// Two groups don't share a cache line, nor two lines next to each other.
    _apart: [u64; 12],
}

impl Shelf {
    fn lock(&self) -> MutexGuard<'_, Option<View>> { self.view.lock().unwrap_or_else(|e| e.into_inner()) }

    /// Somebody looks for a view. All of them write this, so only if it changes.
    fn want(&self) {
        if self.wanted.load(Ordering::Relaxed) != TURNS { self.wanted.store(TURNS, Ordering::Relaxed); }
    }
}

pub(super) struct Views {
    shelves: Vec<Shelf>,
}

impl Views {
    pub(super) fn new() -> Views {
        let mut shelves = Vec::new();
        shelves.resize_with(SHELVES, Shelf::default);
        Views { shelves }
    }

    fn shelf(&self, pid: u32) -> Option<&Shelf> { self.shelves.get(pid as usize % SHELVES) }

    /// The image for a statement of `pid`, if there is a view of this turn, the
    /// session has its definitions, and they decided its verdicts.
    pub(super) fn find(&self, pid: u32, turn: u64, of: (u64, u64), verdicts: &Verdicts) -> Option<SnapshotGuard> {
        let shelf = self.shelf(pid)?;
        shelf.want();
        let held = shelf.lock();
        let view = held.as_ref().filter(|v| v.is(turn, of) && verdicts.by(&v.effects))?;
        Some(SnapshotGuard::clone(&view.image))
    }

    /// The image, if there is a view of this turn with these definitions, for
    /// a statement whose verdict doesn't matter or is known.
    pub(super) fn image(&self, pid: u32, turn: u64, of: (u64, u64)) -> Option<Arc<SnapshotGuard>> {
        let shelf = self.shelf(pid)?;
        shelf.want();
        let held = shelf.lock();
        let view = held.as_ref().filter(|v| v.is(turn, of))?;
        Some(view.image.clone())
    }

    /// The generations of the definitions, if there is a view of this turn.
    pub(super) fn generation(&self, pid: u32, turn: u64) -> Option<(u64, u64)> {
        let shelf = self.shelf(pid)?;
        shelf.want();
        let held = shelf.lock();
        let view = held.as_ref().filter(|v| v.turn == turn)?;
        Some((view.version, view.cluster))
    }

    /// Make a view of `root` for the sessions beside `pid`, which has looked
    /// for one and found none.
    pub(super) fn keep(&self, pid: u32, root: &Root<'_>) {
        let Some(shelf) = self.shelf(pid) else { return; };
        let Some(view) = View::new(root, root.turn()) else { return; };
        shelf.filled.store(true, Ordering::Relaxed);
        let old = shelf.lock().replace(view);
        drop(old);
    }

    /// `root` is published from now on, as of `turn`, and its lock is still
    /// held. The views that somebody uses are made anew, and the others go, so
    /// that they don't keep the memory of an old image. Returns the old ones,
    /// which may take a while to free.
    pub(super) fn show(&self, root: &Published, turn: u64) -> Vec<View> {
        let mut gone = Vec::new();
        for shelf in &self.shelves {
            let wanted = shelf.wanted.load(Ordering::Relaxed);
            if wanted == 0 && !shelf.filled.load(Ordering::Relaxed) { continue; }
            let view = if wanted == 0 { None } else {
                shelf.wanted.store(wanted.saturating_sub(1), Ordering::Relaxed);
                View::new(root, turn)
            };
            shelf.filled.store(view.is_some(), Ordering::Relaxed);
            let old = std::mem::replace(&mut *shelf.lock(), view);
            if let Some(old) = old { gone.push(old); }
        }
        gone
    }
}
