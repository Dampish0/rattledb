//! Heap line pointers are eight bytes each. A slot is a zero-based index
//! into that array, never a byte offset. Tuple contents are opaque.

use types::SqlError;
use crate::page::{self, Header, Page, HEADER_SIZE, HEAP, PAGE_SIZE};
use crate::corrupt;

const LINE: usize = 8;
const UNUSED: u16 = 0;
const NORMAL: u16 = 1;
const DEAD: u16 = 2;
pub const MAX_TUPLE_SIZE: usize = PAGE_SIZE - HEADER_SIZE - LINE;

/// PostgreSQL reports the aligned size of the whole tuple, including its header.
pub fn check_size(len: usize) -> Result<(), SqlError> {
    if len > MAX_TUPLE_SIZE {
        let aligned = (len as u128 + 7) & !7u128;
        return Err(SqlError::new("54000", format!(
            "row is too big: size {}, maximum size {}", aligned, MAX_TUPLE_SIZE)));
    }
    Ok(())
}

pub fn init(p: &mut Page) {
    *p = [0; PAGE_SIZE];
    page::set_header(p, Header {
        lsn: 0, page_type: HEAP, flags: 0, lower: HEADER_SIZE as u16, upper: PAGE_SIZE as u16,
    });
}

fn layout(p: &Page) -> Result<Header, SqlError> {
    let h = page::header(p)?;
    if h.page_type != HEAP || (h.lower as usize - HEADER_SIZE) % LINE != 0 {
        return Err(corrupt());
    }
    Ok(h)
}

fn count(h: Header) -> u16 {
    ((h.lower as usize - HEADER_SIZE) / LINE) as u16
}

// All arithmetic fits even for slot 65535 on the x86-64 target.
fn pointer(slot: u16) -> usize {
    HEADER_SIZE + slot as usize * LINE
}

/// Where the row of a slot starts, its length and its state, in one read:
/// a change of a row looks at every line pointer of the page.
fn line(p: &Page, slot: u16) -> (u16, u16, u16) {
    let at = pointer(slot);
    let mut bytes = [0; LINE];
    if let Some(src) = p.get(at..at.saturating_add(LINE)) {
        bytes.copy_from_slice(src);
    }
    let v = u64::from_le_bytes(bytes);
    (v as u16, (v >> 16) as u16, (v >> 32) as u16)
}

fn state(p: &Page, slot: u16) -> u16 {
    page::word(p, pointer(slot) + 4)
}

fn set_line(p: &mut Page, slot: u16, off: u16, len: u16, kind: u16) {
    let at = pointer(slot);
    page::put(p, at, &off.to_le_bytes());
    page::put(p, at + 2, &len.to_le_bytes());
    page::put(p, at + 4, &kind.to_le_bytes());
}

fn bounds(p: &Page, slot: u16, h: Header) -> Result<std::ops::Range<usize>, SqlError> {
    let (off, len, _) = line(p, slot);
    span(off, len, h)
}

fn span(off: u16, len: u16, h: Header) -> Result<std::ops::Range<usize>, SqlError> {
    let start = off as usize;
    let end = start + len as usize;
    if start < h.upper as usize || end > PAGE_SIZE {
        return Err(corrupt());
    }
    Ok(start..end)
}

/// Mark the bytes from `start` to `end`, one bit each. False if one was
/// marked before or is outside of the page. Every change of a row checks its
/// whole page, so this goes by words.
fn claim(used: &mut [u64; PAGE_SIZE / 64], start: usize, end: usize) -> bool {
    let mut at = start;
    while at < end {
        let bit = at % 64;
        let n = (64 - bit).min(end - at);
        let mask = (u64::MAX >> ((64 - n) % 64)) << bit;
        let Some(word) = used.get_mut(at / 64) else { return false };
        if *word & mask != 0 {
            return false;
        }
        *word |= mask;
        at += n;
    }
    true
}

/// Check every pointer, including overlap, before trusting a disk or WAL image.
pub fn validate(p: &Page) -> Result<(), SqlError> {
    let h = layout(p)?;
    let mut used = [0u64; PAGE_SIZE / 64];
    for slot in 0..count(h) {
        let (off, len, kind) = line(p, slot);
        match kind {
            NORMAL => {
                let row = span(off, len, h)?;
                if !claim(&mut used, row.start, row.end) {
                    return Err(corrupt());
                }
            }
            UNUSED | DEAD if off == 0 && len == 0 => {}
            _ => return Err(corrupt()),
        }
    }
    Ok(())
}

/// Missing and deleted slots return None. Check the target pointer before reading.
pub fn get(p: &Page, slot: u16) -> Result<Option<&[u8]>, SqlError> {
    let h = layout(p)?;
    if slot >= count(h) {
        return Ok(None);
    }
    match state(p, slot) {
        UNUSED | DEAD => Ok(None),
        NORMAL => Ok(Some(p.get(bounds(p, slot, h)?).ok_or_else(corrupt)?)),
        _ => Err(corrupt()),
    }
}

/// Visit live slots in order without allocating a row list.
pub fn visit<F>(p: &Page, mut row: F) -> Result<(), SqlError>
where F: FnMut(u16, &[u8]) -> Result<(), SqlError> {
    validate(p)?;
    for slot in 0..count(layout(p)?) {
        if let Some(bytes) = get(p, slot)? {
            row(slot, bytes)?;
        }
    }
    Ok(())
}

/// Contiguous bytes including room needed for any new line pointer.
pub fn free_space(p: &Page) -> Result<usize, SqlError> {
    let h = layout(p)?;
    Ok((h.upper - h.lower) as usize)
}

/// M2 has no historic readers, so even a dead slot can be reused immediately.
fn candidate(p: &Page, h: Header) -> u16 {
    for slot in 0..count(h) {
        if state(p, slot) != NORMAL {
            return slot;
        }
    }
    count(h)
}

/// Capacity after packing. None means there isn't even room for an empty row.
pub(crate) fn capacity(p: &Page) -> Result<Option<usize>, SqlError> {
    Ok(survey(p)?.0)
}

/// The capacity of a page and, if all of its slots have a row, their number.
pub(crate) fn survey(p: &Page) -> Result<(Option<usize>, Option<u16>), SqlError> {
    let h = layout(p)?;
    let mut lower = h.lower as usize;
    let mut full = true;
    let mut total = 0;
    for slot in 0..count(h) {
        let (_, len, kind) = line(p, slot);
        if kind == NORMAL {
            total += len as usize;
        } else {
            full = false;
        }
    }
    if full {
        lower += LINE;
    }
    Ok((PAGE_SIZE.checked_sub(lower + total), if full { Some(count(h)) } else { None }))
}

/// Insert at the lowest available slot. A fragmented page may need Compact first.
pub fn insert(p: &mut Page, bytes: &[u8]) -> Result<Option<u16>, SqlError> {
    check_size(bytes.len())?;
    validate(p)?;
    let h = layout(p)?;
    insert_at(p, candidate(p, h), bytes)
}

/// Redo can target any vacant existing slot or append the next slot.
pub(crate) fn insert_at(p: &mut Page, slot: u16, bytes: &[u8]) -> Result<Option<u16>, SqlError> {
    let mut h = layout(p)?;
    if slot > count(h) || (slot < count(h) && state(p, slot) == NORMAL) {
        return Err(corrupt());
    }
    if slot == count(h) {
        h.lower += LINE as u16;
    }
    if h.lower as usize + bytes.len() > h.upper as usize {
        return Ok(None);
    }
    h.upper -= bytes.len() as u16;
    page::put(p, h.upper as usize, bytes);
    set_line(p, slot, h.upper, bytes.len() as u16, NORMAL);
    page::set_header(p, h);
    Ok(Some(slot))
}

/// The slot that a row of `len` bytes gets if the page needn't be packed for it.
pub(crate) fn vacancy(p: &Page, len: usize) -> Result<Option<u16>, SqlError> {
    let h = layout(p)?;
    let slot = candidate(p, h);
    let line = if slot == count(h) { LINE } else { 0 };
    let lower = (h.lower as usize).saturating_add(line);
    Ok(if lower.saturating_add(len) <= h.upper as usize { Some(slot) } else { None })
}

/// The slot after the last one, if the page has just `slots` and a row of
/// `len` bytes fits without packing.
pub(crate) fn tail(p: &Page, slots: u16, len: usize) -> Result<Option<u16>, SqlError> {
    let h = layout(p)?;
    let lower = (h.lower as usize).saturating_add(LINE);
    Ok(if count(h) == slots && lower.saturating_add(len) <= h.upper as usize { Some(slots) } else { None })
}

/// What a page has room for once a row of `len` bytes has taken a new slot.
pub(crate) fn after(room: usize, len: usize) -> Option<usize> { room.checked_sub(len)?.checked_sub(LINE) }

/// A page with one row, given in pieces. `flags` say who owns the page.
pub fn single(flags: u8, pieces: &[&[u8]]) -> Result<Box<Page>, SqlError> {
    let len = pieces.iter().fold(0usize, |n, piece| n.saturating_add(piece.len()));
    check_size(len)?;
    let mut p = Box::new([0; PAGE_SIZE]);
    let upper = PAGE_SIZE.saturating_sub(len);
    let mut at = upper;
    for piece in pieces {
        page::put(&mut p, at, piece);
        at = at.saturating_add(piece.len());
    }
    set_line(&mut p, 0, upper as u16, len as u16, NORMAL);
    page::set_header(&mut p, Header {
        lsn: 0, page_type: HEAP, flags, lower: (HEADER_SIZE + LINE) as u16, upper: upper as u16,
    });
    Ok(p)
}

pub fn delete(p: &mut Page, slot: u16) -> Result<(), SqlError> {
    validate(p)?;
    remove(p, slot)
}

/// The same on a page whose layout has been checked.
pub(crate) fn remove(p: &mut Page, slot: u16) -> Result<(), SqlError> {
    get(p, slot)?.ok_or_else(corrupt)?;
    set_line(p, slot, 0, 0, DEAD);
    Ok(())
}

/// Exchange `gone` bytes at `at` of the only row of a page, as `single` makes
/// them, for `new`. The rest of the row moves, and nothing is left of it where
/// the row doesn't reach any more, so the page is what `single` would make of
/// the new row.
pub fn splice(p: &mut Page, at: usize, gone: usize, new: &[&[u8]]) -> Result<(), SqlError> {
    let mut h = layout(p)?;
    let (off, len, kind) = line(p, 0);
    let (start, len) = (off as usize, len as usize);
    if count(h) != 1 || kind != NORMAL || off != h.upper || start.saturating_add(len) != PAGE_SIZE {
        return Err(corrupt());
    }
    let left = at.checked_add(gone).and_then(|end| len.checked_sub(end)).ok_or_else(corrupt)?;
    let more = new.iter().fold(0usize, |n, piece| n.saturating_add(piece.len()));
    let size = at.saturating_add(left).saturating_add(more);
    check_size(size)?;
    let first = PAGE_SIZE.saturating_sub(size);
    // Only what is before the place moves: rows end where the page ends.
    p.copy_within(start..start.saturating_add(at), first);
    if let Some(rest) = p.get_mut(start..first) { rest.fill(0); }
    let mut place = first.saturating_add(at);
    for piece in new {
        page::put(p, place, piece);
        place = place.saturating_add(piece.len());
    }
    h.upper = first as u16;
    set_line(p, 0, h.upper, size as u16, NORMAL);
    page::set_header(p, h);
    Ok(())
}

/// Write over bytes of a row without changing its length.
pub fn patch(p: &mut Page, slot: u16, at: usize, bytes: &[u8]) -> Result<(), SqlError> {
    let h = layout(p)?;
    if slot >= count(h) || state(p, slot) != NORMAL { return Err(corrupt()); }
    let row = bounds(p, slot, h)?;
    if at.saturating_add(bytes.len()) > row.len() { return Err(corrupt()); }
    page::put(p, row.start.saturating_add(at), bytes);
    Ok(())
}

/// Delete several rows. One that isn't there is an error, and the page is of
/// no use then.
pub(crate) fn delete_all(p: &mut Page, slots: &[u16]) -> Result<(), SqlError> {
    validate(p)?;
    for slot in slots {
        get(p, *slot)?.ok_or_else(corrupt)?;
        set_line(p, *slot, 0, 0, DEAD);
    }
    Ok(())
}

/// Repack in slot order, optionally replacing one row. Build the new image
/// separately so a failed growth leaves the old bytes intact.
fn pack(p: &mut Page, change: Option<(u16, &[u8])>) -> Result<bool, SqlError> {
    let mut h = layout(p)?;
    let mut next = [0; PAGE_SIZE];
    h.upper = PAGE_SIZE as u16;
    for slot in 0..count(h) {
        if let Some(old) = get(p, slot)? {
            let bytes = match change {
                Some((target, bytes)) if target == slot => bytes,
                _ => old,
            };
            if h.lower as usize + bytes.len() > h.upper as usize {
                return Ok(false);
            }
            h.upper -= bytes.len() as u16;
            page::put(&mut next, h.upper as usize, bytes);
            set_line(&mut next, slot, h.upper, bytes.len() as u16, NORMAL);
        }
    }
    page::set_header(&mut next, h);
    *p = next;
    Ok(true)
}

/// Preserve every live slot, turning dead pointers into unused pointers.
pub fn compact(p: &mut Page) -> Result<(), SqlError> {
    validate(p)?;
    if !pack(p, None)? {
        return Err(corrupt());
    }
    Ok(())
}

/// Slot count before a logged edit, including vacant slots.
pub fn slots(p: &Page) -> Result<u16, SqlError> {
    if page::header(p)?.page_type == page::FREE { Ok(0) } else { Ok(count(layout(p)?)) }
}

/// Restore one slot in a private page copy. Undoing an append also releases
/// its line pointer, or a preceding shrink might no longer be reversible.
/// Repeating the operation, including after a WAL prefix, is harmless.
pub fn restore(p: &mut Page, slot: u16, prior: u16, row: Option<&[u8]>) -> Result<(), SqlError> {
    let current = slots(p)?;
    if slot > prior || prior > current || (slot == prior && row.is_some())
        || (current > prior && (slot != prior || current - prior != 1)) {
        return Err(corrupt());
    }
    if slot == current {
        return Ok(());
    }
    if get(p, slot)?.is_some() {
        delete(p, slot)?;
    }
    if current > prior {
        let mut h = layout(p)?;
        h.lower -= LINE as u16;
        page::set_header(p, h);
    }
    if let Some(bytes) = row {
        check_size(bytes.len())?;
        compact(p)?;
        insert_at(p, slot, bytes)?.ok_or_else(corrupt)?;
    }
    Ok(())
}

/// Take back a run of inserts, which filled the vacant slots `used` and
/// appended all from `slots` on. Repeating it is harmless.
pub fn vacate(p: &mut Page, slots: u16, used: &[u16]) -> Result<(), SqlError> {
    if page::header(p)?.page_type == page::FREE && slots == 0 && used.is_empty() {
        return Ok(());
    }
    validate(p)?;
    let mut h = layout(p)?;
    if count(h) < slots || used.iter().any(|slot| *slot >= slots) {
        return Err(corrupt());
    }
    for slot in used { set_line(p, *slot, 0, 0, DEAD); }
    h.lower = u16::try_from(pointer(slots)).map_err(|_| corrupt())?;
    page::set_header(p, h);
    Ok(())
}

/// Put in tuples from the first on while they fit, each in the lowest vacant
/// slot. The slots taken, in rising order. The page must be packed.
pub(crate) fn fill(p: &mut Page, rows: &[&[u8]]) -> Result<Vec<u16>, SqlError> {
    validate(p)?;
    let mut taken = Vec::new();
    let mut slot = 0u16;
    for bytes in rows {
        let end = count(layout(p)?);
        while slot < end && state(p, slot) == NORMAL { slot = slot.saturating_add(1); }
        if insert_at(p, slot, bytes)?.is_none() { break; }
        taken.push(slot);
    }
    Ok(taken)
}

/// How many of these tuples, from the first on, a new page takes.
pub fn fitting(rows: &[&[u8]]) -> usize {
    let mut used = HEADER_SIZE;
    rows.iter().take_while(|row| {
        used = used.saturating_add(LINE).saturating_add(row.len());
        used <= PAGE_SIZE
    }).count()
}

/// A new page with exactly these tuples, in slots from zero on.
pub fn filled(rows: &[&[u8]]) -> Result<Box<Page>, SqlError> {
    let mut p = Box::new([0; PAGE_SIZE]);
    init(&mut p);
    for (slot, bytes) in rows.iter().enumerate() {
        check_size(bytes.len())?;
        let slot = u16::try_from(slot).map_err(|_| corrupt())?;
        insert_at(&mut p, slot, bytes)?.ok_or_else(corrupt)?;
    }
    Ok(p)
}

/// Whether a page has room for this many slots and bytes of tuples.
pub fn holds(slots: usize, bytes: usize) -> bool {
    slots.saturating_mul(LINE).saturating_add(HEADER_SIZE).saturating_add(bytes) <= PAGE_SIZE
}

/// A new page with each of these tuples in its slot. The slots rise, and those
/// left out are vacant.
pub fn laid(rows: &[(u16, &[u8])]) -> Result<Box<Page>, SqlError> { laid_among(0, rows) }

/// `laid` with at least this many slots.
fn laid_among(slots: u16, rows: &[(u16, &[u8])]) -> Result<Box<Page>, SqlError> {
    let mut p = Box::new([0; PAGE_SIZE]);
    init(&mut p);
    let slots = rows.last().map_or(0, |r| usize::from(r.0).saturating_add(1)).max(usize::from(slots));
    if !holds(slots, rows.iter().fold(0usize, |n, r| n.saturating_add(r.1.len()))) { return Err(corrupt()); }
    let mut upper = PAGE_SIZE;
    let mut next = 0u16;
    for (slot, bytes) in rows {
        if *slot < next { return Err(corrupt()); }
        next = slot.checked_add(1).ok_or_else(corrupt)?;
        upper = upper.checked_sub(bytes.len()).ok_or_else(corrupt)?;
        page::put(&mut p, upper, bytes);
        set_line(&mut p, *slot, upper as u16, bytes.len() as u16, NORMAL);
    }
    let lower = HEADER_SIZE.saturating_add(slots.saturating_mul(LINE));
    page::set_header(&mut p, Header { lsn: 0, page_type: HEAP, flags: 0, lower: lower as u16, upper: upper as u16 });
    Ok(p)
}

/// Which of these new tuples have to go elsewhere, so that the page can hold
/// the others: as few as possible from the end. They are given by their slots
/// in rising order.
pub fn crowded(p: &Page, new: &[(u16, &[u8])]) -> Result<Vec<bool>, SqlError> {
    let slots = slots(p)?;
    let mut size = 0usize;
    for slot in 0..slots { size = size.saturating_add(get(p, slot)?.map_or(0, |tuple| tuple.len())); }
    for (slot, bytes) in new {
        let old = get(p, *slot)?.ok_or_else(corrupt)?.len();
        size = size.saturating_sub(old).saturating_add(bytes.len());
    }
    let mut gone = vec![false; new.len()];
    for (gone, (_, bytes)) in gone.iter_mut().zip(new).rev() {
        if holds(usize::from(slots), size) { break; }
        *gone = true;
        size = size.saturating_sub(bytes.len());
    }
    Ok(gone)
}

/// The page with new bytes for these tuples, given by their slots in rising
/// order, or without them, and which of them it took. One after the other,
/// each is left as it was if the page can't hold what it is to be.
pub fn renewed(p: &Page, new: &[(u16, Option<&[u8]>)]) -> Result<(Box<Page>, Vec<bool>), SqlError> {
    let slots = slots(p)?;
    let mut rows: Vec<(u16, &[u8])> = Vec::with_capacity(usize::from(slots));
    for slot in 0..slots { if let Some(tuple) = get(p, slot)? { rows.push((slot, tuple)); } }
    let mut size = rows.iter().fold(0usize, |n, r| n.saturating_add(r.1.len()));
    // What goes makes room for those before it, too.
    let mut gone = Vec::new();
    for (slot, _) in new.iter().filter(|(_, bytes)| bytes.is_none()) {
        size = size.saturating_sub(get(p, *slot)?.ok_or_else(corrupt)?.len());
        gone.push(*slot);
    }
    let mut taken = Vec::with_capacity(new.len());
    let mut at = 0usize;
    for (slot, bytes) in new {
        while rows.get(at).map_or(false, |r| r.0 < *slot) { at = at.saturating_add(1); }
        let row = rows.get_mut(at).filter(|r| r.0 == *slot).ok_or_else(corrupt)?;
        let Some(bytes) = bytes else { taken.push(true); continue; };
        let next = size.saturating_sub(row.1.len()).saturating_add(bytes.len());
        let fits = holds(usize::from(slots), next);
        if fits {
            row.1 = bytes;
            size = next;
        }
        taken.push(fits);
    }
    if !gone.is_empty() { rows.retain(|r| gone.binary_search(&r.0).is_err()); }
    Ok((laid_among(slots, &rows)?, taken))
}

/// Preserve the TID, packing on growth only. False means a page move is needed.
pub fn update_in_place(p: &mut Page, slot: u16, bytes: &[u8]) -> Result<bool, SqlError> {
    check_size(bytes.len())?;
    validate(p)?;
    replace(p, slot, bytes)
}

/// The same on a page whose layout has been checked.
pub(crate) fn replace(p: &mut Page, slot: u16, bytes: &[u8]) -> Result<bool, SqlError> {
    let len = get(p, slot)?.ok_or_else(corrupt)?.len();
    if bytes.len() > len {
        return pack(p, Some((slot, bytes)));
    }
    let off = page::word(p, pointer(slot));
    page::put(p, off as usize, bytes);
    set_line(p, slot, off, bytes.len() as u16, NORMAL);
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A page is laid with vacant slots between its rows, up to the last byte.
    #[test]
    fn lays_rows_in_their_slots() {
        let long = vec![7u8; PAGE_SIZE - HEADER_SIZE - 6 * LINE - 3];
        let p = laid(&[(1, &[1, 2, 3]), (5, &long)]).unwrap();
        assert!(validate(&p) == Ok(()) && slots(&p) == Ok(6) && free_space(&p) == Ok(0));
        assert!(get(&p, 0) == Ok(None) && get(&p, 1) == Ok(Some(&[1u8, 2, 3][..])) && get(&p, 5) == Ok(Some(&long[..])));
        assert!(laid(&[(1, &[1, 2, 3, 4]), (5, &long)]).is_err() && laid(&[(5, &[1]), (5, &[1])]).is_err());
        let empty = laid(&[]).unwrap();
        assert!(validate(&empty) == Ok(()) && slots(&empty) == Ok(0));
    }

    /// New tuples take the place of the old ones while there is room, and each
    /// page on the way there could have been.
    #[test]
    fn renews_what_fits() {
        let old = vec![1u8; 1000];
        let mut p = laid(&[(0, &old), (2, &old), (3, &old), (4, &old), (5, &old), (6, &old), (7, &old), (9, &old)]).unwrap();
        delete(&mut p, 9).unwrap();
        let (long, short) = (vec![2u8; 1500], vec![3u8; 10]);
        let new: Vec<(u16, Option<&[u8]>)> = vec![(0, Some(&long)), (2, Some(&long)), (3, Some(&long)), (5, Some(&short)), (6, Some(&long))];
        let (q, taken) = renewed(&p, &new).unwrap();
        assert!(taken == vec![true, true, false, true, true]);
        assert!(validate(&q) == Ok(()) && slots(&q) == Ok(10));
        for (slot, row) in [(0u16, Some(&long)), (1, None), (2, Some(&long)), (3, Some(&old)), (4, Some(&old)), (5, Some(&short)), (6, Some(&long)), (7, Some(&old)), (9, None)] {
            assert!(get(&q, slot) == Ok(row.map(|r| r.as_slice())));
        }
        for slot in [1, 9, 20] {
            for new in [None, Some(short.as_slice())] { assert!(renewed(&p, &[(slot, new)]).is_err()); }
            assert!(crowded(&p, &[(slot, &short)]).is_err());
        }
        assert!(renewed(&p, &[(2, Some(&short)), (0, Some(&short))]).is_err());
        // Without the last two, there is room for all others.
        let all: Vec<(u16, &[u8])> = [0, 2, 3, 4, 5, 6, 7].iter().map(|slot| (*slot, long.as_slice())).collect();
        let gone = crowded(&p, &all).unwrap();
        assert!(gone == vec![false, false, false, false, false, true, true]);
        let new: Vec<(u16, Option<&[u8]>)> = all.iter().zip(&gone).map(|(r, gone)| (r.0, (!gone).then_some(r.1))).collect();
        let (q, taken) = renewed(&p, &new).unwrap();
        assert!(!taken.contains(&false) && validate(&q) == Ok(()));
        for (slot, row) in &new { assert!(get(&q, *slot) == Ok(*row)); }
        assert!(crowded(&p, &[(0, &short), (7, &long)]) == Ok(vec![false, false]));
    }

    /// A row changed at any place gives the page that has the new row from the
    /// start.
    #[test]
    fn splices_like_a_new_page() {
        let row: Vec<u8> = (0..200u8).collect();
        for (at, gone, new) in [(0, 0, vec![1u8, 2]), (200, 0, vec![7; 90]), (15, 30, vec![]), (15, 3, vec![9; 40]),
            (60, 40, vec![5; 7]), (0, 200, vec![3]), (100, 5, vec![4; 5])] {
            let mut p = single(2, &[&row]).unwrap();
            splice(&mut p, at, gone, &[new.get(..new.len() / 2).unwrap(), new.get(new.len() / 2..).unwrap()]).unwrap();
            let expected = single(2, &[row.get(..at).unwrap(), &new, row.get(at + gone..).unwrap()]).unwrap();
            assert!(p == expected && validate(&p) == Ok(()));
        }
        let mut p = single(2, &[&row]).unwrap();
        let before = p.clone();
        for (at, gone, new) in [(201, 0, 0), (190, 11, 0), (usize::MAX, 2, 0), (0, 0, MAX_TUPLE_SIZE - 199)] {
            assert!(splice(&mut p, at, gone, &[&vec![1; new]]).is_err() && p == before);
        }
        splice(&mut p, 200, 0, &[&vec![1; MAX_TUPLE_SIZE - 200]]).unwrap();
        assert!(validate(&p) == Ok(()) && free_space(&p) == Ok(0));
        assert!(patch(&mut p, 0, MAX_TUPLE_SIZE - 1, &[8, 8]).is_err() && patch(&mut p, 1, 0, &[8]).is_err());
        assert!(patch(&mut p, 0, 199, &[8, 8]) == Ok(()));
        assert!(get(&p, 0).unwrap().unwrap().get(198..202) == Some(&[198, 8, 8, 1][..]));
        // Two rows, or none.
        let mut p = filled(&[b"a", b"b"]).unwrap();
        assert!(splice(&mut p, 0, 0, &[]).is_err());
        init(&mut p);
        assert!(splice(&mut p, 0, 0, &[]).is_err());
    }

    #[test]
    fn claims_each_byte_once() {
        for (start, end) in [(0, 1), (0, 64), (63, 65), (5, 200), (64, 128), (100, 100), (8000, 8192)] {
            let mut used = [0; PAGE_SIZE / 64];
            assert!(claim(&mut used, start, end));
            let marked = used.iter().fold(0usize, |n, w| n + w.count_ones() as usize);
            assert!(marked == end - start);
            for at in 0..PAGE_SIZE {
                let mut copy = used;
                assert!(claim(&mut copy, at, at + 1) == (at < start || at >= end));
            }
        }
        assert!(!claim(&mut [0; PAGE_SIZE / 64], 8190, 8193));
    }

    #[test]
    fn fill_reuse_and_pack() {
        let mut p = [0; PAGE_SIZE];
        init(&mut p);
        for slot in 0..1021 {
            assert!(insert(&mut p, &[]) == Ok(Some(slot)));
        }
        assert!(insert(&mut p, &[]) == Ok(None));
        init(&mut p);
        assert!(insert(&mut p, &[1; 4000]) == Ok(Some(0)));
        assert!(insert(&mut p, &[2; 4152]) == Ok(Some(1)));
        assert!(free_space(&p) == Ok(0));
        assert!(delete(&mut p, 0).is_ok());
        assert!(get(&p, 0) == Ok(None));
        assert!(compact(&mut p).is_ok());
        assert!(get(&p, 1) == Ok(Some([2; 4152].as_slice())));
        assert!(insert(&mut p, b"new") == Ok(Some(0)));
        assert!(update_in_place(&mut p, 0, &[3; 4001]) == Ok(false));
        assert!(get(&p, 0) == Ok(Some(b"new".as_slice())));
        page::put(&mut p, pointer(0), &[0, 0]);
        assert!(validate(&p).is_err());
    }

    #[test]
    fn filled_and_taken_back() {
        let mut p = [0; PAGE_SIZE];
        assert!(vacate(&mut p, 0, &[]).is_ok());
        init(&mut p);
        for i in 0..3 { assert!(insert(&mut p, b"first") == Ok(Some(i))); }
        assert!(delete(&mut p, 1).is_ok() && compact(&mut p).is_ok());
        let rows: Vec<&[u8]> = vec![&[7; 2000]; 6];
        assert!(fill(&mut p, &rows) == Ok(vec![1, 3, 4, 5]));
        assert!(validate(&p).is_ok() && slots(&p) == Ok(6));
        for _ in 0..2 {
            assert!(vacate(&mut p, 3, &[1]).is_ok());
            assert!(validate(&p).is_ok() && slots(&p) == Ok(3));
            assert!(get(&p, 0) == Ok(Some(b"first".as_slice())) && get(&p, 1) == Ok(None));
            assert!(get(&p, 2) == Ok(Some(b"first".as_slice())));
        }
        assert!(vacate(&mut p, 4, &[]).is_err() && vacate(&mut p, 3, &[3]).is_err());
        assert!(compact(&mut p).is_ok());
        assert!(fill(&mut p, &rows) == Ok(vec![1, 3, 4, 5]));
    }

    #[test]
    fn row_limit() {
        let mut p = [0; PAGE_SIZE];
        init(&mut p);
        assert!(insert(&mut p, &[1; 8160]) == Ok(Some(0)));
        assert!(insert(&mut p, &[1; 8161]) == Err(SqlError::new("54000",
            "row is too big: size 8168, maximum size 8160".to_string())));
    }
}
