//! Due events and plain-watch routing: an exact-key map plus prefixes, each
//! subscriber with its own bounded queue (no global broadcast).

use std::collections::{BTreeSet, HashMap};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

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

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Filter {
    Key(Key),
    Prefix(Box<str>),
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
        Subscription { rx, lagged }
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
}

impl Subscription {
    /// The next delivery; `None` once disconnected and drained.
    pub async fn recv(&mut self) -> Option<Delivery> {
        loop {
            match self.rx.try_recv() {
                Ok(e) => return Some(Delivery::Event(e)),
                // Queue drained: report drops before waiting for newer events.
                Err(e) => {
                    let n = self.lagged.swap(0, Ordering::Relaxed);
                    if n > 0 {
                        return Some(Delivery::Lagged(n));
                    }
                    if e == TryRecvError::Disconnected {
                        return None;
                    }
                    if let Some(ev) = self.rx.recv().await {
                        return Some(Delivery::Event(ev));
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
        match self.rx.try_recv() {
            Ok(e) => Some(Delivery::Event(e)),
            Err(_) => match self.lagged.swap(0, Ordering::Relaxed) {
                0 => None,
                n => Some(Delivery::Lagged(n)),
            },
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
