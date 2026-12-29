//! The only authoritative checkpoint pointer. Never search for an unpublished checkpoint.
use crate::{corrupt, features, io_error, record::Input, Lsn};
use std::fs::{self, File};
use std::io::{ErrorKind, Read, Write};
use types::SqlError;

const MAGIC: u32 = 0x4b524149;
/// Written while the directory uses no feature, and with features.
const PLAIN: u32 = 3;
const FEATURES: u32 = 4;
/// More than any control file has.
const LONGEST: u64 = 4096;
const UNKNOWN: u64 = u64::MAX;

/// Both pointers are scan starts. A checkpoint at byte zero is valid.
/// Version 2 adds the timestamp of the last commit record at or before
/// the WAL this pointer recovers (None: unknown, as for version 1).
/// Earlier builds reject version 2 files by length, failing closed.
/// Version 3 has the version 2 layout and marks the multi-database
/// system heap (docs/databases.md). Builds before it accept only
/// versions 1 and 2, so they refuse an upgraded directory.
/// Version 4 adds the needed and the noted features, 53 bytes in all. It is
/// written only once one of them is set, so that until then a build before it
/// can still open the directory.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Control {
    pub checkpoint_lsn: Lsn,
    pub redo_lsn: Lsn,
    pub clean_shutdown: bool,
    pub commit_time: Option<u64>,
    /// A bit for each `Feature` that is in use. Bits are never taken back.
    pub needed: u64,
    /// Bits of derived data. A build that doesn't know one may open the
    /// directory, but clears the bit, which says that the data is stale.
    pub noted: u64,
}

impl Control {
    /// A start of recovery, for a directory that uses no feature.
    pub fn at(checkpoint_lsn: Lsn, redo_lsn: Lsn, commit_time: Option<u64>) -> Control {
        Control { checkpoint_lsn, redo_lsn, clean_shutdown: false, commit_time, needed: 0, noted: 0 }
    }

    /// `read`, for whoever is going to change the directory: noted features
    /// that this build doesn't know are cleared on disk before that.
    pub(crate) fn admit(dir: &str) -> Result<Option<Control>, SqlError> {
        let Some(mut control) = Control::read(dir)? else { return Ok(None) };
        // There is none yet that this build knows.
        if control.noted != 0 {
            control.noted = 0;
            control.write(dir)?;
        }
        Ok(Some(control))
    }

    /// Missing means scan from zero. Never silently discard an unreadable pointer.
    /// A directory that needs a feature that this build lacks is an error.
    pub fn read(dir: &str) -> Result<Option<Control>, SqlError> {
        let file = match File::open(format!("{}/krait.control", dir)) {
            Ok(f) => f,
            Err(e) if e.kind() == ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(io_error(e)),
        };
        let mut bytes = Vec::new();
        file.take(LONGEST).read_to_end(&mut bytes).map_err(io_error)?;
        Control::decode(&bytes).map(Some)
    }

    fn decode(bytes: &[u8]) -> Result<Control, SqlError> {
        let mut input = Input(bytes);
        let (magic, version) = match (input.word(), input.word()) {
            (Ok(magic), Ok(version)) => (magic, version),
            _ => return Err(corrupt("wrong control file length")),
        };
        // Whatever else a later version has, it begins like this.
        if magic == MAGIC && version > FEATURES {
            return Err(features::incompatible(format!(
                "The control file has version {}, but this version of rattleDB reads none after {}.", version, FEATURES)));
        }
        let body = match bytes.len() { 29 => 25, 37 => 33, 53 => 49, _ => return Err(corrupt("wrong control file length")) };
        let known = match version { 1 => body == 25, 2 | PLAIN => body == 33, FEATURES => body == 49, _ => false };
        if magic != MAGIC || !known {
            return Err(corrupt("invalid control file magic or version"));
        }
        let checkpoint_lsn = input.long()?;
        let redo_lsn = input.long()?;
        let flag = input.byte()?;
        let commit = if version == 1 { UNKNOWN } else { input.long()? };
        let (needed, noted) = if version == FEATURES { (input.long()?, input.long()?) } else { (0, 0) };
        let data = bytes.get(..body).ok_or_else(|| corrupt("short control file"))?;
        if flag > 1 || redo_lsn > checkpoint_lsn || input.word()? != crc32c::crc32c(data) {
            return Err(corrupt("invalid control file"));
        }
        features::supported(needed)?;
        let commit_time = if commit == UNKNOWN { None } else { Some(commit) };
        Ok(Control { checkpoint_lsn, redo_lsn, clean_shutdown: flag == 1, commit_time, needed, noted })
    }

    /// Online backups use the same bytes as local publication.
    pub fn encode(&self) -> Result<Vec<u8>, SqlError> {
        if self.redo_lsn > self.checkpoint_lsn {
            return Err(crate::invalid("redo starts after checkpoint"));
        }
        let mut bytes = Vec::new();
        bytes.extend_from_slice(&MAGIC.to_le_bytes());
        let plain = self.needed == 0 && self.noted == 0;
        bytes.extend_from_slice(&(if plain { PLAIN } else { FEATURES }).to_le_bytes());
        bytes.extend_from_slice(&self.checkpoint_lsn.to_le_bytes());
        bytes.extend_from_slice(&self.redo_lsn.to_le_bytes());
        bytes.push(self.clean_shutdown as u8);
        bytes.extend_from_slice(&self.commit_time.map_or(UNKNOWN, |t| t.min(UNKNOWN - 1)).to_le_bytes());
        if !plain {
            bytes.extend_from_slice(&self.needed.to_le_bytes());
            bytes.extend_from_slice(&self.noted.to_le_bytes());
        }
        let crc = crc32c::crc32c(&bytes);
        bytes.extend_from_slice(&crc.to_le_bytes());
        Ok(bytes)
    }

    /// The caller serializes control updates and flushes the referenced WAL first.
    /// Where a `Wal` is open, only that writes the file: it knows the features.
    pub fn write(&self, dir: &str) -> Result<(), SqlError> {
        let bytes = self.encode()?;
        let tmp = format!("{}/krait.control.tmp", dir);
        let mut file = File::create(&tmp).map_err(io_error)?;
        file.write_all(&bytes).map_err(io_error)?;
        file.sync_data().map_err(io_error)?;
        fs::rename(tmp, format!("{}/krait.control", dir)).map_err(io_error)?;
        File::open(dir).and_then(|f| f.sync_all()).map_err(io_error)
    }
}
