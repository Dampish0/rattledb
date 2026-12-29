//! How much the server may load in the background. Nobody knows beforehand what
//! a disk does with long reads beside short ones, so it is tried out, again and
//! again. For a moment nothing is loaded, then something is, and what a page
//! took that somebody waited for is compared, as is what the log's syncs took.
//!
//! **Nobody gets less than without the loader.** If two of three pages would have
//! been read, but were loaded, the third may take three times as long, and those
//! who wait are as fast as if they had to read all three. So what was loaded pays
//! for loading more, and the more is here, the faster comes the rest. Pages that
//! were asked for before don't count, as they would be here anyway. To begin with
//! the loader borrows a little, for the indexes: once those are here, one of the
//! two reads for a row is spared, and half of the disk is free. If what it brings
//! isn't asked for, it doesn't get more for long.
//! Loading at three times the wait from the start would fill memory a quarter
//! sooner, and gain 3 % over ten minutes, but at a third of the speed meanwhile.

/// How often somebody waited, how long together, and the sum of the squares of
/// that, all in microseconds. Differences are right even when it overflows.
#[derive(Clone, Copy, Default, Debug, PartialEq)]
pub(crate) struct Sum { pub count: u64, pub us: u64, pub squares: u64 }

impl Sum {
    fn since(self, before: Sum) -> Sum {
        Sum { count: self.count.wrapping_sub(before.count), us: self.us.wrapping_sub(before.us), squares: self.squares.wrapping_sub(before.squares) }
    }

    fn and(self, other: Sum) -> Sum {
        Sum { count: self.count.saturating_add(other.count), us: self.us.saturating_add(other.us), squares: self.squares.saturating_add(other.squares) }
    }

    /// Older numbers count less, but a few are better than none.
    fn less(self) -> Sum { if self.count < 4 * ENOUGH { self } else { Sum { count: self.count / 4, us: self.us / 4, squares: self.squares / 4 } } }

    pub fn mean(self) -> u64 { self.us.checked_div(self.count).unwrap_or(0) }

    /// The variance of the mean, as a share of its square.
    fn doubt(self) -> f64 {
        let (n, mean) = (self.count.max(1) as f64, self.mean().max(1) as f64);
        ((self.squares as f64 / n / (mean * mean)) - 1.0).max(0.0) / n
    }
}

/// What was seen in one stretch of time: pages that somebody waited for the
/// disk for, syncs of the log, and pages that needn't be read as they had been loaded.
#[derive(Clone, Copy, Default, Debug, PartialEq)]
pub(crate) struct Seen { pub misses: Sum, pub syncs: Sum, pub spared: u64 }

impl Seen {
    pub fn since(self, before: Seen) -> Seen { Seen { misses: self.misses.since(before.misses), syncs: self.syncs.since(before.syncs), spared: self.spared.wrapping_sub(before.spared) } }
    fn and(self, other: Seen) -> Seen { Seen { misses: self.misses.and(other.misses), syncs: self.syncs.and(other.syncs), spared: self.spared.saturating_add(other.spared) } }
    fn less(self) -> Seen { Seen { misses: self.misses.less(), syncs: self.syncs.less(), spared: self.spared } }

    /// How long a read may take now, in percent of what it takes without
    /// loading, so that those who wait keep a part of what they are spared.
    fn even(self) -> f64 { 100.0 + SHARED * self.spared as f64 / self.misses.count.max(1) as f64 }
}

/// At most so many pieces of 256 kB are on their way, 64 MB.
pub(crate) const MOST: usize = 256;
/// The first try. If that is far too much, the first stretch shows it.
const FIRST: usize = 8;

/// So much longer than without loading may a read of a page take in any case, in
/// percent, and at most.
const LEND: f64 = 112.0;
const LONGER: f64 = 300.0;
/// So much of what loading spares, in percent, may loading more take.
const SHARED: f64 = 80.0;
/// More than what it spares is lent for so many stretches. Then nothing is
/// loaded for so many, and half as much is lent again.
const LOAN: u32 = 48;
const PAUSE: u32 = 192;
/// But no read should take longer than a second. The slowest take about three
/// times as long as the mean, which may be so long, in microseconds.
const SLOWEST: f64 = 330_000.0;
/// So much longer may the sync of a commit take where those who commit miss
/// few pages: they get nothing back.
const SYNCS: f64 = 150.0;
/// Below this, in percent, a disk is as good as idle.
const LEAST: f64 = 110.0;
/// What is allowed is met if it is off by less than such a share.
const NEAR: f64 = 0.15;
/// A mean of fewer than this says nothing.
const ENOUGH: u64 = 16;

/// So many stretches with loading follow one without: at first, and later.
const SHORT: u32 = 4;
const LONG: u32 = 16;
/// If even one piece at a time is too much, so many are left out.
const REST: u32 = 8;

pub(crate) struct Pace {
    /// How many pieces on their way are thought right.
    depth: usize,
    /// What was seen without loading, the latest counting most, and with it
    /// since `depth` is what it is.
    without: Seen,
    with: Seen,
    /// So many stretches are to come until the next one without loading, and
    /// how many there will be then.
    left: u32,
    next: u32,
    /// For so many stretches more was lent than came back.
    lent: u32,
    /// The stretch that ends was one without loading.
    quiet: bool,
}

/// How long one takes with loading in percent of without, and how far off that
/// may be: twice the deviation, as those who wait in one queue wait alike. None
/// if too few waited to say so.
fn ratio(without: Sum, with: Sum) -> Option<(f64, f64)> {
    // A few who waited very long are enough to say so.
    if without.count < ENOUGH || with.count < ENOUGH && (with.mean() as f64) < SLOWEST { return None; }
    let percent = with.mean() as f64 * 100.0 / without.mean().max(1) as f64;
    Some((percent, 2.0 * percent * (without.doubt() + with.doubt()).sqrt()))
}

impl Pace {
    pub fn new() -> Pace {
        Pace { depth: FIRST, without: Seen::default(), with: Seen::default(), left: SHORT, next: SHORT, lent: 0, quiet: true }
    }

    /// Nothing is loaded any more, whatever the last plan was.
    pub fn pause(&mut self) {
        self.without = Seen::default();
        self.with = Seen::default();
        self.next = SHORT;
        self.quiet = true;
    }

    /// What was seen while the last plan held, which was to load nothing at
    /// first. Returns how many pieces may be on their way now, `most` at most.
    pub fn step(&mut self, seen: Seen, most: usize) -> usize {
        self.depth = self.depth.min(most);
        if self.quiet {
            self.quiet = false;
            self.without = self.without.less().and(seen);
            self.with = Seen::default();
            self.left = self.next;
            self.next = LONG;
            // One more try after a rest.
            self.depth = self.depth.max(1);
            return self.depth;
        }
        self.with = self.with.and(seen);
        self.left = self.left.saturating_sub(1);
        // Nothing is loaded in a rest, so there is nothing to judge.
        if self.depth > 0 {
            let even = seen.even();
            let paid = seen.spared as f64 * 100.0 >= seen.misses.count as f64 * (LEND - 100.0);
            self.lent = if !paid { self.lent.saturating_add(1) } else { self.lent.saturating_sub(1) };
            if self.lent >= LOAN && seen.misses.count > 0 {
                self.lent = LOAN / 2;
                self.left = PAUSE;
                self.depth = 0;
                return 0;
            }
            self.judge(even.clamp(LEND, LONGER), most);
        }
        if self.left == 0 {
            self.quiet = true;
            return 0;
        }
        self.depth
    }

    /// How much of what is allowed is used up by what loading costs now, 1.0
    /// being all of it, and how far off that may be. None if nobody waited.
    fn used(&self, longer: f64) -> Option<(f64, f64)> {
        let misses = longer.min(SLOWEST * 100.0 / self.without.misses.mean().max(1) as f64).max(LEAST);
        // Who waits more for the log than for pages has little use for them.
        let syncs = if self.with.syncs.us > self.with.misses.us { longer.min(SYNCS) } else { longer }.max(LEAST);
        let share = |limit: f64, without: Sum, with: Sum| ratio(without, with).map(|(p, off)| ((p - 100.0) / (limit - 100.0), off / (limit - 100.0)));
        match (share(misses, self.without.misses, self.with.misses), share(syncs, self.without.syncs, self.with.syncs)) {
            (Some(a), Some(b)) => Some(if a.0 >= b.0 { a } else { b }),
            (a, b) => a.or(b),
        }
    }

    /// In one queue the wait grows by as much for each piece in it, so that
    /// says at once how many are right. At most four times as many as before,
    /// as other disks may do otherwise.
    fn judge(&mut self, longer: f64, most: usize) {
        let depth = match self.used(longer) {
            Some((used, off)) if (used - 1.0).abs() <= NEAR.max(off) => return,
            // A single piece costs next to nothing, or a lot.
            Some((used, _)) if self.depth == 1 && used > 1.0 && used < 4.0 => return,
            Some((used, _)) => {
                // The disk itself may have become slower, so look at it again.
                if used > 2.0 { self.left = self.left.min(1); }
                ((self.depth as f64 / used.max(0.25)) as usize).max(self.depth / 4)
            }
            // Somebody waited, but there is nothing to compare that with yet.
            None if self.with.misses.count.max(self.with.syncs.count) >= ENOUGH => { self.left = 0; return; }
            // The next stretches tell more.
            None if self.with.misses.count.max(self.with.syncs.count) > 0 => return,
            None => self.depth.saturating_mul(2),
        };
        if depth == 0 { self.left = REST; }
        self.depth = depth.min(most);
        self.with = Seen::default();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A disk with one queue, by how many turns a piece takes in it, with
    /// clients that wait. In half a second it does `turns`. A sync takes 2 ms
    /// and so much longer for each piece on its way. `here` is the share of
    /// pages that needn't be read.
    #[derive(Clone, Copy)]
    struct Disk { turns: u64, long: f64, clients: u64, sync: f64, here: f64 }

    impl Disk {
        fn serve(&self, depth: usize) -> (Seen, u64) {
            let depth = depth as f64;
            let rounds = self.turns as f64 / (self.clients as f64 + depth * self.long);
            let misses = (rounds * self.clients as f64) as u64;
            let us = (500_000.0 / rounds) as u64;
            let syncs = if self.sync > 0.0 { 100 } else { 0 };
            let sum = |count: u64, us: u64| Sum { count, us: count * us, squares: count * us * us };
            let asked = if self.clients == 0 { 1000.0 } else { misses as f64 / (1.0 - self.here) };
            let spared = (asked * self.here) as u64;
            (Seen { misses: sum(misses, us), syncs: sum(syncs, (2000.0 * (1.0 + self.sync * depth)) as u64), spared }, (rounds * depth * 32.0) as u64)
        }

        /// Pages asked for and loaded beside that in so many steps, and how many pieces were right at the end.
        fn run(&self, pace: &mut Pace, steps: usize) -> (u64, u64, usize) {
            let mut depth = 0;
            let (mut asked, mut loaded) = (0, 0);
            for _ in 0..steps {
                let (seen, more) = self.serve(depth);
                asked += seen.misses.count + seen.spared;
                loaded += more;
                depth = pace.step(seen, MOST);
            }
            (asked, loaded, pace.depth)
        }
    }

    const CLOUD: Disk = Disk { turns: 450, long: 0.8, clients: 64, sync: 0.0, here: 0.0 };

    /// Each client waits for as much longer as it misses less.
    #[test]
    fn one_queue() {
        for (here, least, most) in [(0.12, 7, 13), (0.5, 50, 80), (0.6, 80, 115), (0.9, 135, 190)] {
            let (asked, loaded, depth) = Disk { here, ..CLOUD }.run(&mut Pace::new(), 60);
            assert!((least..=most).contains(&depth), "{} for {}", depth, here);
            assert!(asked * 100 > 450 * 60 * 96 && loaded > 0, "{} for {}", asked, here);
        }
        // One client is in nobody's way but the loader's.
        let (_, _, depth) = Disk { clients: 1, here: 0.8, ..CLOUD }.run(&mut Pace::new(), 60);
        assert!((1..=3).contains(&depth), "{}", depth);
    }

    /// A whole course: 1.6 million pages, of which half of what is asked for
    /// are the first eighth. Nobody gets much less than without loading at any
    /// time, and it is over in two minutes.
    #[test]
    fn from_cold_to_full() {
        const PAGES: f64 = 1_600_000.0;
        let mut pace = Pace::new();
        let (mut depth, mut have, mut steps) = (0, 0.0, 0);
        while have < PAGES * 0.95 {
            let index = (have / PAGES * 8.0).min(1.0);
            let table = ((have - PAGES / 8.0) / (PAGES * 7.0 / 8.0)).max(0.0);
            let (seen, loaded) = Disk { here: (index + table) / 2.0, ..CLOUD }.serve(depth);
            let asked = seen.misses.count + seen.spared;
            assert!(asked >= if have < PAGES / 32.0 { 390 } else { 440 }, "{} in {} with {}", asked, steps, depth);
            have += loaded as f64;
            depth = pace.step(seen, MOST);
            steps += 1;
        }
        assert!(steps < 240, "{}", steps);
    }

    /// What nobody asks for costs little, and less with time.
    #[test]
    fn what_nobody_wants() {
        let mut pace = Pace::new();
        let (first, _, _) = CLOUD.run(&mut pace, 100);
        let (then, loaded, _) = CLOUD.run(&mut pace, 1000);
        assert!(first * 100 > 450 * 100 * 92 && then * 100 > 450 * 1000 * 97 && loaded > 0, "{} {} {}", first, then, loaded);
    }

    /// A slow disk has a queue of a third of a second already.
    #[test]
    fn nobody_waits_for_long() {
        let (_, _, depth) = Disk { turns: 100, here: 0.9, ..CLOUD }.run(&mut Pace::new(), 60);
        assert!(depth <= 9, "{}", depth);
        // A piece as long as many pages: only now and then one.
        let disk = Disk { long: 400.0, here: 0.5, ..CLOUD };
        let (asked, loaded, depth) = disk.run(&mut Pace::new(), 200);
        assert!(depth <= 1 && loaded > 0 && asked * 2 > 450 * 200, "{} {} {}", depth, loaded, asked);
    }

    /// Others take the disk for some seconds: that isn't the loader's doing for
    /// longer than it lasts.
    #[test]
    fn after_a_slow_moment() {
        let disk = Disk { here: 0.5, ..CLOUD };
        for slow in [1, 3, 10, 40] {
            let mut pace = Pace::new();
            disk.run(&mut pace, 20);
            Disk { turns: 40, ..disk }.run(&mut pace, slow);
            let (_, loaded, depth) = disk.run(&mut pace, 40);
            assert!((50..=80).contains(&depth) && loaded > 450 * 40 * 32 / 5, "{} {} after {}", depth, loaded, slow);
        }
    }

    /// Those who commit and miss little lose little. If they miss much, it is
    /// worth more to them.
    #[test]
    fn syncs_of_those_who_miss_nothing() {
        let quick = Disk { turns: 40_000, clients: 0, sync: 0.05, long: 1.0, here: 1.0 };
        let depth = quick.run(&mut Pace::new(), 60).2;
        assert!((8..=12).contains(&depth), "{}", depth);
        assert!(Disk { sync: 0.01, here: 0.9, ..CLOUD }.run(&mut Pace::new(), 60).2 > 120);
    }

    #[test]
    fn nobody_waits() {
        let mut pace = Pace::new();
        let mut most = 0;
        for _ in 0..12 { most = most.max(pace.step(Seen::default(), MOST)); }
        assert!(most == MOST);
        assert!((0..12).all(|_| pace.step(Seen::default(), 9) <= 9));
    }

    /// Waits that scatter a lot, as those for syncs do, don't end the loading
    /// if they are the same with and without.
    #[test]
    fn chance_decides_little() {
        let mut dice = crate::pack::tests::Dice(11);
        let mut pace = Pace::new();
        let (mut depth, mut steps) = (0, 0);
        for i in 0..400 {
            let mut seen = Seen::default();
            for _ in 0..20 {
                let us = [1500, 2500, 9000][dice.roll(3)] + dice.roll(1000) as u64;
                seen.syncs = seen.syncs.and(Sum { count: 1, us, squares: us * us });
            }
            let plan = pace.step(seen, MOST);
            if i > 40 && plan > 0 { depth += plan; steps += 1; }
        }
        assert!(depth > MOST / 2 * steps && steps > 200, "{} in {}", depth, steps);
    }
}
