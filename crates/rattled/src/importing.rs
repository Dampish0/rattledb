//! SET TRANSACTION SNAPSHOT: a transaction starts on the image and the definitions that an
//! open transaction of the same database has exported.
use super::*;

fn refused(code: &'static str, message: &str) -> SqlError { SqlError::new(code,message.to_string()) }

fn absent(id: &str) -> SqlError { SqlError::new("42704",format!("snapshot \"{}\" does not exist",id)) }

/// The snapshot that `stmt` names, if it is SET TRANSACTION SNAPSHOT.
pub(super) fn named(stmt: &Statement) -> Option<&str> {
    match stmt {
        Statement::Setting { name, value: Some(v), .. } if name == "transaction" => v.strip_prefix("snapshot="),
        _ => None,
    }
}

impl<'a> Batch<'a> {
    /// Take over the snapshot `id`. The transaction has begun and read nothing.
    pub(super) fn import(&mut self, id: &str) -> Result<(),SqlError> {
        let serializable = self.settings.isolation() == "serializable";
        let repeatable = serializable || self.settings.isolation() == "repeatable read";
        let read_only = self.settings.read_only();
        let pid = self.settings.pid;
        if self.pinned.is_some() || self.lease.is_some() || self.db.as_ref().ok_or_else(missing)?.has_savepoints() {
            return Err(refused("25001","SET TRANSACTION SNAPSHOT must be called before any query"));
        }
        if !repeatable {
            return Err(refused("0A000","a snapshot-importing transaction must have isolation level SERIALIZABLE or REPEATABLE READ"));
        }
        if !id.bytes().all(|b| matches!(b,b'0'..=b'9' | b'A'..=b'F' | b'-')) {
            return Err(SqlError::new("22023",format!("invalid snapshot identifier: \"{}\"",id)));
        }
        let shared = self.shared;
        let export = shared.exports.find(id).ok_or_else(|| absent(id))?;
        if serializable && !export.serializable {
            return Err(refused("0A000","a serializable transaction cannot import a snapshot from a non-serializable transaction"));
        }
        if serializable && export.read_only && !read_only {
            return Err(refused("0A000","a non-read-only serializable transaction cannot import a snapshot from a read-only serializable transaction"));
        }
        if export.database != self.space.oid {
            return Err(refused("0A000","cannot import a snapshot from a different database"));
        }
        // A snapshot that is kept is on disk and published. One that the
        // exporter knows only by way of a lock may not be yet.
        let changes = export.image.changes();
        if changes.csn > self.space.locks.settled() { shared.settle(&self.space, changes.end)?; }
        // Beside the exporter's own lock, so a change of definitions that
        // waits for the exporter can't get in between and stop both.
        self.space.locks.share_schema(export.pid,pid);
        let own = export.schema.effects();
        let charge = export.image.bytes();
        let effects = {
            let mut root = self.space.lock();
            if root.offline { return Err(offline()); }
            root.rr_bytes = root.rr_bytes.checked_add(charge).ok_or_else(missing)?;
            root.peak_rr = root.peak_rr.max(root.rr_bytes);
            self.charge = charge;
            if root.version == export.generation.0 { root.effects.clone() } else { Arc::new(own) }
        };
        // From here on this reader counts by itself. If the exporter has gone
        // before that, someone may have changed what the image rests on.
        if shared.exports.find(id).is_none() { return Err(absent(id)); }
        let db = self.db.as_mut().ok_or_else(missing)?;
        db.rebind(&export.schema);
        (self.version,self.cluster) = export.generation;
        db.pin(export.image.clone())?;
        if serializable {
            let id = self.space.locks.ssi.begin(pid,export.image.changes().csn,read_only);
            self.sxid = Some(id);
            db.attach_ssi(Some(store::ssi::Session { manager: self.space.locks.ssi.clone(), id, poisoned: self.ssi_poisoned.clone() }))?;
        }
        self.pinned = Some(export.image);
        self.pinned_effects = Some(effects);
        Ok(())
    }
}
