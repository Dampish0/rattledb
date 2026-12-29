//! Tells whoever reads a file beside those who write to it whether what it has
//! read is still what the file has. Each write raises a number that its page
//! shares with its neighbours and, by chance, with some others. That one more
//! page than necessary counts as changed does no harm.

use std::sync::atomic::{AtomicU64, Ordering};

/// So many neighbours share a number.
const NEAR: u32 = 32;

/// There are so many numbers, whatever the size of the files. They take 64 kB.
const SLOTS: usize = 8192;

/// The lower bits count the writes that go on, the others those that began.
const GOING: u64 = 0xffff;
const BEGUN: u64 = GOING + 1;

pub(crate) struct Changes {
    slots: Vec<AtomicU64>,
    /// How often a file was made or dropped: a number can come again.
    files: AtomicU64,
}

/// What the numbers of a run of pages were.
pub(crate) struct Noted {
    group: u32,
    /// None where a write went on.
    values: Vec<Option<u64>>,
    files: u64,
}

impl Changes {
    pub fn new() -> Changes {
        let mut slots = Vec::new();
        slots.resize_with(SLOTS, AtomicU64::default);
        Changes { slots, files: AtomicU64::new(0) }
    }

    fn slot(&self, rel: u32, group: u32) -> Option<&AtomicU64> {
        let place = u64::from(rel).wrapping_mul(0x9E37_79B9).wrapping_add(u64::from(group));
        self.slots.get((place as usize).checked_rem(self.slots.len())?)
    }

    /// The pages from `first` to `last` are about to be written.
    pub fn begin(&self, rel: u32, first: u32, last: u32) {
        for group in first / NEAR..=last / NEAR {
            if let Some(slot) = self.slot(rel, group) { slot.fetch_add(BEGUN | 1, Ordering::SeqCst); }
        }
    }

    /// They have been, or it has failed.
    pub fn end(&self, rel: u32, first: u32, last: u32) {
        for group in first / NEAR..=last / NEAR {
            if let Some(slot) = self.slot(rel, group) { slot.fetch_sub(1, Ordering::SeqCst); }
        }
    }

    /// There is another file with a number, or none any more.
    pub fn file(&self) { self.files.fetch_add(1, Ordering::SeqCst); }

    /// Before `count` pages are read from `first` on.
    pub fn note(&self, rel: u32, first: u32, count: u32) -> Noted {
        let files = self.files.load(Ordering::SeqCst);
        let mut values = Vec::new();
        for group in first / NEAR..=first.saturating_add(count.saturating_sub(1)) / NEAR {
            let value = self.slot(rel, group).map(|slot| slot.load(Ordering::SeqCst));
            values.push(value.filter(|v| v & GOING == 0));
        }
        Noted { group: first / NEAR, values, files }
    }

    /// Whether nobody has written to page `n` since that.
    pub fn same(&self, noted: &Noted, rel: u32, n: u32) -> bool {
        let group = n / NEAR;
        let before = group.checked_sub(noted.group).and_then(|i| noted.values.get(i as usize)).copied().flatten();
        before.is_some() && self.files.load(Ordering::SeqCst) == noted.files
            && self.slot(rel, group).map(|slot| slot.load(Ordering::SeqCst)) == before
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_write_before_during_or_after() {
        let changes = Changes::new();
        let noted = changes.note(7, 10, 100);
        assert!((10..110).all(|n| changes.same(&noted, 7, n)));
        // Not among those that were asked about.
        assert!(!changes.same(&noted, 7, 128) && !changes.same(&changes.note(7, 64, 32), 7, 63));
        changes.begin(7, 40, 40);
        assert!(!changes.same(&noted, 7, 33) && changes.same(&noted, 7, 31) && changes.same(&noted, 7, 64));
        // While the write goes on nobody can tell what a read finds.
        let during = changes.note(7, 32, 64);
        assert!(!changes.same(&during, 7, 40) && changes.same(&during, 7, 70));
        changes.end(7, 40, 40);
        assert!(!changes.same(&during, 7, 40) && !changes.same(&noted, 7, 40));
        let after = changes.note(7, 32, 64);
        assert!(changes.same(&after, 7, 40));
        changes.begin(7, 30, 64);
        changes.end(7, 30, 64);
        assert!([32, 64].iter().all(|n| !changes.same(&after, 7, *n)));
        let after = changes.note(7, 0, 1);
        changes.file();
        assert!(!changes.same(&after, 7, 0));
    }
}
