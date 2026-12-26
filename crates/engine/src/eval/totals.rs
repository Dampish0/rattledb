//! What the values of a whole array come to, as the state that the aggregate
//! would have after the same rows one by one.
use super::*;

/// The outcome for one group.
pub(crate) enum Total {
    Count(i64),
    /// A sum in units of the last of so many places, and of how many numbers.
    Sum(i128,u32,i64),
    Float(f64,i64),
    Best(Value),
    Moments(crate::stats::Moments),
}

/// Whether the aggregate is nothing more than its function of its argument,
/// where its filter lets a row pass.
pub(crate) fn plain(spec: &AggSpec) -> bool {
    merges(spec) && !unique(spec) && spec.separator.is_none()
}

/// The sum as the row by row addition has it, or its error.
#[inline]
pub(crate) fn plus(sum: f64, x: f64) -> Result<f64,SqlError> {
    let next = sum + x;
    if next.is_infinite() && sum.is_finite() && x.is_finite() { return Err(overflow()); }
    Ok(next)
}

impl AggState {
    pub fn of_total(spec: &AggSpec, total: Total) -> Result<AggState,SqlError> {
        let mut state = AggState::new(spec);
        match (&mut state.value,total) {
            (Accumulator::Count(n),Total::Count(total)) => *n = total,
            // Nothing was added.
            (_,Total::Sum(_,_,0) | Total::Float(_,0)) => {}
            (Accumulator::SumInt(sum),Total::Sum(total,0,_)) => {
                let Ok(total) = i64::try_from(total) else {
                    return Err(SqlError::new(codes::NUMERIC_VALUE_OUT_OF_RANGE,"bigint out of range".to_string()));
                };
                *sum = Some(total);
            }
            (Accumulator::Numbers(a),Total::Sum(total,scale,count)) => a.add_sum(total,scale,count)?,
            (Accumulator::SumFloat(sum),Total::Float(total,count)) => {
                *sum = Some(total);
                if spec.func == AggFunc::Avg { state.count = count; }
            }
            (Accumulator::FloatStats(_,all),Total::Moments(moments)) => *all = moments,
            (Accumulator::Extreme(best),Total::Best(value)) => *best = value,
            _ => return Err(crate::scalar::bad()),
        }
        Ok(state)
    }
}
