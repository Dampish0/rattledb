//! A range of log that a standby receives. It ends between two transactions,
//! and nothing of it is logged or repeated before all of it is there. So one
//! that is cut off is simply forgotten.
use crate::{corrupt, io};
use std::fs::{self, File, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use types::SqlError;
use wal::{Checked, Frames, Summary};

/// Pieces of a range have at least so many bytes, but for the last one.
const PIECE: usize = 1024 * 1024;
/// More than this isn't kept in memory. The primary cuts ranges at 16 MiB
/// unless a single transaction is longer.
const MEMORY: usize = 64 * 1024 * 1024;

pub struct Range {
    /// Where a range goes that is too long for memory.
    path: String,
    from: u64,
    frames: Frames,
    pieces: Vec<Checked>,
    held: usize,
    most: usize,
    file: Option<File>,
}

impl Range {
    /// `from` is where the store's log ends. `path` may get a file, which has
    /// no name any more once it is in use, so nothing is ever left of it.
    pub fn new(path: &str, from: u64) -> Range { Range::with_memory(path, from, MEMORY) }

    pub(crate) fn with_memory(path: &str, from: u64, most: usize) -> Range {
        Range { path: path.to_string(), from, frames: Frames::new(from), pieces: Vec::new(), held: 0, most, file: None }
    }

    pub fn start(&self) -> u64 { self.from }

    /// Where the next byte belongs.
    pub fn end(&self) -> u64 { self.frames.end() }

    pub fn summary(&self) -> Summary { self.frames.summary() }

    /// Take in the bytes that follow, wherever they are cut.
    pub fn push(&mut self, data: &[u8]) -> Result<(), SqlError> {
        self.frames.push(data)?;
        if self.frames.ready() >= PIECE { self.cut()?; }
        Ok(())
    }

    /// All bytes are there. An error if they end within a transaction.
    pub fn finish(&mut self) -> Result<(), SqlError> {
        if !self.frames.quiet() { return Err(corrupt()); }
        if self.frames.ready() > 0 { self.cut()?; }
        Ok(())
    }

    fn cut(&mut self) -> Result<(), SqlError> {
        let piece = self.frames.cut();
        if let Some(file) = &mut self.file { return file.write_all(piece.bytes()).map_err(io); }
        self.held = self.held.saturating_add(piece.bytes().len());
        self.pieces.push(piece);
        if self.held <= self.most { return Ok(()); }
        remove(&self.path)?;
        let mut file = OpenOptions::new().read(true).write(true).create_new(true).open(self.path.as_str()).map_err(io)?;
        remove(&self.path)?;
        for piece in self.pieces.drain(..) { file.write_all(piece.bytes()).map_err(io)?; }
        self.held = 0;
        self.file = Some(file);
        Ok(())
    }

    /// The whole range, if it is in memory.
    pub(crate) fn pieces(&self) -> Option<&[Checked]> { if self.file.is_some() { None } else { Some(&self.pieces) } }

    /// Go through the pieces, wherever they are.
    pub(crate) fn each(&mut self, visit: &mut dyn FnMut(&Checked) -> Result<(), SqlError>) -> Result<(), SqlError> {
        let end = self.end();
        let Some(file) = &mut self.file else {
            for piece in &self.pieces { visit(piece)?; }
            return Ok(());
        };
        file.seek(SeekFrom::Start(0)).map_err(io)?;
        let mut frames = Frames::new(self.from);
        let mut buffer = vec![0; PIECE];
        while frames.end() < end {
            let n = file.read(&mut buffer).map_err(io)?;
            if n == 0 { return Err(corrupt()); }
            frames.push(buffer.get(..n).ok_or_else(corrupt)?)?;
            if frames.ready() > 0 { visit(&frames.cut())?; }
        }
        Ok(())
    }
}

/// Remove a file that may be there.
fn remove(path: &str) -> Result<(), SqlError> {
    match fs::remove_file(path) {
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(io(e)),
        _ => Ok(()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use wal::{Kind, Record};

    /// In memory and in a file a range gives the same records.
    #[test]
    fn long_ranges_go_to_a_file() {
        let dir = crate::tests::scratch("long_ranges");
        fs::create_dir_all(dir.as_str()).unwrap();
        let path = format!("{}/range", dir);
        let mut log = Vec::new();
        for n in 0..3000u32 {
            let kind = if n % 10 == 9 { Kind::CommitAt(u64::from(n)) } else { Kind::PageRedo { rel: 20000, page_no: n, payload: vec![n as u8; 1500] } };
            log.extend(Record::new(u64::from(n / 10 + 3), 0, kind).encode().unwrap());
        }
        for most in [usize::MAX, 2 * PIECE, 0] {
            let mut range = Range::with_memory(&path, 500, most);
            for data in log.chunks(65536) { range.push(data).unwrap(); }
            range.finish().unwrap();
            assert!(range.pieces().is_some() == (most == usize::MAX));
            assert!(fs::metadata(path.as_str()).is_err());
            // It can be read more than once.
            for _ in 0..2 {
                let mut seen = Vec::new();
                range.each(&mut |piece| {
                    assert!(piece.start() == 500 + seen.len() as u64);
                    seen.extend_from_slice(piece.bytes());
                    Ok(())
                }).unwrap();
                assert!(seen == log);
            }
            assert!(range.end() == 500 + log.len() as u64 && range.summary().next_xid == 303);
        }
        let mut open = Range::new(&path, 0);
        open.push(log.get(..1600).unwrap()).unwrap();
        assert!(open.finish().is_err());
    }
}
