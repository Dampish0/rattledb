//! rattleDB's page, file and heap layer. The engine supplies WAL append and flush.

pub mod page;
pub mod heap_page;
pub mod ops;
pub mod file;
pub mod buffer;
pub mod heap;
mod free_space;
mod copied;
mod pack;
mod changes;
mod kept;
mod pace;
mod loader;
mod ahead;

pub use heap::{Append, EditLog, Heap, LoggedOp, Part, RunLog, Tid};

pub use copied::Copied;

pub use buffer::{BufferPool, ReadGuard, WalFlush, WriteGuard};

pub use file::{DataFiles, Lane};

pub use loader::{Room, Waits};

pub use self::pack::{pack, unpack};
pub use page::{Page, PAGE_SIZE};
pub use ops::{IMAGE, PageOp, apply, is_image, redo};
use types::SqlError;

fn corrupt() -> SqlError {
    SqlError::new("XX001", "invalid page or page operation".to_string())
}

fn internal() -> SqlError {
    SqlError::new("XX000", "inconsistent storage state".to_string())
}

#[cfg(test)]
fn scratch(name: &str) -> String {
    let root = std::env::var("TEST_TMPDIR").unwrap();
    assert!(!root.is_empty());
    format!("{}/{}", root, name)
}
