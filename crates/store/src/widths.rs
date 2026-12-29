//! Which rows of a table have more than so many values. ADD COLUMN leaves the
//! rows as they are, and an UPDATE of the new column changes them all at once
//! in the table's definition, but not those that hold the column already.
use super::*;
use crate::locks::{self, Resource};

impl Txn {
    /// Whether this transaction reads the table as it was committed: it has
    /// changed no row of it.
    pub fn as_committed(&self, rel: u32) -> bool {
        let Ok(Some(view)) = self.sight(rel) else { return false; };
        let Some(pages) = view.pages(rel) else { return false; };
        match &self.private.base {
            Some(base) => base.pages(rel).map_or(false, |b| b.same(pages)),
            None => !self.pending(),
        }
    }

    /// Before the table gets a column: note that no row has more than `width`
    /// values so far. Whoever writes longer ones knows the new definition, so
    /// this stays true if the transaction ends without it.
    pub fn note_width(&self, rel: u32, width: usize) {
        if !self.as_committed(rel) { return; }
        if let Ok(Some(view)) = self.sight(rel) {
            if let Some(pages) = view.pages(rel) { pages.note_width(width, view.cut()); }
        }
    }

    /// The rows with more than `width` values, in the order of their
    /// addresses, of a table that this transaction has `as_committed`. None if
    /// they are more than `most`. If there are none, the next call need only
    /// look at newer rows.
    pub fn longer_rows(&self, rel: u32, width: usize, most: usize) -> Result<Option<Vec<Tid>>, SqlError> {
        let view = self.sight(rel)?.ok_or_else(corrupt)?;
        if view.is_live() { return Ok(None); }
        let pages = view.pages(rel).ok_or_else(corrupt)?;
        let cut = view.cut();
        // What is known of newer rows says nothing about those that they replaced.
        let since = Some(pages.narrow(width)).filter(|s| *s <= cut).unwrap_or(0);
        let check = self.locks.as_ref().and_then(|l| l.check.as_ref());
        let mut found = Vec::new();
        let mut seen = 0usize;
        pages.since(since, |(tid, (_, version, bytes))| {
            seen = seen.saturating_add(1);
            if seen % 1024 == 0 { if let Some(c) = check { c.check()?; } }
            if *version > since && codec::longer(bytes.as_slice(), width)? { found.push(*tid); }
            Ok(found.len() <= most)
        })?;
        if found.is_empty() { pages.note_width(width, cut); }
        Ok(if found.len() > most { None } else { Some(found) })
    }

    /// Whether `try_alter` can succeed for a table of this kind of transaction.
    pub fn may_alter(&self, rel: u32) -> bool {
        self.alone(rel) || self.locks.as_ref().map_or(false, |l| !l.repeatable)
    }

    /// Whether nobody else can write the table or lock its rows until this
    /// transaction ends.
    pub fn has_alone(&self, rel: u32) -> bool { self.alone(rel) }

    /// `alter_lock` in PostgreSQL's EXCLUSIVE mode for a statement that has
    /// another way to go if somebody uses the table: false then, and nobody
    /// waits. Two of them that hold it for writing already would wait for
    /// each other.
    pub fn try_alter(&self, oid: u32, parts: &[u32], name: &str) -> Result<bool, SqlError> {
        if !self.private.definitions || self.temp.contains(oid) { return Ok(false); }
        if self.alone(oid) { return Ok(true); }
        let l = self.locks.as_ref().ok_or_else(corrupt)?;
        if l.repeatable { return Ok(false); }
        if !l.manager.holds(l.pid, &Resource::Table(oid), locks::READABLE) {
            if !l.acquire(Resource::Table(oid), locks::READABLE, locks::SKIP, name)? { return Ok(false); }
            self.note_late(l, oid)?;
        }
        self.covers(l, oid, parts, locks::READABLE)?;
        Ok(true)
    }
}
