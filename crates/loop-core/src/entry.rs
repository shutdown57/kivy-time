//! Entries, keys, modes and operations.

use std::sync::Arc;

use imbl::OrdMap;

use crate::events::{EvPos, Event};
use crate::schedule::{CatchUp, Limits, ScheduleSpec};
use crate::subs::{DlqAction, SubConfig};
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

#[derive(Clone, Debug, PartialEq)]
pub enum Entries {
    Single(Entry),
    History(OrdMap<(Nanos, u32), Entry>),
}

#[derive(Clone, Debug, PartialEq)]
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
    /// Set by `Op::Repeat`: what to do after the pending entry fires.
    pub sched: Option<Arc<Repeat>>,
}

/// A key's repeating schedule.
#[derive(Clone, Debug, PartialEq)]
pub struct Repeat {
    pub spec: ScheduleSpec,
    pub limits: Limits,
    /// Used when the server starts after missing occurrences.
    pub catch_up: CatchUp,
    /// The first due time (phase of `every`/`calendar`, sub-second offset of cron).
    pub anchor: Nanos,
    /// Occurrences fired so far (for `limits.count`).
    pub fired: u64,
    /// History keys get a new entry with this value at each occurrence.
    pub template: Value,
    /// The pending entry this schedule owns: only its firing advances it.
    pub next: (Nanos, u32),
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
    /// Writes an entry at the schedule's first due time and makes the key
    /// repeat: single keys move the entry forward after each fire, history
    /// keys add a new entry. A later `Set` removes the schedule; `Append`
    /// keeps it. `start`: the first due time (default: now, so `every 10s`
    /// first fires in 10 s).
    Repeat {
        key: Key,
        value: Value,
        mode: Option<Mode>,
        spec: ScheduleSpec,
        limits: Limits,
        catch_up: CatchUp,
        start: Option<Nanos>,
    },
    /// From the scheduler: these pending entries are due. `at`: the fire
    /// decision time (used as "now"). `catch_up` is set for missed entries
    /// at startup (the policy for non-repeating entries; repeating ones use
    /// their own).
    Fire {
        items: Vec<(Key, Nanos, u32)>,
        catch_up: Option<CatchUp>,
        at: Nanos,
    },
    /// Moves the key's pending entry (the schedule's, else the latest
    /// pending one) to `to`. A repeating key keeps its schedule.
    Defer {
        key: Key,
        to: Nanos,
    },
    /// Durable subscriptions (docs/events.md); per shard, see `subs`.
    SubCreate {
        name: Arc<str>,
        cfg: SubConfig,
    },
    SubDelete {
        name: Arc<str>,
    },
    SubAck {
        name: Arc<str>,
        ids: Vec<EvPos>,
    },
    SubDlq {
        name: Arc<str>,
        ids: Vec<EvPos>,
        action: DlqAction,
    },
    /// Replaces the whole key with this state (import). `id`, `create_rev`,
    /// `mod_rev` and `version` are ignored: the shard sets its own.
    Load {
        key: Key,
        ke: Box<KeyEntry>,
    },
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

#[derive(Clone, Debug, PartialEq)]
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
    /// The events this `Fire` produced (also kept in the shard's log).
    Fired {
        rev: u64,
        events: Vec<Arc<Event>>,
    },
    /// Subscription ops: how many things changed.
    Count {
        rev: u64,
        n: u64,
    },
    Swept {
        rev: u64,
        removed: u64,
    },
}
