//! Due events, the retained event log, and plain-watch routing: an
//! exact-key map plus prefixes, each subscriber with its own bounded queue
//! (no global broadcast).

use std::collections::{BTreeSet, HashMap, VecDeque};
use std::ops::Bound;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use imbl::OrdMap;
use tokio::sync::mpsc;
use tokio::sync::mpsc::error::{TryRecvError, TrySendError};

use crate::entry::Key;
use crate::time::Nanos;
use crate::value::Value;

/// Unique per fired occurrence. Receivers deduplicate on it.
#[derive(Copy, Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct EventId {
    pub shard: u16,
    /// The rev of the `Fire` op that fired it.
    pub rev: u64,
    /// Position within that op (one op fires many entries).
    pub idx: u32,
}

impl std::fmt::Display for EventId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}-{}-{}", self.shard, self.rev, self.idx)
    }
}

impl std::str::FromStr for EventId {
    type Err = String;

    /// `shard-rev-idx`, as `Display` writes it.
    fn from_str(s: &str) -> Result<Self, String> {
        let bad = || format!("bad event id {s:?} (want shard-rev-idx)");
        let mut p = s.split('-');
        let (Some(a), Some(b), Some(c), None) = (p.next(), p.next(), p.next(), p.next()) else {
            return Err(bad());
        };
        Ok(Self {
            shard: a.parse().map_err(|_| bad())?,
            rev: b.parse().map_err(|_| bad())?,
            idx: c.parse().map_err(|_| bad())?,
        })
    }
}

/// An entry's time arrived (created after the `Fire` op is applied).
#[derive(Clone, Debug, PartialEq)]
pub struct Event {
    pub id: EventId,
    pub key: Key,
    pub seq: u32,
    /// The due time.
    pub time: Nanos,
    pub value: Value,
    /// When the scheduler decided to fire (`CLOCK_REALTIME`).
    pub fired_at: Nanos,
    pub late_by_ns: i64,
    /// Occurrences of a repeating key skipped or coalesced into this one.
    pub missed: u64,
    pub delivery_count: u32,
}

/// An event's place in its shard's log: `(rev, idx)`.
pub type EvPos = (u64, u32);

impl Event {
    #[must_use]
    pub fn pos(&self) -> EvPos {
        (self.id.rev, self.id.idx)
    }
}

/// A shard's retained events, part of its state (WAL + snapshots).
#[derive(Clone, Debug, Default)]
pub struct EventLog {
    pub(crate) list: OrdMap<EvPos, Arc<Event>>,
    /// Everything at or before this was trimmed.
    pub(crate) trimmed: EvPos,
}

impl EventLog {
    /// Retained events after `p`, in order.
    pub fn after(&self, p: EvPos) -> impl Iterator<Item = &Arc<Event>> {
        self.list
            .range((Bound::Excluded(p), Bound::Unbounded))
            .map(|(_, e)| e)
    }

    #[must_use]
    pub fn trimmed(&self) -> EvPos {
        self.trimmed
    }

    #[must_use]
    pub fn last(&self) -> EvPos {
        self.list.get_max().map_or(self.trimmed, |(p, _)| *p)
    }

    #[must_use]
    pub fn len(&self) -> usize {
        self.list.len()
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.list.is_empty()
    }
}

/// A plain-watch resume position: the last event seen, per shard.
/// Text form: `rev.idx` per shard, comma separated (`12.0,7.3`).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Cursor(pub Vec<EvPos>);

impl Cursor {
    pub fn advance(&mut self, e: &Event) {
        let i = usize::from(e.id.shard);
        if self.0.len() <= i {
            self.0.resize(i + 1, (0, 0));
        }
        self.0[i] = self.0[i].max(e.pos());
    }
}

impl std::fmt::Display for Cursor {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        for (i, (r, x)) in self.0.iter().enumerate() {
            write!(f, "{}{r}.{x}", if i > 0 { "," } else { "" })?;
        }
        Ok(())
    }
}

impl std::str::FromStr for Cursor {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, String> {
        if s.is_empty() {
            return Ok(Self::default());
        }
        s.split(',')
            .map(|p| {
                let (r, x) = p
                    .split_once('.')
                    .ok_or_else(|| format!("bad cursor part {p:?} (want rev.idx)"))?;
                Ok((
                    r.parse().map_err(|_| format!("bad rev {r:?}"))?,
                    x.parse().map_err(|_| format!("bad idx {x:?}"))?,
                ))
            })
            .collect::<Result<_, String>>()
            .map(Self)
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Filter {
    Key(Key),
    Prefix(Box<str>),
}

impl Filter {
    #[must_use]
    pub fn matches(&self, key: &str) -> bool {
        match self {
            Self::Key(k) => **k == *key,
            Self::Prefix(p) => key.starts_with(&**p),
        }
    }
}

/// What happens when a subscriber's queue is full.
#[derive(Copy, Clone, Debug, Default, PartialEq, Eq)]
pub enum Overflow {
    /// Drop it: it gets the queued events, then `Lagged(n)`, then the end.
    #[default]
    Disconnect,
    /// Drop events until there is room; `Lagged(n)` comes before the next one.
    SkipAhead,
}

#[derive(Clone, Debug, PartialEq)]
pub enum Delivery {
    Event(Arc<Event>),
    /// `n` events were dropped here because the queue was full.
    Lagged(u64),
    /// Resuming: this shard's events from the cursor on were no longer
    /// retained; delivery continues with the oldest retained one.
    Reset {
        shard: u16,
    },
}

#[derive(Debug)]
struct Sub {
    tx: mpsc::Sender<Arc<Event>>,
    lagged: Arc<AtomicU64>,
    overflow: Overflow,
}

#[derive(Debug, Default)]
struct Table {
    next: u64,
    subs: HashMap<u64, Sub>,
    exact: HashMap<Key, Vec<u64>>,
    prefix: HashMap<Box<str>, Vec<u64>>,
    /// Distinct prefix lengths, so a key is checked against each once.
    lens: BTreeSet<usize>,
}

impl Table {
    fn unlink(&mut self, id: u64) {
        self.subs.remove(&id);
        self.exact.retain(|_, v| {
            v.retain(|x| *x != id);
            !v.is_empty()
        });
        self.prefix.retain(|_, v| {
            v.retain(|x| *x != id);
            !v.is_empty()
        });
        self.lens = self.prefix.keys().map(|p| p.len()).collect();
    }
}

/// ponytail: one mutex over the table; publish holds it per event. Switch to
/// an RCU table (arc-swap) if subscribe churn ever contends with firing.
#[derive(Debug, Default)]
pub struct EventRouter(Mutex<Table>);

impl EventRouter {
    /// A new subscriber with a queue of `queue` events.
    ///
    /// # Panics
    /// `queue` is 0.
    pub fn subscribe(&self, filter: Filter, queue: usize, overflow: Overflow) -> Subscription {
        let (tx, rx) = mpsc::channel(queue);
        let lagged = Arc::new(AtomicU64::new(0));
        let mut t = self.0.lock().expect("router lock");
        let id = t.next;
        t.next += 1;
        match filter {
            Filter::Key(k) => t.exact.entry(k).or_default().push(id),
            Filter::Prefix(p) => {
                t.lens.insert(p.len());
                t.prefix.entry(p).or_default().push(id);
            }
        }
        t.subs.insert(
            id,
            Sub {
                tx,
                lagged: lagged.clone(),
                overflow,
            },
        );
        Subscription {
            rx,
            lagged,
            pending: VecDeque::new(),
            skip: Vec::new(),
        }
    }

    /// Delivers to every matching subscriber without blocking.
    pub fn publish(&self, ev: &Arc<Event>) {
        let mut t = self.0.lock().expect("router lock");
        let mut ids: Vec<u64> = t.exact.get(&ev.key).cloned().unwrap_or_default();
        for &n in &t.lens {
            if let Some(v) = ev.key.get(..n).and_then(|p| t.prefix.get(p)) {
                ids.extend(v);
            }
        }
        let mut gone = Vec::new();
        for id in ids {
            let s = &t.subs[&id];
            match s.tx.try_send(ev.clone()) {
                Ok(()) => {}
                Err(TrySendError::Closed(_)) => gone.push(id),
                Err(TrySendError::Full(_)) => {
                    s.lagged.fetch_add(1, Ordering::Relaxed);
                    if s.overflow == Overflow::Disconnect {
                        gone.push(id);
                    }
                }
            }
        }
        for id in gone {
            t.unlink(id);
        }
    }

    #[must_use]
    pub fn subscribers(&self) -> usize {
        self.0.lock().expect("router lock").subs.len()
    }
}

/// The receiving end; dropping it unsubscribes.
#[derive(Debug)]
pub struct Subscription {
    rx: mpsc::Receiver<Arc<Event>>,
    lagged: Arc<AtomicU64>,
    /// Replayed deliveries, given before live ones.
    pending: VecDeque<Delivery>,
    /// Per shard: live events at or before this were replayed already.
    skip: Vec<EvPos>,
}

impl Subscription {
    /// Queues replayed events from `logs` (one per shard) after `from`.
    pub(crate) fn replay<'a>(
        &mut self,
        filter: &Filter,
        from: &Cursor,
        logs: impl Iterator<Item = &'a EventLog>,
    ) {
        for (i, log) in logs.enumerate() {
            let mut start = from.0.get(i).copied().unwrap_or((0, 0));
            if start < log.trimmed {
                self.pending.push_back(Delivery::Reset {
                    shard: u16::try_from(i).expect("shard fits u16"),
                });
                start = log.trimmed;
            }
            self.pending.extend(
                log.after(start)
                    .filter(|e| filter.matches(&e.key))
                    .map(|e| Delivery::Event(e.clone())),
            );
            self.skip.push(log.last());
        }
    }

    /// Drops live events that were already replayed.
    fn fresh(&self, e: Arc<Event>) -> Option<Delivery> {
        let seen = self
            .skip
            .get(usize::from(e.id.shard))
            .is_some_and(|s| e.pos() <= *s);
        (!seen).then_some(Delivery::Event(e))
    }

    /// The next delivery; `None` once disconnected and drained.
    pub async fn recv(&mut self) -> Option<Delivery> {
        if let Some(d) = self.pending.pop_front() {
            return Some(d);
        }
        loop {
            match self.rx.try_recv() {
                Ok(e) => {
                    if let Some(d) = self.fresh(e) {
                        return Some(d);
                    }
                }
                // Queue drained: report drops before waiting for newer events.
                Err(err) => {
                    let n = self.lagged.swap(0, Ordering::Relaxed);
                    if n > 0 {
                        return Some(Delivery::Lagged(n));
                    }
                    if err == TryRecvError::Disconnected {
                        return None;
                    }
                    match self.rx.recv().await {
                        Some(e) => {
                            if let Some(d) = self.fresh(e) {
                                return Some(d);
                            }
                        }
                        None => continue,
                    }
                }
            }
        }
    }

    /// `recv` for non-async callers.
    pub fn blocking_recv(&mut self) -> Option<Delivery> {
        crate::shard::block_on(self.recv())
    }

    /// The next delivery if one is ready.
    pub fn try_recv(&mut self) -> Option<Delivery> {
        if let Some(d) = self.pending.pop_front() {
            return Some(d);
        }
        while let Ok(e) = self.rx.try_recv() {
            if let Some(d) = self.fresh(e) {
                return Some(d);
            }
        }
        match self.lagged.swap(0, Ordering::Relaxed) {
            0 => None,
            n => Some(Delivery::Lagged(n)),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ev(key: &str, i: u32) -> Arc<Event> {
        Arc::new(Event {
            id: EventId {
                shard: 0,
                rev: 1,
                idx: i,
            },
            key: Arc::from(key),
            seq: 0,
            time: Nanos(0),
            value: Value::None,
            fired_at: Nanos(0),
            late_by_ns: 0,
            missed: 0,
            delivery_count: 1,
        })
    }

    fn drain(s: &mut Subscription) -> Vec<String> {
        std::iter::from_fn(|| s.try_recv())
            .map(|d| match d {
                Delivery::Event(e) => format!("{}#{}", e.key, e.id.idx),
                Delivery::Lagged(n) => format!("lagged{n}"),
                Delivery::Reset { shard } => format!("reset{shard}"),
            })
            .collect()
    }

    #[test]
    fn routing_and_overflow() {
        let r = EventRouter::default();
        let mut exact = r.subscribe(Filter::Key(Arc::from("a/1")), 8, Overflow::Disconnect);
        let mut pre = r.subscribe(Filter::Prefix("a/".into()), 8, Overflow::Disconnect);
        let mut all = r.subscribe(Filter::Prefix("".into()), 2, Overflow::SkipAhead);
        let mut slow = r.subscribe(Filter::Prefix("b".into()), 1, Overflow::Disconnect);
        for (i, k) in ["a/1", "a/2", "b", "b", "a"].iter().enumerate() {
            r.publish(&ev(k, u32::try_from(i).unwrap()));
        }
        assert_eq!(drain(&mut exact), ["a/1#0"]);
        assert_eq!(drain(&mut pre), ["a/1#0", "a/2#1"]);
        assert_eq!(drain(&mut all), ["a/1#0", "a/2#1", "lagged3"]);
        assert_eq!(drain(&mut slow), ["b#2", "lagged1"]);
        assert_eq!(slow.blocking_recv(), None, "disconnected after overflow");
        assert_eq!(r.subscribers(), 3);
        drop(exact);
        r.publish(&ev("a/1", 9));
        assert_eq!(r.subscribers(), 2, "a dropped subscription is removed");
        assert_eq!(drain(&mut all), ["a/1#9"]);
    }
}

#[test]
fn cursor_text() {
    let c: Cursor = "12.0,7.3".parse().unwrap();
    assert_eq!(c.0, [(12, 0), (7, 3)]);
    assert_eq!(c.to_string(), "12.0,7.3");
    assert!("12".parse::<Cursor>().is_err());
    assert_eq!("".parse::<Cursor>().unwrap(), Cursor::default());
}
