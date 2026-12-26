//! Numbers as a whole number of units of their last place.
use super::*;

impl Numeric {
    /// `n` times 10 to the power of `-scale`, shown with `scale` places.
    pub fn of_units(n: i128, scale: u32) -> Numeric {
        let groups = scale.div_ceil(4);
        let by = 10i128.checked_pow(groups.saturating_mul(4).saturating_sub(scale));
        let whole = i32::try_from(groups).ok().zip(i32::try_from(scale).ok()).zip(by.and_then(|by| n.checked_mul(by)));
        let Some(((groups,places),whole)) = whole else {
            return Numeric::parse(&format!("{}e-{}",n,scale)).unwrap_or_else(|_| Numeric::zero(0));
        };
        let mut rest = whole.unsigned_abs();
        // Ten groups of four digits hold any i128. Zeros in front are dropped.
        let mut digits = [0u16; 10];
        for d in digits.iter_mut().rev() {
            *d = (rest % 10_000) as u16;
            rest /= 10_000;
        }
        Numeric::finite(n < 0,9i32.saturating_sub(groups),places,&digits)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn units_are_the_digits() {
        for (n,scale,text) in [(0i128,2u32,"0.00"),(5,0,"5"),(-12345,2,"-123.45"),(7,5,"0.00007"),(120_000,4,"12.0000"),(-1,16,"-0.0000000000000001"),
            (i128::MAX,0,"170141183460469231731687303715884105727"),(i128::MIN,3,"-170141183460469231731687303715884105.728")] {
            let made = Numeric::of_units(n,scale);
            assert!(made.to_string() == text, "{}", text);
            assert!(Numeric::parse(text).ok() == Some(made));
        }
    }

    #[test]
    fn a_sum_counts_like_its_numbers() {
        for op in [Aggregate::Sum,Aggregate::Avg] {
            let (mut one,mut whole) = (Accumulator::new(op),Accumulator::new(op));
            let mut sum = 0i128;
            for n in 0..50i64 {
                let units = n * 7919 - 100_000;
                sum += i128::from(units);
                if let Ok(x) = Numeric::parse(&format!("{}e-3",units)) { assert!(one.add(&x).is_ok()); }
            }
            assert!(whole.add_sum(sum,3,50).is_ok());
            let (a,b) = (one.finish().ok().flatten(),whole.finish().ok().flatten());
            assert!(a.is_some() && a.map(|x| x.to_string()) == b.map(|x| x.to_string()));
        }
    }
}
