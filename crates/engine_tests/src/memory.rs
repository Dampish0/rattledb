//! The meter of the memory that statements hold.

use engine::memory::{configured, scope, Meter, Pool};
use std::sync::Arc;

const MB: usize = 1024 * 1024;

fn pool(limit: usize) -> &'static Pool { Box::leak(Box::new(Pool::new(limit))) }

#[test]
fn limit_of_one_statement_and_release() {
    let pool = pool(64 * MB);
    let m = Meter::of(pool);
    assert!(m.add(40 * MB).is_ok());
    assert!(m.add(9 * MB).map_err(|e| e.code == "53200") == Err(true));
    let mark = m.mark();
    assert!(m.add(8 * MB).is_ok());
    m.release(mark);
    assert!(m.mark() == 40 * MB);
    assert!(m.keep(MB).is_ok());
    m.release(0);
    assert!(m.total() == MB);
    m.clear();
    assert!(m.total() == 0 && pool.used() == 0);
}

#[test]
fn full_server_lets_small_statements_through() {
    let pool = pool(64 * MB);
    let a = Meter::of(pool);
    let b = Meter::of(pool);
    assert!(a.add(48 * MB).is_ok());
    assert!(b.add(32 * MB).is_err());
    assert!(b.add(15 * MB).is_ok());
    assert!(b.add(2 * MB).is_err());
    drop(a);
    assert!(b.add(2 * MB).is_ok());
    drop(b);
    assert!(pool.used() == 0);
}

#[test]
fn scope_gives_back() {
    let m = Arc::new(Meter::of(pool(64 * MB)));
    assert!(m.add(MB).is_ok());
    {
        let _inner = scope(&m);
        assert!(m.add(3 * MB).is_ok() && m.keep(MB).is_ok());
    }
    assert!(m.total() == MB);
}

#[test]
fn setting_or_half_of_the_machine() {
    let info = Some(2 * MB);
    assert!(configured(Some("1000"), info) == 1000);
    assert!(configured(Some("junk"), info) == MB);
    assert!(configured(None, None) == 4096 * MB);
}

#[test]
fn long_statements_and_binary_values_are_weighed_first() {
    let small = "values ".to_string() + &"(1),".repeat(1000) + "(1)";
    assert!(matches!(engine::memory::stating(&small), Ok(None)));
    // A long string is one value, whatever is in it.
    let text = format!("select '{}'", "(1),".repeat(MB));
    assert!(matches!(engine::memory::stating(&text), Ok(None)));
    let rows = "values ".to_string() + &"(1),".repeat(MB / 2) + "(1)";
    assert!(engine::memory::stating(&rows).map_or(true, |m| m.map_or(false, |m| m.total() > 100 * MB)));
    let ty = types::Type::Jsonb;
    let json = b"\x01[".iter().copied().chain(b"1,".repeat(MB)).chain(*b"1]").collect::<Vec<u8>>();
    assert!(engine::memory::receiving(ty, &json).map_or(true, |m| m.map_or(false, |m| m.total() > 16 * MB)));
    // Counts that the bytes can't hold don't count.
    let array = [[0, 0, 0, 1], [0; 4], [0, 0, 0, 23], [127, 255, 255, 255], [0, 0, 0, 1]].concat();
    assert!(matches!(engine::memory::receiving(types::Type::Int4.array(), &array), Ok(None)));
}
