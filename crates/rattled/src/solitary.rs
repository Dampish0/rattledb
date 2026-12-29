//! Statements that need their database to themselves, but not the store. They
//! wait for all writers of the database and keep new ones out, as the schema
//! lock keeps out whoever can't run beside them. What they change stays
//! private until COMMIT like any other write, so that the installer lease is
//! free meanwhile: other databases don't notice, however long the transaction
//! is open.
//!
//! The lease from the first change on is for the rest: what the whole cluster
//! shares, what the store can only do in place, changes that don't fit into a
//! private set, and SERIALIZABLE, whose definition changes aren't tracked.
use super::*;

impl Batch<'_> {
    /// Whether `stmt` may run this way. A denial while it runs remains
    /// possible, and sends it to the lease.
    pub(super) fn secludes(&self, stmt: &Statement) -> bool {
        if self.turning || self.was_standby || self.standby() || self.settings.isolation() == "serializable" { return false; }
        match stmt {
            Statement::Maintenance { vacuum, .. } => !vacuum,
            Statement::Checkpoint => false,
            Statement::Routine(src) | Statement::Comment(src) => !clustered(src),
            _ => true,
        }
    }

    /// Once all writers of the database are kept out: whether there is an
    /// image to go on from, which has all that they committed.
    pub(super) fn seclude(&self) -> Result<bool, SqlError> {
        // Then nobody has to wait for a sync here.
        if self.space.lock().is_vacant() { return Ok(false); }
        // The last of them gave up their locks before they were on disk.
        if let Some(lsn) = self.space.unsettled() { self.shared.settle(&self.space, lsn)?; }
        let root = self.space.lock();
        // One that reads the store has no room for all that this may change.
        let Some(image) = root.image.as_ref().filter(|image| !image.is_live()) else { return Ok(false); };
        // A transaction that keeps its snapshot can't follow other changes.
        // Those that came after it had the database to itself are no matter.
        let kept = self.pinned.as_ref().map_or(false, |own| own.changes().csn != image.changes().csn);
        if kept && !self.db.as_ref().map_or(false, Engine::solitary) { return Err(locks::stale()); }
        Ok(true)
    }
}

/// Whether a statement that is kept as its text changes what all databases
/// share: roles, databases and the settings of the server.
fn clustered(src: &str) -> bool {
    let words: Vec<String> = src.split(|c: char| c.is_whitespace() || c == '(' || c == ';').filter(|w| !w.is_empty())
        .take(64).map(str::to_ascii_lowercase).collect();
    let word = |i: usize| words.get(i).map_or("", String::as_str);
    let shared = |w: &str| matches!(w, "role" | "user" | "group" | "database" | "tablespace" | "system" | "parameter");
    match word(0) {
        // CREATE USER MAPPING belongs to a database.
        "create" | "alter" | "drop" => shared(word(1)) && word(2) != "mapping",
        "comment" => shared(word(2)),
        // Without ON it grants a role.
        "grant" | "revoke" => words.iter().position(|w| w == "on").map_or(true, |i| shared(word(i.saturating_add(1)))),
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::clustered;

    #[test]
    fn shared_things() {
        for sql in ["create role r", "ALTER USER u password 'x'", "drop database d", "comment on role r is 'x'", "grant a to b",
            "revoke a from b", "grant connect on database d to r", "alter system set work_mem = 1"] { assert!(clustered(sql)); }
        for sql in ["create function user() returns int", "comment on table role is 'x'", "grant select on t to r", "drop function f()",
            "create user mapping for u server s", "alter type t rename to u", "do $$ begin end $$", ""] { assert!(!clustered(sql)); }
    }
}
