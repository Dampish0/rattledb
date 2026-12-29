//! The private set of a transaction, put into its image only once a statement
//! reads what it changed.
//!
//! At READ COMMITTED each statement begins with the newest root, and the image
//! that it reads is that root with the transaction's own edits. Among many
//! writers the root is another one for every statement, and staging the edits
//! again is work that most statements have no use for: they read other tables
//! than the ones before them wrote. So a small set of plain edits is *late*:
//! `snapshot` is the bare root. `sight` gives a relation's reader that root if
//! no edit is about the relation, and the whole image otherwise, which is then
//! made once for this root.
//!
//! One edit of many rows, as a bulk INSERT or UPDATE makes it, may be late as
//! well until the next edit or statement: most of these commit at once, and
//! their image would copy a leaf for almost every entry.
//!
//! A set is never late while a query keeps an older view for itself
//! (`hold_view`), and never one that creates, drops or refills something. The
//! exception is a command that does nothing but give a table a new file with
//! the same rows (`withheld`): nobody reads that set before COMMIT, and its
//! image would take as much room as the set itself.
use super::*;
use crate::Edit;

/// More edits than this are staged at once.
const FEW: usize = 32;
/// And so are more bytes, for the image is what counts them.
const SMALL: usize = 1 << 16;

/// What the image may take for each row or entry of an edit of many: its leaf.
const LEAF: usize = 6 << 10;

#[derive(Default)]
pub(crate) struct Late {
    /// Whether the transaction's snapshot lacks its edits.
    on: bool,
    /// The snapshot with them.
    whole: std::cell::OnceCell<SnapshotGuard>,
}

/// The edit of one row or of one entry, whose relation it names.
fn about(e: &Edit) -> Option<u32> {
    match e {
        Edit::Row(rel,..) | Edit::Pair(rel,..) => Some(*rel),
        _ => None,
    }
}

/// Whether it is about `rel`. One of many rows names their table only, but has
/// the entries of its indexes too.
fn touches(e: &Edit, rel: u32) -> bool {
    e.relation() == rel || match e {
        Edit::Bulk(_,new) => new.keys.iter().any(|k| k.index == rel),
        Edit::Renew(_,new) => new.turned_indexes().any(|i| i == rel),
        _ => false,
    }
}

impl Txn {
    /// The image to read relation or index `rel` from. `None` if this reads
    /// the store itself.
    pub(crate) fn sight(&self, rel: u32) -> Result<Option<&SnapshotGuard>, SqlError> {
        if self.concerns(rel) { return self.whole().map(Some); }
        match &self.snapshot { Some(_) => self.view().map(Some), None => Ok(None) }
    }

    /// Whether the snapshot lacks an edit of `rel`.
    fn concerns(&self, rel: u32) -> bool {
        self.private.unstaged.on && self.private.edits.iter().any(|(_,e)| touches(e,rel))
    }

    /// The image with all edits, whether the snapshot has them or not.
    fn whole(&self) -> Result<&SnapshotGuard, SqlError> {
        let late = &self.private.unstaged;
        if !late.on { return self.view(); }
        if let Some(image) = late.whole.get() { return Ok(image); }
        let root = self.view()?;
        let image = if self.pending() { self.overlay(root.clone())? } else { root.fork(self.private.meter.as_ref().ok_or_else(corrupt)?)? };
        Ok(late.whole.get_or_init(|| image))
    }

    /// `whole` for whoever reads anything of it.
    pub(crate) fn all_seen(&self) -> Result<Option<&SnapshotGuard>, SqlError> {
        if self.snapshot.is_none() { Ok(None) } else { self.whole().map(Some) }
    }

    /// What this transaction reads from now, its own changes included, for a
    /// reader who goes on while it writes. `None` if that is the store.
    pub fn apart(&self) -> Result<Option<SnapshotGuard>, SqlError> {
        // Edits are staged only in an image that nobody else holds.
        match (self.all_seen()?, &self.private.meter) {
            (Some(view), Some(meter)) if self.pending() => Ok(Some(view.fork(meter)?)),
            (view, _) => Ok(view.cloned()),
        }
    }

    /// Whether a look into an image is all that reading a row by a key takes:
    /// SERIALIZABLE has to note it, and a reader's part may lack the row.
    pub fn looks_up(&self) -> bool {
        self.snapshot.is_some() && self.ssi.is_none() && self.part.is_none() && self.alone_in_view()
    }

    /// Whether all edits of `table` give a row new content where it is, and
    /// `index` has none. Then the root knows which row has a key.
    fn only_rewrites(&self, table: u32, index: u32) -> bool {
        self.private.edits.iter().all(|(_,e)| match e {
            Edit::Row(rel,Some(old),Some((new,_))) if *rel == table => old == new && !crate::private::synthetic(*new),
            _ => !touches(e,table) && !touches(e,index),
        })
    }

    /// The row of `table` with `key` in its unique btree `index` as the running
    /// statement sees it, or that there is none. The outer None is for what
    /// isn't read from an image. Only where `looks_up` says so.
    ///
    /// A transaction often reads the row that it has just updated. With only
    /// such edits it finds the row in the root and the content in its last edit
    /// of it, and no image of them all is made for that.
    pub fn seen_by_key(&self, table: u32, index: u32, key: &[types::Value]) -> Result<Option<Option<crate::Seen>>, SqlError> {
        if self.temp.contains(table) || self.temp.contains(index) { return Ok(None); }
        if self.snapshot.is_none() { return Ok(None); }
        let root = self.view()?;
        if !self.concerns(table) && !self.concerns(index) { return root.seen_by_key(table,index,key).map(Some); }
        if !self.only_rewrites(table,index) {
            let mut seen = self.whole()?.seen_by_key(table,index,key)?;
            // The numbers of its versions aren't those of the snapshot.
            if let Some(s) = &mut seen { s.mark = None; }
            return Ok(Some(seen));
        }
        let mut seen = root.seen_by_key(table,index,key)?;
        if let Some(s) = &mut seen {
            for (_,e) in self.private.edits.iter().rev() {
                let Edit::Row(rel,_,Some((at,bytes))) = e else { continue; };
                if *rel == table && *at == s.tid { s.bytes = crate::bytes::Bytes::whole(bytes.clone()); break; }
            }
        }
        Ok(Some(seen))
    }

    /// Have the snapshot hold all edits.
    pub(crate) fn settle(&mut self) -> Result<(), SqlError> {
        if !self.private.unstaged.on { return Ok(()); }
        self.whole()?;
        let late = std::mem::take(&mut self.private.unstaged);
        if let Some(image) = late.whole.into_inner() { self.snapshot = Some(image); }
        Ok(())
    }

    /// Take `root` for the snapshot, as one that lacks the edits if there are
    /// any. Only where `defers` allows it.
    pub(crate) fn postpone(&mut self, root: SnapshotGuard) {
        self.private.unstaged = Late { on: self.pending(), whole: Default::default() };
        self.snapshot = Some(root);
    }

    /// `postpone` before the first edit, which gives `whole` a meter to use.
    pub(crate) fn awaits(&mut self, root: SnapshotGuard) {
        self.private.unstaged = Late { on: true, whole: Default::default() };
        self.snapshot = Some(root);
    }

    /// The snapshot has all edits, by another way than `settle`.
    pub(crate) fn staged(&mut self) { self.private.unstaged = Late::default(); }

    /// Whether the set may be late with the edits that it has.
    pub(crate) fn defers(&self) -> bool {
        self.alone_in_view() && self.private.edits.len() < FEW && self.staged_bytes() <= SMALL.min(self.allowance())
            && self.private.edits.iter().all(|(_,e)| about(e).is_some())
    }

    /// Whether the snapshot, which lacks edits, may lack `more` of `bytes` as
    /// well. Nobody has read its edits yet, or their image is made anyway.
    pub(crate) fn defers_more(&self, more: usize, bytes: usize) -> bool {
        self.private.unstaged.on && self.private.unstaged.whole.get().is_none() && self.alone_in_view()
            && self.private.edits.len().saturating_add(more) < FEW
            && self.staged_bytes().saturating_add(bytes) <= SMALL.min(self.allowance())
    }

    /// The same for one edit of many rows. Its image has to fit for sure, for
    /// whoever reads it can't go another way any more.
    pub(crate) fn defers_block(&self, e: &Edit, bytes: usize) -> bool {
        matches!(e,Edit::Bulk(..) | Edit::Renew(..)) && self.private.unstaged.on && self.private.unstaged.whole.get().is_none() && self.alone_in_view()
            && self.private.edits.len() < FEW && self.staged_bytes() <= SMALL && bytes < self.journal.limit / 32
            && e.count().saturating_mul(LEAF).saturating_add(bytes) <= self.allowance().min(self.journal.limit / 4) / 2
    }

    /// Whether `defers_more` can take this one.
    pub(crate) fn plain(e: &Edit) -> bool { about(e).is_some() }

    /// Whether the snapshot lacks edits that nobody has read.
    pub(crate) fn late(&self) -> bool { self.private.unstaged.on && self.pending() }

    /// Whether the snapshot lacks edits.
    #[cfg(test)]
    pub(crate) fn is_late(&self) -> bool { self.private.unstaged.on }
}
