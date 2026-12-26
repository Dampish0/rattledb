//! How the texts that a session runs again and again can run, so they aren't
//! split into words for each execution. Not shared between sessions: a lock
//! for all of them would be taken by every statement of the server.
use engine::{Effects, Verdict};
use std::collections::BTreeMap;
use std::sync::{Arc, Weak};

/// The longest text that is kept, in bytes, and how many are.
const LONGEST: usize = 4096;
const MANY: usize = 64;

#[derive(Default)]
pub struct Verdicts {
    /// What they were decided by, which changes with the definitions.
    _by: Weak<Effects>,
    /// Where these are. `_by` keeps anything else from getting that place.
    place: usize,
    known: BTreeMap<String, Verdict>,
}

fn place(effects: &Effects) -> usize { std::ptr::from_ref(effects).addr() }

impl Verdicts {
    /// What was decided before by the same definitions.
    pub fn known(&self, effects: &Arc<Effects>, text: &str) -> Option<Verdict> {
        if self.place != place(effects) { return None; }
        self.known.get(text).copied()
    }

    pub fn of(&mut self, effects: &Arc<Effects>, text: &str) -> Verdict {
        if text.len() > LONGEST { return effects.verdict(text); }
        if self.place != place(effects) {
            self.known.clear();
            self._by = Arc::downgrade(effects);
            self.place = place(effects);
        }
        if let Some(verdict) = self.known.get(text) { return *verdict; }
        let verdict = effects.verdict(text);
        if self.known.len() >= MANY { self.known.clear(); }
        self.known.insert(text.to_string(), verdict);
        verdict
    }
}
