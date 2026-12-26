//! Work that helper threads do ahead of the one that needs it.

use engine::ahead;

/// Doubles the numbers up to `end`, and fails where `bad` says so.
fn run(helpers: usize, end: usize, bad: Option<usize>, unread: bool) -> (Vec<usize>,Result<(),usize>) {
    let mut at = 0usize;
    let mut seen = Vec::new();
    let result = ahead(helpers,&mut || {
        if at == end { return if unread { Err(end) } else { Ok(None) }; }
        at = at.saturating_add(1);
        Ok(Some((at,1 << 20)))
    },&|n: usize| {
        // Some pieces take longer than those after them.
        if n % 7 == 1 { std::thread::sleep(std::time::Duration::from_millis(1)); }
        n.saturating_mul(2)
    },&mut |n: usize| {
        if bad == Some(n) { return Err(n); }
        seen.push(n);
        Ok(())
    });
    (seen,result)
}

#[test]
fn pieces_are_finished_in_order() {
    let all: Vec<usize> = (1..=200).map(|n: usize| n.saturating_mul(2)).collect();
    for helpers in 0..4 { assert!(run(helpers,200,None,false) == (all.clone(),Ok(()))); }
    assert!(run(2,0,None,false) == (Vec::new(),Ok(())));
}

#[test]
fn the_first_error_counts() {
    for helpers in 0..4 {
        assert!(run(helpers,200,Some(6),false) == (vec![2,4],Err(6)));
        // What can't be read comes after all that was.
        assert!(run(helpers,3,None,true) == (vec![2,4,6],Err(3)));
    }
}
