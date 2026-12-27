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

impl Txn {
    /// The image to read relation or index `rel` from. `None` if this reads
    /// the store itself.
    pub(crate) fn sight(&self, rel: u32) -> Result<Option<&SnapshotGuard>, SqlError> {
        if self.concerns(rel) { self.whole().map(Some) } else { Ok(self.snapshot.as_ref()) }
    }

    /// Whether the snapshot lacks an edit of `rel`.
    fn concerns(&self, rel: u32) -> bool {
        self.private.unstaged.on && self.private.edits.iter().any(|(_,e)| e.relation() == rel)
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

    /// The image to read all of these relations and indexes from.
    pub fn image_of(&self, rels: &[u32]) -> Result<Option<SnapshotGuard>, SqlError> {
        if rels.iter().any(|rel| self.temp.contains(*rel)) { return Ok(None); }
        for rel in rels { if self.concerns(*rel) { return Ok(self.all_seen()?.cloned()); } }
        Ok(self.snapshot.clone())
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

    /// Whether `defers_more` can take this one.
    pub(crate) fn plain(e: &Edit) -> bool { about(e).is_some() }

    /// Whether the snapshot lacks edits.
    #[cfg(test)]
    pub(crate) fn is_late(&self) -> bool { self.private.unstaged.on }
}
