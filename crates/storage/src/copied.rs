//! Neighbouring pages of a relation, copied at once. Whoever reads a whole
//! relation asks the disk a few large questions this way instead of many small
//! ones, leaves the pool to others, and can hand the copy to another thread.
//! That thread also checks what came from the file, which takes longer than
//! reading it from the system's memory.

use std::collections::BTreeMap;
use std::sync::Arc;
use types::SqlError;
use crate::{internal, ops, page, BufferPool, DataFiles, Page, PAGE_SIZE};

/// Fewer pages than this go through the pool one by one.
const FEW: u32 = 8;

pub struct Copied {
    files: Arc<DataFiles>,
    rel: u32,
    first: u32,
    /// From the file, one after the other. Not checked yet.
    bytes: Vec<u8>,
    /// Those that the pool had, which are newer than the file.
    held: BTreeMap<u32, Box<Page>>,
}

impl Copied {
    /// How many bytes the pages take.
    pub fn size(&self) -> usize {
        self.bytes.len()
    }

    /// Visit the pages in order. With `check`, one from the file has to have
    /// its checksum and a valid layout and to be no newer than the log, as if
    /// the pool had read it.
    pub fn each<F>(&self, check: bool, mut visit: F) -> Result<(), SqlError>
    where F: FnMut(u32, &Page) -> Result<(), SqlError> {
        let mut p = Box::new([0; PAGE_SIZE]);
        let mut n = self.first;
        for bytes in self.bytes.chunks_exact(PAGE_SIZE) {
            match self.held.get(&n) {
                Some(held) => visit(n, held)?,
                None => {
                    p.copy_from_slice(bytes);
                    if check {
                        if !page::checksum_ok(&p) || ops::validate(&p).is_err() {
                            return Err(SqlError::new("XX001", format!("invalid page in block {} of relation base/{}", n, self.rel)));
                        }
                        self.files.covered(self.rel, n, &p)?;
                    }
                    visit(n, &p)?;
                }
            }
            n = n.saturating_add(1);
        }
        Ok(())
    }
}

impl BufferPool {
    /// Copy `count` pages from `first` on. Nobody may change them meanwhile:
    /// a page that isn't in the pool now is read from the file, and a change
    /// of it would not be seen.
    pub fn copied(&self, rel: u32, first: u32, count: u32) -> Result<Copied, SqlError> {
        let end = first.checked_add(count).ok_or_else(internal)?;
        let mut held = BTreeMap::new();
        if count < FEW {
            for n in first..end { held.insert(n, Box::new(*self.pin_read(rel, n)?.page()?)); }
            let bytes = vec![0; PAGE_SIZE.saturating_mul(held.len())];
            return Ok(Copied { files: self.files().clone(), rel, first, bytes, held });
        }
        // Before the file is read: a page stays listed until it is written.
        let present = self.present(rel, first, end);
        let bytes = self.files().read_run(rel, first, count)?;
        for n in present { held.insert(n, Box::new(*self.pin_read(rel, n)?.page()?)); }
        Ok(Copied { files: self.files().clone(), rel, first, bytes, held })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{heap_page, WalFlush};

    struct NoWal;
    impl WalFlush for NoWal {
        fn flush_to(&self, _lsn: u64) -> Result<(), SqlError> { Ok(()) }
    }

    /// Pages in the pool win over the file, and a damaged one is refused
    /// unless it is only looked at.
    #[test]
    fn newest_pages_in_order() {
        let root = crate::scratch("copied");
        let files = Arc::new(DataFiles::open(&root).unwrap());
        files.create(9).unwrap();
        let pool = BufferPool::new(files.clone(), 4, Arc::new(NoWal)).unwrap();
        for n in 0..12u32 {
            files.extend(9).unwrap();
            let row = [n as u8];
            files.write_page(9, n, &*heap_page::filled(&[&row]).unwrap()).unwrap();
        }
        pool.put_new(9, 5, heap_page::filled(&[&[77]]).unwrap()).unwrap();
        let rows = |copy: &Copied| {
            let mut all = Vec::new();
            let done = copy.each(true, |n, p| { all.push((n, heap_page::get(p, 0)?.map(|b| b.to_vec()))); Ok(()) });
            (all, done.is_ok())
        };
        for (first, count) in [(0u32, 12u32), (2, 9), (4, 3), (11, 1)] {
            let (all, sound) = rows(&pool.copied(9, first, count).unwrap());
            assert!(sound && all.len() == count as usize);
            for (i, (n, row)) in all.iter().enumerate() {
                let want = if *n == 5 { 77 } else { *n as u8 };
                assert!(*n == first + i as u32 && *row == Some(vec![want]));
            }
        }
        assert!(pool.copied(9, 4, 9).is_err());
        let mut copy = pool.copied(9, 0, 12).unwrap();
        if let Some(b) = copy.bytes.get_mut(3 * PAGE_SIZE + PAGE_SIZE - 1) { *b ^= 1; }
        assert!(!rows(&copy).1);
        assert!(copy.each(false, |_, _| Ok(())).is_ok());
        // Pages that are newer than the log, for a server that has only found them.
        drop(copy);
        drop(pool);
        for n in 0..12u32 {
            let mut p = *files.read_page(9, n).unwrap();
            page::set_lsn(&mut p, u64::from(n) + 1);
            files.write_page(9, n, &p).unwrap();
        }
        drop(files);
        let files = Arc::new(DataFiles::open(&root).unwrap());
        files.open_relation(9).unwrap();
        files.log_ended(11);
        let pool = BufferPool::new(files.clone(), 4, Arc::new(NoWal)).unwrap();
        assert!(rows(&pool.copied(9, 0, 11).unwrap()).1);
        let copy = pool.copied(9, 0, 12).unwrap();
        assert!(rows(&copy).0.len() == 11 && copy.each(true, |_, _| Ok(())).err().map_or(false, |e| e.hint.is_some()));
        assert!(copy.each(false, |_, _| Ok(())).is_ok() && pool.copied(9, 11, 1).is_err());
    }
}
