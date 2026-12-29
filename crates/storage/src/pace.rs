//! How much the server may load in the background. Nobody knows beforehand what
//! a disk does with a long read beside short ones: one that counts requests
//! serves both at the same price, another takes as long as for the bytes. So it
//! is tried out, again and again. For a moment nothing is loaded, then
//! something is, and what a page took that somebody waited for is compared, as
//! is what the log's syncs took. Whoever waits may lose a little of that for a
//! while, as each long read spares many short ones later.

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

    fn less(self) -> Sum { Sum { count: self.count / 8 * 7, us: self.us / 8 * 7, squares: self.squares / 8 * 7 } }

    pub fn mean(self) -> u64 { self.us.checked_div(self.count).unwrap_or(0) }

    /// The variance of the mean, as a share of its square.
    fn doubt(self) -> f64 {
        let (n, mean) = (self.count.max(1) as f64, self.mean().max(1) as f64);
        ((self.squares as f64 / n / (mean * mean)) - 1.0).max(0.0) / n
    }
}

/// What was seen in one stretch of time: pages that somebody waited for the
/// disk for, and syncs of the log.
#[derive(Clone, Copy, Default, Debug, PartialEq)]
pub(crate) struct Seen { pub misses: Sum, pub syncs: Sum }

impl Seen {
    pub fn since(self, before: Seen) -> Seen { Seen { misses: self.misses.since(before.misses), syncs: self.syncs.since(before.syncs) } }
    fn and(self, other: Seen) -> Seen { Seen { misses: self.misses.and(other.misses), syncs: self.syncs.and(other.syncs) } }
    fn less(self) -> Seen { Seen { misses: self.misses.less(), syncs: self.syncs.less() } }
    fn some(self) -> bool { self.misses.count.max(self.syncs.count) >= ENOUGH }
}

/// What to do in the next one.
#[derive(Clone, Copy, Default, Debug, PartialEq)]
pub(crate) struct Plan {
    /// So many pieces are on their way at a time.
    pub depth: usize,
    /// Whoever needs a page reads its neighbours with it.
    pub around: bool,
}

/// At most so many pieces of 256 kB are on their way, 16 MB.
pub(crate) const MOST: usize = 64;
/// The first try. If that is far too much, a quarter of a second shows it.
const FIRST: usize = 16;

/// In percent of what it took while nothing was loaded: up to the first number
/// more may be loaded, and above the second less has to be.
const MORE: f64 = 107.0;
const LESS: f64 = 100.0 + SHARE;
const SHARE: f64 = 12.0;
/// Those who wait for a page may get so much of the speed that they would have
/// with nothing in memory, in percent. What is loaded pays that back: with a
/// quarter of all pages here they are a third faster, and may lose that again
/// until the rest is here as well. A cloud disk with 64 clients took 18 % for
/// loading 64 MB/s, 31 % for 105 and 49 % for 153. With the last one memory is
/// full in less than half the time, and those who wait are even after the same
/// 40 seconds.
const LEFT: f64 = 68.0;
/// But one read takes at most so much longer, in percent, and the sync of a
/// commit, which gets nothing back.
const LONGER: f64 = 300.0;
const SYNCS: f64 = 150.0;
/// A read of all neighbours may take so much longer than that of one page. It
/// brings 32 times as much.
const AROUND: f64 = 125.0;
/// A mean of fewer than this says nothing.
const ENOUGH: u64 = 16;

/// So many stretches with loading follow one without, while the right amount is
/// looked for and once it is found.
const SHORT: u32 = 3;
const LONG: u32 = 8;
/// While the numbers scatter too much to say, so many rounds are put together
/// at most. Then half of that certainty has to do.
const ROUNDS: u32 = 4;
/// After so many rounds something that was too much is tried again. The number
/// doubles each time, up to the second one, and halves when more was right.
const AGAIN: u32 = 2;
const RARELY: u32 = 32;

/// When to try something that has failed.
struct Retry { wait: u32, next: u32 }

impl Retry {
    fn new() -> Retry { Retry { wait: 0, next: AGAIN } }
    fn failed(&mut self) {
        self.wait = self.next;
        self.next = self.next.saturating_mul(2).min(RARELY);
    }
    fn worked(&mut self) { self.next = (self.next / 2).max(AGAIN); }
    /// Whether it is time, asked once in each round.
    fn due(&mut self) -> bool {
        self.wait = self.wait.saturating_sub(1);
        self.wait == 0
    }
}

pub(crate) struct Pace {
    /// How many pieces on their way are thought right.
    depth: usize,
    around: bool,
    /// Reading the neighbours is being tried out.
    trial: bool,
    /// How long more of them, and that, are left alone.
    more: Retry,
    whole: Retry,
    /// What was seen without loading and with it since the plan is what it is,
    /// in so many rounds, and how many stretches of the latter are to come.
    without: Seen,
    with: Seen,
    rounds: u32,
    left: u32,
    settled: bool,
    /// The next thing seen was without loading.
    quiet: bool,
}

/// How long one takes with loading in percent of without, and how far off that
/// may be: twice the deviation, as those who wait in one queue wait alike. None
/// if too few waited to say so.
fn ratio(without: Sum, with: Sum) -> Option<(f64, f64)> {
    if without.count < ENOUGH || with.count < ENOUGH { return None; }
    let percent = with.mean() as f64 * 100.0 / without.mean().max(1) as f64;
    Some((percent, 2.0 * percent * (without.doubt() + with.doubt()).sqrt()))
}

impl Pace {
    pub fn new() -> Pace {
        Pace { depth: FIRST, around: false, trial: false, more: Retry::new(), whole: Retry::new(), without: Seen::default(), with: Seen::default(),
            rounds: 0, left: 0, settled: false, quiet: true }
    }

    /// Nothing is loaded any more, whatever the last plan was.
    pub fn pause(&mut self) {
        self.quiet = true;
        self.trial = false;
        self.left = 0;
        self.anew();
    }

    fn anew(&mut self) {
        self.rounds = 0;
        self.without = Seen::default();
        self.with = Seen::default();
    }

    /// What was seen while the last plan held, which has none at first, and
    /// what to do now.
    /// `here` is the share of all pages that are in memory.
    pub fn step(&mut self, seen: Seen, here: f64) -> Plan {
        if self.quiet {
            self.quiet = false;
            self.trial = !self.around && self.whole.due();
            if self.trial { self.anew(); }
            self.without = self.without.and(seen);
            self.left = if self.trial { 1 } else if self.settled { LONG } else { SHORT };
        } else {
            self.with = self.with.and(seen);
            self.left = self.left.saturating_sub(1);
            // One is enough to see that it is far too much.
            if self.left > 0 && self.repaid(here).map_or(false, |(p, off)| p - off > LESS + SHARE) { self.left = 0; }
        }
        if self.left > 0 { return self.plan(); }
        self.rounds = self.rounds.saturating_add(1);
        self.judge(here);
        self.quiet = true;
        Plan::default()
    }

    fn plan(&self) -> Plan {
        if self.trial { return Plan { depth: 0, around: true }; }
        Plan { depth: self.depth, around: self.around }
    }

    /// The worse of the two ratios. None if nobody waited for anything.
    fn price(&self) -> Option<(f64, f64)> { self.dearer(100.0 + SHARE, 100.0 + SHARE) }

    /// The same for what is loaded in order, which is paid back.
    fn repaid(&self, here: f64) -> Option<(f64, f64)> {
        let longer = (100.0 * 100.0 / (LEFT * (1.0 - here.clamp(0.0, 0.9)))).min(LONGER);
        self.dearer(longer, longer.min(SYNCS))
    }

    /// Both as if `LESS` were the limit where these are.
    fn dearer(&self, misses: f64, syncs: f64) -> Option<(f64, f64)> {
        let scaled = |limit: f64, without: Sum, with: Sum| ratio(without, with).map(|(p, off)| (100.0 + (p - 100.0) * SHARE / (limit - 100.0), off * SHARE / (limit - 100.0)));
        match (scaled(misses, self.without.misses, self.with.misses), scaled(syncs, self.without.syncs, self.with.syncs)) {
            (Some(a), Some(b)) => Some(if a.0 - a.1 >= b.0 - b.1 { a } else { b }),
            (a, b) => a.or(b),
        }
    }

    fn judge(&mut self, here: f64) {
        let price = self.price();
        if self.trial {
            self.trial = false;
            // Who misses nothing has no use for it.
            let some = ratio(self.without.misses, self.with.misses).is_some();
            self.around = some && price.map_or(false, |(p, _)| p <= AROUND);
            if !self.around { self.whole.failed(); }
            // With that the rest begins anew.
            else { self.depth = 0; self.settled = true; self.more.failed(); }
            self.anew();
            return;
        }
        let (price, off) = match if self.around { price } else { self.repaid(here) } {
            Some(p) => p,
            // Somebody waited, but there is nothing to compare that with.
            None if self.with.some() || self.without.some() => return,
            None => (0.0, 0.0),
        };
        if self.around {
            if price > AROUND + LESS - 100.0 {
                self.around = false;
                self.whole.failed();
                self.depth = 1;
            }
            self.anew();
            return;
        }
        let known = self.rounds >= ROUNDS;
        if price - if known { off / 2.0 } else { off } > LESS {
            self.depth /= 2;
            self.settled = true;
            self.more.failed();
            self.anew();
        } else if price <= MORE && (known || price + off <= LESS) && self.depth < MOST && (!self.settled || self.more.due()) {
            self.depth = self.depth.saturating_mul(2).clamp(1, MOST);
            self.settled = false;
            self.more.worked();
            self.anew();
        } else if known {
            self.settled = true;
            // What was long ago counts less and less.
            self.without = self.without.less();
            self.with = self.with.less();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A disk by what one read costs in it, with 64 clients that wait. In half
    /// a second it does `turns`, of which a long read takes `long` and one with
    /// all neighbours `around`.
    struct Disk { turns: u64, long: f64, around: f64, clients: u64, sync: f64, here: f64 }

    impl Disk {
        /// What is loaded is in the same queue as the clients' reads.
        fn serve(&self, plan: Plan) -> (Seen, u64) {
            let each = if plan.around { self.around } else { 1.0 };
            let depth = plan.depth as f64;
            let round = self.clients as f64 * each + depth * self.long;
            let rounds = self.turns as f64 / round;
            let misses = (rounds * self.clients as f64) as u64;
            let us = (500_000.0 / rounds) as u64;
            let syncs = if self.sync > 0.0 { 100 } else { 0 };
            let sum = |count: u64, us: u64| Sum { count, us: count * us, squares: count * us * us };
            (Seen { misses: sum(misses, us), syncs: sum(syncs, (2000.0 * (1.0 + self.sync * depth)) as u64) },
                (rounds * depth * 32.0) as u64 + if plan.around { misses * 31 } else { 0 })
        }

        /// Answers and pages loaded beside them in so many steps, and the last plan with loading.
        fn run(&self, pace: &mut Pace, steps: usize) -> (u64, u64, Plan) {
            let mut plan = Plan::default();
            let (mut answers, mut loaded, mut last) = (0, 0, plan);
            for _ in 0..steps {
                let (seen, more) = self.serve(plan);
                answers += seen.misses.count;
                loaded += more;
                if plan != Plan::default() { last = plan; }
                plan = pace.step(seen, self.here);
            }
            (answers, loaded, last)
        }
    }

    /// Long reads take the turn of a short one, but those of all neighbours
    /// more than two: the machine whose files are on a loop device.
    #[test]
    fn a_disk_where_neighbours_cost() {
        let disk = Disk { turns: 394, long: 1.0, around: 2.2, clients: 64, sync: 0.0, here: 0.0 };
        let mut pace = Pace::new();
        let (answers, loaded, last) = disk.run(&mut pace, 200);
        assert!(!last.around && last.depth >= 8);
        // Together they lost less than a third, and many pages came for each lost answer.
        let lost = 394 * 200 - answers;
        assert!(lost < 394 * 200 / 3 && loaded > lost * 20);
        // A single client pays for each long read that is in its way.
        let disk = Disk { turns: 300, long: 5.0, around: 2.2, clients: 1, sync: 0.0, here: 0.0 };
        let mut pace = Pace::new();
        let (answers, ..) = disk.run(&mut pace, 400);
        assert!(answers > 300 * 400 * 9 / 10);
    }

    /// Those of all neighbours cost little more: a disk that counts requests.
    #[test]
    fn a_disk_that_counts_requests() {
        let disk = Disk { turns: 720, long: 4.0, around: 1.2, clients: 64, sync: 0.0, here: 0.0 };
        let mut pace = Pace::new();
        let (_, loaded, last) = disk.run(&mut pace, 100);
        assert!(last.around && loaded > 720 * 100 * 15);
        // It gets slower, and that is noticed.
        let disk = Disk { around: 3.0, ..disk };
        assert!(!disk.run(&mut pace, 100).2.around);
    }

    /// The more pages are here, the more may be loaded beside those who wait.
    #[test]
    fn what_is_here_pays() {
        let disk = Disk { turns: 394, long: 1.0, around: 2.2, clients: 64, sync: 0.0, here: 0.0 };
        assert!(disk.run(&mut Pace::new(), 60).2.depth < MOST);
        let disk = Disk { here: 0.3, ..disk };
        assert!(disk.run(&mut Pace::new(), 60).2.depth == MOST);
        let disk = Disk { long: 25.0, here: 0.0, ..disk };
        assert!(disk.run(&mut Pace::new(), 60).2.depth <= 1);
    }

    #[test]
    fn syncs_come_first() {
        let disk = Disk { turns: 394, long: 0.1, around: 2.2, clients: 64, sync: 0.3, here: 0.0 };
        let mut pace = Pace::new();
        disk.run(&mut pace, 60);
        // Two pieces are too much already, so little is loaded.
        let (_, loaded, _) = disk.run(&mut pace, 200);
        let free = Disk { sync: 0.0, ..disk };
        assert!(loaded * 5 < free.run(&mut Pace::new(), 200).1);
    }

    #[test]
    fn nobody_waits() {
        let mut pace = Pace::new();
        let mut most = 0;
        for _ in 0..60 { most = most.max(pace.step(Seen::default(), 0.0).depth); }
        assert!(most == MOST);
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
            let plan = pace.step(seen, 0.0);
            if i > 40 && plan.depth > 0 { depth += plan.depth; steps += 1; }
        }
        assert!(depth > 16 * steps && steps > 200, "{} in {}", depth, steps);
    }
}
