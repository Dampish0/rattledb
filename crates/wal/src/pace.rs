//! When the next sync of the log begins, if others are still at work.
//!
//! With one sync at a time, whoever commits during one waits for the rest of
//! it and then for its own, so nearly twice as long as the disk needs. Many
//! disks do several at once as fast as one. There the next one begins a
//! fraction of a sync after the last, which still collects many commits. Other
//! disks do them one after the other, and more of them only make each slower.
//! Which kind it is shows in how long they take, so both ways are tried again
//! from time to time.
use std::time::Duration;

/// So many syncs may be at work.
const MOST: usize = 8;
/// They begin this part of a sync apart.
const SHARE: u64 = 4;
/// A disk that is faster than this (in ns) gets one at a time: waiting for one
/// costs less than doing more of them.
const QUICK: u64 = 200_000;
/// Of so many syncs, the first `TRIES` may overlap in any case, and as many in
/// the middle may not.
const ROUND: u32 = 256;
const TRIES: u32 = 8;

/// What whoever writes next has to do before that.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Step {
    Go,
    /// Collect more, for this long at most.
    Pause(Duration),
    /// Wait until a sync is done.
    Queue,
}

/// How long syncs take on average, in ns; 0 if not known yet.
#[derive(Default)]
pub(crate) struct Pace {
    /// One that had the disk to itself.
    alone: u64,
    /// One that others were at work beside, at least for a part of it.
    beside: u64,
    turns: u32,
}

/// An average that follows the last few. A single slow one hardly counts.
fn follow(old: u64, new: u64) -> u64 {
    if old == 0 { return new.max(1); }
    let new = new.min(old.saturating_mul(4));
    (old.saturating_mul(7).saturating_add(new) / 8).max(1)
}

impl Pace {
    /// Whether the next sync may begin while others are at work.
    pub(crate) fn overlaps(&self) -> bool {
        if self.quick() { return false; }
        let turn = self.turns % ROUND;
        if turn < TRIES { return true; }
        if turn >= ROUND / 2 && turn < ROUND / 2 + TRIES { return false; }
        // Waiting for one's turn costs about half a sync more.
        self.alone == 0 || self.beside == 0 || self.beside <= self.alone.saturating_add(self.alone / 2)
    }

    /// Whether a sync takes so little time that hardly anybody commits during
    /// it, or it isn't known yet.
    pub(crate) fn quick(&self) -> bool { self.alone < QUICK }

    /// `flying` syncs are at work, and the last of them began `ago`.
    pub(crate) fn step(&self, flying: usize, ago: Duration) -> Step {
        if flying == 0 { return Step::Go; }
        if flying >= MOST || !self.overlaps() { return Step::Queue; }
        match Duration::from_nanos(self.alone / SHARE).checked_sub(ago) {
            Some(rest) if rest > Duration::ZERO => Step::Pause(rest),
            _ => Step::Go,
        }
    }

    /// A sync took this long.
    pub(crate) fn note(&mut self, alone: bool, took: Duration) {
        self.turns = self.turns.wrapping_add(1);
        let took = u64::try_from(took.as_nanos()).unwrap_or(u64::MAX);
        if alone { self.alone = follow(self.alone, took); } else { self.beside = follow(self.beside, took); }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ms() -> Duration { Duration::from_millis(1) }

    fn pace(alone: u64, beside: u64) -> Pace { Pace { alone, beside, turns: TRIES } }

    #[test]
    fn a_disk_that_does_several_gets_several() {
        let p = pace(4_000_000, 4_400_000);
        assert!(p.step(0, Duration::ZERO) == Step::Go);
        assert!(p.step(1, Duration::ZERO) == Step::Pause(ms()));
        assert!(p.step(3, ms()) == Step::Go);
        assert!(p.step(MOST, ms()) == Step::Queue);
        // Too fast for that to matter.
        assert!(pace(50_000, 60_000).step(1, ms()) == Step::Queue);
    }

    #[test]
    fn a_disk_that_does_one_gets_one_but_for_a_few_tries() {
        let mut p = pace(4_000_000, 8_000_000);
        assert!(p.step(1, ms()) == Step::Queue && p.step(0, ms()) == Step::Go);
        p.turns = ROUND;
        assert!(p.step(1, ms()) == Step::Go);
        // And the other way round.
        let mut p = pace(4_000_000, 4_000_000);
        p.turns = ROUND / 2;
        assert!(p.step(1, ms()) == Step::Queue);
    }

    #[test]
    fn averages_follow_the_disk() {
        let mut p = Pace::default();
        for _ in 0..TRIES { p.note(true, ms()); }
        assert!(p.alone == 1_000_000 && p.beside == 0);
        p.note(true, ms().saturating_mul(1000));
        assert!(p.alone == 1_375_000);
        for _ in 0..40 { p.note(false, ms().saturating_mul(3)); }
        assert!(p.step(1, ms()) == Step::Queue);
    }
}
