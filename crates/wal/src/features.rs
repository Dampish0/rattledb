//! What a cluster uses that older servers can't read.

/// A form on disk that older servers don't know. The number is its bit in the
/// control file.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Feature {
    /// A table's definition says which of its missing values an UPDATE put there.
    Fills = 0,
    PackedValues = 1,
    TimeKeys = 2,
    PackedImages = 3,
}

impl Feature {
    pub fn bit(self) -> u64 {
        match self { Feature::Fills => 1, Feature::PackedValues => 2, Feature::TimeKeys => 4, Feature::PackedImages => 8 }
    }
}
