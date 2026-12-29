//! Whole pages in the log, which are shorter there with `wal_compression`:
//!
//! ```text
//! 9 | tag u8 | page as storage::pack writes it
//! ```
//!
//! The tag is the one that the record has with a plain page: 6 for a table, and
//! those of crates/btree/src/ops.rs that bring a page. A directory has such
//! records only after `Feature::PackedImages`. A page that hardly gets
//! smaller stays plain, so a reader finds both kinds side by side.
use crate::redo::is_image;
use crate::{corrupt, Shared};
use crate::recovery::page_record;
use std::sync::atomic::Ordering;
use storage::{Page, PageOp, PAGE_SIZE};
use types::SqlError;
use wal::{Kind, PageFrame, Record};

const PACKED: u8 = 9;

/// How pages and their records are made.
#[derive(Clone, Copy, Default)]
pub(crate) struct Making {
    /// How many threads may help.
    pub helpers: usize,
    pub packs: bool,
}

/// The file that made pages are for, and whether the log gets them packed.
#[derive(Clone, Copy)]
pub(crate) struct Target {
    pub file: u32,
    pub packs: bool,
}

impl Target {
    /// The record of a whole page. `tag` is its one with a plain page.
    pub fn frame(self, n: u32, tag: &[u8], page: &Page) -> Result<PageFrame, SqlError> {
        if let (true, [tag]) = (self.packs, tag) {
            let mut packed = Vec::with_capacity(PAGE_SIZE);
            if storage::pack(page, &mut packed) { return PageFrame::new(self.file, n, &[PACKED, *tag], &packed); }
        }
        PageFrame::new(self.file, n, tag, page.as_slice())
    }
}

/// Pack the page of an encoded change, if it brings one and that is worth it.
fn shorten(payload: &mut Vec<u8>) {
    if !is_image(payload) { return; }
    let Some((tag, page)) = payload.split_first() else { return; };
    let Ok(page) = <&Page>::try_from(page) else { return; };
    let mut packed = Vec::with_capacity(PAGE_SIZE);
    if !storage::pack(page, &mut packed) { return; }
    let tag = *tag;
    payload.clear();
    payload.extend_from_slice(&[PACKED, tag]);
    payload.extend_from_slice(&packed);
}

/// What says which change a payload is: it begins with the tag.
pub(crate) fn told(payload: &[u8]) -> &[u8] {
    match payload {
        [PACKED, rest @ ..] => rest,
        _ => payload,
    }
}

/// The payload with a plain page, if this one has a packed one. Whatever the
/// bytes are, this makes one page or an error.
pub(crate) fn plain(payload: &[u8]) -> Result<Option<Vec<u8>>, SqlError> {
    let [PACKED, tag, packed @ ..] = payload else {
        return if payload.first() == Some(&PACKED) { Err(corrupt()) } else { Ok(None) };
    };
    let mut out = vec![0; PAGE_SIZE.saturating_add(1)];
    let (first, page) = out.split_first_mut().ok_or_else(corrupt)?;
    *first = *tag;
    let page: &mut Page = page.try_into().map_err(|_| corrupt())?;
    storage::unpack(packed, page).ok_or_else(corrupt)?;
    if *tag == PACKED || !is_image(&out) { return Err(corrupt()); }
    Ok(Some(out))
}

/// The page that a frame brings. `room` has it if the frame's is packed.
pub(crate) fn page<'a>(frame: &'a PageFrame, room: &'a mut Vec<u8>) -> Result<&'a Page, SqlError> {
    let payload = match plain(frame.payload())? {
        Some(made) => { *room = made; room.as_slice() }
        None => frame.payload(),
    };
    payload.get(1..).and_then(|p| p.try_into().ok()).ok_or_else(corrupt)
}

impl Shared {
    /// Whether the transaction that writes now packs its page images. Each
    /// begins without that (`Txn::pack_images`).
    pub(crate) fn packs(&self) -> bool { self.packs.load(Ordering::Relaxed) }

    pub(crate) fn making(&self, helpers: usize) -> Making { Making { helpers, packs: self.packs() } }

    /// The record of a change of a table's page.
    pub(crate) fn page_change(&self, rel: u32, n: u32, op: &PageOp) -> Record {
        let mut kind = page_record(rel, n, op);
        if let (PageOp::FullImage(_), Kind::PageRedo { payload, .. }) = (op, &mut kind) { self.shorten(payload); }
        Record::new(0, 0, kind)
    }

    /// Pack the page in an encoded change, if there is one and the writer
    /// wants that.
    pub(crate) fn shorten(&self, payload: &mut Vec<u8>) { if self.packs() { shorten(payload); } }
}

impl crate::Txn {
    /// Whether this transaction packs the page images that it makes from now
    /// on. The first time this writes to the control file, so a private
    /// transaction says it before others wait for it. If the directory can't
    /// have the feature the images stay plain, as nobody depends on it.
    pub fn pack_images(&mut self, store: &crate::Store, on: bool) {
        self.packs = on && store.need(crate::Feature::PackedImages).is_ok();
        if self.owner.is_some() { store.inner.packs.store(self.packs, Ordering::Relaxed); }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn text() -> Page {
        let mut page = [0; PAGE_SIZE];
        for (n, b) in page.iter_mut().enumerate().skip(4000) { *b = (n % 97) as u8 ^ (n / 700) as u8; }
        page
    }

    fn noise() -> Page {
        let mut page = [0; PAGE_SIZE];
        let mut x = 88172645463325252u64;
        for b in &mut page { x ^= x << 13; x ^= x >> 7; x ^= x << 17; *b = x as u8; }
        page
    }

    #[test]
    fn frames_and_payloads_have_the_same_bytes() {
        for (page, smaller) in [(text(), true), (noise(), false), ([0; PAGE_SIZE], true)] {
            for tag in [6u8, 32, 33, 34, 37, 38, 42, 44] {
                let mut payload = vec![tag];
                payload.extend_from_slice(&page);
                let before = payload.clone();
                shorten(&mut payload);
                assert!((payload.len() < before.len() / 2) == smaller && (payload == before) != smaller);
                assert!(is_image(&payload) && crate::redo::is_index(&payload) == (tag != 6));
                let Ok(frame) = (Target { file: 7, packs: true }).frame(3, &[tag], &page) else { panic!("no frame") };
                assert!(frame.payload() == payload.as_slice());
                let mut room = Vec::new();
                assert!(matches!(super::page(&frame, &mut room), Ok(p) if *p == page));
                assert!(plain(&payload).ok() == Some(if smaller { Some(before.clone()) } else { None }));
                let Ok(frame) = (Target { file: 7, packs: false }).frame(3, &[tag], &page) else { panic!("no frame") };
                assert!(frame.payload() == before.as_slice());
            }
        }
        // What brings no page stays.
        for payload in [vec![], vec![2, 0, 0, 1, 0, 5], vec![43; PAGE_SIZE + 1], vec![6; 100]] {
            let mut same = payload.clone();
            shorten(&mut same);
            assert!(same == payload);
        }
    }

    #[test]
    fn damaged_images_are_errors() {
        let mut good = vec![6];
        good.extend_from_slice(&text());
        shorten(&mut good);
        for bad in [&[PACKED][..], &[PACKED, 6], &[PACKED, PACKED, 6, 0], &[PACKED, 6, 255, 255, 255], &[PACKED, 43, 0]] {
            assert!(plain(bad).is_err() && !is_image(bad.get(..1).unwrap_or_default()));
        }
        // Neither a change without a page nor another packed one is in one.
        for tag in [0, 2, 9, 35, 43, 200] {
            let mut other = good.clone();
            other[1] = tag;
            assert!(plain(&other).is_err() && !is_image(&other));
        }
        for end in 0..good.len() { assert!(end == 0 || plain(&good[..end]).is_err()); }
        let mut seed = 5u32;
        for _ in 0..20_000 {
            let mut bytes = good.clone();
            for _ in 0..3 {
                seed = seed.wrapping_mul(1664525).wrapping_add(1013904223);
                let at = 2 + (seed >> 8) as usize % (bytes.len() - 2);
                bytes[at] = (seed >> 3) as u8;
            }
            assert!(!matches!(plain(&bytes), Ok(Some(p)) if p.len() != PAGE_SIZE + 1));
        }
    }
}
