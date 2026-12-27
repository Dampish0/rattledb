//! The error function and its complement. The approximations and their
//! constants are those of fdlibm's s_erf.c:
//!
//! Copyright (C) 1993 by Sun Microsystems, Inc. All rights reserved.
//! Developed at SunPro, a Sun Microsystems, Inc. business.
//! Permission to use, copy, modify, and distribute this software is freely
//! granted, provided that this notice is preserved.

const PP: [f64; 5] = [0.12837916709551256, -0.3250421072470015, -0.02848174957559851, -0.005770270296489442,
    -2.3763016656650163e-05];
const QQ: [f64; 6] = [1.0, 0.39791722395915535, 0.0650222499887673, 0.005081306281875766,
    0.00013249473800432164, -3.960228278775368e-06];
const PA: [f64; 7] = [-0.0023621185607526594, 0.41485611868374833, -0.3722078760357013, 0.31834661990116175,
    -0.11089469428239668, 0.035478304325618236, -0.002166375594868791];
const QA: [f64; 7] = [1.0, 0.10642088040084423, 0.540397917702171, 0.07182865441419627, 0.12617121980876164,
    0.01363708391202905, 0.011984499846799107];
const RA: [f64; 8] = [-0.009864944034847148, -0.6938585727071818, -10.558626225323291, -62.375332450326006,
    -162.39666946257347, -184.60509290671104, -81.2874355063066, -9.814329344169145];
const SA: [f64; 9] = [1.0, 19.651271667439257, 137.65775414351904, 434.56587747522923, 645.3872717332679,
    429.00814002756783, 108.63500554177944, 6.570249770319282, -0.0604244152148581];
const RB: [f64; 7] = [-0.0098649429247001, -0.799283237680523, -17.757954917754752, -160.63638485582192,
    -637.5664433683896, -1025.0951316110772, -483.5191916086514];
const SB: [f64; 8] = [1.0, 30.33806074348246, 325.7925129965739, 1536.729586084437, 3199.8582195085955,
    2553.0504064331644, 474.52854120695537, -22.44095244658582];
const ERX: f64 = 0.8450629115104675;
const EFX: f64 = 0.1283791670955126;

/// The polynomial with these coefficients, the constant first.
fn poly(coefficients: &[f64], x: f64) -> f64 { coefficients.iter().rev().fold(0.0, |sum, c| c + x * sum) }

/// 1 - erf(x) from 1.25 up to 28.
fn tail(x: f64) -> f64 {
    let s = 1.0 / (x * x);
    let ratio = if x < 1.0 / 0.35 { poly(&RA, s) / poly(&SA, s) } else { poly(&RB, s) / poly(&SB, s) };
    let z = f64::from_bits(x.to_bits() & 0xffff_ffff_0000_0000);
    (-z * z - 0.5625).exp() * ((z - x) * (z + x) + ratio).exp() / x
}

/// (erf(x) - x) / x near zero.
fn near(x: f64) -> f64 { poly(&PP, x * x) / poly(&QQ, x * x) }

/// erf(x) - ERX around one.
fn middle(x: f64) -> f64 { poly(&PA, x - 1.0) / poly(&QA, x - 1.0) }

pub fn erf(x: f64) -> f64 {
    let a = x.abs();
    if a < 0.84375 { return if a < 3.725290298461914e-9 { x + EFX * x } else { x + x * near(x) }; }
    let y = if a < 1.25 { ERX + middle(a) } else if a < 6.0 { 1.0 - tail(a) } else if a.is_nan() { return x; } else { 1.0 };
    if x < 0.0 { -y } else { y }
}

pub fn erfc(x: f64) -> f64 {
    let a = x.abs();
    if a < 0.84375 {
        return if a < 1.3877787807814457e-17 { 1.0 - x }
            else if x < 0.25 { 1.0 - (x + x * near(x)) }
            else { 0.5 - (x - 0.5 + x * near(x)) };
    }
    if a.is_nan() { return x; }
    if x < 0.0 {
        return if a < 1.25 { 1.0 + (ERX + middle(a)) } else if a < 6.0 { 2.0 - tail(a) } else { 2.0 };
    }
    if a < 1.25 { 1.0 - ERX - middle(a) } else if a < 28.0 { tail(a) } else { 0.0 }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Values of PostgreSQL 17.
    #[test]
    fn known_values() {
        for (x, y) in [(0.5, 0.5204998778130465), (1.0, 0.8427007929497149), (-2.0, -0.9953222650189527),
            (0.9, 0.7969082124228322), (0.0, 0.0), (7.0, 1.0)] {
            assert!(erf(x) == y);
        }
        for (x, y) in [(0.5, 0.4795001221869535), (3.0, 2.2090496998585438e-05), (0.9, 0.20309178757716786),
            (27.0, 5.23705e-319), (f64::INFINITY, 0.0), (f64::NEG_INFINITY, 2.0)] {
            assert!(erfc(x) == y);
        }
        assert!(erf(f64::NAN).is_nan() && erfc(f64::NAN).is_nan());
    }
}
