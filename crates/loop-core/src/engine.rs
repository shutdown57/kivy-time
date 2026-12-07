//! In-memory engine: one writer per shard, lock-free readers.
//!
//! The writer owns a working [`Snapshot`] built on `imbl` persistent
//! collections. After each batch it publishes a clone (O(1)) through
//! `ArcSwap` and only then returns, so every reply follows the publish
//! (read-your-writes). Readers `load()` a snapshot and never block the writer.

pub mod fjall;

use std::ops::Bound;
use std::sync::Arc;

use arc_swap::{ArcSwap, Guard};
use imbl::shared_ptr::DefaultSharedPtr;
use imbl::{GenericHashMap, OrdMap, OrdSet};

use crate::entry::{
    Check, Cond, Entries, Entry, EntryState, Key, KeyEntry, KeyId, Mode, Op, OpResult, Repeat,
};
use crate::error::Error;
use crate::events::{Event, EventId, EventLog};
use crate::schedule::{CATCH_UP_MAX, CatchUp};
use crate::subs::{self, Subs};
use crate::time::{Nanos, TimeRange};
use crate::value::Value;

/// Persistent hash map with foldhash (randomly seeded per process).
type FastMap<K, V> = GenericHashMap<K, V, foldhash::fast::RandomState, DefaultSharedPtr>;

/// Position in the time index: `(time, key id, seq)`. Also the cursor for `range`.
pub type TimeCursor = (Nanos, KeyId, u32);
/// Position in a time-ordered listing: the last returned `(time, key, seq)`.
/// Independent of shards and key ids, so it stays valid across shards.
pub type RangeCursor = (Nanos, Key, u32);

pub(crate) fn range_cursor((k, e): &(Key, Entry)) -> RangeCursor {
    (e.time, k.clone(), e.seq)
}

/// Input limits, checked before anything is allocated or changed.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub struct Limits {
    pub key_max_bytes: usize,
    pub value_max_bytes: usize,
    pub txn_max_ops: usize,
    /// Retained events older than this are trimmed (unless a durable
    /// subscription still needs them).
    pub event_window_ns: i64,
    /// At most this many retained events (same exception).
    pub event_max: usize,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            key_max_bytes: 1024,
            value_max_bytes: 1 << 20,
            txn_max_ops: 1000,
            event_window_ns: 3_600_000_000_000,
            event_max: 1_000_000,
        }
    }
}

impl Limits {
    pub(crate) const UNLIMITED: Self = Self {
        key_max_bytes: usize::MAX,
        value_max_bytes: usize::MAX,
        txn_max_ops: usize::MAX,
        event_window_ns: i64::MAX,
        event_max: usize::MAX,
    };

    fn check_key(&self, key: &str) -> Result<(), Error> {
        if key.is_empty() {
            return Err(Error::InvalidArgument("empty key".into()));
        }
        if key.len() > self.key_max_bytes {
            return Err(Error::TooLarge(format!(
                "key is {} bytes, limit {}",
                key.len(),
                self.key_max_bytes
            )));
        }
        if key.chars().any(char::is_control) {
            return Err(Error::InvalidArgument(
                "keys may not contain control characters".into(),
            ));
        }
        Ok(())
    }

    fn check_value(&self, v: &Value) -> Result<(), Error> {
        if v.size() > self.value_max_bytes {
            return Err(Error::TooLarge(format!(
                "value is {} bytes, limit {}",
                v.size(),
                self.value_max_bytes
            )));
        }
        Ok(())
    }
}

/// One page of results; `next` is the cursor for the following page.
#[derive(Clone, Debug, PartialEq)]
pub struct Page<T, C> {
    pub items: Vec<T>,
    pub next: Option<C>,
}

impl<T, C> Page<T, C> {
    /// `items` holds up to `limit + 1` results; the extra one means there is more.
    pub(crate) fn from_extra(mut items: Vec<T>, limit: usize, cursor: impl Fn(&T) -> C) -> Self {
        let next = if items.len() > limit {
            items.truncate(limit);
            items.last().map(&cursor)
        } else {
            None
        };
        Self { items, next }
    }
}

#[derive(Copy, Clone, Debug, Default, PartialEq, Eq)]
pub struct HistoryQuery {
    pub range: Option<TimeRange>,
    /// Continue after this `(time, seq)` (exclusive).
    pub after: Option<(Nanos, u32)>,
    pub limit: usize,
    pub reverse: bool,
}

#[derive(Copy, Clone, Debug, Default, PartialEq, Eq)]
pub struct Stats {
    pub rev: u64,
    pub keys: usize,
    pub entries: usize,
    pub pending: usize,
}

/// One shard's state as the write path sees it: keys and the time index
/// come from the engine (`K`, `I`), the rest is in memory for every engine.
#[derive(Clone, Debug, Default)]
pub struct State<K, I> {
    pub(crate) rev: u64,
    pub(crate) keys: K,
    pub(crate) idx: I,
    pub(crate) next_id: KeyId,
    /// Not stored: set when the shard is opened (event ids carry it).
    pub(crate) shard: u16,
    pub(crate) events: EventLog,
    pub(crate) subs: Subs,
}

/// A consistent, immutable view of one shard (memory engine).
pub type Snapshot = State<MemKeys, TimeIdx>;

/// Keys as the write path needs them. `get` takes `&mut self` so an
/// engine on disk can load into its overlay.
pub(crate) trait KeyTable: Clone {
    fn get(&mut self, key: &str) -> Option<&KeyEntry>;
    fn get_mut(&mut self, key: &str) -> Option<&mut KeyEntry>;
    /// Adds a key that does not exist yet.
    fn insert(&mut self, key: Key, ke: KeyEntry);
    fn remove(&mut self, key: &str) -> Option<Arc<KeyEntry>>;
    /// Keys a retention sweep at `now` would change.
    fn expired(&mut self, now: Nanos) -> Vec<Key>;
}

/// The `by_time` and `due` indexes, write side.
pub(crate) trait IdxTable: Clone {
    fn add(&mut self, id: KeyId, e: &Entry);
    fn remove(&mut self, id: KeyId, e: &Entry);
    fn remove_due(&mut self, c: TimeCursor);
}

/// The memory engine's keys.
#[derive(Clone, Debug, Default)]
pub struct MemKeys {
    map: FastMap<Key, Arc<KeyEntry>>,
    /// Key order for prefix scans. Changes only when a key is created or
    /// deleted, so updates never pay for it.
    order: OrdSet<Key>,
    ids: FastMap<KeyId, Key>,
}

impl KeyTable for MemKeys {
    fn get(&mut self, key: &str) -> Option<&KeyEntry> {
        self.map.get(key).map(|k| &**k)
    }

    fn get_mut(&mut self, key: &str) -> Option<&mut KeyEntry> {
        self.map.get_mut(key).map(Arc::make_mut)
    }

    fn insert(&mut self, key: Key, ke: KeyEntry) {
        self.ids.insert(ke.id, key.clone());
        self.order.insert(key.clone());
        self.map.insert(key, Arc::new(ke));
    }

    fn remove(&mut self, key: &str) -> Option<Arc<KeyEntry>> {
        let ke = self.map.remove(key)?;
        self.ids.remove(&ke.id);
        self.order.remove(key);
        Some(ke)
    }

    /// ponytail: scans every key each sweep (O(keys)); keep a set of keys with
    /// `max_age` if sweeps show up in profiles.
    fn expired(&mut self, now: Nanos) -> Vec<Key> {
        self.map
            .iter()
            .filter(|(_, ke)| has_expired(ke, now))
            .map(|(k, _)| k.clone())
            .collect()
    }
}

/// The parts of a snapshot besides keys.
#[derive(Clone, Debug, Default)]
pub(crate) struct Extras {
    pub shard: u16,
    pub events: EventLog,
    pub subs: Subs,
}

/// The memory engine's time indexes.
#[derive(Clone, Debug, Default)]
pub struct TimeIdx {
    by_time: OrdSet<TimeCursor>,
    /// `Pending` entries only.
    due: OrdSet<TimeCursor>,
}

impl IdxTable for TimeIdx {
    fn add(&mut self, id: KeyId, e: &Entry) {
        self.by_time.insert((e.time, id, e.seq));
        if e.state == EntryState::Pending {
            self.due.insert((e.time, id, e.seq));
        }
    }

    fn remove(&mut self, id: KeyId, e: &Entry) {
        self.by_time.remove(&(e.time, id, e.seq));
        self.due.remove(&(e.time, id, e.seq));
    }

    fn remove_due(&mut self, c: TimeCursor) {
        self.due.remove(&c);
    }
}

impl Snapshot {
    /// The shard revision: bumped once per changing op (once per txn).
    #[must_use]
    pub fn rev(&self) -> u64 {
        self.rev
    }

    #[must_use]
    pub fn get(&self, key: &str) -> Option<&KeyEntry> {
        self.keys.map.get(key).map(|k| &**k)
    }

    #[must_use]
    pub fn exists(&self, key: &str) -> bool {
        self.keys.map.contains_key(key)
    }

    #[must_use]
    pub fn stats(&self) -> Stats {
        Stats {
            rev: self.rev,
            keys: self.keys.map.len(),
            entries: self.idx.by_time.len(),
            pending: self.idx.due.len(),
        }
    }

    /// Entries of one key, in `(time, seq)` order (or reverse).
    ///
    /// # Errors
    /// `NotFound` when the key does not exist.
    pub fn history(&self, key: &str, q: &HistoryQuery) -> Result<Page<Entry, (Nanos, u32)>, Error> {
        let ke = self
            .get(key)
            .ok_or_else(|| Error::NotFound(format!("key {key:?}")))?;
        Ok(history_of(ke, q))
    }

    /// Every entry with a time in `range`, ordered by `(time, key id, seq)`.
    #[must_use]
    pub fn range(
        &self,
        range: TimeRange,
        after: Option<RangeCursor>,
        limit: usize,
    ) -> Page<(Key, Entry), RangeCursor> {
        let items = self.range_raw(range, after.as_ref(), limit.saturating_add(1));
        Page::from_extra(items, limit, range_cursor)
    }

    /// Up to `n` entries in `range` after `after`, in `(time, key, seq)` order.
    pub(crate) fn range_raw(
        &self,
        range: TimeRange,
        after: Option<&RangeCursor>,
        n: usize,
    ) -> Vec<(Key, Entry)> {
        let start = after.map_or(range.start, |c| c.0.max(range.start));
        ordered(
            self.idx.by_time.range((start, 0, 0)..).copied(),
            range,
            after,
            n,
            |c| self.resolve(c),
        )
    }

    /// The shard's retained events.
    #[must_use]
    pub fn events(&self) -> &EventLog {
        &self.events
    }

    /// Durable subscription state in this shard.
    #[must_use]
    pub fn subs(&self) -> &Subs {
        &self.subs
    }

    pub(crate) fn extras(&self) -> Extras {
        Extras {
            shard: self.shard,
            events: self.events.clone(),
            subs: self.subs.clone(),
        }
    }

    pub(crate) fn set_shard(&mut self, shard: u16) {
        self.shard = shard;
    }

    /// The earliest pending time.
    #[must_use]
    pub fn first_due(&self) -> Option<Nanos> {
        self.idx.due.get_min().map(|c| c.0)
    }

    /// Every pending entry due at or before `t`, in `(time, key id, seq)` order.
    pub(crate) fn due_until(&self, t: Nanos) -> Vec<(Key, Nanos, u32)> {
        self.idx
            .due
            .range(..=(t, KeyId::MAX, u32::MAX))
            .map(|&(time, id, seq)| (self.keys.ids[&id].clone(), time, seq))
            .collect()
    }

    /// The first `n` pending entries by due time.
    #[must_use]
    pub fn next_due(&self, n: usize) -> Vec<(Key, Entry)> {
        ordered(self.idx.due.iter().copied(), TimeRange::ALL, None, n, |c| {
            self.resolve(c)
        })
    }

    /// Keys starting with `prefix`, in order, after `after` (exclusive).
    #[must_use]
    pub fn keys(&self, prefix: &str, after: Option<&str>, limit: usize) -> Page<Key, Key> {
        let lo = match after {
            Some(a) if a >= prefix => Bound::Excluded(a),
            _ => Bound::Included(prefix),
        };
        let items = self
            .keys
            .order
            .range::<_, str>((lo, Bound::Unbounded))
            .take_while(|k| k.starts_with(prefix))
            .take(limit.saturating_add(1))
            .cloned()
            .collect();
        Page::from_extra(items, limit, Key::clone)
    }

    /// `(rev, next key id, every key)` for writing a snapshot file.
    pub(crate) fn parts(&self) -> (u64, KeyId, impl Iterator<Item = (&Key, &KeyEntry)>) {
        (
            self.rev,
            self.next_id,
            self.keys.map.iter().map(|(k, v)| (k, &**v)),
        )
    }

    /// This snapshot with every value-log pointer replaced by its value.
    /// O(1) plus the keys that have pointers (indexes don't change).
    pub(crate) fn inlined(&self) -> Self {
        let mut s = self.clone();
        for (k, ke) in &self.keys.map {
            let r = resolved_key(ke);
            if !Arc::ptr_eq(&r, ke) {
                s.keys.map.insert(k.clone(), r);
            }
        }
        s
    }

    /// Rebuilds a snapshot (all indexes) from a snapshot file's contents.
    pub(crate) fn from_parts(
        rev: u64,
        next_id: KeyId,
        entries: Vec<(Key, KeyEntry)>,
        x: Extras,
    ) -> Result<Self, String> {
        let mut s = Self {
            rev,
            next_id,
            shard: x.shard,
            events: x.events,
            subs: x.subs,
            ..Self::default()
        };
        for (k, ke) in entries {
            if ke.id >= next_id || s.keys.ids.insert(ke.id, k.clone()).is_some() {
                return Err(format!("key {k:?}: bad or duplicate id {}", ke.id));
            }
            for e in ke.iter() {
                s.idx.add(ke.id, e);
            }
            s.keys.order.insert(k.clone());
            if s.keys.map.insert(k.clone(), Arc::new(ke)).is_some() {
                return Err(format!("duplicate key {k:?}"));
            }
        }
        s.check_invariants()?;
        Ok(s)
    }

    fn resolve(&self, (time, id, seq): TimeCursor) -> Option<(Key, Entry)> {
        let key = self.keys.ids.get(&id)?;
        let e = self.keys.map.get(key)?.entry(time, seq)?;
        Some((key.clone(), e.clone()))
    }

    /// Checks that every index agrees with the key map (tests).
    ///
    /// # Errors
    /// A description of the first disagreement.
    pub fn check_invariants(&self) -> Result<(), String> {
        let (mut entries, mut pending) = (0, 0);
        if self.keys.ids.len() != self.keys.map.len()
            || self.keys.order.len() != self.keys.map.len()
        {
            return Err(format!(
                "{} ids, {} ordered, {} keys",
                self.keys.ids.len(),
                self.keys.order.len(),
                self.keys.map.len()
            ));
        }
        for (k, ke) in &self.keys.map {
            if self.keys.ids.get(&ke.id) != Some(k) || !self.keys.order.contains(k) {
                return Err(format!("{k}: id {} does not map back", ke.id));
            }
            match (&ke.entries, ke.mode) {
                (Entries::Single(_), Mode::Single) => {}
                (Entries::History(m), Mode::History { max_entries, .. }) => {
                    if m.is_empty() {
                        return Err(format!("{k}: empty history"));
                    }
                    if max_entries.is_some_and(|max| m.len() as u64 > max) {
                        return Err(format!("{k}: {} entries over max_entries", m.len()));
                    }
                    if m.iter().any(|((t, s), e)| (*t, *s) != (e.time, e.seq)) {
                        return Err(format!("{k}: history map key does not match entry"));
                    }
                }
                _ => return Err(format!("{k}: mode does not match entries")),
            }
            if !(ke.create_rev <= ke.mod_rev && ke.mod_rev <= self.rev && ke.version >= 1) {
                return Err(format!(
                    "{k}: bad revisions {}/{}/{}",
                    ke.create_rev, ke.mod_rev, ke.version
                ));
            }
            if let Some(r) = &ke.sched
                && ke
                    .entry(r.next.0, r.next.1)
                    .is_some_and(|e| e.state != EntryState::Pending)
            {
                return Err(format!("{k}: schedule's entry {:?} is not pending", r.next));
            }
            for e in ke.iter() {
                let c = (e.time, ke.id, e.seq);
                entries += 1;
                if e.seq >= ke.next_seq {
                    return Err(format!("{k}: seq {} >= next_seq {}", e.seq, ke.next_seq));
                }
                if !self.idx.by_time.contains(&c) {
                    return Err(format!("{k}: entry {c:?} missing from by_time"));
                }
                let is_pending = e.state == EntryState::Pending;
                pending += usize::from(is_pending);
                if self.idx.due.contains(&c) != is_pending {
                    return Err(format!(
                        "{k}: entry {c:?} due index disagrees with state {:?}",
                        e.state
                    ));
                }
            }
        }
        if self.idx.by_time.len() != entries || self.idx.due.len() != pending {
            return Err(format!(
                "index sizes: by_time {} vs {entries} entries, due {} vs {pending} pending",
                self.idx.by_time.len(),
                self.idx.due.len()
            ));
        }
        Ok(())
    }
}

/// One page of a key's entries.
pub(crate) fn history_of(ke: &KeyEntry, q: &HistoryQuery) -> Page<Entry, (Nanos, u32)> {
    let in_range = |e: &&Entry| q.range.is_none_or(|r| r.contains(e.time));
    let take = q.limit.saturating_add(1);
    let items: Vec<Entry> = match (&ke.entries, q.reverse) {
        (Entries::Single(e), _) => std::iter::once(e)
            .filter(in_range)
            .filter(|e| {
                q.after.is_none_or(|a| {
                    if q.reverse {
                        (e.time, e.seq) < a
                    } else {
                        (e.time, e.seq) > a
                    }
                })
            })
            .take(take)
            .cloned()
            .collect(),
        (Entries::History(m), false) => {
            let lo = match (q.after, q.range) {
                (Some(a), _) => Bound::Excluded(a),
                (None, Some(r)) => Bound::Included((r.start, 0)),
                (None, None) => Bound::Unbounded,
            };
            m.range((lo, Bound::Unbounded))
                .map(|(_, e)| e)
                .take_while(|e| q.range.is_none_or(|r| e.time < r.end))
                .filter(in_range)
                .take(take)
                .cloned()
                .collect()
        }
        (Entries::History(m), true) => {
            let hi = match (q.after, q.range) {
                (Some(a), _) => Bound::Excluded(a),
                (None, Some(r)) => Bound::Excluded((r.end, 0)),
                (None, None) => Bound::Unbounded,
            };
            m.range((Bound::Unbounded, hi))
                .rev()
                .map(|(_, e)| e)
                .take_while(|e| q.range.is_none_or(|r| e.time >= r.start))
                .filter(in_range)
                .take(take)
                .cloned()
                .collect()
        }
    };
    Page::from_extra(items, q.limit, |e: &Entry| (e.time, e.seq))
}

/// Up to `n` entries from `cursors` (starting at the page) in `range` after
/// `after`, in `(time, key, seq)` order: the same on every shard, so pages merge.
/// ponytail: entries that share one timestamp are gathered and sorted by
/// key (the index orders them by key id), O(entries at that time) per page.
pub(crate) fn ordered(
    cursors: impl Iterator<Item = TimeCursor>,
    range: TimeRange,
    after: Option<&RangeCursor>,
    n: usize,
    resolve: impl Fn(TimeCursor) -> Option<(Key, Entry)>,
) -> Vec<(Key, Entry)> {
    let mut out = Vec::new();
    let mut group: Vec<(Key, Entry)> = Vec::new();
    let flush = |group: &mut Vec<(Key, Entry)>, out: &mut Vec<(Key, Entry)>| {
        group.sort_by(|a, b| (&a.0, a.1.seq).cmp(&(&b.0, b.1.seq)));
        out.extend(
            group
                .drain(..)
                .filter(|(k, e)| after.is_none_or(|c| (e.time, k, e.seq) > (c.0, &c.1, c.2))),
        );
    };
    for c in cursors {
        if c.0 >= range.end {
            break;
        }
        if group.first().is_some_and(|(_, e)| e.time != c.0) {
            flush(&mut group, &mut out);
            if out.len() >= n {
                break;
            }
        }
        group.extend(resolve(c));
    }
    flush(&mut group, &mut out);
    out.truncate(n);
    out
}

/// Removes a key and its index entries; false when it was missing.
fn remove_key<K: KeyTable, I: IdxTable>(s: &mut State<K, I>, key: &str) -> bool {
    let Some(ke) = s.keys.remove(key) else {
        return false;
    };
    for e in ke.iter() {
        s.idx.remove(ke.id, e);
    }
    true
}

/// The entry with its value-log pointer read (`VRef::load`).
pub(crate) fn resolved(e: Entry) -> Entry {
    match &e.value {
        Value::Ref(r) => Entry {
            value: r.load(),
            ..e
        },
        _ => e,
    }
}

fn resolved_all(v: Vec<(Key, Entry)>) -> Vec<(Key, Entry)> {
    v.into_iter().map(|(k, e)| (k, resolved(e))).collect()
}

/// The key with every value-log pointer read; shared when there are none.
/// ponytail: reads every moved entry of a history key (O(entries) preads,
/// cached); resolve only the latest if callers ever need just that.
pub(crate) fn resolved_key(ke: &Arc<KeyEntry>) -> Arc<KeyEntry> {
    if !ke.iter().any(|e| matches!(e.value, Value::Ref(_))) {
        return ke.clone();
    }
    let mut k = (**ke).clone();
    k.entries = match k.entries {
        Entries::Single(e) => Entries::Single(resolved(e)),
        Entries::History(m) => {
            Entries::History(m.into_iter().map(|(p, e)| (p, resolved(e))).collect())
        }
    };
    Arc::new(k)
}

/// A read view of one shard, whatever the engine.
#[derive(Clone, Debug)]
pub enum ShardView {
    Mem(Arc<Snapshot>),
    Fjall(Arc<fjall::FjallView>),
}

impl ShardView {
    #[must_use]
    pub fn rev(&self) -> u64 {
        match self {
            Self::Mem(s) => s.rev(),
            Self::Fjall(v) => v.rev,
        }
    }

    #[must_use]
    pub fn get(&self, key: &str) -> Option<Arc<KeyEntry>> {
        match self {
            Self::Mem(s) => s.keys.map.get(key).map(resolved_key),
            Self::Fjall(v) => v.get(key),
        }
    }

    #[must_use]
    pub fn stats(&self) -> Stats {
        match self {
            Self::Mem(s) => s.stats(),
            Self::Fjall(v) => v.stats,
        }
    }

    /// # Errors
    /// `NotFound` when the key does not exist.
    pub fn history(&self, key: &str, q: &HistoryQuery) -> Result<Page<Entry, (Nanos, u32)>, Error> {
        match self {
            Self::Mem(s) => s.history(key, q).map(|mut p| {
                p.items = p.items.into_iter().map(resolved).collect();
                p
            }),
            Self::Fjall(v) => v.history(key, q),
        }
    }

    pub(crate) fn range_raw(
        &self,
        range: TimeRange,
        after: Option<&RangeCursor>,
        n: usize,
    ) -> Vec<(Key, Entry)> {
        match self {
            Self::Mem(s) => resolved_all(s.range_raw(range, after, n)),
            Self::Fjall(v) => v.range_raw(range, after, n),
        }
    }

    #[must_use]
    pub fn next_due(&self, n: usize) -> Vec<(Key, Entry)> {
        match self {
            Self::Mem(s) => resolved_all(s.next_due(n)),
            Self::Fjall(v) => v.next_due(n),
        }
    }

    #[must_use]
    pub fn first_due(&self) -> Option<Nanos> {
        match self {
            Self::Mem(s) => s.first_due(),
            Self::Fjall(v) => v.first_due,
        }
    }

    pub(crate) fn due_until(&self, t: Nanos) -> Vec<(Key, Nanos, u32)> {
        match self {
            Self::Mem(s) => s.due_until(t),
            Self::Fjall(v) => v.due_until(t),
        }
    }

    #[must_use]
    pub fn keys(&self, prefix: &str, after: Option<&str>, limit: usize) -> Page<Key, Key> {
        match self {
            Self::Mem(s) => s.keys(prefix, after, limit),
            Self::Fjall(v) => v.keys(prefix, after, limit),
        }
    }

    #[must_use]
    pub fn events(&self) -> &EventLog {
        match self {
            Self::Mem(s) => s.events(),
            Self::Fjall(v) => &v.events,
        }
    }

    #[must_use]
    pub fn subs(&self) -> &Subs {
        match self {
            Self::Mem(s) => s.subs(),
            Self::Fjall(v) => &v.subs,
        }
    }
}

/// Read handle of one shard, whatever the engine.
#[derive(Clone, Debug)]
pub enum ShardReader {
    Mem(Reader),
    Fjall(Arc<ArcSwap<fjall::FjallView>>),
}

impl ShardReader {
    #[must_use]
    pub fn load(&self) -> ShardView {
        match self {
            Self::Mem(r) => ShardView::Mem(r.load_full()),
            Self::Fjall(r) => ShardView::Fjall(r.load_full()),
        }
    }
}

/// Cheap, cloneable read handle.
#[derive(Clone, Debug)]
pub struct Reader(Arc<ArcSwap<Snapshot>>);

impl Reader {
    /// For short point reads.
    #[must_use]
    pub fn load(&self) -> Guard<Arc<Snapshot>> {
        self.0.load()
    }

    /// For scans, pagination and anything held for long.
    #[must_use]
    pub fn load_full(&self) -> Arc<Snapshot> {
        self.0.load_full()
    }
}

/// The writer side. Not `Sync` by design: one thread applies batches.
#[derive(Debug)]
pub struct MemoryEngine {
    snap: Snapshot,
    published: Arc<ArcSwap<Snapshot>>,
    limits: Limits,
}

impl MemoryEngine {
    #[must_use]
    pub fn new(limits: Limits) -> Self {
        Self {
            snap: Snapshot::default(),
            published: Arc::new(ArcSwap::from_pointee(Snapshot::default())),
            limits,
        }
    }

    #[must_use]
    pub fn reader(&self) -> Reader {
        Reader(Arc::clone(&self.published))
    }

    /// The writer's current state (same as the last publish after `apply` returns).
    #[must_use]
    pub fn snapshot(&self) -> &Snapshot {
        &self.snap
    }

    /// Applies `ops` in order (draining it, so the caller can reuse the
    /// buffer), pushes one result per op, then publishes once.
    pub fn apply(
        &mut self,
        ops: &mut Vec<Op>,
        now: Nanos,
        results: &mut Vec<Result<OpResult, Error>>,
    ) {
        let before = self.snap.rev;
        for op in ops.drain(..) {
            let r = self.apply_one(op, now);
            results.push(r);
        }
        if self.snap.rev != before {
            self.publish();
        }
    }

    /// Like `apply`, but also encodes every op that changed state as a WAL
    /// frame, and does not publish: the caller writes the frames first.
    pub(crate) fn apply_logged(
        &mut self,
        ops: &mut Vec<Op>,
        now: Nanos,
        results: &mut Vec<Result<OpResult, Error>>,
        enc: &mut crate::wal::FrameEncoder,
    ) {
        for op in ops.drain(..) {
            let rev = self.snap.rev + 1;
            let mark = enc.begin(&op, rev, now);
            let r = self.apply_one(op, now);
            if self.snap.rev == rev {
                enc.commit(mark, rev);
            } else {
                enc.rollback(mark);
            }
            results.push(r);
        }
    }

    /// Entries moved to the value log by a snapshot job now hold pointers
    /// (same content: no rev, nothing logged).
    pub(crate) fn swap_values(&mut self, moves: &[crate::vlog::Move]) {
        if crate::vlog::swap(&mut self.snap, moves) > 0 {
            self.publish();
        }
    }

    /// Makes the writer's state visible to readers.
    pub(crate) fn publish(&self) {
        self.published.store(Arc::new(self.snap.clone()));
    }

    /// Puts back an unpublished earlier state (a failed WAL write).
    pub(crate) fn restore(&mut self, s: Snapshot) {
        self.snap = s;
    }

    /// Re-applies a logged op during recovery, without limits (they may have
    /// been lowered since), and returns the rev it produced. Not published.
    pub(crate) fn replay(&mut self, op: Op, ts: Nanos) -> Result<u64, Error> {
        // Size limits may have been lowered since; event retention applies as configured.
        let unlimited = Limits {
            event_window_ns: self.limits.event_window_ns,
            event_max: self.limits.event_max,
            ..Limits::UNLIMITED
        };
        let limits = std::mem::replace(&mut self.limits, unlimited);
        let r = self.apply_one(op, ts);
        self.limits = limits;
        r.map(|_| self.snap.rev)
    }

    /// Recovery with `SkipCorrupted`: jump over missing revisions.
    pub(crate) fn set_rev(&mut self, rev: u64) {
        self.snap.rev = rev;
    }

    /// Starts from a recovered state and publishes it.
    pub(crate) fn from_snapshot(snap: Snapshot, limits: Limits) -> Self {
        let e = Self {
            published: Arc::new(ArcSwap::from_pointee(snap.clone())),
            snap,
            limits,
        };
        e.publish();
        e
    }

    fn apply_one(&mut self, op: Op, now: Nanos) -> Result<OpResult, Error> {
        apply_one(&mut self.snap, &self.limits, op, now)
    }
}

/// Applies one op (a txn as a whole) and bumps the rev when it changed something.
pub(crate) fn apply_one<K: KeyTable, I: IdxTable>(
    s: &mut State<K, I>,
    lim: &Limits,
    op: Op,
    now: Nanos,
) -> Result<OpResult, Error> {
    match op {
        Op::Txn { conds, ops } => txn(s, lim, conds, ops, now),
        op => {
            let rev = s.rev + 1;
            let (r, changed) = write(s, lim, op, now, rev)?;
            if changed {
                s.rev = rev;
            }
            Ok(r)
        }
    }
}

fn txn<K: KeyTable, I: IdxTable>(
    s: &mut State<K, I>,
    lim: &Limits,
    conds: Vec<Cond>,
    ops: Vec<Op>,
    now: Nanos,
) -> Result<OpResult, Error> {
    if conds.len() + ops.len() > lim.txn_max_ops {
        return Err(Error::TooLarge(format!(
            "txn has {} parts, limit {}",
            conds.len() + ops.len(),
            lim.txn_max_ops
        )));
    }
    if ops.iter().any(|o| {
        matches!(
            o,
            Op::Txn { .. }
                | Op::RetentionSweep
                | Op::Fire { .. }
                | Op::SubCreate { .. }
                | Op::SubDelete { .. }
                | Op::SubAck { .. }
                | Op::SubDlq { .. }
        )
    }) {
        return Err(Error::InvalidArgument(
            "a txn may not contain a txn or a retention sweep".into(),
        ));
    }
    for c in &conds {
        let cur = s.keys.get(&c.key);
        let ok = match &c.check {
            Check::ModRev(r) => cur.map_or(0, |k| k.mod_rev) == *r,
            Check::Value(v) => cur.is_some_and(|k| k.latest().value == *v),
        };
        if !ok {
            return Err(Error::Conflict(format!(
                "txn condition failed on key {:?}",
                c.key
            )));
        }
    }
    let backup = s.clone(); // O(1) for both engines: persistent collections
    let rev = s.rev + 1;
    let mut changed = false;
    let mut results = Vec::with_capacity(ops.len());
    for op in ops {
        match write(s, lim, op, now, rev) {
            Ok((r, c)) => {
                changed |= c;
                results.push(r);
            }
            Err(e) => {
                *s = backup;
                return Err(e);
            }
        }
    }
    if changed {
        s.rev = rev;
    }
    Ok(OpResult::Txn {
        rev: s.rev,
        results,
    })
}

/// `Op::Load`: checks the state, then replaces the key with it.
fn load<K: KeyTable, I: IdxTable>(
    s: &mut State<K, I>,
    lim: &Limits,
    key: Key,
    mut ke: KeyEntry,
    rev: u64,
) -> Result<(OpResult, bool), Error> {
    lim.check_key(&key)?;
    let bad = |why: &str| Err(Error::InvalidArgument(format!("key {key:?}: {why}")));
    match (&ke.mode, &ke.entries) {
        (Mode::Single, Entries::Single(_)) => {}
        (Mode::History { .. }, Entries::History(m)) => {
            if m.is_empty() {
                return bad("no entries");
            }
            if m.iter().any(|(p, e)| *p != (e.time, e.seq)) {
                return bad("history entries out of place");
            }
        }
        _ => return bad("mode and entries disagree"),
    }
    for e in ke.iter() {
        lim.check_value(&e.value)?;
        if e.seq >= ke.next_seq {
            return bad("an entry's seq is not below next_seq");
        }
    }
    if let Some(r) = &ke.sched {
        let (t, q) = r.next;
        if ke
            .entry(t, q)
            .is_none_or(|e| e.state != EntryState::Pending)
        {
            return bad("the schedule's next entry is not a pending entry");
        }
    }
    let old = s.keys.get(&key).map(|o| (o.id, o.create_rev, o.version));
    remove_key(s, &key);
    let (id, create_rev, version) = match old {
        Some((id, c, v)) => (id, c, v + 1),
        None => {
            s.next_id += 1;
            (s.next_id - 1, rev, 1)
        }
    };
    (ke.id, ke.create_rev, ke.mod_rev, ke.version) = (id, create_rev, rev, version);
    for e in ke.iter() {
        s.idx.add(id, e);
    }
    let latest = ke.latest();
    let (time, seq) = (latest.time, latest.seq);
    s.keys.insert(key, ke);
    Ok((OpResult::Put { rev, time, seq }, true))
}

/// Applies one non-txn op under `rev`. Returns the result and whether anything
/// changed. Validates everything before the first change.
fn write<K: KeyTable, I: IdxTable>(
    s: &mut State<K, I>,
    lim: &Limits,
    op: Op,
    now: Nanos,
    rev: u64,
) -> Result<(OpResult, bool), Error> {
    match op {
        Op::Set {
            key,
            time,
            value,
            fire,
            mode,
        } => put(s, lim, key, time, value, fire, mode, false, now, rev),
        Op::Append {
            key,
            time,
            value,
            fire,
        } => put(s, lim, key, time, value, fire, None, true, now, rev),
        Op::Del { key } => {
            let existed = remove_key(s, &key);
            Ok((
                OpResult::Deleted {
                    rev: if existed { rev } else { s.rev },
                    existed,
                },
                existed,
            ))
        }
        Op::DelEntry { key, time, seq } => del_entry(s, &key, time, seq, now, rev),
        Op::RetentionSweep => sweep(s, lim, now, rev),
        Op::Repeat {
            key,
            value,
            mode,
            spec,
            limits,
            catch_up,
            start,
        } => {
            let anchor = start.unwrap_or(now);
            let after = if anchor > now {
                Nanos(anchor.0 - 1)
            } else {
                now
            };
            let first = spec
                .schedule()
                .upcoming(anchor, after, limits, 0)
                .next()
                .ok_or_else(|| {
                    Error::InvalidArgument(format!(
                        "schedule {:?} never fires within its limits",
                        spec.text()
                    ))
                })?;
            let template = value.clone();
            let (r, changed) = put(
                s,
                lim,
                key.clone(),
                first,
                value,
                true,
                mode,
                false,
                now,
                rev,
            )?;
            let OpResult::Put { seq, .. } = r else {
                unreachable!()
            };
            let ke = s.keys.get_mut(&key).expect("just written");
            ke.sched = Some(Arc::new(Repeat {
                spec,
                limits,
                catch_up,
                anchor,
                fired: 0,
                template,
                next: (first, seq),
            }));
            Ok((r, changed))
        }
        Op::Fire {
            items,
            catch_up,
            at,
        } => Ok(fire(s, lim, items, catch_up, at, rev)),
        Op::Defer { key, to } => defer(s, &key, to, now, rev),
        Op::Load { key, ke } => load(s, lim, key, *ke, rev),
        Op::SubCreate { name, cfg } => {
            sub_op(s, rev, |log, subs| subs::create(log, subs, name, cfg))
        }
        Op::SubDelete { name } => sub_op(s, rev, |_, subs| {
            Ok(u64::from(subs.remove(&name).is_some()))
        }),
        Op::SubAck { name, ids } => sub_op(s, rev, |log, subs| subs::ack(log, subs, &name, &ids)),
        Op::SubDlq { name, ids, action } => sub_op(s, rev, |log, subs| {
            subs::dlq(log, subs, &name, &ids, action)
        }),
        Op::Txn { .. } => unreachable!("handled by txn"),
    }
}

#[allow(clippy::too_many_arguments)]
fn put<K: KeyTable, I: IdxTable>(
    s: &mut State<K, I>,
    lim: &Limits,
    key: Key,
    time: Nanos,
    value: Value,
    fire: bool,
    mode: Option<Mode>,
    append: bool,
    now: Nanos,
    rev: u64,
) -> Result<(OpResult, bool), Error> {
    lim.check_key(&key)?;
    lim.check_value(&value)?;
    if let Some(Mode::History {
        max_entries,
        max_age_ns,
    }) = mode
    {
        if max_entries == Some(0) {
            return Err(Error::InvalidArgument(
                "max_entries must be at least 1".into(),
            ));
        }
        if max_age_ns.is_some_and(|a| a <= 0) {
            return Err(Error::InvalidArgument("max_age must be positive".into()));
        }
    }
    let state = if fire || time > now {
        EntryState::Pending
    } else {
        EntryState::Silent
    };

    let Some(cur) = s.keys.get(&key) else {
        let id = s.next_id;
        s.next_id += 1;
        let mode = mode.unwrap_or(if append { Mode::HISTORY } else { Mode::Single });
        let e = Entry {
            time,
            seq: 0,
            value,
            state,
        };
        s.idx.add(id, &e);
        let entries = match mode {
            Mode::Single => Entries::Single(e),
            Mode::History { .. } => Entries::History(OrdMap::unit((time, 0), e)),
        };
        let ke = KeyEntry {
            id,
            mode,
            entries,
            next_seq: 1,
            create_rev: rev,
            mod_rev: rev,
            version: 1,
            created: now,
            updated: now,
            sched: None,
        };
        s.keys.insert(key, ke);
        return Ok((OpResult::Put { rev, time, seq: 0 }, true));
    };

    // Validate on the shared entry before changing anything.
    let target = match (cur.mode, mode) {
        (Mode::Single, _) if append => {
            return Err(Error::Conflict(format!(
                "key {key:?} is single; append needs a history key"
            )));
        }
        (Mode::History { .. }, Some(Mode::Single)) => {
            return Err(Error::Conflict(format!(
                "key {key:?} is history and cannot become single"
            )));
        }
        (_, Some(m)) | (m, None) => m,
    };
    let seq = cur.next_seq;
    let next_seq = seq
        .checked_add(1)
        .ok_or_else(|| Error::Conflict(format!("key {key:?}: too many writes (seq overflow)")))?;

    // One traversal: copy-on-write the path and the entry in place.
    let ke = s.keys.get_mut(&key).expect("checked above");
    ke.next_seq = next_seq;
    if !append {
        cancel_repeat(&mut s.idx, ke); // a plain set is a one-off
    }
    if let (Entries::Single(e), Mode::History { .. }) = (&ke.entries, target) {
        ke.entries = Entries::History(OrdMap::unit((e.time, e.seq), e.clone()));
    }
    ke.mode = target;
    let e = Entry {
        time,
        seq,
        value,
        state,
    };
    s.idx.add(ke.id, &e);
    match &mut ke.entries {
        Entries::Single(old_e) => {
            s.idx.remove(ke.id, old_e);
            *old_e = e;
        }
        Entries::History(m) => {
            m.insert((time, seq), e);
        }
    }
    retention(&mut s.idx, ke, now, Some((time, seq)));
    ke.mod_rev = rev;
    ke.version += 1;
    ke.updated = now;
    Ok((OpResult::Put { rev, time, seq }, true))
}

/// Applies history retention; never removes `keep` (the entry just written).
/// Returns how many entries were removed.
fn retention<I: IdxTable>(
    idx: &mut I,
    ke: &mut KeyEntry,
    now: Nanos,
    keep: Option<(Nanos, u32)>,
) -> u64 {
    let Mode::History {
        max_entries,
        max_age_ns,
    } = ke.mode
    else {
        return 0;
    };
    let Entries::History(m) = &mut ke.entries else {
        return 0;
    };
    let mut gone = Vec::new();
    let cutoff = max_age_ns.map(|age| (Nanos(now.0.saturating_sub(age)), 0));
    if let Some(c) = cutoff {
        gone.extend(m.range(..c).map(|(k, _)| *k).filter(|k| Some(*k) != keep));
    }
    if let Some(max) = max_entries {
        let max = usize::try_from(max).unwrap_or(usize::MAX);
        let excess = (m.len() - gone.len()).saturating_sub(max);
        // Everything below the cutoff is already gone (or is `keep`).
        let rest = match cutoff {
            Some(c) => m.range(c..),
            None => m.range::<_, (Nanos, u32)>(..),
        };
        let more: Vec<_> = rest
            .map(|(k, _)| *k)
            .filter(|k| Some(*k) != keep)
            .take(excess)
            .collect();
        gone.extend(more);
    }
    for k in &gone {
        if let Some(e) = m.remove(k) {
            idx.remove(ke.id, &e);
        }
    }
    gone.len() as u64
}

/// True when a sweep at `now` would remove something from this key.
fn has_expired(ke: &KeyEntry, now: Nanos) -> bool {
    match (ke.mode, &ke.entries) {
        (
            Mode::History {
                max_age_ns: Some(age),
                ..
            },
            Entries::History(m),
        ) => m
            .get_min()
            .is_some_and(|((t, _), _)| t.0 < now.0.saturating_sub(age)),
        _ => false,
    }
}

fn del_entry<K: KeyTable, I: IdxTable>(
    s: &mut State<K, I>,
    key: &str,
    time: Nanos,
    seq: u32,
    now: Nanos,
    rev: u64,
) -> Result<(OpResult, bool), Error> {
    let ke = s
        .keys
        .get(key)
        .ok_or_else(|| Error::NotFound(format!("key {key:?}")))?;
    if ke.entry(time, seq).is_none() {
        return Err(Error::NotFound(format!(
            "entry ({}, {seq}) of key {key:?}",
            time.0
        )));
    }
    if ke.len() == 1 {
        remove_key(s, key);
        return Ok((OpResult::Deleted { rev, existed: true }, true));
    }
    let ke = s.keys.get_mut(key).expect("checked above");
    if let Entries::History(m) = &mut ke.entries
        && let Some(e) = m.remove(&(time, seq))
    {
        s.idx.remove(ke.id, &e);
    }
    if ke.sched.as_ref().is_some_and(|r| r.next == (time, seq)) {
        ke.sched = None;
    }
    ke.mod_rev = rev;
    ke.version += 1;
    ke.updated = now;
    Ok((OpResult::Deleted { rev, existed: true }, true))
}

/// Drops entries past their key's `max_age`, and retained events past the
/// replay window that every subscription is done with (as after a fire), so
/// both happen even when nothing is written or fires.
fn sweep<K: KeyTable, I: IdxTable>(
    s: &mut State<K, I>,
    lim: &Limits,
    now: Nanos,
    rev: u64,
) -> Result<(OpResult, bool), Error> {
    let expired = s.keys.expired(now);
    let mut removed = 0;
    for key in expired {
        let ke = s.keys.get_mut(&key).expect("collected above");
        removed += retention(&mut s.idx, ke, now, None);
        if ke.is_empty() {
            s.keys.remove(&key);
        } else {
            ke.mod_rev = rev;
            ke.version += 1;
            ke.updated = now;
        }
    }
    // Moving a subscription's floor also drops acks: a change to log too.
    let floors = |s: &State<K, I>| s.subs.values().map(|x| x.floor).collect::<Vec<_>>();
    let (events, before) = (s.events.list.len(), floors(s));
    subs::after_fire(
        &mut s.events,
        &mut s.subs,
        now,
        lim.event_window_ns,
        lim.event_max,
    );
    let changed = removed > 0 || s.events.list.len() != events || floors(s) != before;
    Ok((
        OpResult::Swept {
            rev: if changed { rev } else { s.rev },
            removed,
        },
        changed,
    ))
}

/// Removes a key's schedule; its pending occurrence (history keys) goes silent.
fn cancel_repeat<I: IdxTable>(idx: &mut I, ke: &mut KeyEntry) {
    let Some(r) = ke.sched.take() else { return };
    if let Entries::History(m) = &mut ke.entries
        && let Some(e) = m.get_mut(&r.next)
        && e.state == EntryState::Pending
    {
        idx.remove_due((e.time, ke.id, e.seq));
        e.state = EntryState::Silent;
    }
}

/// Marks due entries fired and moves repeating keys to their next
/// occurrence. Entries that are gone or no longer pending (deleted or
/// replaced since the scheduler saw them) are skipped. Only the entry a
/// schedule owns (`Repeat::next`) advances it; other pending entries of the
/// key fire as one-offs.
fn fire<K: KeyTable, I: IdxTable>(
    s: &mut State<K, I>,
    lim: &Limits,
    items: Vec<(Key, Nanos, u32)>,
    catch_up: Option<CatchUp>,
    now: Nanos,
    rev: u64,
) -> (OpResult, bool) {
    let mut out = Vec::new();
    let mut touched = false;
    for (key, time, seq) in items {
        let pending = s
            .keys
            .get(&key)
            .and_then(|ke| ke.entry(time, seq))
            .is_some_and(|e| e.state == EntryState::Pending);
        if !pending {
            continue;
        }
        touched = true;
        let ke = s.keys.get_mut(&key).expect("checked");
        let id = ke.id;
        s.idx.remove_due((time, id, seq));
        let raw = ke.entry(time, seq).expect("checked").value.clone();
        let value = raw.resolved().into_owned();
        let sched = ke.sched.clone().filter(|r| r.next == (time, seq));
        // What fires now, how many were missed, and the next due time.
        let (fires, missed, next) = match &sched {
            None if catch_up == Some(CatchUp::Skip) => (vec![], 0, None),
            None => (vec![time], 0, None),
            Some(r) => {
                let sch = r.spec.schedule();
                let later = sch
                    .upcoming(r.anchor, time, r.limits, r.fired.saturating_add(1))
                    .take_while(|t| *t <= now)
                    .take(CATCH_UP_MAX)
                    .count() as u64;
                match catch_up {
                    // Startup: the key's own policy, not the batch's.
                    Some(_) => {
                        let f = sch.catch_up(r.anchor, time, now, r.limits, r.fired, r.catch_up);
                        let missed = (later + 1).saturating_sub(f.fire.len() as u64);
                        (f.fire, missed, f.next)
                    }
                    // Running: fire this one, coalesce any already past (`missed`).
                    None => {
                        let used = r.fired.saturating_add(1);
                        (
                            vec![time],
                            later,
                            sch.upcoming(r.anchor, now, r.limits, used).next(),
                        )
                    }
                }
            }
        };
        let state = if fires.is_empty() {
            EntryState::Silent
        } else {
            EntryState::Fired
        };
        match &mut ke.entries {
            Entries::Single(e) => e.state = state,
            Entries::History(m) => m.get_mut(&(time, seq)).expect("checked").state = state,
        }
        if let Some(r) = sched {
            ke.sched = None;
            if let Some(n) = next
                && let nseq = ke.next_seq
                && nseq < u32::MAX
            {
                ke.next_seq = nseq + 1;
                let v = match ke.entries {
                    Entries::Single(_) => raw.clone(),
                    Entries::History(_) => r.template.clone(),
                };
                let e = Entry {
                    time: n,
                    seq: nseq,
                    value: v,
                    state: EntryState::Pending,
                };
                s.idx.add(id, &e);
                match &mut ke.entries {
                    Entries::Single(old) => {
                        s.idx.remove(id, old);
                        *old = e;
                    }
                    Entries::History(m) => {
                        m.insert((n, nseq), e);
                    }
                }
                // ponytail: retention may drop the owned entry (max_entries with later user entries); the schedule then just stops.
                retention(&mut s.idx, ke, now, Some((n, nseq)));
                let mut r = (*r).clone();
                r.fired = r.fired.saturating_add(fires.len() as u64);
                r.next = (n, nseq);
                ke.sched = Some(Arc::new(r));
            }
        }
        ke.mod_rev = rev;
        ke.version += 1;
        ke.updated = now;
        for (i, t) in fires.into_iter().enumerate() {
            let idx = u32::try_from(out.len()).expect("fire batches are far below 4G events");
            let ev = Arc::new(Event {
                id: EventId {
                    shard: s.shard,
                    rev,
                    idx,
                },
                key: key.clone(),
                seq,
                time: t,
                value: value.clone(),
                fired_at: now,
                late_by_ns: now.0.saturating_sub(t.0),
                missed: if i == 0 { missed } else { 0 },
                delivery_count: 1,
            });
            s.events.list.insert(ev.pos(), ev.clone());
            out.push(ev);
        }
    }
    if touched {
        subs::after_fire(
            &mut s.events,
            &mut s.subs,
            now,
            lim.event_window_ns,
            lim.event_max,
        );
    }
    (
        OpResult::Fired {
            rev: if touched { rev } else { s.rev },
            events: out,
        },
        touched,
    )
}

fn defer<K: KeyTable, I: IdxTable>(
    s: &mut State<K, I>,
    key: &str,
    to: Nanos,
    now: Nanos,
    rev: u64,
) -> Result<(OpResult, bool), Error> {
    let ke = s
        .keys
        .get(key)
        .ok_or_else(|| Error::NotFound(format!("key {key:?}")))?;
    let target = match &ke.sched {
        Some(r) => Some(r.next),
        None => ke
            .iter()
            .rev()
            .find(|e| e.state == EntryState::Pending)
            .map(|e| (e.time, e.seq)),
    }
    .filter(|&(t, q)| {
        ke.entry(t, q)
            .is_some_and(|e| e.state == EntryState::Pending)
    })
    .ok_or_else(|| Error::NotFound(format!("key {key:?} has no pending entry")))?;
    let seq = ke.next_seq;
    let next_seq = seq
        .checked_add(1)
        .ok_or_else(|| Error::Conflict(format!("key {key:?}: too many writes (seq overflow)")))?;
    let ke = s.keys.get_mut(key).expect("checked");
    let id = ke.id;
    let old = ke.entry(target.0, target.1).expect("checked").clone();
    s.idx.remove(id, &old);
    let e = Entry {
        time: to,
        seq,
        ..old
    };
    s.idx.add(id, &e);
    match &mut ke.entries {
        Entries::Single(x) => *x = e,
        Entries::History(m) => {
            m.remove(&target);
            m.insert((to, seq), e);
        }
    }
    if let Some(r) = &mut ke.sched {
        Arc::make_mut(r).next = (to, seq);
    }
    ke.next_seq = next_seq;
    ke.mod_rev = rev;
    ke.version += 1;
    ke.updated = now;
    Ok((OpResult::Put { rev, time: to, seq }, true))
}

/// Runs a subscription op; changed when it reports a count above 0.
fn sub_op<K: KeyTable, I: IdxTable>(
    s: &mut State<K, I>,
    rev: u64,
    f: impl FnOnce(&EventLog, &mut Subs) -> Result<u64, Error>,
) -> Result<(OpResult, bool), Error> {
    let n = f(&s.events, &mut s.subs)?;
    Ok((
        OpResult::Count {
            rev: if n > 0 { rev } else { s.rev },
            n,
        },
        n > 0,
    ))
}
