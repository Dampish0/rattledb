//! Disk indexes on storage's exclusive pins. See docs/btree.md for recovery.

mod key;
mod suffix;
mod node;
mod raw;
mod ops;
mod tree;
mod scan;
mod part;
mod bulk;
mod run;
mod right;
mod unlink;
mod verify;

#[cfg(test)]
mod tests;

pub use bulk::{distinct, merged, outline, Filling, Laid, Leaf, Made, MadeLeaves, NewPages};
pub use key::{Column, Plain, Spec, encode, plain_onto, whole};
pub use ops::{BtreeOp, apply, is_image, redo, LEAF};
pub use part::Part;
pub use run::{Appends, NewPair};
pub use scan::{after, interval, packed, unpacked};
pub use right::Strip;
pub use tree::{Append, Bound, Btree, Direction, InsertResult};
pub use unlink::{Look, Swept};
pub use storage::Tid;
use types::SqlError;

fn corrupt() -> SqlError {
    SqlError::new("XX001", "invalid btree page or operation".to_string())
}

fn invalid(message: &str) -> SqlError {
    SqlError::new("22023", message.to_string())
}

fn internal() -> SqlError {
    SqlError::new("XX000", "inconsistent btree state".to_string())
}
