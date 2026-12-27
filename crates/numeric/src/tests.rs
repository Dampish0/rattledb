use super::*;
use std::time::Instant;

fn hex(bytes: &[u8]) -> String {
    let mut result = String::new();
    for b in bytes {
        result.push_str(&format!("{:02x}", b));
    }
    result
}

fn unhex(s: &str) -> Vec<u8> {
    let mut bytes = Vec::new();
    for pair in s.as_bytes().chunks(2) {
        let mut v = 0u8;
        for b in pair {
            v = v * 16 + (*b as char).to_digit(16).unwrap_or(0) as u8;
        }
        bytes.push(v);
    }
    bytes
}

fn maybe(n: Option<i32>) -> String {
    n.map(|v| v.to_string()).unwrap_or_else(|| String::from("NULL"))
}

fn evaluate(op: &str, a: &str, b: &str, c: &str, d: &str) -> Result<String, SqlError> {
    let aggregate = match op {
        "sum" | "sum8" => Some(Aggregate::Sum),
        "avg" | "avg8" => Some(Aggregate::Avg),
        "var_pop" => Some(Aggregate::VarPop),
        "var_samp" => Some(Aggregate::VarSamp),
        "stddev_pop" => Some(Aggregate::StddevPop),
        "stddev_samp" => Some(Aggregate::StddevSamp),
        _ => None,
    };
    if let Some(kind) = aggregate {
        let mut left = Accumulator::new(kind);
        let mut right = Accumulator::new(kind);
        for (i, input) in a.split(',').filter(|s| !s.is_empty()).enumerate() {
            let state = if i % 2 == 0 { &mut left } else { &mut right };
            if op.ends_with('8') {
                state.add_i64(input.parse().unwrap_or(0))?;
            } else {
                state.add(&Numeric::parse(input)?)?;
            }
        }
        left.merge(&right)?;
        return Ok(left.finish()?.map(|n| n.to_string()).unwrap_or_else(|| String::from("NULL")));
    }
    match op {
        "fromint" => return Ok(Numeric::from_i64(a.parse().unwrap_or(0)).to_string()),
        "fromfloat4" => return Ok(Numeric::from_f32(a.parse().unwrap_or(0.0))?.to_string()),
        "fromfloat8" => return Ok(Numeric::from_f64(a.parse().unwrap_or(0.0))?.to_string()),
        "recv" => return Ok(Numeric::recv(&unhex(a))?.to_string()),
        _ => {}
    }
    let x = Numeric::parse(a)?;
    let places = b.parse::<i32>().unwrap_or(0);
    let answer = match op {
        "parse" => x,
        "fmt" => return Ok(format!("[{}]", x.to_char(b)?)),
        "ln" => x.ln()?,
        "exp" => x.exp()?,
        "sqrt" => x.sqrt()?,
        "log10" => x.log10()?,
        "round" => x.round(places)?,
        "trunc" => x.trunc(places),
        "coerce" => x.coerce(places, c.parse().unwrap_or(0))?,
        "neg" => x.neg(),
        "abs" => x.abs(),
        "sign" => x.sign(),
        "floor" => x.floor()?,
        "ceil" => x.ceil()?,
        "scale" => return Ok(maybe(x.scale())),
        "min_scale" => return Ok(maybe(x.min_scale())),
        "trim_scale" => x.trim_scale(),
        "factorial" => Numeric::factorial(x.to_i64()?)?,
        "int2" => return Ok(x.to_i16()?.to_string()),
        "int4" => return Ok(x.to_i32()?.to_string()),
        "int8" => return Ok(x.to_i64()?.to_string()),
        "float4" => return Ok(hex(&x.to_f32()?.to_bits().to_be_bytes())),
        "float8" => return Ok(hex(&x.to_f64()?.to_bits().to_be_bytes())),
        "send" => return Ok(hex(&x.send())),
        _ => {
            let y = Numeric::parse(b)?;
            match op {
                "power" => x.power(&y)?,
                "log" => x.log(&y)?,
                "+" => x.add(&y)?,
                "-" => x.sub(&y)?,
                "*" => x.mul(&y)?,
                "/" => x.div(&y)?,
                "%" => x.modulo(&y)?,
                "div" => x.div_trunc(&y)?,
                "gcd" => x.gcd(&y)?,
                "lcm" => x.lcm(&y)?,
                "width" => return Ok(x.width_bucket(&y, &Numeric::parse(c)?, d.parse().unwrap_or(0))?.to_string()),
                "cmp" => {
                    let ord = x.cmp(&y);
                    assert!(ord == x.key().cmp(&y.key()));
                    return Ok(String::from(match ord {
                        Ordering::Less => "-1",
                        Ordering::Equal => "0",
                        Ordering::Greater => "1",
                    }));
                }
                _ => return Err(error("XX000", "unknown fixture operation")),
            }
        }
    };
    Ok(answer.to_string())
}

#[test]
fn postgres_17() {
    let mut failed = 0;
    for line in fixtures::TABLES.iter().flat_map(|table| table.lines()).filter(|s| !s.is_empty()) {
        let (args, expected) = line.rsplit_once('|').unwrap_or(("", ""));
        let mut fields = args.split('|');
        let op = fields.next().unwrap_or("");
        let a = fields.next().unwrap_or("");
        let b = fields.next().unwrap_or("");
        let c = fields.next().unwrap_or("");
        let d = fields.next().unwrap_or("");
        let actual = match evaluate(op, a, b, c, d) {
            Ok(s) => s,
            Err(e) => {
                let mut s = format!("{} {}", e.code, e.message);
                if let Some(detail) = e.detail {
                    s.push(' ');
                    s.push_str(&detail);
                }
                s
            }
        };
        if actual != expected {
            failed += 1;
            if failed <= 30 {
                println!("{} expected {} got {}", args, expected, actual);
            }
        }
    }
    assert!(failed == 0);
}

// Small, independent fixed-point oracle. Magnitudes below 10^12 leave
// room for the exact product, common-scale sums and remainders in i128.
fn fixed(n: i128, scale: usize) -> String {
    let sign = if n < 0 { "-" } else { "" };
    let mut digits = n.abs().to_string();
    while digits.len() <= scale {
        digits.insert(0, '0');
    }
    if scale > 0 {
        digits.insert(digits.len() - scale, '.');
    }
    format!("{}{}", sign, digits)
}

fn random(seed: &mut u64) -> u64 {
    *seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1);
    *seed >> 12
}

fn hash(n: &Numeric) -> u64 {
    let mut h = std::hash::DefaultHasher::new();
    n.hash(&mut h);
    h.finish()
}

fn properties() -> Result<(), SqlError> {
    let mut seed = 17;
    for _ in 0..2000 {
        let i = (random(&mut seed) % 2000000000000) as i128 - 1000000000000;
        let j = (random(&mut seed) % 2000000000000) as i128 - 1000000000000;
        let s = (random(&mut seed) % 9) as usize;
        let t = (random(&mut seed) % 9) as usize;
        let a = Numeric::parse(&fixed(i, s))?;
        let b = Numeric::parse(&fixed(j, t))?;
        let scale = s.max(t);
        let x = i * 10i128.pow((scale - s) as u32);
        let y = j * 10i128.pow((scale - t) as u32);
        let sum = a.add(&b)?;
        let product = a.mul(&b)?;
        assert!(sum.to_string() == fixed(x + y, scale));
        assert!(sum.sub(&b)?.to_string() == fixed(x, scale));
        assert!(product.to_string() == fixed(i * j, s + t));
        if y != 0 {
            assert!(product.div(&b)?.round(s as i32)?.to_string() == fixed(i, s));
            assert!(a.div_trunc(&b)?.to_string() == (x / y).to_string());
            assert!(a.modulo(&b)?.to_string() == fixed(x % y, scale));
        }
        assert!(x.cmp(&y) == a.cmp(&b));
        assert!(a.cmp(&b) == a.key().cmp(&b.key()));
        assert!(a.key() == a.trim_scale().key());
        assert!(hash(&a) == hash(&a.trim_scale()));
        assert!(Numeric::parse(&product.to_string())? == product);
        assert!(Numeric::recv(&a.send())?.to_string() == a.to_string());
    }
    Ok(())
}

// SELECT length((1e131071 + 1e-16383)::text),
//        octet_length(numeric_send(1e131071 + 1e-16383)) and scale(round(...)).
fn limits() -> Result<(), SqlError> {
    let wide = Numeric::parse("1e131071")?.add(&Numeric::parse("1e-16383")?)?;
    assert!(wide.to_string().len() == 147456);
    assert!(wide.send().len() == 73736);
    assert!(Numeric::recv(&wide.send())? == wide);
    assert!(Numeric::parse(&wide.to_string())? == wide);
    let tiny = Numeric::parse("1e-16383")?;
    assert!(tiny.mul(&Numeric::parse("0.6")?)?.to_string().ends_with("000001"));
    assert!(tiny.mul(&Numeric::parse("0.49")?)?.to_string().ends_with("000000"));
    assert!(Numeric::from_i64(1).round(i32::MAX)?.scale() == Some(16383));
    assert!(Numeric::from_i64(1).trunc(i32::MAX).scale() == Some(16383));
    Ok(())
}

#[test]
fn storage_limits() {
    assert!(limits().is_ok());
}

#[test]
fn fixed_point_properties() {
    assert!(properties().is_ok());
}

fn performance() -> Result<(), SqlError> {
    let mut seed = 127;
    let mut values = Vec::new();
    for _ in 0..4096 {
        let cents = (random(&mut seed) % 200000000) as i128 - 100000000;
        values.push((Numeric::parse(&fixed(cents, 2))?, cents));
    }
    let mut state = Accumulator::new(Aggregate::Sum);
    let mut expected = 0i128;
    let start = Instant::now();
    for _ in 0..1000000 {
        let index = (random(&mut seed) % 4096) as usize;
        let (x, cents) = values.get(index).ok_or_else(overflow)?;
        state.add(x)?;
        expected += *cents;
    }
    let result = state.finish()?.ok_or_else(overflow)?;
    println!("million two-place inputs: {} us", start.elapsed().as_micros());
    assert!(result.to_string() == fixed(expected, 2));
    let a = Numeric::parse(&"9876543210".repeat(100))?;
    let b = Numeric::parse(&"1234567890".repeat(100))?;
    let start = Instant::now();
    let product = a.mul(&b)?;
    println!("1000 x 1000 digits: {} us", start.elapsed().as_micros());
    assert!(product.div_trunc(&b)? == a);
    Ok(())
}

#[test]
fn million_sums_and_wide_product() {
    assert!(performance().is_ok());
}

/// The short way to read a number gives what the long way gives.
#[test]
fn short_numbers() {
    let mut texts = Vec::new();
    for s in ["", ".", "-", "-.", "5.", ".5", "-0", "0.000", "-0.00", "1.2.3", "+1", " 1", "1e3", "1_0", "0x1", "0001.5000", "0.00010",
        "10000", "9999.9999", "123456789012345678", "1234567890123456789", ".123456789012345678", ".00000000000000001", "0.12345678901234567",
        "99999999.0000", "100000000000000000", "-1", "a", "1a", "1.a"] { texts.push(String::from(s)); }
    let mut seed = 7u64;
    for _ in 0..3000 {
        let mut s = String::new();
        seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
        let long = (seed >> 33) % 20;
        let point = (seed >> 40) % 20;
        if (seed >> 50) % 3 == 0 { s.push('-'); }
        for n in 0..long {
            if n == point { s.push('.'); }
            seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
            let digit = if (seed >> 60) % 2 == 0 { 0 } else { (seed >> 35) % 10 };
            s.push_str(&digit.to_string());
        }
        texts.push(s);
    }
    for s in texts {
        let short = Numeric::parse(&s).map(|n| format!("{:?}", n)).map_err(|e| e.message);
        let long = Numeric::parse_any(&s).map(|n| format!("{:?}", n)).map_err(|e| e.message);
        assert!(short == long, "{}", s);
    }
}

/// A sum is the same as that of the numbers added one by one, its scale included.
#[test]
fn sums_of_all_sizes() {
    let texts = ["0", "0.000", "1", "-1", "1.50", "-0.0001", "12345.6789", "0.00000001", "-99999999999999999999.9999999999999999",
        "99999999999999999999", "100000000000000000000", "0.0000000000000001", "0.00000000000000001", "-123456789012345678901234567890.5",
        "9999.99", "10000", "-10000.0000000000000000000", "NaN", "Infinity", "-Infinity"];
    let mut seed = 99u64;
    for round in 0..400usize {
        // Special values hide all others, so most rounds have none.
        let choice = if round % 8 == 0 { texts.len() } else if round % 8 == 1 { 11 } else { texts.len() - 3 };
        let mut state = Accumulator::new(Aggregate::Sum);
        let mut other = Accumulator::new(Aggregate::Sum);
        let mut plain = Numeric::zero(0);
        for i in 0..60 {
            seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
            let pick = (seed >> 33) as usize;
            let part = if i < 40 { &mut state } else { &mut other };
            if pick % 5 == 0 {
                let n = if pick % 2 == 0 { i64::MIN } else { (seed >> 1) as i64 };
                part.add_i64(n).unwrap();
                plain = plain.sum(&Numeric::from_i64(n));
            } else {
                let text = if round % 8 == 2 { "-99999999999999999999.9999999999999999" } else { texts[pick % choice] };
                let n = Numeric::parse(text).unwrap();
                part.add(&n).unwrap();
                plain = plain.sum(&n);
            }
        }
        state.merge(&other).unwrap();
        assert!(state.finish().unwrap().unwrap().to_string() == plain.to_string());
    }
}
