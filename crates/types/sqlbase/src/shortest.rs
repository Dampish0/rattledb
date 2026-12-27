//! The shortest decimal digits of a floating-point number, as PostgreSQL picks them. The standard
//! library's `{:e}` also reads back as the same number, but it takes a decimal that lies exactly
//! half way to the next number, where PostgreSQL writes one more digit (`8.999999e+09`), and rounds
//! an exact tie up, where PostgreSQL takes the even digit (`8099.0312`).

/// A number `m * 2^q`. `low` marks a power of two, whose neighbour below is only half as far away
/// as the one above.
struct Binary { m: u64, q: i32, low: bool }

impl Binary {
    fn single(x: f32) -> Self {
        let bits = x.to_bits();
        let (e,part) = (bits >> 23 & 0xff,(bits & 0x7f_ffff) as u64);
        if e == 0 { return Binary { m: part,q: -149,low: false }; }
        Binary { m: part | 1 << 23,q: (e as i32).saturating_sub(150),low: part == 0 && e > 1 }
    }

    fn double(x: f64) -> Self {
        let bits = x.to_bits();
        let (e,part) = (bits >> 52 & 0x7ff,bits & 0xf_ffff_ffff_ffff);
        if e == 0 { return Binary { m: part,q: -1074,low: false }; }
        Binary { m: part | 1 << 52,q: (e as i32).saturating_sub(1075),low: part == 0 && e > 1 }
    }

    /// Whether `d * 10^e` lies exactly half way to a neighbour. Reading rounds it to the number
    /// with the even mantissa, so only that one could be written so.
    fn edge(&self, d: u64, e: i32) -> bool {
        if self.m & 1 != 0 { return false; }
        let twice = self.m.saturating_mul(2);
        let q = self.q.saturating_sub(1);
        if same(d,e,twice.saturating_add(1),q) { return true; }
        if self.low { same(d,e,twice.saturating_mul(2).saturating_sub(1),q.saturating_sub(1)) }
        else { same(d,e,twice.saturating_sub(1),q) }
    }
}

/// Whether `d * 10^e` and `m * 2^q` are the same number. A product too large for 128 bits has an
/// odd factor that the other side has no room for.
fn same(d: u64, e: i32, m: u64, q: i32) -> bool {
    if d == 0 || m == 0 { return d == m; }
    let Some(fives) = 5u128.checked_pow(e.unsigned_abs()) else { return false; };
    let (left,right) = if e >= 0 { ((d as u128).checked_mul(fives),Some(m as u128)) }
        else { (Some(d as u128),(m as u128).checked_mul(fives)) };
    let (Some(left),Some(right)) = (left,right) else { return false; };
    let (a,b) = (left.trailing_zeros(),right.trailing_zeros());
    left.checked_shr(a) == right.checked_shr(b)
        && (a as i64).saturating_add(e as i64) == (b as i64).saturating_add(q as i64)
}

/// The digits of `1.25e-7` as a whole number and the exponent of its last digit.
fn decimal(text: &str) -> Option<(u64,i32)> {
    let (digits,e) = text.split_once('e')?;
    let (whole,part) = digits.split_once('.').unwrap_or((digits,""));
    let d = format!("{}{}",whole,part).parse::<u64>().ok()?;
    Some((d,e.parse::<i32>().ok()?.checked_sub(i32::try_from(part.len()).ok()?)?))
}

/// `d * 10^e` in the form of `{:e}`.
fn written(d: u64, e: i32) -> String {
    let digits = d.to_string();
    let after = digits.len().saturating_sub(1);
    let e = e.saturating_add(i32::try_from(after).unwrap_or(0));
    let (first,rest) = digits.split_at_checked(1).unwrap_or((digits.as_str(),""));
    let rest = rest.trim_end_matches('0');
    format!("{}{}{}e{}",first,if rest.is_empty() { "" } else { "." },rest,e)
}

/// Whether PostgreSQL could write the positive number `x` as `text`.
fn fits(text: &str, x: f64, b: &Binary, single: bool) -> bool {
    let back = if single { text.parse::<f32>().map(f64::from) } else { text.parse::<f64>() };
    back.map_or(false,|v| v == x) && decimal(text).map_or(false,|(d,e)| !b.edge(d,e))
}

/// `text`, which `{:e}` gave for the positive number `x`, or what PostgreSQL has instead.
fn settled(text: String, x: f64, b: Binary, single: bool) -> String {
    let Some((d,e)) = decimal(&text) else { return text; };
    if b.edge(d,e) {
        for places in d.to_string().len()..17 {
            let near = format!("{:.*e}",places,x);
            let Some((d,e)) = decimal(&near) else { return text; };
            // Below a power of two the nearest one can be too far away already.
            for d in [d,d.saturating_add(1)] {
                let one = written(d,e);
                if fits(&one,x,&b,single) { return one; }
            }
        }
        return text;
    }
    let half = d.saturating_mul(10).saturating_sub(5);
    if d & 1 == 1 && same(half,e.saturating_sub(1),b.m,b.q) {
        let even = written(d.saturating_sub(1),e);
        if fits(&even,x,&b,single) { return even; }
    }
    text
}

fn signed(negative: bool, text: String) -> String {
    if negative { format!("-{}",text) } else { text }
}

/// A finite `real` in the form of `{:e}`.
pub fn shortest_float4(x: f32) -> String {
    let size = x.abs();
    let text = format!("{:e}",size);
    if size == 0.0 || !size.is_finite() { return signed(x.is_sign_negative(),text); }
    signed(x < 0.0,settled(text,f64::from(size),Binary::single(size),true))
}

/// A finite `double precision` in the form of `{:e}`.
pub fn shortest_float8(x: f64) -> String {
    let size = x.abs();
    let text = format!("{:e}",size);
    if size == 0.0 || !size.is_finite() { return signed(x.is_sign_negative(),text); }
    signed(x < 0.0,settled(text,size,Binary::double(size),false))
}

mod tests {
    use super::*;
    // Every text here is PostgreSQL 17.11's.
    #[test]
    fn a_tie_takes_the_even_digit() {
        for (x,want) in [(3157170.25f32,"3.1571702e6"),(8099.03125,"8.0990312e3"),(-305404.125,"-3.0540412e5"),
            (0.000244140625,"2.4414062e-4"),(0.5,"5e-1"),(0.0,"0e0"),(-0.0,"-0e0"),(8099.09375,"8.0990938e3")] {
            assert!(shortest_float4(x) == want, "{} {}", want, shortest_float4(x));
        }
        assert!(shortest_float8(1125899906842624.25) == "1.1258999068426242e15");
        assert!(shortest_float8(1125899906842624.75) == "1.1258999068426248e15");
    }
    #[test]
    fn half_way_to_the_next_number_takes_another_digit() {
        for (x,want) in [(8.999999e9f32,"8.999999e9"),(3.355445e7,"3.3554448e7"),(3.4366717e10,"3.4366718e10"),(1e10,"1e10"),
            (33554432.0,"3.3554432e7"),(1.1754944e-38,"1.1754944e-38"),(1.4e-45,"1e-45")] {
            assert!(shortest_float4(x) == want, "{} {}", want, shortest_float4(x));
        }
        for (x,want) in [(1e23,"9.999999999999999e22"),(8.41e21,"8.409999999999999e21"),(2e22,"2e22"),(5e-324,"5e-324"),
            (9.5e-323,"9.4e-323"),(1.7976931348623157e308,"1.7976931348623157e308"),(2.2250738585072014e-308,"2.2250738585072014e-308"),
            (9007199254740993.0,"9.007199254740992e15"),(-1e45,"-1e45")] {
            assert!(shortest_float8(x) == want, "{} {}", want, shortest_float8(x));
        }
    }
}
