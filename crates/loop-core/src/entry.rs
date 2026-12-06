//! Entries, keys, modes and operations.

use std::sync::Arc;

use imbl::OrdMap;

use crate::time::Nanos;
use crate::value::Value;

pub type Key = Arc<str>;
/// Per-shard interned key id; the time indexes store it instead of the key.
/// Never reused.
pub type KeyId = u64;

#[derive(Copy, Clone, Debug, PartialEq, Eq, Hash)]
pub enum EntryState {
    /// Waiting to fire (in the `due` index).
    Pending,
    Fired,
    /// Written at or before "now" without `fire`: never fires.
    Silent,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Entry {
    pub time: Nanos,
    /// Per-key write counter; tells apart entries with the same time.
    pub seq: u32,
    pub value: Value,
    pub state: EntryState,
}

#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum Mode {
    /// One entry; `set` replaces it.
    Single,
    /// Many entries; `set`/`append` add one. Retention drops the oldest.
    History {
        max_entries: Option<u64>,
        max_age_ns: Option<i64>,
    },
}

impl Mode {
    pub const HISTORY: Self = Self::History {
        max_entries: None,
        max_age_ns: None,
    };
}

#[derive(Clone, Debug)]
pub enum Entries {
    Single(Entry),
    History(OrdMap<(Nanos, u32), Entry>),
}

#[derive(Clone, Debug)]
pub struct KeyEntry {
    pub id: KeyId,
    pub mode: Mode,
    /// Never empty: a key whose last entry goes is deleted.
    pub entries: Entries,
    pub next_seq: u32,
    /// etcd-style revisions: the shard rev that created / last changed the key.
    pub create_rev: u64,
    pub mod_rev: u64,
    /// Number of changes since creation.
    pub version: u64,
    pub created: Nanos,
    pub updated: Nanos,
}

impl KeyEntry {
    /// The entry with the greatest `(time, seq)`.
    ///
    /// # Panics
    /// Never: a key always has at least one entry.
    #[must_use]
    pub fn latest(&self) -> &Entry {
        match &self.entries {
            Entries::Single(e) => e,
            Entries::History(m) => &m.get_max().expect("keys are never empty").1,
        }
    }

    /// Entries in `(time, seq)` order.
    pub fn iter(&self) -> Box<dyn DoubleEndedIterator<Item = &Entry> + '_> {
        match &self.entries {
            Entries::Single(e) => Box::new(std::iter::once(e)),
            Entries::History(m) => Box::new(m.values()),
        }
    }

    #[must_use]
    pub fn len(&self) -> usize {
        match &self.entries {
            Entries::Single(_) => 1,
            Entries::History(m) => m.len(),
        }
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    #[must_use]
    pub fn entry(&self, time: Nanos, seq: u32) -> Option<&Entry> {
        match &self.entries {
            Entries::Single(e) => (e.time == time && e.seq == seq).then_some(e),
            Entries::History(m) => m.get(&(time, seq)),
        }
    }
}

/// A condition for `Txn`, checked against the key's current state.
#[derive(Clone, Debug, PartialEq)]
pub enum Check {
    /// The key's `mod_rev` equals this; 0 means the key must not exist.
    ModRev(u64),
    /// The latest entry's value equals this.
    Value(Value),
}

#[derive(Clone, Debug, PartialEq)]
pub struct Cond {
    pub key: Key,
    pub check: Check,
}

/// A write. Applied by the shard's writer only.
#[derive(Clone, Debug, PartialEq)]
pub enum Op {
    /// Single keys: replace the entry. History keys: add one.
    /// `mode`: `None` keeps the key's mode (new keys are `Single`);
    /// `Single → History` converts; `History → Single` is a conflict.
    Set {
        key: Key,
        time: Nanos,
        value: Value,
        fire: bool,
        mode: Option<Mode>,
    },
    /// Adds an entry to a history key, creating one when missing.
    Append {
        key: Key,
        time: Nanos,
        value: Value,
        fire: bool,
    },
    Del {
        key: Key,
    },
    DelEntry {
        key: Key,
        time: Nanos,
        seq: u32,
    },
    /// All-or-nothing: if every condition holds, apply every op under one rev.
    Txn {
        conds: Vec<Cond>,
        ops: Vec<Op>,
    },
    /// Drops history entries older than each key's `max_age`.
    RetentionSweep,
}

impl Op {
    /// Compare-and-swap on `mod_rev` (0 = must not exist).
    #[must_use]
    pub fn cas(key: Key, mod_rev: u64, op: Op) -> Self {
        Self::Txn {
            conds: vec![Cond {
                key,
                check: Check::ModRev(mod_rev),
            }],
            ops: vec![op],
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum OpResult {
    Put {
        rev: u64,
        time: Nanos,
        seq: u32,
    },
    /// `rev` is unchanged when nothing existed.
    Deleted {
        rev: u64,
        existed: bool,
    },
    Txn {
        rev: u64,
        results: Vec<OpResult>,
    },
    Swept {
        rev: u64,
        removed: u64,
    },
}
