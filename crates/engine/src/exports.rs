//! Snapshots that open transactions exported with `pg_export_snapshot()`, for others to
//! start on with SET TRANSACTION SNAPSHOT: the image and the definitions that go with it.
//! The session takes care of the locks and of the count of readers.
use super::*;
use std::sync::{Arc, Mutex};
use std::sync::atomic::{AtomicUsize, Ordering};
use store::SnapshotGuard;

/// What a transaction that starts on an exported snapshot takes over.
pub struct Export {
    /// The session that exported it.
    pub pid: u32,
    pub database: u32,
    pub image: SnapshotGuard,
    pub schema: Schema,
    /// Generations of the definitions, as the server counts them.
    pub generation: (u64,u64),
    pub serializable: bool,
    pub read_only: bool,
}

#[derive(Default)]
struct List {
    /// Transactions that have exported something so far.
    transactions: u64,
    /// By session: the number of its transaction, and its snapshots in order.
    open: BTreeMap<u32,(u64,Vec<Export>)>,
}

/// All exported snapshots of the cluster.
#[derive(Default)]
pub struct Exports {
    list: Mutex<List>,
    /// Sessions in the list, so that most transactions end without its lock.
    count: AtomicUsize,
}

fn identifier(pid: u32, transaction: u64, n: usize) -> String { format!("{:08X}-{:08X}-{}",pid,transaction,n) }

impl Exports {
    fn lock(&self) -> std::sync::MutexGuard<'_,List> { self.list.lock().unwrap_or_else(|e| e.into_inner()) }

    fn add(&self, export: Export) -> String {
        let mut list = self.lock();
        let next = list.transactions.wrapping_add(1);
        let pid = export.pid;
        let entry = list.open.entry(pid).or_insert_with(|| (next,Vec::new()));
        entry.1.push(export);
        let id = identifier(pid,entry.0,entry.1.len());
        if entry.0 == next { list.transactions = next; }
        self.count.store(list.open.len(),Ordering::Release);
        id
    }

    /// The snapshot called `id`, if the transaction that exported it is still open.
    pub fn find(&self, id: &str) -> Option<Export> {
        let list = self.lock();
        for (pid,(transaction,exports)) in &list.open {
            for (i,e) in exports.iter().enumerate() {
                if identifier(*pid,*transaction,i.saturating_add(1)) == id {
                    return Some(Export { pid: e.pid, database: e.database, image: e.image.clone(), schema: e.schema.0.schema(),
                        generation: e.generation, serializable: e.serializable, read_only: e.read_only });
                }
            }
        }
        None
    }

    /// The transaction of `pid` ends. Says whether it had exported anything.
    pub fn end(&self, pid: u32) -> bool {
        if self.count.load(Ordering::Acquire) == 0 { return false; }
        let mut list = self.lock();
        let had = list.open.remove(&pid).is_some();
        self.count.store(list.open.len(),Ordering::Release);
        had
    }
}

impl Engine {
    /// Where this session's exports go, and which generation of the definitions it has.
    /// Every statement says so, and all sessions share the list, so its count
    /// of references is left alone if the session has it already.
    pub fn exports_to(&mut self, exports: &Arc<Exports>, generation: (u64,u64)) {
        match &mut self.exports {
            Some((kept,of)) if Arc::ptr_eq(kept,exports) => *of = generation,
            other => *other = Some((exports.clone(),generation)),
        }
    }

    /// `pg_export_snapshot()`
    pub(super) fn export_snapshot(&self) -> Result<Value,SqlError> {
        let refused = |code: &'static str, message: &str| SqlError::new(code,message.to_string());
        if self.has_savepoints() { return Err(refused("25001","cannot export a snapshot from a subtransaction")); }
        let tx = self.tx()?;
        let missing = || refused("55000","there is no snapshot to export");
        let Some((exports,generation)) = &self.exports else { return Err(missing()); };
        if self.changed_catalog || tx.defined() || tx.wrote_shared() || tx.wrote_local() {
            return Err(refused("0A000","cannot export a snapshot from a transaction that has changed definitions"));
        }
        let level = self.settings.isolation();
        let id = exports.add(Export { pid: self.settings.pid, database: self.store()?.space(),
            image: tx.image()?.ok_or_else(missing)?, schema: self.schema(), generation: *generation,
            serializable: level == "serializable", read_only: self.settings.read_only() });
        Ok(Value::Text(id))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn nothing_is_found_or_ended_in_an_empty_list() {
        let exports = Exports::default();
        assert!(exports.find("00000001-00000001-1").is_none());
        assert!(!exports.end(1));
        assert!(identifier(27,3,1) == "0000001B-00000003-1");
    }
}
