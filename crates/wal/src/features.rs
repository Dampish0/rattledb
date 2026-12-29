//! What a data directory needs from the build that opens it (ADR 0017). A
//! needed feature has a bit in the control file from its first use on. A build
//! that can't read one of them refuses the directory, so a new format needs no
//! new version of the control file.
use types::SqlError;

/// A form of data that builds before it can't read. The number is that of its
/// bit, on disk and in the log, and never changes.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Feature {
    /// Values that an UPDATE gave a column beside the rows.
    Fills = 0,
    /// Long texts, JSON and bytea packed.
    PackedValues = 1,
    /// Dates and times of 4 and 8 bytes in the keys of indexes.
    TimeKeys = 2,
    /// Page images packed in the log.
    PackedImages = 3,
    /// No build reads this one.
    #[cfg(test)]
    Nobodys = 60,
}

/// What this build reads: `need` refuses the others. A feature comes in here
/// together with the code that reads it, or a build would open data that it
/// takes for something else.
const BUILT: [Feature; 4] = [Feature::Fills, Feature::PackedValues, Feature::TimeKeys, Feature::PackedImages];

impl Feature {
    pub fn bit(self) -> u64 { 1u64.wrapping_shl(self as u32) }
}

fn name(bit: u32) -> Option<&'static str> {
    match bit {
        0 => Some("fills"),
        1 => Some("packed long values"),
        2 => Some("short time keys"),
        3 => Some("packed page images"),
        _ => None,
    }
}

/// An error that names each of the needed features that this build lacks.
pub fn supported(needed: u64) -> Result<(), SqlError> {
    let lacking = BUILT.iter().fold(needed, |bits, f| bits & !f.bit());
    if lacking == 0 { return Ok(()); }
    let mut list = String::new();
    for bit in 0..u64::BITS {
        if lacking.wrapping_shr(bit) & 1 == 0 { continue; }
        if !list.is_empty() { list.push_str(", "); }
        list.push_str(&bit.to_string());
        if let Some(name) = name(bit) { list.push_str(&format!(" ({})", name)); }
    }
    let bits = if lacking.count_ones() == 1 { "bit" } else { "bits" };
    Err(incompatible(format!("The data uses features that this version of rattleDB can't read: {} {}.", bits, list)))
}

/// PostgreSQL's words and SQLSTATE for a control file of another version.
pub(crate) fn incompatible(detail: String) -> SqlError {
    SqlError::new("55000", "database files are incompatible with server".to_string())
        .with_detail(detail).with_hint("Open the data directory with a newer version of rattleDB.".to_string())
}
