use super::*;

/// SQL numeric aggregates. Sum and Avg also accept bigint through add_i64.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Aggregate {
    Sum,
    Avg,
    VarPop,
    VarSamp,
    StddevPop,
    StddevSamp,
}

/// Mergeable state for one aggregate. The executor skips NULLs. Keeping
/// exact sums and squares lets partitions merge in any order, including
/// when cancellation would lose every useful digit of a rounded sum.
#[derive(Clone, Debug)]
pub struct Accumulator {
    op: Aggregate,
    count: i64,
    sum: Numeric,
    /// Added to `sum` later, in units of 10000^-PLACES: numbers of a usual
    /// size are added without making a new `Numeric` for each.
    recent: i128,
    /// The largest scale of the numbers in `recent`.
    scale: i32,
    squares: Numeric,
}

/// The groups of four digits behind the point that `recent` has.
const PLACES: i32 = 4;
/// 10000^PLACES.
const UNIT: i128 = 10_000_000_000_000_000;

/// 10000^0 and so on.
const POWERS: [i64; 5] = [1, 10_000, 100_000_000, 1_000_000_000_000, 10_000_000_000_000_000];

/// `value` in units of 10000^-PLACES, if it's a whole number of them below
/// 10000^5.
fn units(value: &Numeric) -> Option<i128> {
    if !value.is_finite() || value.weight > 4 { return None; }
    if value.is_zero() { return Some(0); }
    let zeros = value.low().checked_add(PLACES).filter(|n| *n >= 0)?;
    // Most numbers have four groups at most, which a machine word holds.
    if let (true, Some(power)) = (value.digits().len() <= 4, POWERS.get(zeros as usize)) {
        let mut few = 0i64;
        for d in value.digits().iter() { few = few.saturating_mul(10000).saturating_add(i64::from(*d)); }
        let n = i128::from(few).checked_mul(i128::from(*power))?;
        return if value.negative() { n.checked_neg() } else { Some(n) };
    }
    let mut n = 0i128;
    for d in value.digits().iter() { n = n.checked_mul(10000)?.checked_add(i128::from(*d))?; }
    for _ in 0..zeros { n = n.checked_mul(10000)?; }
    if value.negative() { n.checked_neg() } else { Some(n) }
}

fn from_units(n: i128, scale: i32) -> Numeric {
    let mut rest = n.unsigned_abs();
    // Ten groups hold any i128. Zeros in front are dropped.
    let mut digits = [0u16; 10];
    for d in digits.iter_mut().rev() {
        *d = (rest % 10000) as u16;
        rest /= 10000;
    }
    Numeric::finite(n < 0, 9 - PLACES, scale, &digits)
}

impl Accumulator {
    /// Start empty. Sum and Avg skip the sum of squares entirely.
    pub fn new(op: Aggregate) -> Self {
        Self { op, count: 0, sum: Numeric::zero(0), recent: 0, scale: 0, squares: Numeric::zero(0) }
    }

    /// Add one non-NULL input.
    pub fn add(&mut self, value: &Numeric) -> Result<(), SqlError> {
        self.count = self.count.checked_add(1).ok_or_else(overflow)?;
        match units(value) {
            Some(n) => self.collect(n, value.dscale),
            None => self.sum = self.sum.sum(value),
        }
        if !matches!(self.op, Aggregate::Sum | Aggregate::Avg) {
            self.squares = self.squares.sum(&value.product(value));
        }
        Ok(())
    }

    fn collect(&mut self, n: i128, scale: i32) {
        self.scale = self.scale.max(scale);
        match self.recent.checked_add(n) {
            Some(total) => self.recent = total,
            None => {
                self.sum = self.total();
                self.recent = n;
            }
        }
    }

    fn total(&self) -> Numeric { self.sum.sum(&from_units(self.recent, self.scale)) }

    /// Bigint input never overflows a bigint running total.
    pub fn add_i64(&mut self, value: i64) -> Result<(), SqlError> {
        if let (Aggregate::Sum | Aggregate::Avg, Some(n)) = (self.op, i128::from(value).checked_mul(UNIT)) {
            self.count = self.count.checked_add(1).ok_or_else(overflow)?;
            self.collect(n, 0);
            return Ok(());
        }
        self.add(&Numeric::from_i64(value))
    }

    /// Adds `count` numbers of the given scale whose sum in units of their
    /// last place is `sum`. Only for Sum and Avg.
    pub fn add_sum(&mut self, sum: i128, scale: u32, count: i64) -> Result<(), SqlError> {
        self.add_total(&Numeric::of_units(sum, scale), count)
    }

    /// Adds `count` numbers whose sum is `sum`, which shows as many places as
    /// the one with the most. Only for Sum and Avg.
    pub fn add_total(&mut self, sum: &Numeric, count: i64) -> Result<(), SqlError> {
        self.count = self.count.checked_add(count).ok_or_else(overflow)?;
        self.sum = self.sum.sum(sum);
        Ok(())
    }

    /// Combine partial states without consuming either partition.
    pub fn merge(&mut self, rhs: &Self) -> Result<(), SqlError> {
        if self.op != rhs.op {
            return Err(error("22023", "cannot merge different numeric aggregates"));
        }
        self.count = self.count.checked_add(rhs.count).ok_or_else(overflow)?;
        self.sum = self.sum.sum(&rhs.total());
        self.squares = self.squares.sum(&rhs.squares);
        Ok(())
    }

    /// SQL NULL for no rows, or fewer than two for sample statistics.
    pub fn finish(&self) -> Result<Option<Numeric>, SqlError> {
        use Aggregate::*;
        let sample = matches!(self.op, VarSamp | StddevSamp);
        if self.count == 0 || (sample && self.count < 2) {
            return Ok(None);
        }
        let n = Numeric::from_i64(self.count);
        let sum = self.total();
        match self.op {
            Sum => return sum.checked().map(Some),
            Avg => return sum.div(&n).map(Some),
            _ => {}
        }
        if !sum.is_finite() {
            return Ok(Some(Numeric::empty(Nan)));
        }
        let top = self.squares.product(&n).sum(&sum.product(&sum).neg());
        if top.is_zero() {
            return Ok(Some(Numeric::zero(0)));
        }
        let bottom = if sample { n.product(&Numeric::from_i64(self.count - 1)) } else { n.product(&n) };
        let places = top.div_scale(&bottom);
        let variance = top.quotient(&bottom, places, true)?;
        if matches!(self.op, StddevPop | StddevSamp) {
            variance.root(places)?.checked().map(Some)
        } else {
            variance.checked().map(Some)
        }
    }
}
