//! What a data directory needs from the build that opens it (ADR 0017).
//!
//! Stands in for the file of w60-format, which replaces it: here the bits are
//! only in memory.
use std::sync::atomic::{AtomicU64, Ordering};
use types::SqlError;

/// A form of data that builds before it can't read. The number is that of its bit.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Feature {
    Fills = 0,
    /// Long texts, JSON and bytea packed.
    PackedValues = 1,
    TimeKeys = 2,
    PackedImages = 3,
}

static NEEDED: AtomicU64 = AtomicU64::new(0);

impl Feature {
    pub fn bit(self) -> u64 { 1u64.wrapping_shl(self as u32) }
}

pub fn has(feature: Feature) -> bool { NEEDED.load(Ordering::Acquire) & feature.bit() != 0 }

pub fn need(feature: Feature) -> Result<(), SqlError> {
    if !has(feature) { NEEDED.fetch_or(feature.bit(), Ordering::AcqRel); }
    Ok(())
}
