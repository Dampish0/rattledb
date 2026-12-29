//! A writer edits a private COW directory. Installation replays values
//! and index keys, never SQL. A private TID remains stable until replay,
//! where earlier moves and inserts determine the actual physical TID.
//!
//! A private set is charged to its own meter (copied leaves, directory,
//! and the `edits`/`log` copies), never to the reader budget. When a READ
//! COMMITTED set would exceed its allowance, or when no published image
//! is available to check against, the writer is denied: the session
//! discards the statement and reruns it on the serialized path, which
//! replays the earlier private changes first.
use super::*;
use crate::leaves::{Keys,Meter};
use locks::{Client,Resource};
use types::Value;
use crate::Counter;
use crate::txn::Ready;
use crate::snapshot::Fate;

/// Fewer edits than this are staged again on a new root one by one.
const LARGE: usize = 32;

/// One logical edit: `Row(relation, address, is an insert, new row)` and
/// `Pair(relation, index, address, key, is an addition)`. Rows are encoded,
/// and an edit of the image shares the bytes.
#[derive(Clone)]
pub enum Change {
    Row(u32,Tid,bool,Option<Arc<Vec<u8>>>),
    Pair(u32,u32,Tid,Arc<Vec<Value>>,bool),
    /// A new version of a row whose keys stay the same: relation, address,
    /// row, and the key in each index. They're needed because the row may
    /// not fit where it is, which only the install finds out.
    Rewrite(u32,Tid,Arc<Vec<u8>>,Vec<(u32,Vec<Value>)>),
    /// The same for many rows of a table.
    Renew(u32,Arc<crate::Renewal>),
    /// Many rows of a table go, with their entries in all indexes.
    Erase(u32,Arc<crate::Erasure>),
    /// All rows of a table that has just been cleared.
    Block(u32,Arc<crate::Block>),
    /// Many new rows of a table, with their entries in all indexes.
    Bulk(u32,Arc<crate::Bulk>),
    /// A new heap under a reserved OID.
    Create(u32),
    /// A new index of a heap with all its entries, in order: relation,
    /// index, keys as the tree holds them.
    Fill(u32,u32,Arc<btree::Spec>,Arc<Keys>),
    /// The end of a relation that this transaction created.
    Drop(u32),
    /// All rows of a heap go: it gets a new empty file.
    Clear(u32),
    /// An index gets these entries for all that it had: relation, index, keys
    /// as the tree holds them, in order.
    Refill(u32,u32,Arc<Keys>),
    /// New values of a column for all rows of a table.
    Filled(u32,Arc<crate::filling::Laying>),
    /// A catalog entry's value before and after.
    Define(u32,Option<Arc<Vec<u8>>>,Option<Arc<Vec<u8>>>),
}

#[derive(Default)]
pub(crate) struct Writes {
    pub enabled: bool,
    /// The statement may create relations and change definitions here.
    pub definitions: bool,
    /// Whether any statement so far might have.
    pub redefined: bool,
    /// No other session can write in this database before the transaction
    /// ends: it has the place of all writers.
    solitary: bool,
    /// Tables whose new rows are old ones in another file: they keep `xmin`.
    pub(crate) kept: BTreeSet<u32>,
    /// The edits come from `rewrite_privately`, and stay out of the image
    /// however many they are.
    pub(crate) withheld: bool,
    /// The set gives a table a new file.
    renewed: bool,
    /// At how many bytes to look again whether it will.
    look: usize,
    /// The running statement was denied for want of room, or for something
    /// else that being the only writer doesn't change.
    crowded: std::cell::Cell<bool>,
    /// Whether it changes a definition that other sessions already have.
    revised: std::cell::Cell<bool>,
    /// Relations that others may be using and that this changes, each with
    /// the lock mode and the table that was locked for it.
    altered: std::cell::RefCell<BTreeMap<u32,(u8,u32)>>,
    /// Those of them that others may write meanwhile, but whose definition
    /// a statement has to read again afterwards.
    reshaped: std::cell::RefCell<BTreeSet<u32>>,
    /// Tables locked after commits that the running statement doesn't see.
    late: std::cell::RefCell<BTreeSet<u32>>,
    /// The statement gave up its place among all others to wait.
    yielded: std::cell::Cell<bool>,
    /// The last OID that was reserved, to log at the install.
    reserved: std::cell::Cell<u32>,
    /// Live counters of sequences created here. As everywhere, rolling back
    /// to a savepoint doesn't take them back.
    counters: std::cell::RefCell<BTreeMap<u32,Counter>>,
    pub(crate) base: Option<SnapshotGuard>,
    /// Whether the snapshot still lacks the edits.
    pub(crate) unstaged: crate::late::Late,
    /// The image with all edits, while a query goes on reading the view that
    /// it began with. Otherwise the transaction's snapshot is that image.
    ahead: Option<SnapshotGuard>,
    held: Held,
    pub edits: Vec<(CommandId,Edit)>,
    /// The sum of their `Edit::count`: a statement among many small commits
    /// asks for it after each of those.
    pub(crate) count: usize,
    pub(crate) log: Vec<Change>,
    /// Estimated bytes of each `edits`/`log` pair, charged to `meter`.
    sizes: Vec<usize>,
    bytes: usize,
    pub(crate) meter: Option<Arc<Meter>>,
    /// The rows of others that this changed.
    touched: Arc<BTreeSet<(u32,Tid)>>,
    /// And those that `Edit::Renew` changed, by their tables.
    renewals: Vec<(u32,Arc<crate::Renewal>)>,
    /// Those that `Edit::Erase` took away.
    erasures: Vec<(u32,Arc<crate::Erasure>)>,
    /// Tables with nothing but rows of this transaction, each with the place
    /// of its last `Edit::Block`.
    pub(crate) remade: BTreeMap<u32,usize>,
    /// Tables that it has a fill for.
    pub(crate) filled: BTreeSet<u32>,
    next: u32,
    /// The last constraint overlay: published CSN, edits staged, image.
    /// Boxed so that `Writes`, and every frame holding a `Txn`, stays small.
    checked: std::cell::Cell<Option<Box<(Csn,usize,SnapshotGuard)>>>,
}

/// Whether a query that is still reading needs the current view, and that
/// view once the routine that it called has moved on to another.
#[derive(Default)]
pub struct Held { on: bool, view: Option<SnapshotGuard> }

impl Drop for Writes {
    fn drop(&mut self) {
        if let Some(m) = &self.meter { m.sub(self.bytes); }
    }
}

/// One edit plus its logical copy, and overhead. They share a row's bytes;
/// a key is there encoded and as values.
fn weight(e:&Edit) -> usize {
    let payload = match e {
        Edit::Row(_,_,Some((_,v))) => v.len() / 2,
        Edit::Pair(_,v,..) => v.len(),
        Edit::Define(_,_,Some(v)) => v.len(),
        // Both share it all.
        Edit::Renew(_,new) => new.held() / 2,
        Edit::Erase(_,gone) => gone.held() / 2,
        Edit::Block(_,new) => new.held() / 2,
        Edit::Filled(_,fill) => fill.weight() / 2,
        Edit::Bulk(_,new) => new.held() / 2,
        // Both copies share the keys.
        Edit::Fill(_,_,keys) | Edit::Refill(_,keys) => keys.len().saturating_mul(48).saturating_add(keys.bytes()) / 2,
        Edit::Row(..) | Edit::Create(..) | Edit::Drop(_) | Edit::Clear(_) | Edit::Load(..) | Edit::Relay(..) | Edit::Define(..) => 0,
    };
    payload.saturating_mul(2).saturating_add(160)
}

/// What a change holds that its edit doesn't.
fn extra(c:&Change) -> usize {
    if let Change::Filled(_,new) = c { return new.weight(); }
    let Change::Rewrite(_,_,_,keys) = c else { return 0; };
    keys.iter().flat_map(|(_,key)| key).fold(keys.len().saturating_mul(48),|n,v| {
        let text = if let Value::Text(s) = v { s.len() } else { 0 };
        n.saturating_add(text).saturating_add(80)
    })
}

/// The entries of an index with the addresses that the rows of `heap` got.
pub(crate) fn placed(moved:&crate::run::Moved,heap:u32,keys:&Arc<Keys>) -> Arc<Keys> {
    if !moved.any(heap) { return keys.clone(); }
    let mut now: Vec<(Vec<u8>,Tid)> = Vec::with_capacity(keys.len());
    for (key,t) in keys.iter() { now.push((key.to_vec(),moved.find(heap,t).unwrap_or(t))); }
    // Equal keys follow the addresses, which may have changed.
    now.sort_unstable();
    Arc::new(Keys::new(now))
}

/// Private inserts carry a synthetic slot that no physical page has.
/// Nobody else can see such a row, so it never needs a tuple lock.
pub(crate) fn synthetic(tid:Tid) -> bool { tid.1 == u16::MAX }

/// The identity of a row that a write set changes. None stands for the whole
/// relation, which is always safe, so it covers a failure to look too.
fn identity(root:Option<&SnapshotGuard>,rel:u32,tid:Tid) -> Option<crate::RowId> {
    root?.row_id(rel,tid).ok().flatten()
}

/// One of so many frames of the pool is for the pages of one commit.
const SHARE: usize = 16;
/// So many pages of one commit are logged whole from what `warm` made of them.
/// It holds the records until the commit is installed, which takes longer the
/// more it changes.
const IMAGES: usize = 32;
/// More of them if they are to be packed, which takes several times as long as
/// the checksum. These are up to 4 MB.
const PACKED: usize = 512;

impl Store {
    /// Load the pages of the rows that `tx` changed in its private set, so
    /// that its installation finds them in memory. It holds the locks on
    /// their tables, so none of them goes away meanwhile. The pages that no
    /// commit changed since the last checkpoint must be logged whole, and
    /// those records are made here too: with its checksum, one takes longer
    /// than all else that the installation has to do for a short commit.
    pub fn warm(&self,tx:&mut Txn) {
        tx.images.clear();
        let room = if tx.packs { PACKED } else { IMAGES };
        let db = &self.inner;
        let most = db.pool.frames() / SHARE;
        let mut pages = BTreeSet::new();
        for (_,edit) in &tx.private.edits {
            if let Edit::Renew(rel,new) = edit {
                if tx.prebuilt.as_ref().map_or(false,|p| p.files.has(*rel)) { continue; }
                let Some(phys) = tx.snapshot.as_ref().and_then(|v| v.file(*rel)) else { continue; };
                let (mut last,mut left) = (None,most);
                // They are logged as they will be.
                for row in new.iter() {
                    if last == Some(row.0.0) { continue; }
                    let Some(n) = left.checked_sub(1) else { break; };
                    left = n;
                    last = Some(row.0.0);
                    db.pool.warm(phys,row.0.0);
                }
            }
            if let Edit::Erase(rel,gone) = edit {
                if tx.prebuilt.as_ref().map_or(false,|p| p.files.has(*rel)) { continue; }
                let Some(phys) = tx.snapshot.as_ref().and_then(|v| v.file(*rel)) else { continue; };
                for tid in gone.tids() {
                    if pages.len() >= most { break; }
                    pages.insert((phys,tid.0));
                }
            }
            let Edit::Row(rel,Some(tid),_) = edit else { continue };
            if synthetic(*tid) || tx.private.remade.contains_key(rel) || tx.prebuilt.as_ref().map_or(false,|p| p.files.has(*rel)) { continue; }
            // The snapshot knows the files. The state would too, but whoever
            // installs a commit has it for as long as that takes. If the file
            // isn't there any more, there is just nothing to load.
            if let Some(phys) = tx.snapshot.as_ref().and_then(|v| v.file(*rel)) { pages.insert((phys,tid.0)); }
            if pages.len() >= most { break; }
        }
        self.warm_leaves(tx,most);
        for (rel,n) in db.pool.unready(&pages) {
            db.pool.warm(rel,n);
            if tx.images.len() >= room { continue; }
            let Some(p) = db.pool.unlogged(rel,n) else { continue; };
            let Ok(frame) = (crate::images::Target { file: rel, packs: tx.packs }).frame(n,storage::IMAGE,&p) else { continue; };
            tx.images.push(Ready { rel, n, lsn: storage::page::lsn(&p), frame });
        }
    }

    /// The same for the leaves that get or lose single entries. A statement
    /// has read those of a unique index, but those of others only change now.
    /// In an index that is larger than memory and whose keys come in no order,
    /// nearly each entry has to wait for the disk. A database that has an image
    /// is much smaller than memory and doesn't need this.
    fn warm_leaves(&self,tx:&Txn,most:usize) {
        let Some(view) = tx.snapshot.as_ref().filter(|v| v.is_live()) else { return; };
        let db = &self.inner;
        let mut leaves = BTreeSet::new();
        for (_,edit) in &tx.private.edits {
            let Edit::Pair(index,key,tid,added) = edit else { continue };
            if tx.prebuilt.as_ref().map_or(false,|p| p.files.has(*index)) { continue; }
            let Some(tree) = view.tree(*index) else { continue; };
            if *added && tree.specification().unique { continue; }
            // A new row has no place yet. Most come after all others.
            let tid = if synthetic(*tid) { (u32::MAX,u16::MAX) } else { *tid };
            let Ok(Some(n)) = tree.leaf_of(&btree::packed(key.clone(),tid)) else { continue; };
            if !leaves.insert((*index,n)) { continue; }
            if let Some(phys) = view.file(*index) { db.pool.warm(phys,n); }
            if leaves.len() >= most { break; }
        }
    }
}

/// The bytes of a key of one number.
const SMALL_KEY: usize = 9;

/// What building an index of so many pairs takes at most: an entry to sort and
/// one for the image each, and the keys in both. Those are gone when the leaves
/// are made, which take as much.
fn room_for(pairs: usize, bytes: usize) -> usize { pairs.saturating_mul(64).saturating_add(bytes.saturating_mul(2)) }

impl Txn {
    pub fn participate(&mut self,client:Client,write:bool) {
        self.locks = Some(client);
        self.private.enabled |= write;
    }

    /// Whether the statement that starts may keep its new relations and
    /// definitions in the private set. Without this they need the lease.
    pub fn define_privately(&mut self,on:bool) {
        self.private.definitions = on && self.private.enabled && self.snapshot.as_ref().map_or(false,|view| !view.is_live());
        self.private.redefined |= self.private.definitions;
        self.private.solitary = (self.private.definitions || self.private.solitary) && self.sole_writer();
        self.private.crowded.set(false);
    }

    pub(crate) fn sole_writer(&self) -> bool {
        self.locks.as_ref().map_or(false,|l| l.manager.holds(l.pid,&Resource::Writers,locks::EXCLUSIVE))
    }

    /// Whether this private transaction is the only one that can write in its
    /// database until it ends. Then it may change any definition, and needs
    /// no lock on what it changes.
    pub fn solitary(&self) -> bool { self.private.solitary }

    /// Deny the running statement what it could not do as the only writer of
    /// its database either.
    pub fn refuse(&self) { self.deny(); self.private.crowded.set(true); }

    /// Whether the running statement was denied for a reason that is still
    /// there when nobody else writes in the database.
    pub fn crowded(&self) -> bool { self.private.crowded.get() || self.out_of_reach() }

    /// Whether the running statement may define privately.
    pub fn defining(&self) -> bool { self.private.definitions }

    /// Whether any statement of this transaction might have.
    pub fn redefined(&self) -> bool { self.private.redefined }

    /// Whether this transaction made or dropped catalog entry `key` itself:
    /// no other transaction has ever seen it.
    pub fn owns_definition(&self,key:u32) -> bool {
        self.temp.contains(key) || self.private.base.as_ref().map_or(false,|b| !b.definitions().contains_key(&key))
            && self.snapshot.as_ref().map_or(false,|v| v.definitions().contains_key(&key))
    }

    /// Note that the transaction changes catalog entry `key`, or what hangs
    /// on it, where others may already have it: at COMMIT they have to hear
    /// of it as of any other change.
    pub fn revise(&self,key:u32) {
        if !self.private.definitions || self.private.solitary || self.temp.contains(key) { return; }
        let base = self.private.base.as_ref().or(self.snapshot.as_ref());
        // Built-in objects may have no entry of their own.
        if key < 16384 || base.map_or(true,|b| b.definitions().contains_key(&key)) { self.private.revised.set(true); }
    }

    /// Whether `revise` found such a change.
    pub fn revises(&self) -> bool { self.private.revised.get() }

    /// Whether the transaction wrote catalog entry `key`: a new one or a change.
    pub fn wrote_definition(&self,key:u32) -> bool {
        if self.temp.contains(key) { return true; }
        match (&self.private.base,&self.snapshot) {
            (Some(base),Some(view)) => view.definitions().get(&key)
                .map_or(false,|now| base.definitions().get(&key) != Some(now)),
            _ => false,
        }
    }

    /// Hold a name that this statement defines until the transaction ends,
    /// so that another definition of it waits. Definitions may have been
    /// committed since this statement's were read. If `takes` says that one
    /// of those entries has the name, the statement has to run again.
    pub fn claim(&self,space:u32,name:&str,takes:&dyn Fn(u32,&[u8]) -> bool) -> Result<(),SqlError> {
        if !self.hold(space,name,takes)? { return Ok(()); }
        if self.locks.as_ref().map_or(false,|l| l.repeatable) { return Err(locks::stale()); }
        Err(self.run_again())
    }

    /// `claim`, for a caller that has its own answer where this statement had
    /// to wait and the holder then committed what `takes` accepts: true.
    pub fn hold(&self,space:u32,name:&str,takes:&dyn Fn(u32,&[u8]) -> bool) -> Result<bool,SqlError> {
        if !self.private.definitions || self.private.solitary || self.temp.contains(space) { return Ok(false); }
        let l = self.locks.as_ref().ok_or_else(corrupt)?;
        let entry = Resource::Name(space,name.to_string());
        // Whoever had it before is among the definitions this statement read.
        if l.manager.holds(l.pid,&entry,locks::EXCLUSIVE) { return Ok(false); }
        // The name of an object claim starts with a NUL.
        let shown = name.trim_start_matches('\0');
        let waited = !l.acquire(entry.clone(),locks::EXCLUSIVE,locks::SKIP,shown)?;
        if waited { l.acquire(entry,locks::EXCLUSIVE,locks::WAIT,shown)?; }
        let base = match &self.private.base { Some(b) => b, None => self.view()? };
        if !self.latest(l)?.newer_definitions(base).any(|(key,bytes)| takes(key,bytes)) { return Ok(false); }
        if waited { return Ok(true); }
        if l.repeatable { return Err(locks::stale()); }
        Err(self.run_again())
    }

    fn run_again(&self) -> SqlError {
        self.outdated.set(true);
        self.deny();
        locks::changed()
    }

    /// Whether the statement failed only because definitions have moved on.
    pub fn outdated(&self) -> bool { self.outdated.get() }

    /// Forget why the last run of the statement was denied.
    pub fn again(&self) {
        self.outdated.set(false);
        self.private.yielded.set(false);
        self.allow();
    }

    /// The state of a sequence that only this transaction can see.
    pub(crate) fn own_counter(&self,rel:u32) -> Result<Option<Counter>,SqlError> {
        if !self.created(rel) { return Ok(None); }
        if let Some(c) = self.private.counters.try_borrow().map_err(|_|corrupt())?.get(&rel) { return Ok(Some(*c)); }
        let mut found = None;
        self.view()?.visit(rel,|_,bytes| {
            let row = crate::codec::decode_row(bytes)?;
            if let [Value::Int8(value),Value::Bool(called)] = row.as_slice() {
                found = Some(Counter { value:*value,called:*called,log:0 });
            }
            Ok(true)
        })?;
        found.ok_or_else(corrupt).map(Some)
    }

    pub(crate) fn set_own_counter(&self,rel:u32,c:Counter) -> Result<(),SqlError> {
        self.private.counters.try_borrow_mut().map_err(|_|corrupt())?.insert(rel,c);
        Ok(())
    }

    /// Whether the private set holds new relations or definitions.
    pub fn defined(&self) -> bool {
        self.definition_edits() > 0
    }

    /// How many changes of relations and definitions it holds.
    pub fn definition_edits(&self) -> usize {
        self.private.edits.iter().filter(|(_,e)| matches!(e,Edit::Create(..) | Edit::Fill(..) | Edit::Drop(_) | Edit::Define(..))).count()
    }

    /// Whether this transaction created the relation, unseen by others.
    pub fn created(&self,rel:u32) -> bool {
        self.private.base.as_ref().map_or(false,|b| !b.has_relation(rel))
            && self.snapshot.as_ref().map_or(false,|v| v.has_relation(rel))
    }

    pub(crate) fn create_private(&mut self) -> Result<u32,SqlError> {
        let rel = self.reserve_oid()?;
        self.append_private(Edit::Create(rel),Change::Create(rel))?;
        Ok(rel)
    }

    /// Create an index of `heap` with these entries, as one edit: at the
    /// install it is written from the leaves up like any new index.
    pub(crate) fn fill_private<F>(&mut self,heap:u32,spec:btree::Spec,rows:&[(Vec<Value>,Tid)],mut check:F)
        -> Result<u32,SqlError>
    where F: FnMut() -> Result<(),SqlError> {
        let allowed = self.allowance();
        let mut size = 0usize;
        let mut keys = Vec::new();
        for (row,tid) in rows {
            check()?;
            let key = spec.key(row)?;
            // Here and in the image.
            size = size.saturating_add(key.len().saturating_mul(2)).saturating_add(160);
            if size > allowed { return Err(self.fallback()); }
            keys.push((key,*tid,!row.iter().any(|v| v.is_null())));
        }
        keys.sort_unstable();
        if spec.unique {
            let mut before: Option<&Vec<u8>> = None;
            for (key,_,alone) in &keys {
                // Only a key without NULL can clash with another.
                if *alone && before == Some(key) {
                    return Err(SqlError::new("23505",format!("could not create unique index \"{}\"",spec.name)));
                }
                before = Some(key);
            }
        }
        self.stage_fill(heap,spec,Keys::new(keys.into_iter().map(|(key,tid,_)| (key,tid)).collect()))
    }

    /// `fill_private` for keys as the tree holds them, in order. That no two
    /// of a unique index are equal has been checked.
    pub(crate) fn fill_keys<F>(&mut self,heap:u32,spec:btree::Spec,keys:Keys,mut check:F) -> Result<u32,SqlError>
    where F: FnMut() -> Result<(),SqlError> {
        let allowed = self.allowance();
        check()?;
        if room_for(keys.len(),keys.bytes()) > allowed { return Err(self.fallback()); }
        self.stage_fill(heap,spec,keys)
    }

    fn stage_fill(&mut self,heap:u32,spec:btree::Spec,keys:Keys) -> Result<u32,SqlError> {
        let keys = Arc::new(keys);
        let index = self.reserve_oid()?;
        let spec = Arc::new(spec);
        self.append_private(Edit::Fill(index,spec.clone(),keys.clone()),Change::Fill(heap,index,spec,keys))?;
        Ok(index)
    }

    pub(crate) fn reserve_oid(&self) -> Result<u32,SqlError> {
        let oid = self.sequencer()?.reserve_oid()?;
        self.private.reserved.set(self.private.reserved.get().max(oid));
        Ok(oid)
    }

    pub(crate) fn view(&self) -> Result<&SnapshotGuard,SqlError> {
        let view = self.snapshot.as_ref().ok_or_else(corrupt)?;
        if view.is_hollow() { Err(self.fallback()) } else { Ok(view) }
    }

    /// Deny private execution. The session reruns the statement under
    /// the installer lease after rolling back to the statement start.
    pub(crate) fn fallback(&self) -> SqlError {
        self.deny();
        self.private.crowded.set(true);
        SqlError::new("53200","private write set moved to the serialized path".to_string())
    }

    /// The statement can run in another way if there was no room for this one,
    /// unless it writes to the store itself already.
    fn spill(&self,e:SqlError) -> SqlError {
        if e.code == "53200" && self.owner.is_none() { self.fallback() } else { e }
    }

    /// READ COMMITTED sets may use a quarter of the reader budget, and three
    /// quarters if they give a table a new file: that work done again under the
    /// installer lease would stop every database for as long as it takes. All
    /// sets together never have more than the budget (`room`). A
    /// REPEATABLE READ set is not capped: its cut cannot move to the
    /// physical transaction without a serialization failure.
    pub(crate) fn allowance(&self) -> usize {
        if self.locks.as_ref().map_or(false,|l|l.repeatable) { usize::MAX }
        else if self.private.renewed { self.journal.limit / 4 * 3 }
        else { self.journal.limit / 4 }
    }

    /// Find out now and then whether the set changes enough of a table to give
    /// it a new file (`relay`).
    fn widen(&mut self) {
        let step = self.journal.limit / 32;
        if self.private.renewed || self.private.bytes < self.private.look.max(step) { return; }
        self.private.look = self.private.bytes.saturating_add(step);
        self.private.renewed = self.relays();
    }

    /// The size of the changes staged so far, without the image's copies.
    pub fn staged_bytes(&self) -> usize { self.private.bytes }

    /// Deny a load as soon as it shows that it won't fit into the private
    /// set, not when the set is full and all of its work has to be done
    /// again. `done` of its `all` rows are written, and `before` was staged
    /// when it began. The image takes about as much for a new row and its
    /// keys as the changes do. The leaves that it copies aren't counted ahead:
    /// they stop growing once most of the table's are copied.
    pub fn foresee(&self,before:usize,done:usize,all:usize) -> Result<(),SqlError> {
        let allowed = self.allowance();
        if !self.private.enabled || allowed == usize::MAX { return Ok(()); }
        let each = self.private.bytes.saturating_sub(before).saturating_mul(2).checked_div(done).unwrap_or(0);
        let used = self.private.meter.as_ref().map_or(0,|m| m.live());
        if used.saturating_add(each.saturating_mul(all.saturating_sub(done))) > allowed { return Err(self.fallback()); }
        Ok(())
    }

    fn latest(&self,l:&Client) -> Result<SnapshotGuard,SqlError> {
        l.latest()?.ok_or_else(||self.fallback())
    }

    /// Restaging an admitted set is never refused. The next new edit
    /// checks the allowance again.
    pub(crate) fn overlay(&self,base:SnapshotGuard) -> Result<SnapshotGuard,SqlError> {
        if !self.pending() { return Ok(base); }
        let meter = self.private.meter.as_ref().ok_or_else(corrupt)?;
        let mut image = base.fork(meter)?;
        image.stage_all(&self.private.edits,usize::MAX)?;
        Ok(image)
    }

    /// The overlay of a newer root. A large set isn't staged once more for
    /// each commit of others, unless that is less work than theirs. One that is
    /// late has to be: the snapshot lacks it.
    pub(crate) fn carried(&self,root:SnapshotGuard) -> Result<SnapshotGuard,SqlError> {
        let edits = self.edit_count();
        if edits >= LARGE && !self.late() {
            if let (Some(base),Some(own),Some(meter)) = (&self.private.base,&self.snapshot,&self.private.meter) {
                let mut image = root.fork(meter)?;
                if image.follow_up(base,own,edits)? { return Ok(image); }
            }
        }
        self.overlay(root)
    }

    /// A query calls a routine and keeps its view meanwhile, whatever the
    /// routine reads and writes. `release_view` takes the answer.
    pub fn hold_view(&mut self) -> Held { std::mem::replace(&mut self.private.held,Held { on:true,view:None }) }

    /// The routine has ended: give the query its view back.
    pub fn release_view(&mut self,before:Held) {
        let held = std::mem::replace(&mut self.private.held,before);
        if let Some(view) = held.view { self.private.ahead = self.snapshot.replace(view); }
    }

    /// The query has read all of its rows. What follows sees what the
    /// routines did that it called.
    pub fn join_view(&mut self) {
        if self.private.held.on { return; }
        if let Some(image) = self.private.ahead.take() { self.snapshot = Some(image); }
    }

    /// What a statement that is about to write reads until it ends, for
    /// `look_back`. `None` if this doesn't have a view of its own.
    pub fn keep_view(&mut self) -> Result<Option<SnapshotGuard>,SqlError> {
        if !self.private.enabled { return Ok(None); }
        self.onward()?;
        if self.private.ahead.is_some() { return Ok(None); }
        let view = self.view()?.clone();
        // Edits are staged only in an image that nobody else holds.
        if self.pending() { self.snapshot = Some(view.fork(self.private.meter.as_ref().ok_or_else(corrupt)?)?); }
        Ok(Some(view))
    }

    /// Read from a view of `keep_view` again, until `join_view`. A routine
    /// that writes meanwhile goes on from the image with all edits.
    pub fn look_back(&mut self,view:&SnapshotGuard) -> Result<(),SqlError> {
        if self.private.ahead.is_some() { return Ok(()); }
        self.settle()?;
        self.private.ahead = self.snapshot.replace(view.clone());
        Ok(())
    }

    /// Whether no query needs another view than the newest.
    pub(crate) fn alone_in_view(&self) -> bool {
        !self.private.held.on && self.private.held.view.is_none() && self.private.ahead.is_none()
    }

    /// Leave a view that a query still reads for the image with all edits.
    fn onward(&mut self) -> Result<(),SqlError> {
        self.settle()?;
        if !self.private.held.on { return Ok(()); }
        let view = self.view()?.clone();
        let next = match self.private.ahead.take() {
            Some(image) => image,
            None if self.pending() => view.fork(self.private.meter.as_ref().ok_or_else(corrupt)?)?,
            None => view.clone(),
        };
        self.snapshot = Some(next);
        self.private.held = Held { on:false,view:Some(view) };
        Ok(())
    }

    pub(crate) fn rebase(&mut self,root:SnapshotGuard) -> Result<(),SqlError> {
        let old = self.snapshot.as_ref().ok_or_else(corrupt)?;
        if old.changes().csn == root.changes().csn && old.is_hollow() == root.is_hollow() { return Ok(()); }
        // The constraint overlay of an older root would only pin it.
        *self.private.checked.get_mut() = None;
        if self.defers() {
            self.postpone(root.clone());
        } else {
            let image = self.carried(root.clone())?;
            self.staged();
            self.snapshot = Some(image);
        }
        self.private.base = if self.pending() { Some(root) } else { None };
        Ok(())
    }

    pub(crate) fn rewind_private(&mut self,n:usize) -> Result<(),SqlError> {
        if self.private.edits.len() == n { return Ok(()); }
        let removed = self.private.sizes.get(n..).map_or(0,|t|t.iter().fold(0usize,|a,b|a.saturating_add(*b)));
        if let Some(m) = &self.private.meter { m.sub(removed); }
        self.private.bytes = self.private.bytes.saturating_sub(removed);
        self.private.sizes.truncate(n);
        *self.private.checked.get_mut() = None;
        let gone = self.private.edits.get(n..).map_or(0,|t|t.iter().fold(0usize,|all,(_,e)|all.saturating_add(e.count())));
        self.private.count = self.private.count.saturating_sub(gone);
        self.private.edits.truncate(n);
        self.private.renewed = self.private.edits.iter().any(|(_,e)| matches!(e,Edit::Clear(_)));
        self.private.look = 0;
        self.private.log.truncate(n);
        self.private.remade = self.private.edits.iter().enumerate().filter(|(_,(_,e))| matches!(e,Edit::Block(..)))
            .map(|(n,(_,e))| (e.relation(),n)).collect();
        self.private.filled = self.private.edits.iter().filter(|(_,e)| matches!(e,Edit::Filled(..))).map(|(_,e)| e.relation()).collect();
        self.private.touched = Arc::default();
        for change in &self.private.log {
            if let Change::Row(rel,tid,..) | Change::Rewrite(rel,tid,..) = change {
                if !synthetic(*tid) { Arc::make_mut(&mut self.private.touched).insert((*rel,*tid)); }
            }
        }
        // There are as many as the log still has.
        let left = self.private.log.iter().filter(|c| matches!(c,Change::Renew(..))).count();
        self.private.renewals.truncate(left);
        let left = self.private.log.iter().filter(|c| matches!(c,Change::Erase(..))).count();
        self.private.erasures.truncate(left);
        let root = self.private.base.clone().ok_or_else(corrupt)?;
        if self.defers() {
            self.postpone(root);
            if n == 0 { self.private.base = None; }
            return Ok(());
        }
        let image = Some(self.overlay(root)?);
        self.staged();
        // A query that still reads goes on with its own view.
        if self.private.ahead.is_some() { self.private.ahead = image; } else { self.snapshot = image; }
        if n == 0 { self.private.base = None; }
        Ok(())
    }

    pub(crate) fn append_private(&mut self,e:Edit,change:Change) -> Result<(),SqlError> {
        if let Some(s) = &self.ssi {
            let mut one = crate::ssi::WriteSet::default();
            match &e {
                Edit::Row(rel, None, Some(_)) => one.record_insert(*rel),
                Edit::Row(rel, Some(tid), _) => {
                    if synthetic(*tid) {
                        one.record_insert(*rel);
                    } else if let Some(id) = identity(self.private.base.as_ref().or(self.snapshot.as_ref()), *rel, *tid) {
                        one.record_tuple(*rel, id);
                    } else {
                        one.record_rel_all(*rel);
                    }
                }
                Edit::Row(rel, None, None) => one.record_rel_all(*rel),
                Edit::Pair(index, key, ..) => one.record_key(*index, key.clone()),
                Edit::Renew(rel,_) | Edit::Erase(rel,_) | Edit::Block(rel,_) | Edit::Bulk(rel,_) | Edit::Filled(rel,_) => one.record_rel_all(*rel),
                Edit::Clear(rel) => one.record_rel_all(*rel),
                Edit::Refill(index,_) => one.record_index_all(*index),
                Edit::Create(..) | Edit::Fill(..) | Edit::Drop(_) | Edit::Load(..) | Edit::Relay(..) | Edit::Define(..) => {}
            }
            s.check_write(&one)?;
        }
        let size = weight(&e).saturating_add(extra(&change));
        let late = self.fork_private(if Self::plain(&e) { 1 } else { usize::MAX },size,Some((&e,size)))?;
        self.private.meter.as_ref().ok_or_else(corrupt)?.add(size);
        self.private.bytes = self.private.bytes.saturating_add(size);
        self.private.sizes.push(size);
        self.private.log.push(change);
        self.private.renewed |= matches!(e,Edit::Clear(_));
        if let Edit::Block(rel,_) = &e { self.private.remade.insert(*rel,self.private.edits.len()); }
        if let Edit::Filled(rel,_) = &e { self.private.filled.insert(*rel); }
        self.private.count = self.private.count.saturating_add(e.count());
        self.private.edits.push((self.journal.command,e.clone()));
        if late { return Ok(()); }
        self.widen();
        let limit = self.allowance();
        let staged = self.snapshot.as_mut().ok_or_else(corrupt)?.stage(&e,limit);
        staged.map_err(|x|self.spill(x))
    }

    /// `append_private` for each of these. Not for SERIALIZABLE.
    pub(crate) fn append_many(&mut self,new:Vec<(Edit,Change)>) -> Result<(),SqlError> {
        if new.is_empty() { return Ok(()); }
        let few = new.len() < LARGE && new.iter().all(|(e,_)| Self::plain(e));
        // Only plain ones wait for being small: any other has a rule of its own.
        let size = if few { new.iter().fold(0usize,|n,(e,c)| n.saturating_add(weight(e)).saturating_add(extra(c))) } else { usize::MAX };
        let block = match new.as_slice() { [(e,c)] if !few => Some((e,weight(e).saturating_add(extra(c)))), _ => None };
        let late = self.fork_private(new.len(),size,block)?;
        let start = self.private.edits.len();
        let mut total = 0usize;
        for (e,change) in new {
            let size = weight(&e).saturating_add(extra(&change));
            total = total.saturating_add(size);
            self.private.sizes.push(size);
            self.private.log.push(change);
            self.private.count = self.private.count.saturating_add(e.count());
            self.private.edits.push((self.journal.command,e));
        }
        self.private.meter.as_ref().ok_or_else(corrupt)?.add(total);
        self.private.bytes = self.private.bytes.saturating_add(total);
        if late { return Ok(()); }
        self.widen();
        let limit = self.allowance();
        let edits = self.private.edits.get(start..).ok_or_else(corrupt)?;
        let staged = self.snapshot.as_mut().ok_or_else(corrupt)?.stage_all(edits,limit);
        staged.map_err(|x|self.spill(x))
    }

    /// Before `more` edits of `size` bytes: a view of its own to stage them
    /// in, or true if they can wait until someone reads what they change.
    /// So can `block`, if that is the only one, with many rows and its own size.
    fn fork_private(&mut self,more:usize,size:usize,block:Option<(&Edit,usize)>) -> Result<bool,SqlError> {
        if self.private.held.on { self.onward()?; }
        // A query that writes by itself, as `lo_put` does for each row.
        if self.private.ahead.is_some() { return Err(self.fallback()); }
        if !self.pending() {
            self.assign_xid()?;
            let root = self.view()?.clone();
            let meter = match &self.private.meter {
                Some(m) => m.clone(),
                None => root.private_meter(),
            };
            self.private.meter = Some(meter);
            self.private.base = Some(root.clone());
            self.awaits(root);
        }
        if self.private.withheld { return self.fitting().map(|()| true); }
        if self.defers_more(more,size) || block.map_or(false,|(e,own)| self.defers_block(e,own)) { return Ok(true); }
        self.settle()?;
        Ok(false)
    }

    /// Deny the statement if the edits so far are too many. Those that go
    /// into the image are counted there.
    pub(crate) fn fitting(&self) -> Result<(),SqlError> {
        let meter = self.private.meter.as_ref().ok_or_else(corrupt)?;
        crate::snapshot::room(meter,self.allowance()).map_err(|e|self.spill(e))
    }

    /// The address of a new row until the install.
    pub(crate) fn new_name(&mut self) -> Result<Tid,SqlError> {
        self.private.next = self.private.next.checked_add(1)
            .ok_or_else(||SqlError::new("54000","private tuple limit exceeded".to_string()))?;
        // Physical slot numbers are bounded by the 8 KiB page.
        Ok((self.private.next,u16::MAX))
    }

    /// The number that the next new row has in its name.
    pub(crate) fn next_name(&self) -> Result<u32,SqlError> { self.private.next.checked_add(1).ok_or_else(corrupt) }

    /// The next `count` names are taken.
    pub(crate) fn name_rows(&mut self,count:usize) -> Result<(),SqlError> {
        self.private.next = u32::try_from(count).ok().and_then(|n|self.private.next.checked_add(n))
            .ok_or_else(||SqlError::new("54000","private tuple limit exceeded".to_string()))?;
        Ok(())
    }

    /// Note that this transaction changed rows that others may know.
    pub(crate) fn touch(&mut self,rel:u32,tids:&[Tid]) {
        let touched = Arc::make_mut(&mut self.private.touched);
        for tid in tids.iter().filter(|t| !synthetic(**t)) { touched.insert((rel,*tid)); }
    }

    /// Whether this transaction made the row or changed it.
    fn own(&self,rel:u32,tid:Tid) -> bool {
        synthetic(tid) || self.private.remade.contains_key(&rel) || self.private.filled.contains(&rel) || self.private.touched.contains(&(rel,tid)) || self.private.renewals.iter().any(|(r,new)| *r == rel && new.has(tid))
            || self.private.erasures.iter().any(|(r,gone)| *r == rel && gone.has(tid))
    }

    /// The same for all rows of `Edit::Renew`, after it was appended.
    pub(crate) fn note_renewal(&mut self,rel:u32,new:Arc<crate::Renewal>) { self.private.renewals.push((rel,new)); }

    /// The same for those of `Edit::Erase`.
    pub(crate) fn note_erasure(&mut self,rel:u32,gone:Arc<crate::Erasure>) { self.private.erasures.push((rel,gone)); }

    /// Whether the set may have rows that are new.
    pub(crate) fn has_new_rows(&self) -> bool { self.private.next != 0 }

    pub(crate) fn stage(&mut self,rel:u32,old:Option<Tid>,row:Option<&[Value]>) -> Result<Tid,SqlError> {
        let tid = match old {
            Some(t) => t,
            None => self.new_name()?,
        };
        let new = match row {
            Some(row) => Some(Arc::new(self.stamped_row(rel,row,old)?)),
            None => None,
        };
        self.append_private(Edit::Row(rel,old,new.clone().map(|v|(tid,v))),Change::Row(rel,tid,old.is_none(),new))?;
        if !synthetic(tid) { Arc::make_mut(&mut self.private.touched).insert((rel,tid)); }
        Ok(tid)
    }

    /// Update a row without a change of its keys, which are `keys` by index.
    /// Entries follow the row by themselves in a private set; otherwise the
    /// caller moves them when the address isn't the same any more.
    pub fn rewrite(&mut self,rel:u32,tid:Tid,row:&[Value],keys:Vec<(u32,Vec<Value>)>) -> Result<Tid,SqlError> {
        if !self.private.enabled || self.temp.contains(rel) { return self.update(rel,tid,row); }
        let new = Arc::new(self.stamped_row(rel,row,Some(tid))?);
        self.append_private(Edit::Row(rel,Some(tid),Some((tid,new.clone()))),Change::Rewrite(rel,tid,new,keys))?;
        if !synthetic(tid) { Arc::make_mut(&mut self.private.touched).insert((rel,tid)); }
        Ok(tid)
    }

    /// Refuse to show a row's address while it can still move: a private
    /// write gets its place at commit, so the statement reruns serialized.
    /// Who only remembers it for later in this transaction needn't ask, but
    /// has to look in what `replay` returns.
    pub fn locator(&self,rel:u32,tid:Tid) -> Result<(),SqlError> {
        if self.private.enabled && !self.temp.contains(rel)
            && self.own(rel,tid) {
            return Err(self.fallback());
        }
        Ok(())
    }

    /// There is no row at an address that a statement asks for. One that this
    /// transaction made may yet get that place, so the statement reruns once
    /// it has. A serializable transaction has read that nothing is there.
    pub fn vacant(&self,rel:u32) -> Result<(),SqlError> {
        if self.private.enabled && self.private.next != 0 && self.pending() && !self.temp.contains(rel) { return Err(self.fallback()); }
        self.read_relation(rel)
    }

    /// The same, before a statement that shows the address of each row it
    /// inserts has done anything, such as drawing numbers from a sequence.
    pub fn placed(&self,rel:u32) -> Result<(),SqlError> {
        if self.private.enabled && !self.temp.contains(rel) { return Err(self.fallback()); }
        Ok(())
    }

    pub fn membership(&mut self,heap:u32,index:u32,key:&[Value],tid:Tid,add:bool) -> Result<bool,SqlError> {
        if !self.private.enabled || self.temp.contains(index) { return self.index_edit(index,key,tid,add); }
        let bytes = self.view()?.encoded_key(index,key)?;
        self.append_private(Edit::Pair(index,bytes,tid,add),Change::Pair(heap,index,tid,Arc::new(key.to_vec()),add))?;
        Ok(true)
    }

    /// Lock a table for the running statement. Its definition may have
    /// changed since this statement read it: then the statement runs again.
    pub fn relation(&self,oid:u32,mode:u8,how:u8,name:&str) -> Result<(),SqlError> {
        let Some(l) = &self.locks else { return Ok(()); };
        if self.temp.contains(oid) { self.temp.touch(); return Ok(()); }
        // Nobody defines privately beside the only writer.
        if self.snapshot.is_none() || self.private.solitary { l.acquire(Resource::Table(oid),mode,how,name)?; return Ok(()); }
        // Reading a table that has changed since needs no note.
        let had = mode < locks::MAINTAIN || l.manager.holds(l.pid,&Resource::Table(oid),mode);
        self.table_lock(l,oid,mode,how,name)?;
        if !had { self.note_late(l,oid)?; }
        if !l.manager.altered_since(oid,self.known) { return Ok(()); }
        if !l.repeatable { return Err(self.run_again()); }
        // An old snapshot goes with the old definition, but not a new row.
        if mode == locks::ACCESS { Ok(()) } else { Err(locks::stale()) }
    }

    /// Whoever has the table may next need a statement that waits for all
    /// others. So a READ COMMITTED statement waits without its place among
    /// them, and then starts over.
    fn table_lock(&self,l:&Client,oid:u32,mode:u8,how:u8,name:&str) -> Result<(),SqlError> {
        let r = Resource::Table(oid);
        if how != locks::WAIT || l.repeatable { l.acquire(r,mode,how,name)?; return Ok(()); }
        if l.acquire(r.clone(),mode,locks::SKIP,name)? { return Ok(()); }
        l.manager.forget(l.pid,&Resource::Schema);
        // Pending private writes keep theirs until COMMIT.
        if !self.pending() { l.manager.forget(l.pid,&Resource::Writers); }
        self.private.yielded.set(true);
        l.acquire(r,mode,locks::WAIT,name)?;
        Err(self.run_again())
    }

    /// Remember a lock that came after commits this statement doesn't see.
    pub(crate) fn note_late(&self,l:&Client,oid:u32) -> Result<(),SqlError> {
        if self.latest(l)?.changes().csn != self.known {
            self.private.late.try_borrow_mut().map_err(|_|corrupt())?.insert(oid);
        }
        Ok(())
    }

    /// Lock a table that others may be using, to change it or its `parts`
    /// (indexes and the like) in the private set. The statement has to see
    /// all that was committed before it got the lock, or it runs again with
    /// the lock. A transaction that keeps its snapshot can't do that, and
    /// may only take a mode that keeps out no writer.
    pub fn alter_lock(&self,oid:u32,parts:&[u32],mode:u8,name:&str) -> Result<(),SqlError> {
        if !self.private.definitions || self.private.solitary || self.temp.contains(oid) { return Ok(()); }
        let l = self.locks.as_ref().ok_or_else(corrupt)?;
        if l.repeatable && mode > locks::MAINTAIN {
            self.deny();
            return Err(SqlError::new("25006","cannot change a table from an older snapshot".to_string()));
        }
        self.relation(oid,mode,locks::WAIT,name)?;
        self.covers(l,oid,parts,mode)
    }

    /// Note the lock on a table that this transaction may now change.
    pub(crate) fn covers(&self,l:&Client,oid:u32,parts:&[u32],mode:u8) -> Result<(),SqlError> {
        if l.manager.altered_since(oid,self.known) { return Err(if l.repeatable { locks::stale() } else { self.run_again() }); }
        if !l.repeatable && self.private.late.try_borrow().map_err(|_|corrupt())?.contains(&oid) { return Err(self.run_again()); }
        let mut all = self.private.altered.try_borrow_mut().map_err(|_|corrupt())?;
        for part in std::iter::once(&oid).chain(parts) {
            let entry = all.entry(*part).or_insert((mode,oid));
            if entry.0 < mode { *entry = (mode,oid); }
        }
        Ok(())
    }

    /// Note that a table which `alter_lock` covers has other partitions after
    /// COMMIT, so that statements on it start over even where the lock let
    /// them go on.
    pub fn reshape(&self,oid:u32) -> Result<(),SqlError> {
        if self.private.definitions && !self.private.solitary && !self.temp.contains(oid) {
            self.private.reshaped.try_borrow_mut().map_err(|_|corrupt())?.insert(oid);
        }
        Ok(())
    }

    /// Before the running statement makes something that refers to a table
    /// that others may have: the table stays as it is until COMMIT.
    pub fn refer(&self,oid:u32,name:&str) -> Result<(),SqlError> {
        if !self.private.definitions || self.private.solitary || self.temp.contains(oid) || self.created(oid) { return Ok(()); }
        self.relation(oid,locks::ACCESS,locks::WAIT,name)?;
        match &self.locks {
            Some(l) if l.manager.altered_since(oid,self.known) => Err(locks::stale()),
            _ => Ok(()),
        }
    }

    /// Whether a change of all rows of the table fits into the private set.
    pub fn roomy(&self,oid:u32) -> Result<bool,SqlError> {
        let size = usize::try_from(self.relation_bytes(oid)?).unwrap_or(usize::MAX);
        let fits = size.saturating_mul(4) <= self.allowance();
        self.private.crowded.set(!fits);
        Ok(fits)
    }

    /// Whether an index of the table probably fits. It takes room for the
    /// keys, however wide the rows are. `sampled_keys` knows more about them,
    /// and `fill_keys` counts what they need.
    pub fn roomy_keys(&self,oid:u32) -> Result<bool,SqlError> {
        if self.roomy(oid)? { return Ok(true); }
        let fits = self.about(oid).map_or(false,|rows| room_for(rows,rows.saturating_mul(SMALL_KEY)) <= self.allowance());
        self.private.crowded.set(!fits);
        Ok(fits)
    }

    /// Deny an index of `rel` that has no room if all its keys are as long as
    /// these of its first rows: before they are read, as it's done again.
    pub fn sampled_keys(&self,heap:u32,first:&crate::Pile) -> Result<(),SqlError> {
        if first.is_empty() || !self.private.definitions || !self.created(heap) && !self.alters(heap) { return Ok(()); }
        let rows = self.about(heap).unwrap_or(0).max(first.len());
        let bytes = first.key_bytes().saturating_mul(rows) / first.len();
        if room_for(rows,bytes) > self.allowance() { Err(self.fallback()) } else { Ok(()) }
    }

    /// Whether `alter_lock` covers the relation, or nobody else could change it.
    pub fn alters(&self,rel:u32) -> bool {
        self.private.solitary || self.private.altered.try_borrow().map_or(false,|all| all.contains_key(&rel))
    }

    /// Whether nobody else can change the relation or lock its rows until
    /// this transaction ends.
    pub(crate) fn alone(&self,rel:u32) -> bool {
        self.private.solitary || self.private.altered.try_borrow().map_or(false,|all| all.get(&rel).map_or(false,|a| a.0 >= locks::READABLE))
    }

    /// The relations of others that this transaction may have changed in a
    /// way that a statement on them has to know of. A comment isn't one.
    pub fn altered(&self) -> BTreeSet<u32> {
        let (Ok(all),Ok(reshaped)) = (self.private.altered.try_borrow(),self.private.reshaped.try_borrow()) else { return BTreeSet::new(); };
        if all.is_empty() { return BTreeSet::new(); }
        all.iter().filter(|(oid,a)| a.0 > locks::MAINTAIN || reshaped.contains(oid)).map(|(oid,_)| *oid).collect()
    }

    /// A rolled back savepoint gave up locks: what they covered goes too.
    pub(crate) fn unlocked(&mut self) {
        self.private.solitary = self.private.solitary && self.sole_writer();
        let Some(l) = &self.locks else { return };
        self.private.altered.get_mut().retain(|_,(mode,table)| l.manager.holds(l.pid,&Resource::Table(*table),*mode));
    }

    /// Take over what `old` altered, which this transaction installs.
    pub fn inherit_altered(&mut self,old:&mut Txn) {
        *self.private.altered.get_mut() = std::mem::take(old.private.altered.get_mut());
        *self.private.reshaped.get_mut() = std::mem::take(old.private.reshaped.get_mut());
        self.private.revised.set(old.revises());
    }

    pub(crate) fn yielded(&self) -> bool { self.private.yielded.get() }

    /// A new statement sees everything up to now.
    pub(crate) fn refreshed(&mut self) { self.private.late.get_mut().clear(); }

    /// Whether a new key of this index has to be locked first.
    pub(crate) fn reserves(&self,index:u32) -> bool {
        self.private.enabled && !self.temp.contains(index) && !self.alone(index)
    }

    pub fn reserve(&self,index:u32,key:Vec<u8>) -> Result<(),SqlError> {
        if let Some(l) = &self.locks {
            if self.reserves(index) {
                // An inserter has its ID before it can wait, as in PostgreSQL.
                self.assign_xid()?;
                l.acquire(Resource::Key(index,Arc::new(key)),locks::UPDATE,locks::WAIT,"unique index")?;
            }
        }
        Ok(())
    }

    /// Wait until no transaction holds `key` exclusively, keeping no grant,
    /// as PostgreSQL's XactLockTableWait takes and drops a ShareLock. Two
    /// waiters on one owner therefore never queue behind each other.
    pub fn await_key(&self,index:u32,key:Vec<u8>) -> Result<(),SqlError> {
        if let Some(l) = &self.locks {
            if self.private.enabled && !self.temp.contains(index) {
                let mark = l.manager.mark(l.pid);
                l.acquire(Resource::Key(index,Arc::new(key)),locks::SHARE,locks::WAIT,"exclusion constraint")?;
                l.manager.rewind(l.pid,mark);
            }
        }
        Ok(())
    }

    /// Check constraint probes against the latest committed owner even
    /// on RR. The caller retains its original statement view.
    pub fn constraint_view(&self,rel:u32) -> Result<Option<Txn>,SqlError> {
        if !self.private.enabled || self.temp.contains(rel) { return Ok(None); }
        let l = self.locks.as_ref().ok_or_else(corrupt)?;
        let latest = self.latest(l)?;
        if latest.changes().csn == self.view()?.changes().csn { return Ok(None); }
        let mut tx = Txn::reader(self.checked(latest)?);
        tx.locks = self.locks.clone();
        tx.ssi = self.ssi.clone();
        tx.private.touched = self.private.touched.clone();
        tx.private.renewals = self.private.renewals.clone();
        tx.private.erasures = self.private.erasures.clone();
        Ok(Some(tx))
    }

    /// Checks against a newer root reuse the previous overlay of that
    /// root and stage only the edits added since, so a stale writer's N
    /// checks restage O(N) edits rather than O(N²).
    fn checked(&self,latest:SnapshotGuard) -> Result<SnapshotGuard,SqlError> {
        let csn = latest.changes().csn;
        let total = self.private.edits.len();
        let mut reuse = match self.private.checked.take() {
            Some(cached) if cached.0 == csn && cached.1 <= total => Some(cached),
            _ => None,
        };
        if let Some(cached) = &mut reuse { if !cached.2.unique() { reuse = None; } }
        let image = match reuse {
            Some(cached) => {
                let (_,n,mut image) = *cached;
                image.stage_all(self.private.edits.get(n..).ok_or_else(corrupt)?,usize::MAX)?;
                image
            }
            None => self.carried(latest).map_err(|e| self.spill(e))?,
        };
        self.private.checked.set(Some(Box::new((csn,total,image.clone()))));
        Ok(image)
    }

    /// Whether the image that constraints are checked in couldn't be read.
    pub(crate) fn checks_failed(&self) -> bool {
        let checked = self.private.checked.take();
        let failed = checked.as_ref().map_or(false,|c| c.2.has_failed());
        self.private.checked.set(checked);
        failed
    }

    pub fn refresh_write(&mut self) -> Result<(),SqlError> {
        if self.private.enabled {
            if self.private.held.on { self.onward()?; }
            let l = self.locks.clone().ok_or_else(corrupt)?;
            if !l.repeatable {
                let root = self.latest(&l)?;
                // The statement may have caught that it couldn't read something.
                if self.out_of_reach() { return Err(self.fallback()); }
                self.rebase(root)?;
            }
        }
        Ok(())
    }

    /// None means skipped or deleted. An unchanged candidate needs no
    /// re-evaluation of potentially volatile predicates. A row this
    /// transaction already changed is still locked in the requested mode:
    /// a non-key update followed by a delete or key change must convert
    /// NO KEY UPDATE to UPDATE, which waits for foreign key probes.
    pub fn lock_row(&self,rel:u32,tid:Tid,mode:u8,how:u8,name:&str)
        -> Result<Option<(Tid,Option<Vec<Value>>)>,SqlError> { self.lock_version(rel,tid,None,mode,how,name) }

    /// `lock_row` for a row that `seen_by_key` has found, which needs no other
    /// look into the statement's own image.
    pub fn lock_seen(&self,rel:u32,seen:&crate::Seen,mode:u8,how:u8,name:&str)
        -> Result<Option<(Tid,Option<Vec<Value>>)>,SqlError> { self.lock_version(rel,seen.tid,seen.mark,mode,how,name) }

    /// `mark` is what `SnapshotGuard::mark` gives for the row, if it is known.
    fn lock_version(&self,rel:u32,tid:Tid,mark:Option<(u64,u64)>,mode:u8,how:u8,name:&str)
        -> Result<Option<(Tid,Option<Vec<Value>>)>,SqlError> {
        let same = Some((tid,None));
        let Some(l) = &self.locks else { return Ok(same); };
        if self.temp.contains(rel) || synthetic(tid) || self.alone(rel) { return Ok(same); }
        let Some(view) = &self.snapshot else { return Ok(same); };
        let mark = match mark { Some(mark) => mark, None => view.mark(rel,tid).map_err(|e| self.spill(e))?.ok_or_else(corrupt)? };
        let id = view.identity(rel,mark.0);
        if let Some(s) = &self.ssi { s.read_tuple(rel, id)?; }
        if self.private.enabled || self.owner.is_some() { self.assign_xid()?; }
        if !l.acquire(Resource::Row(rel,id.generation,id.slot),mode,how,name)? { return Ok(None); }
        // Our own version is authoritative; nobody else could change it.
        if self.own(rel,tid) { return Ok(same); }
        let latest = self.latest(l)?;
        // The row can't be found by an identity that it no longer has.
        if !latest.related(view) { return Err(if l.repeatable { locks::stale() } else { self.fallback() }); }
        match latest.pursue(view,rel,tid,mark).map_err(|e| self.spill(e))? {
            Fate::Same => Ok(same),
            Fate::Gone if l.repeatable => Err(locks::deleted()),
            _ if l.repeatable => Err(locks::stale()),
            Fate::Gone => Ok(None),
            Fate::Newer(t,bytes) => Ok(Some((t,Some(crate::codec::decode_wanted(bytes.as_slice(),&[])?)))),
        }
    }

    /// What to find rows by later that were read just now (`whereabouts`).
    /// Rows that were `locked` may be newer than the snapshot. None if this
    /// transaction reads the store itself.
    pub fn sighting(&self,locked:bool) -> Result<Option<SnapshotGuard>,SqlError> {
        match (&self.snapshot,&self.locks) {
            (Some(_),Some(l)) if locked => l.latest(),
            // Edits are staged only in an image that nobody else holds.
            (Some(view),_) if self.pending() => Ok(Some(view.fork(self.private.meter.as_ref().ok_or_else(corrupt)?)?)),
            (Some(_),_) => self.view().cloned().map(Some),
            (None,_) => Ok(None),
        }
    }

    /// Where the row is now that was at `tid` in `then`: it may have moved,
    /// and another may be in its place. None if it is gone.
    pub fn whereabouts(&self,then:&SnapshotGuard,rel:u32,tid:Tid) -> Result<Option<Tid>,SqlError> {
        // Nobody else knows such a row, and no other gets its number.
        if synthetic(tid) || self.private.remade.contains_key(&rel) || !then.has_table(rel) { return Ok(Some(tid)); }
        self.led(then,self.snapshot.as_ref().ok_or_else(corrupt)?,rel,tid)
    }

    fn led(&self,then:&SnapshotGuard,now:&SnapshotGuard,rel:u32,tid:Tid) -> Result<Option<Tid>,SqlError> {
        if !now.related(then) { return Err(locks::stale()); }
        if then.row_id(rel,tid).map_err(|e| self.spill(e))?.is_none() { return Ok(None); }
        Ok(now.follow(then,rel,tid).map_err(|e| self.spill(e))?.map(|(at,_)| at))
    }

    /// Those of the rows that `then` had at `spots` which the newest commit has
    /// elsewhere or not at all. A transaction asks before it writes to the
    /// store itself: from then on, `whither` tells where they are.
    pub fn astray<'a>(&self,then:&SnapshotGuard,spots:impl Iterator<Item=&'a (u32,Tid)>) -> Result<BTreeMap<(u32,Tid),Option<Tid>>,SqlError> {
        let mut gone = BTreeMap::new();
        let newest = match &self.locks { Some(l) => l.latest()?, None => None };
        if newest.as_ref().map_or(false,|now| now.related(then) && now.changes().csn == then.changes().csn) { return Ok(gone); }
        for &(rel,tid) in spots {
            if synthetic(tid) || self.private.remade.contains_key(&rel) || !then.has_table(rel) { continue; }
            let now = self.led(then,newest.as_ref().ok_or_else(locks::stale)?,rel,tid)?;
            if now != Some(tid) { gone.insert((rel,tid),now); }
        }
        Ok(gone)
    }

    /// Whether this transaction's snapshot has a row at `tid`. A row an
    /// upsert found in a newer root may have moved after the snapshot was
    /// refreshed; the caller then refreshes and probes again.
    pub fn knows_row(&self,rel:u32,tid:Tid) -> Result<bool,SqlError> {
        if self.locks.is_none() || self.temp.contains(rel) || synthetic(tid) { return Ok(true); }
        self.sight(rel)?.map_or(Ok(true),|view| Ok(view.row_id(rel,tid)?.is_some()))
    }

    /// Whether this transaction's snapshot sees the latest committed
    /// version of the row at `tid` (its own changes count as seen). ON
    /// CONFLICT on REPEATABLE READ must not act on a conflicting version
    /// its snapshot cannot see: PostgreSQL raises 40001 there.
    pub fn sees_latest(&self,rel:u32,tid:Tid) -> Result<bool,SqlError> {
        let Some(l) = &self.locks else { return Ok(true); };
        if !self.private.enabled || self.temp.contains(rel) || synthetic(tid) { return Ok(true); }
        if self.own(rel,tid) { return Ok(true); }
        let view = self.view()?;
        let latest = self.latest(l)?;
        if latest.changes().csn == view.changes().csn { return Ok(true); }
        latest.same_version(view,rel,tid).map_err(|e| self.spill(e))
    }

    /// Release locks taken since `mark` (from Txn::lock_mark) while keeping
    /// staged changes, e.g. key reservations of an upsert that found a
    /// conflicting row and will lock it instead.
    pub fn release_locks(&self,mark:usize) {
        if let Some(l) = &self.locks { l.manager.rewind(l.pid,mark); }
    }

    pub fn lock_mark(&self) -> usize {
        self.locks.as_ref().map_or(0,|l|l.manager.mark(l.pid))
    }

    /// Summarize this transaction's staged or journaled edits for SSI
    /// conflict checking against concurrent SERIALIZABLE readers.
    pub fn write_set(&self, prior: Option<&SnapshotGuard>) -> crate::ssi::WriteSet {
        let mut out = crate::ssi::WriteSet::default();
        if self.pending() {
            // Use the unmodified base snapshot so DELETEs still resolve
            // their committed RowId instead of promoting to rel_all.
            let view = self.private.base.as_ref().or(self.snapshot.as_ref());
            for (_, edit) in &self.private.edits {
                match edit {
                    Edit::Row(rel, None, Some(_)) => out.record_insert(*rel),
                    Edit::Row(rel, Some(tid), _) => {
                        if synthetic(*tid) {
                            out.record_insert(*rel);
                        } else if let Some(id) = identity(view, *rel, *tid) {
                            out.record_tuple(*rel, id);
                        } else {
                            out.record_rel_all(*rel);
                        }
                    }
                    Edit::Row(rel, None, None) => out.record_rel_all(*rel),
                    Edit::Renew(rel,new) => for row in new.iter() {
                        match identity(view, *rel, row.0) {
                            Some(id) => out.record_tuple(*rel, id),
                            None => out.record_rel_all(*rel),
                        }
                        for index in new.turned_indexes() { out.record_index_all(index); }
                    },
                    Edit::Erase(rel,gone) => {
                        for tid in gone.tids() {
                            match identity(view, *rel, *tid) {
                                Some(id) => out.record_tuple(*rel, id),
                                None => out.record_rel_all(*rel),
                            }
                        }
                        for index in gone.indexes() {
                            match gone.keys_in(index) {
                                Ok(keys) => for key in keys { out.record_key(index, key); },
                                Err(_) => out.record_index_all(index),
                            }
                        }
                    }
                    Edit::Pair(index, key, ..) => out.record_key(*index, key.clone()),
                    Edit::Clear(rel) | Edit::Block(rel,_) | Edit::Bulk(rel,_) | Edit::Filled(rel,_) => out.record_rel_all(*rel),
                    Edit::Refill(index,_) => out.record_index_all(*index),
                    // Which readers a new definition affects is unknown.
                    Edit::Create(..) | Edit::Fill(..) | Edit::Drop(_) | Edit::Load(..) | Edit::Relay(..) | Edit::Define(..) =>
                        return crate::ssi::WriteSet::everything(),
                }
            }
            return out;
        }
        // With snapshots off the journal keeps nothing.
        if self.journal.limit == 0 || self.journal.overflowed() {
            return crate::ssi::WriteSet::everything();
        }
        for (_, edit) in &self.journal.edits {
            match edit {
                Edit::Row(rel, None, Some(_)) => out.record_insert(*rel),
                Edit::Row(rel, Some(tid), _) => {
                    if let Some(id) = identity(prior, *rel, *tid) {
                        out.record_tuple(*rel, id);
                    } else {
                        out.record_rel_all(*rel);
                    }
                }
                Edit::Row(rel, None, None) => out.record_rel_all(*rel),
                Edit::Pair(index, key, ..) => out.record_key(*index, key.clone()),
                Edit::Clear(rel) | Edit::Relay(rel,_) | Edit::Renew(rel,_) | Edit::Erase(rel,_) | Edit::Block(rel,_) | Edit::Bulk(rel,_) | Edit::Filled(rel,_) => out.record_rel_all(*rel),
                Edit::Refill(index,_) => out.record_index_all(*index),
                Edit::Load(rel,fresh) => {
                    out.record_insert(*rel);
                    for (index,parts) in &fresh.pairs {
                        for pair in parts.iter().flat_map(|p| p.items.iter()) { out.record_key(*index, pair.0.0.as_slice().to_vec()); }
                    }
                }
                Edit::Create(..) | Edit::Fill(..) | Edit::Drop(_) | Edit::Define(..) =>
                    return crate::ssi::WriteSet::everything(),
            }
        }
        out
    }

    /// Translate private savepoints before replaying their next change.
    /// No lock acquisition or user expression is allowed under installation.
    /// What `writer` watches learns where the rows are now that this set wrote.
    pub fn replay(&self,writer:&mut Txn,marks:&mut [Mark]) -> Result<(),SqlError> {
        writer.journal.limit = self.journal.limit;
        writer.private.kept = self.private.kept.clone();
        if self.private.reserved.get() != 0 { writer.log_oids(self.private.reserved.get())?; }
        let (laid,indexes) = writer.lay_files()?;
        if let Some(trail) = writer.trail.get_mut() { for rel in &laid { trail.lose(*rel); } }
        let mut moved = crate::run::Moved::default();
        moved.laid = indexes;
        // After which step each run was in the store.
        let mut ran: Vec<usize> = Vec::new();
        let mut marks = marks.iter_mut().peekable();
        let (log,edits) = (&self.private.log,&self.private.edits);
        let mut n = 0usize;
        // Up to here, changes go in one by one.
        let mut single = 0usize;
        loop {
            ran.resize(moved.runs.len(),writer.steps.len().saturating_sub(1));
            while marks.peek().map_or(false,|m|m.intents==n) {
                let m = marks.next().ok_or_else(corrupt)?;
                let mut physical = writer.mark();
                physical.locks = m.locks;
                physical.temporary = m.temporary;
                *m = physical;
            }
            let Some(change) = log.get(n) else { break; };
            if !laid.is_empty() && crate::relay::heap_of(change).map_or(false,|rel| laid.contains(&rel)) { n = n.saturating_add(1); continue; }
            writer.journal.command = edits.get(n).ok_or_else(corrupt)?.0;
            if let Change::Bulk(_,new) = change {
                let until = marks.peek().map_or(usize::MAX,|m|m.intents);
                if let Some((load,end)) = writer.prebuilt.as_mut().and_then(|p| p.bulk(n,until)) {
                    if writer.apply_load(&mut moved,load)? { n = end; continue; }
                }
                writer.apply_bulk(&mut moved,new)?;
                n = n.saturating_add(1);
                continue;
            }
            if n >= single {
                let until = marks.peek().map_or(usize::MAX,|m|m.intents);
                let (rows,end) = crate::run::run_at(log,edits,n,until);
                if rows >= crate::run::RUN {
                    if let Some(load) = writer.prebuilt.as_mut().and_then(|p| p.take(n,end)) {
                        if writer.apply_load(&mut moved,load)? { n = end; continue; }
                    }
                    let part = (log.get(n..end).ok_or_else(corrupt)?,edits.get(n..end).ok_or_else(corrupt)?);
                    writer.apply_run(&mut moved,part.0,part.1)?;
                    n = end;
                    continue;
                }
                let (gone,last) = crate::removals::removals_at(log,edits,&laid,n,until);
                if gone >= crate::run::RUN {
                    let part = (log.get(n..last).ok_or_else(corrupt)?,edits.get(n..last).ok_or_else(corrupt)?);
                    writer.apply_removals(&moved,part.0,part.1)?;
                    n = last;
                    continue;
                }
                single = end.max(last);
            }
            // Its rows may get addresses that others of it had.
            if let Change::Clear(rel) = change {
                let mut runs = moved.runs.iter();
                ran.retain(|_| runs.next().map_or(false,|run| run.rel != *rel));
                moved.forget(*rel);
            }
            if !writer.apply_renewed(n,change)? { writer.apply_change(&mut moved,change)?; }
            n = n.saturating_add(1);
        }
        if marks.next().is_some() { return Err(corrupt()); }
        // A counter's heap has one row, the first.
        for (&rel,c) in self.private.counters.try_borrow().map_err(|_|corrupt())?.iter() {
            if self.created(rel) { writer.update(rel,(0,0),&[Value::Int8(c.value),Value::Bool(c.called)])?; }
        }
        if let Some(trail) = writer.trail.get_mut() { trail.ran(ran.into_iter().zip(moved.runs).collect()); }
        Ok(())
    }

    /// Tell the trail where the row is that the private set calls `name`.
    fn named(&mut self,rel:u32,name:Tid,tid:Tid) {
        if let Some(trail) = self.trail.get_mut() { trail.named(self.steps.len().saturating_sub(1),rel,name,tid); }
    }

    /// Apply one logical edit to this physical writer. `moved` holds the
    /// rows that are no longer at the address the log names them by.
    pub(crate) fn apply_change(&mut self,moved:&mut crate::run::Moved,change:&Change) -> Result<(),SqlError> {
        match change {
            Change::Row(rel,t,insert,row) => {
                let tid = moved.find(*rel,*t).unwrap_or(*t);
                if let Some(bytes) = row {
                    let physical = self.put_bytes(*rel,if *insert { None } else { Some(tid) },bytes)?;
                    moved.note(*rel,*t,physical);
                    self.named(*rel,*t,physical);
                } else { self.delete(*rel,tid)?; }
            }
            Change::Rewrite(rel,t,bytes,keys) => {
                let tid = moved.find(*rel,*t).unwrap_or(*t);
                let physical = self.put_bytes(*rel,Some(tid),bytes)?;
                moved.note(*rel,*t,physical);
                self.named(*rel,*t,physical);
                if physical == tid { return Ok(()); }
                for (index,key) in keys {
                    if !self.index_edit(*index,key,tid,false)? || !self.index_edit(*index,key,physical,true)? { return Err(corrupt()); }
                }
            }
            Change::Renew(rel,new) => {
                self.apply_renewal(moved,*rel,new)?;
                if self.trail.get_mut().as_ref().map_or(false,|trail| trail.watches(*rel)) {
                    for row in new.iter() { if let Some(tid) = moved.find(*rel,row.0) { self.named(*rel,row.0,tid); } }
                }
            }
            Change::Erase(rel,gone) => self.apply_erasure(moved,*rel,gone)?,
            Change::Pair(heap,index,t,key,add) => {
                let tid = moved.find(*heap,*t).unwrap_or(*t);
                if !self.index_edit(*index,key,tid,*add)? { return Err(corrupt()); }
            }
            Change::Bulk(_,new) => self.apply_bulk(moved,new)?,
            Change::Block(rel,new) => {
                self.lay_block(*rel,new,&mut || Ok(()))?;
                if let Some(p) = self.prebuilt.as_mut() { p.renewed.laid(*rel,new.count()); }
            }
            Change::Create(rel) => self.create_reserved(*rel)?,
            Change::Fill(heap,index,spec,keys) => {
                self.create_reserved(*index)?;
                self.load_index(*index,(**spec).clone(),placed(moved,*heap,keys),Default::default(),|| Ok(()))?;
            }
            Change::Drop(rel) => self.drop_relation(*rel)?,
            Change::Clear(rel) => self.clear_stored(*rel)?,
            Change::Filled(rel,new) => self.apply_filled(*rel,new)?,
            Change::Refill(heap,index,keys) => self.refill_stored(*index,placed(moved,*heap,keys),|| Ok(()))?,
            Change::Define(key,before,after) => {
                if self.entry_bytes(*key)?.as_ref() != before.as_deref() { return Err(locks::changed()); }
                match after {
                    Some(value) => self.catalog_put(*key,value)?,
                    None => self.catalog_delete(*key)?,
                }
            }
        }
        Ok(())
    }
}
