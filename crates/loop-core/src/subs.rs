//! Durable subscriptions (designed after NATS JetStream pull consumers and
//! Redis Streams groups).
//!
//! - State, per shard and part of the shard's state (WAL + snapshots): the
//!   config, the ack floor (every event at or before it is done), acked
//!   events above it, the DLQ, and DLQ events replayed for redelivery.
//!   Create / delete go to every shard; an ack goes to its event's shard.
//! - Delivery, in memory: a read cursor, the in-flight table (consumer,
//!   deadline, delivery count). After a restart everything unacked is
//!   delivered again with a count of 1.
//! - Only events with rev ≤ the shard's `durable_rev` are delivered.
//! - Per-key order holds only with `ordered_per_key` (one in flight per key);
//!   otherwise redelivery reorders.

use std::collections::{BTreeMap, HashMap};
use std::ops::Bound;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use imbl::{OrdMap, OrdSet};

use crate::entry::{Op, OpResult};
use crate::error::Error;
use crate::events::{EvPos, Event, EventId, EventLog, Filter};
use crate::shard::{Db, DurabilityMode};
use crate::time::Nanos;

/// Where a new subscription starts (in each shard).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Deliver {
    /// From the oldest retained event.
    All,
    /// Only events fired after creation.
    New,
    /// Events fired at or after this time (among the retained ones).
    From(Nanos),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SubConfig {
    pub filter: Filter,
    /// Unacked this long after delivery → delivered again.
    pub ack_wait: Duration,
    /// Most events in flight, per shard.
    pub max_inflight: u32,
    /// Deliveries before an event goes to the DLQ.
    pub max_deliveries: u32,
    /// Redelivery delay after the n-th nack without a delay (last one repeats).
    pub backoff: Vec<Duration>,
    pub ordered_per_key: bool,
    pub deliver: Deliver,
}

impl Default for SubConfig {
    fn default() -> Self {
        Self {
            filter: Filter::Prefix("".into()),
            ack_wait: Duration::from_secs(30),
            max_inflight: 1000,
            max_deliveries: 5,
            backoff: [1, 5, 30, 300].map(Duration::from_secs).to_vec(),
            ordered_per_key: false,
            deliver: Deliver::All,
        }
    }
}

/// One subscription's state in one shard.
#[derive(Clone, Debug, PartialEq)]
pub struct SubState {
    pub cfg: SubConfig,
    pub floor: EvPos,
    pub acked: OrdSet<EvPos>,
    pub dlq: OrdMap<EvPos, Arc<Event>>,
    /// DLQ events replayed: delivered again even though behind the floor.
    pub retry: OrdMap<EvPos, Arc<Event>>,
}

impl SubState {
    /// Acked, dead-lettered, or behind the floor (and not replayed).
    #[must_use]
    pub fn done(&self, p: EvPos) -> bool {
        !self.retry.contains_key(&p)
            && (p <= self.floor || self.acked.contains(&p) || self.dlq.contains_key(&p))
    }

    /// Moves the floor over events that are done or don't match.
    fn advance(&mut self, log: &EventLog) {
        for (p, e) in log
            .list
            .range((Bound::Excluded(self.floor), Bound::Unbounded))
        {
            if self.acked.remove(p).is_some()
                || self.dlq.contains_key(p)
                || !self.cfg.filter.matches(&e.key)
            {
                self.floor = *p;
            } else {
                break;
            }
        }
    }
}

#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum DlqAction {
    /// Dead-letter these events (after `max_deliveries`).
    Add,
    /// Deliver them again.
    Replay,
    /// Drop them for good.
    Purge,
}

pub type Subs = OrdMap<Arc<str>, Arc<SubState>>;

fn get<'a>(subs: &'a mut Subs, name: &str) -> Result<&'a mut SubState, Error> {
    subs.get_mut(name)
        .map(Arc::make_mut)
        .ok_or_else(|| Error::NotFound(format!("subscription {name:?}")))
}

/// `Op::SubCreate`: 1 if created, 0 if it exists with the same config.
pub(crate) fn create(
    log: &EventLog,
    subs: &mut Subs,
    name: Arc<str>,
    cfg: SubConfig,
) -> Result<u64, Error> {
    if name.is_empty() || name.len() > 256 {
        return Err(Error::InvalidArgument(
            "subscription names are 1 to 256 bytes".into(),
        ));
    }
    if cfg.max_inflight == 0 || cfg.max_deliveries == 0 || cfg.ack_wait.is_zero() {
        return Err(Error::InvalidArgument(
            "max_inflight, max_deliveries and ack_wait must be positive".into(),
        ));
    }
    if let Some(s) = subs.get(&name) {
        return if s.cfg == cfg {
            Ok(0)
        } else {
            Err(Error::Conflict(format!(
                "subscription {name:?} exists with another config"
            )))
        };
    }
    let floor = match cfg.deliver {
        Deliver::All => log.trimmed,
        Deliver::New => log.last(),
        Deliver::From(t) => log
            .list
            .iter()
            .take_while(|(_, e)| e.fired_at < t)
            .last()
            .map_or(log.trimmed, |(p, _)| *p),
    };
    let mut st = SubState {
        cfg,
        floor,
        acked: OrdSet::new(),
        dlq: OrdMap::new(),
        retry: OrdMap::new(),
    };
    st.advance(log);
    subs.insert(name, Arc::new(st));
    Ok(1)
}

/// `Op::SubAck`: how many were newly acked.
pub(crate) fn ack(
    log: &EventLog,
    subs: &mut Subs,
    name: &str,
    ids: &[EvPos],
) -> Result<u64, Error> {
    let st = get(subs, name)?;
    let mut n = 0;
    for &p in ids {
        if st.retry.remove(&p).is_some()
            || (!st.done(p) && log.list.contains_key(&p) && st.acked.insert(p).is_none())
        {
            n += 1;
        }
    }
    st.advance(log);
    Ok(n)
}

/// `Op::SubDlq`: how many events it applied to.
pub(crate) fn dlq(
    log: &EventLog,
    subs: &mut Subs,
    name: &str,
    ids: &[EvPos],
    action: DlqAction,
) -> Result<u64, Error> {
    let st = get(subs, name)?;
    let mut n = 0;
    for &p in ids {
        let hit = match action {
            DlqAction::Add => {
                let ev = st
                    .retry
                    .remove(&p)
                    .or_else(|| (!st.done(p)).then(|| log.list.get(&p).cloned()).flatten());
                ev.map(|e| st.dlq.insert(p, e)).is_some()
            }
            DlqAction::Replay => st.dlq.remove(&p).map(|e| st.retry.insert(p, e)).is_some(),
            DlqAction::Purge => {
                let hit = st.dlq.remove(&p).is_some();
                if hit && p > st.floor {
                    st.acked.insert(p); // done for good
                }
                hit
            }
        };
        n += u64::from(hit);
    }
    st.advance(log);
    Ok(n)
}

/// After a `Fire` appended events: advance floors, then trim events older
/// than `window_ns` (or beyond `max`) that every subscription is past.
pub(crate) fn after_fire(
    log: &mut EventLog,
    subs: &mut Subs,
    at: Nanos,
    window_ns: i64,
    max: usize,
) {
    let names: Vec<Arc<str>> = subs.keys().cloned().collect();
    for k in names {
        if let Some(st) = subs.get_mut(&k) {
            Arc::make_mut(st).advance(log);
        }
    }
    let min_floor = subs
        .values()
        .map(|s| s.floor)
        .min()
        .unwrap_or((u64::MAX, u32::MAX));
    let cutoff = at.0.saturating_sub(window_ns);
    while let Some((p, e)) = log.list.get_min().map(|(p, e)| (*p, e.fired_at)) {
        if p > min_floor || (e.0 >= cutoff && log.list.len() <= max) {
            break;
        }
        log.list.remove(&p);
        log.trimmed = p;
    }
}

/// Reshard: subscriptions keep their config and start over in the new
/// shards (the event log, acks and DLQ are per shard and are dropped).
pub(crate) fn reset(subs: &Subs) -> Subs {
    subs.iter()
        .map(|(k, s)| {
            let st = SubState {
                cfg: s.cfg.clone(),
                floor: (0, 0),
                acked: OrdSet::new(),
                dlq: OrdMap::new(),
                retry: OrdMap::new(),
            };
            (k.clone(), Arc::new(st))
        })
        .collect()
}

// ---- delivery (in memory) ----

#[derive(Debug)]
struct Inflight {
    ev: Arc<Event>,
    consumer: Arc<str>,
    delivered: Nanos,
    deadline: Nanos,
    count: u32,
}

#[derive(Debug, Default)]
struct ShardLive {
    /// The last log position handed out.
    cursor: Option<EvPos>,
    inflight: BTreeMap<EvPos, Inflight>,
}

/// In-flight state of every subscription.
#[derive(Debug, Default)]
pub(crate) struct Live(Mutex<HashMap<Arc<str>, Vec<ShardLive>>>);

/// Totals over all shards.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SubInfo {
    pub config: Option<SubConfig>,
    /// Durable events not yet acked, dead-lettered or in flight.
    pub pending: u64,
    pub inflight: u64,
    pub dlq: u64,
}

fn after(now: Nanos, d: Duration) -> Nanos {
    Nanos(
        now.0
            .saturating_add(i64::try_from(d.as_nanos()).unwrap_or(i64::MAX)),
    )
}

fn with_count(e: &Arc<Event>, count: u32) -> Arc<Event> {
    let mut e = (**e).clone();
    e.delivery_count = count;
    Arc::new(e)
}

fn first_err(r: Vec<Result<OpResult, Error>>) -> Result<u64, Error> {
    let mut n = 0;
    for x in r {
        if let OpResult::Count { n: c, .. } = x? {
            n += c;
        }
    }
    Ok(n)
}

impl Db {
    /// Creates a subscription in every shard (idempotent with the same config).
    ///
    /// # Errors
    /// Invalid config, or one with the same name and another config.
    pub async fn sub_create(&self, name: &str, cfg: SubConfig) -> Result<(), Error> {
        let name: Arc<str> = Arc::from(name);
        for s in 0..usize::from(self.shards()) {
            let op = Op::SubCreate {
                name: name.clone(),
                cfg: cfg.clone(),
            };
            first_err(self.submit_to(s, vec![op], DurabilityMode::Group).await)?;
        }
        Ok(())
    }

    /// # Errors
    /// `NotFound` when it exists in no shard.
    pub async fn sub_delete(&self, name: &str) -> Result<(), Error> {
        let name: Arc<str> = Arc::from(name);
        let mut n = 0;
        for s in 0..usize::from(self.shards()) {
            let op = Op::SubDelete { name: name.clone() };
            n += first_err(self.submit_to(s, vec![op], DurabilityMode::Group).await)?;
        }
        self.live.0.lock().expect("subs lock").remove(&name);
        if n == 0 {
            return Err(Error::NotFound(format!("subscription {name:?}")));
        }
        Ok(())
    }

    /// Subscriptions and their configs.
    #[must_use]
    pub fn subs(&self) -> Vec<(Arc<str>, SubConfig)> {
        let v = self.view();
        v.shard(0)
            .subs()
            .iter()
            .map(|(k, s)| (k.clone(), s.cfg.clone()))
            .collect()
    }

    #[must_use]
    pub fn sub_info(&self, name: &str) -> SubInfo {
        let v = self.view();
        let live = self.live.0.lock().expect("subs lock");
        let mut info = SubInfo::default();
        for i in 0..usize::from(self.shards()) {
            let snap = v.shard(i);
            let Some(st) = snap.subs().get(name) else {
                continue;
            };
            info.config = Some(st.cfg.clone());
            let durable = self.durability(i).durable_rev();
            let inflight = live.get(name).map_or(0, |l| l[i].inflight.len() as u64);
            let waiting = snap
                .events()
                .after(st.floor)
                .take_while(|e| e.id.rev <= durable)
                .filter(|e| st.cfg.filter.matches(&e.key) && !st.done(e.pos()))
                .count() as u64
                + st.retry.len() as u64;
            info.inflight += inflight;
            info.pending += waiting.saturating_sub(inflight);
            info.dlq += st.dlq.len() as u64;
        }
        info
    }

    /// Up to `max` events for `consumer`: due redeliveries first, then
    /// replayed DLQ events, then new ones. Each carries its delivery count.
    /// Events past `max_deliveries` go to the DLQ instead.
    ///
    /// # Errors
    /// `NotFound`; a DLQ write failed.
    pub async fn fetch(
        &self,
        name: &str,
        consumer: &str,
        max: usize,
    ) -> Result<Vec<Arc<Event>>, Error> {
        let now = Nanos::now();
        let consumer: Arc<str> = Arc::from(consumer);
        let v = self.view();
        let n = usize::from(self.shards());
        let mut out = Vec::new();
        let mut dead = Vec::new();
        {
            let mut live = self.live.0.lock().expect("subs lock");
            let shards = live
                .entry(Arc::from(name))
                .or_insert_with(|| (0..n).map(|_| ShardLive::default()).collect());
            let mut found = false;
            for (i, sl) in shards.iter_mut().enumerate() {
                let snap = v.shard(i);
                let Some(st) = snap.subs().get(name) else {
                    continue;
                };
                found = true;
                let cfg = &st.cfg;
                let durable = self.durability(i).durable_rev();
                sl.inflight.retain(|p, _| !st.done(*p));
                let mut d = Vec::new();
                for (p, f) in &mut sl.inflight {
                    if out.len() >= max {
                        break;
                    }
                    if f.deadline > now {
                        continue;
                    }
                    if f.count >= cfg.max_deliveries {
                        d.push(*p);
                        continue;
                    }
                    f.count += 1;
                    f.consumer = consumer.clone();
                    f.delivered = now;
                    f.deadline = after(now, cfg.ack_wait);
                    out.push(with_count(&f.ev, f.count));
                }
                for p in &d {
                    sl.inflight.remove(p);
                }
                if !d.is_empty() {
                    dead.push((i, d));
                }
                // ponytail: the per-key check scans the in-flight table (max_inflight long).
                let busy = |sl: &ShardLive, e: &Event| {
                    cfg.ordered_per_key && sl.inflight.values().any(|f| f.ev.key == e.key)
                };
                let room = |sl: &ShardLive, out: &Vec<_>| {
                    out.len() < max && sl.inflight.len() < cfg.max_inflight as usize
                };
                for e in st.retry.values() {
                    if !room(sl, &out) {
                        break;
                    }
                    if sl.inflight.contains_key(&e.pos()) || busy(sl, e) {
                        continue;
                    }
                    let f = Inflight {
                        ev: e.clone(),
                        consumer: consumer.clone(),
                        delivered: now,
                        deadline: after(now, cfg.ack_wait),
                        count: 1,
                    };
                    sl.inflight.insert(e.pos(), f);
                    out.push(with_count(e, 1));
                }
                let start = sl.cursor.unwrap_or(st.floor).max(st.floor);
                for e in snap.events().after(start) {
                    if !room(sl, &out) || e.id.rev > durable {
                        break;
                    }
                    if !cfg.filter.matches(&e.key) || st.done(e.pos()) {
                        sl.cursor = Some(e.pos());
                        continue;
                    }
                    if busy(sl, e) {
                        break; // keeps the key's order: nothing later from this shard
                    }
                    let f = Inflight {
                        ev: e.clone(),
                        consumer: consumer.clone(),
                        delivered: now,
                        deadline: after(now, cfg.ack_wait),
                        count: 1,
                    };
                    sl.inflight.insert(e.pos(), f);
                    sl.cursor = Some(e.pos());
                    out.push(with_count(e, 1));
                }
            }
            if !found {
                live.remove(name);
                return Err(Error::NotFound(format!("subscription {name:?}")));
            }
        }
        for (i, ids) in dead {
            let op = Op::SubDlq {
                name: Arc::from(name),
                ids,
                action: DlqAction::Add,
            };
            first_err(self.submit_to(i, vec![op], DurabilityMode::Group).await)?;
        }
        Ok(out)
    }

    /// Acknowledges an event (durably). `false`: it was already acked (or
    /// is unknown).
    ///
    /// # Errors
    /// `NotFound`, a bad shard, or the write failed.
    pub async fn ack(&self, name: &str, id: EventId) -> Result<bool, Error> {
        let s = usize::from(id.shard);
        if s >= usize::from(self.shards()) {
            return Err(Error::InvalidArgument(format!("event {id}: no shard {s}")));
        }
        let op = Op::SubAck {
            name: Arc::from(name),
            ids: vec![(id.rev, id.idx)],
        };
        let n = first_err(self.submit_to(s, vec![op], DurabilityMode::Group).await)?;
        if let Some(l) = self.live.0.lock().expect("subs lock").get_mut(name) {
            l[s].inflight.remove(&(id.rev, id.idx));
        }
        Ok(n > 0)
    }

    /// Gives an in-flight event back: delivered again after `delay`, or the
    /// backoff for its delivery count. `false`: not in flight.
    #[must_use]
    pub fn nack(&self, name: &str, id: EventId, delay: Option<Duration>) -> bool {
        let mut live = self.live.0.lock().expect("subs lock");
        let Some(f) = live
            .get_mut(name)
            .and_then(|l| l.get_mut(usize::from(id.shard)))
            .and_then(|sl| sl.inflight.get_mut(&(id.rev, id.idx)))
        else {
            return false;
        };
        let backoff = || {
            let v = self.view();
            let st = v
                .shard(usize::from(id.shard))
                .subs()
                .get(name)
                .map(|s| s.cfg.backoff.clone())
                .unwrap_or_default();
            let i = (f.count as usize)
                .saturating_sub(1)
                .min(st.len().saturating_sub(1));
            st.get(i).copied().unwrap_or_default()
        };
        f.deadline = after(Nanos::now(), delay.unwrap_or_else(backoff));
        true
    }

    /// Takes over events in flight for at least `min_idle` with other
    /// consumers (like `XAUTOCLAIM`). Each counts as a delivery.
    #[must_use]
    pub fn claim(
        &self,
        name: &str,
        consumer: &str,
        min_idle: Duration,
        max: usize,
    ) -> Vec<Arc<Event>> {
        let now = Nanos::now();
        let v = self.view();
        let mut live = self.live.0.lock().expect("subs lock");
        let Some(l) = live.get_mut(name) else {
            return vec![];
        };
        let mut out = Vec::new();
        for (i, sl) in l.iter_mut().enumerate() {
            let Some(st) = v.shard(i).subs().get(name).cloned() else {
                continue;
            };
            for f in sl.inflight.values_mut() {
                if out.len() >= max {
                    break;
                }
                if *f.consumer != *consumer
                    && after(f.delivered, min_idle) <= now
                    && !st.done(f.ev.pos())
                {
                    f.consumer = Arc::from(consumer);
                    f.count += 1;
                    f.delivered = now;
                    f.deadline = after(now, st.cfg.ack_wait);
                    out.push(with_count(&f.ev, f.count));
                }
            }
        }
        out
    }

    /// Dead-lettered events, oldest first per shard.
    #[must_use]
    pub fn dlq(&self, name: &str) -> Vec<Arc<Event>> {
        let v = self.view();
        (0..usize::from(self.shards()))
            .filter_map(|i| v.shard(i).subs().get(name).cloned())
            .flat_map(|s| s.dlq.values().cloned().collect::<Vec<_>>())
            .collect()
    }

    /// Replays (`Replay`) or drops (`Purge`) DLQ events; how many it applied to.
    ///
    /// # Errors
    /// `NotFound`, or the write failed.
    pub async fn dlq_apply(
        &self,
        name: &str,
        ids: &[EventId],
        action: DlqAction,
    ) -> Result<u64, Error> {
        let mut per: BTreeMap<u16, Vec<EvPos>> = BTreeMap::new();
        for id in ids {
            if id.shard >= self.shards() {
                return Err(Error::InvalidArgument(format!(
                    "event {id}: no shard {}",
                    id.shard
                )));
            }
            per.entry(id.shard).or_default().push((id.rev, id.idx));
        }
        let mut n = 0;
        for (s, ids) in per {
            let op = Op::SubDlq {
                name: Arc::from(name),
                ids,
                action,
            };
            n += first_err(
                self.submit_to(usize::from(s), vec![op], DurabilityMode::Group)
                    .await,
            )?;
        }
        Ok(n)
    }
}
