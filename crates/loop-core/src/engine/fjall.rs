//! fjall engine: keys and time indexes in an LSM tree, for data larger than RAM.
//!
//! One `Database` per data directory (`<data_dir>/fjall`). Each shard has
//! its own keyspaces `s<i>_keys|ids|time|due|events|subs|meta`.
//!
//! The write path is the memory engine's (`engine::apply_one`) over an
//! overlay: keys are loaded on first touch, and a batch's changes are
//! committed as one atomic `WriteBatch`, then a new view is published.
//! Events and subscription state stay in memory too (bounded by event
//! retention) and are written through.
//!
//! Durability: fjall's journal. `async` = after the commit (the batch is
//! `PersistMode::Buffer`); `group`/`sync` wait for a flusher thread that
//! calls `persist(SyncData)` for everything written so far.

use std::ops::Bound;
use std::sync::{Arc, OnceLock};

use arc_swap::ArcSwap;
use fjall::{
    Database, Keyspace, KeyspaceCreateOptions, KvSeparationOptions, PersistMode, Readable,
};

use super::{
    IdxTable, KeyTable, Limits, Page, RangeCursor, State, Stats, TimeCursor, apply_one,
    has_expired, history_of, ordered,
};
use crate::codec::{self, Dec};
use crate::entry::{Entry, EntryState, Key, KeyEntry, KeyId, Op, OpResult};
use crate::error::Error;
use crate::events::{EvPos, EventLog};
use crate::store::{OpenError, RecoveryReport};
use crate::subs::Subs;
use crate::time::{Nanos, TimeRange};
use crate::wal::{Durability, ExternalSync};

/// One shard's keyspaces.
pub(crate) struct Spaces {
    keys: Keyspace,
    ids: Keyspace,
    time: Keyspace,
    due: Keyspace,
    events: Keyspace,
    subs: Keyspace,
    meta: Keyspace,
}

impl Spaces {
    fn open(db: &Database, shard: u16) -> fjall::Result<Self> {
        let ks = |name: &str, separate: bool| {
            db.keyspace(&format!("s{shard}_{name}"), || {
                let o = KeyspaceCreateOptions::default();
                if separate {
                    // Large values go to blob files (fjall's own KV separation).
                    o.with_kv_separation(Some(KvSeparationOptions::default()))
                } else {
                    o
                }
            })
        };
        Ok(Self {
            keys: ks("keys", true)?,
            ids: ks("ids", false)?,
            time: ks("time", false)?,
            due: ks("due", false)?,
            events: ks("events", true)?,
            subs: ks("subs", false)?,
            meta: ks("meta", false)?,
        })
    }
}

/// `(time, id, seq)` as 20 bytes that sort like the tuple.
fn cur_key((t, id, seq): TimeCursor) -> [u8; 20] {
    let mut b = [0; 20];
    b[..8].copy_from_slice(&(t.0.cast_unsigned() ^ (1 << 63)).to_be_bytes());
    b[8..16].copy_from_slice(&id.to_be_bytes());
    b[16..].copy_from_slice(&seq.to_be_bytes());
    b
}

fn cur_of(b: &[u8]) -> Option<TimeCursor> {
    let t = u64::from_be_bytes(b.get(..8)?.try_into().ok()?) ^ (1 << 63);
    let id = u64::from_be_bytes(b.get(8..16)?.try_into().ok()?);
    let seq = u32::from_be_bytes(b.get(16..20)?.try_into().ok()?);
    Some((Nanos(t.cast_signed()), id, seq))
}

fn pos_key((rev, idx): EvPos) -> [u8; 12] {
    let mut b = [0; 12];
    b[..8].copy_from_slice(&rev.to_be_bytes());
    b[8..].copy_from_slice(&idx.to_be_bytes());
    b
}

fn enc_key_entry(key: &str, ke: &KeyEntry) -> Vec<u8> {
    let mut b = Vec::new();
    codec::put_key_entry(&mut b, key, ke);
    b
}

fn dec_key_entry(b: &[u8]) -> Result<KeyEntry, String> {
    Dec::new(b)
        .key_entry()
        .map(|(_, ke)| ke)
        .map_err(|e| e.to_string())
}

/// A read failure inside the write path: the batch is failed at commit.
type ReadErr = Arc<OnceLock<String>>;

/// The write overlay over the keys at the start of the batch.
#[derive(Clone)]
pub(crate) struct FjallKeys {
    sp: Arc<Spaces>,
    snap: fjall::Snapshot,
    /// Keys touched by this batch: current state, and whether to write it.
    loaded: imbl::HashMap<Key, (Option<Arc<KeyEntry>>, bool)>,
    ids: imbl::HashMap<KeyId, Option<Key>>,
    added: i64,
    err: ReadErr,
}

impl FjallKeys {
    fn new(sp: Arc<Spaces>, snap: fjall::Snapshot) -> Self {
        Self {
            sp,
            snap,
            loaded: imbl::HashMap::new(),
            ids: imbl::HashMap::new(),
            added: 0,
            err: ReadErr::default(),
        }
    }

    fn read(&self, key: &str) -> Option<Arc<KeyEntry>> {
        let r = self
            .snap
            .get(&self.sp.keys, key.as_bytes())
            .map_err(|e| e.to_string())
            .and_then(|v| v.map(|v| dec_key_entry(&v)).transpose());
        match r {
            Ok(v) => v.map(Arc::new),
            Err(e) => {
                let _ = self.err.set(format!("reading key {key:?}: {e}"));
                None
            }
        }
    }

    fn load(&mut self, key: &str) -> &mut (Option<Arc<KeyEntry>>, bool) {
        if !self.loaded.contains_key(key) {
            let v = self.read(key);
            self.loaded.insert(Key::from(key), (v, false));
        }
        self.loaded.get_mut(key).expect("just loaded")
    }
}

impl KeyTable for FjallKeys {
    fn get(&mut self, key: &str) -> Option<&KeyEntry> {
        self.load(key).0.as_deref()
    }

    fn get_mut(&mut self, key: &str) -> Option<&mut KeyEntry> {
        let slot = self.load(key);
        let ke = slot.0.as_mut()?;
        slot.1 = true;
        Some(Arc::make_mut(ke))
    }

    fn insert(&mut self, key: Key, ke: KeyEntry) {
        self.ids.insert(ke.id, Some(key.clone()));
        self.loaded.insert(key, (Some(Arc::new(ke)), true));
        self.added += 1;
    }

    fn remove(&mut self, key: &str) -> Option<Arc<KeyEntry>> {
        let slot = self.load(key);
        let ke = slot.0.take()?;
        slot.1 = true;
        self.ids.insert(ke.id, None);
        self.added -= 1;
        Some(ke)
    }

    /// ponytail: reads every key from disk each sweep (O(keys)); keep a
    /// keyspace of keys with `max_age` if sweeps get slow on big data.
    fn expired(&mut self, now: Nanos) -> Vec<Key> {
        let mut out = Vec::new();
        for g in self.snap.iter(&self.sp.keys) {
            match g.into_inner() {
                Ok((k, v)) => {
                    let Ok(k) = std::str::from_utf8(&k) else {
                        continue;
                    };
                    if !self.loaded.contains_key(k)
                        && dec_key_entry(&v).is_ok_and(|ke| has_expired(&ke, now))
                    {
                        out.push(Key::from(k));
                    }
                }
                Err(e) => {
                    let _ = self.err.set(format!("sweep: {e}"));
                    return vec![];
                }
            }
        }
        for (k, (v, _)) in &self.loaded {
            if v.as_ref().is_some_and(|ke| has_expired(ke, now)) {
                out.push(k.clone());
            }
        }
        out
    }
}

/// Index changes of the batch: the final state of each touched cursor.
#[derive(Clone, Default)]
pub(crate) struct FjallIdx {
    time: imbl::OrdMap<TimeCursor, bool>,
    due: imbl::OrdMap<TimeCursor, bool>,
    entries: i64,
    pending: i64,
}

impl IdxTable for FjallIdx {
    fn add(&mut self, id: KeyId, e: &Entry) {
        let c = (e.time, id, e.seq);
        self.time.insert(c, true);
        self.entries += 1;
        if e.state == EntryState::Pending {
            self.due.insert(c, true);
            self.pending += 1;
        }
    }

    fn remove(&mut self, id: KeyId, e: &Entry) {
        let c = (e.time, id, e.seq);
        self.time.insert(c, false);
        self.entries -= 1;
        if e.state == EntryState::Pending {
            self.due.insert(c, false);
            self.pending -= 1;
        }
    }

    fn remove_due(&mut self, c: TimeCursor) {
        self.due.insert(c, false);
        self.pending -= 1;
    }
}

type Work = State<FjallKeys, FjallIdx>;

/// A consistent read view of one shard.
pub struct FjallView {
    sp: Arc<Spaces>,
    snap: fjall::Snapshot,
    pub(crate) rev: u64,
    pub(crate) stats: Stats,
    pub(crate) first_due: Option<Nanos>,
    /// No pending entry is earlier: due scans seek here, past the
    /// tombstones fired and replaced entries leave at the head.
    floor: Nanos,
    pub(crate) events: EventLog,
    pub(crate) subs: Subs,
}

impl std::fmt::Debug for FjallView {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("FjallView")
            .field("rev", &self.rev)
            .field("stats", &self.stats)
            .finish_non_exhaustive()
    }
}

/// ponytail: read errors in views are logged and read as "missing"; the
/// read API has no error path. Writes fail loudly instead.
fn logged<T>(r: Result<T, impl std::fmt::Display>, what: &str) -> Option<T> {
    r.map_err(|e| tracing::error!(error = %e, "fjall read: {what}"))
        .ok()
}

impl FjallView {
    pub(crate) fn get(&self, key: &str) -> Option<Arc<KeyEntry>> {
        let v = logged(self.snap.get(&self.sp.keys, key.as_bytes()), key)??;
        logged(dec_key_entry(&v), key).map(Arc::new)
    }

    /// The whole shard as an in-memory snapshot (backups).
    ///
    /// # Errors
    /// A read or decoding error.
    ///
    /// ponytail: holds every key in RAM at once; stream keys into the
    /// snapshot writer if fjall backups outgrow memory.
    pub(crate) fn to_snapshot(&self, shard: u16) -> Result<super::Snapshot, String> {
        let mut keys = Vec::new();
        let mut next_id = 0;
        for g in self.snap.iter(&self.sp.keys) {
            let (k, v) = g.into_inner().map_err(|e| e.to_string())?;
            let k = std::str::from_utf8(&k).map_err(|e| e.to_string())?;
            let ke = dec_key_entry(&v)?;
            next_id = next_id.max(ke.id + 1);
            keys.push((Key::from(k), ke));
        }
        let x = super::Extras {
            shard,
            events: self.events.clone(),
            subs: self.subs.clone(),
        };
        super::Snapshot::from_parts(self.rev, next_id, keys, x)
    }

    fn key_of(&self, id: KeyId) -> Option<Key> {
        let v = logged(self.snap.get(&self.sp.ids, id.to_be_bytes()), "ids")??;
        logged(std::str::from_utf8(&v), "ids").map(Key::from)
    }

    fn resolve(&self, (time, id, seq): TimeCursor) -> Option<(Key, Entry)> {
        let key = self.key_of(id)?;
        let e = self.get(&key)?.entry(time, seq)?.clone();
        Some((key, e))
    }

    fn cursors(&self, it: fjall::Iter) -> impl Iterator<Item = TimeCursor> {
        it.map_while(|g| logged(g.key(), "index").and_then(|k| cur_of(&k)))
    }

    pub(crate) fn history(
        &self,
        key: &str,
        q: &super::HistoryQuery,
    ) -> Result<Page<Entry, (Nanos, u32)>, Error> {
        let ke = self
            .get(key)
            .ok_or_else(|| Error::NotFound(format!("key {key:?}")))?;
        Ok(history_of(&ke, q))
    }

    pub(crate) fn range_raw(
        &self,
        range: TimeRange,
        after: Option<&RangeCursor>,
        n: usize,
    ) -> Vec<(Key, Entry)> {
        let start = after.map_or(range.start, |c| c.0.max(range.start));
        let it = self.snap.range(&self.sp.time, cur_key((start, 0, 0))..);
        ordered(self.cursors(it), range, after, n, |c| self.resolve(c))
    }

    pub(crate) fn next_due(&self, n: usize) -> Vec<(Key, Entry)> {
        let it = self.snap.range(&self.sp.due, cur_key((self.floor, 0, 0))..);
        ordered(self.cursors(it), TimeRange::ALL, None, n, |c| {
            self.resolve(c)
        })
    }

    pub(crate) fn due_until(&self, t: Nanos) -> Vec<(Key, Nanos, u32)> {
        let it = self.snap.range(
            &self.sp.due,
            cur_key((self.floor, 0, 0))..=cur_key((t, KeyId::MAX, u32::MAX)),
        );
        self.cursors(it)
            .filter_map(|(time, id, seq)| Some((self.key_of(id)?, time, seq)))
            .collect()
    }

    pub(crate) fn keys(&self, prefix: &str, after: Option<&str>, limit: usize) -> Page<Key, Key> {
        let lo = match after {
            Some(a) if a >= prefix => Bound::Excluded(a.as_bytes()),
            _ => Bound::Included(prefix.as_bytes()),
        };
        let items = self
            .snap
            .range::<&[u8], _>(&self.sp.keys, (lo, Bound::Unbounded))
            .map_while(|g| logged(g.key(), "keys"))
            .map_while(|k| std::str::from_utf8(&k).ok().map(Key::from))
            .take_while(|k| k.starts_with(prefix))
            .take(limit.saturating_add(1))
            .collect();
        Page::from_extra(items, limit, Key::clone)
    }
}

/// The meta record: `rev, next_id, trimmed, keys, entries, pending`.
fn enc_meta(w: &Work, st: &Stats) -> Vec<u8> {
    let mut b = Vec::new();
    codec::put_u64(&mut b, w.rev);
    codec::put_u64(&mut b, w.next_id);
    codec::put_u64(&mut b, w.events.trimmed.0);
    codec::put_u32(&mut b, w.events.trimmed.1);
    for n in [st.keys, st.entries, st.pending] {
        codec::put_u64(&mut b, n as u64);
    }
    b
}

/// A shard on the fjall engine (the writer's side).
pub struct FjallStore {
    db: Database,
    sp: Arc<Spaces>,
    work: Work,
    stats: Stats,
    limits: Limits,
    published: Arc<ArcSwap<FjallView>>,
    sync: ExternalSync,
    shard: u16,
}

impl std::fmt::Debug for FjallStore {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("FjallStore")
            .field("shard", &self.shard)
            .field("rev", &self.work.rev)
            .finish_non_exhaustive()
    }
}

fn open_err(what: &str) -> impl FnOnce(fjall::Error) -> OpenError + '_ {
    move |e| OpenError::Corrupt(format!("fjall {what}: {e}"))
}

/// Offline check of a fjall data directory: every shard opens, and every key
/// record and index entry reads back (fjall checks block checksums) and
/// decodes. One line per finding; problems start with `ERROR`.
///
/// # Errors
/// The database can't be opened.
pub fn verify(dir: &std::path::Path, shards: u16) -> Result<Vec<String>, OpenError> {
    let db = FjallStore::open_db(dir)?;
    let mut out = Vec::new();
    for shard in 0..shards {
        let sp = match Spaces::open(&db, shard) {
            Ok(sp) => sp,
            Err(e) => {
                out.push(format!("ERROR shard {shard}: keyspaces: {e}"));
                continue;
            }
        };
        let (st, _) = match FjallStore::open(&db, shard, Limits::default()) {
            Ok(x) => x,
            Err(e) => {
                out.push(format!("ERROR shard {shard}: {e}"));
                continue;
            }
        };
        let want = st.view().stats();
        let snap = db.snapshot();
        let (mut keys, mut bad) = (0usize, 0usize);
        for g in snap.iter(&sp.keys) {
            match g.into_inner() {
                Ok((k, v)) => match dec_key_entry(&v) {
                    Ok(_) => keys += 1,
                    Err(e) => {
                        bad += 1;
                        out.push(format!(
                            "ERROR shard {shard}: key {:?}: {e}",
                            String::from_utf8_lossy(&k)
                        ));
                    }
                },
                Err(e) => {
                    bad += 1;
                    out.push(format!("ERROR shard {shard}: reading keys: {e}"));
                }
            }
        }
        for (name, ks) in [("ids", &sp.ids), ("time", &sp.time), ("due", &sp.due)] {
            for g in snap.iter(ks) {
                if let Err(e) = g.into_inner() {
                    out.push(format!("ERROR shard {shard}: reading {name}: {e}"));
                }
            }
        }
        if bad == 0 && keys != want.keys {
            out.push(format!(
                "ERROR shard {shard}: {keys} key records, the shard's count says {}",
                want.keys
            ));
        }
        out.push(format!("shard {shard}: rev {}, {keys} keys", want.rev));
    }
    Ok(out)
}

impl FjallStore {
    /// Opens the shared database of a data directory.
    ///
    /// # Errors
    /// fjall could not open or recover it.
    pub fn open_db(dir: &std::path::Path) -> Result<Database, OpenError> {
        // Startup replays the journals: keep them at fjall's minimum.
        Database::builder(dir.join("fjall"))
            .max_journaling_size(64 << 20)
            .open()
            .map_err(open_err("open"))
    }

    /// Opens shard `shard`: reads its meta record, events and subscriptions.
    ///
    /// # Errors
    /// I/O or decoding errors.
    pub fn open(
        db: &Database,
        shard: u16,
        limits: Limits,
    ) -> Result<(Self, RecoveryReport), OpenError> {
        let sp = Arc::new(Spaces::open(db, shard).map_err(open_err("keyspace"))?);
        let snap = db.snapshot();
        let bad = |e: codec::DecodeError| OpenError::Corrupt(format!("shard {shard}: {e}"));
        let mut work = Work {
            rev: 0,
            keys: FjallKeys::new(sp.clone(), snap.clone()),
            idx: FjallIdx::default(),
            next_id: 0,
            shard,
            events: EventLog::default(),
            subs: Subs::default(),
        };
        let mut stats = Stats::default();
        if let Some(m) = snap.get(&sp.meta, "state").map_err(open_err("meta"))? {
            let mut d = Dec::new(&m);
            work.rev = d.u64().map_err(bad)?;
            work.next_id = d.u64().map_err(bad)?;
            work.events.trimmed = (d.u64().map_err(bad)?, d.u32().map_err(bad)?);
            let mut n = || d.u64().map(|v| usize::try_from(v).unwrap_or(usize::MAX));
            stats.keys = n().map_err(bad)?;
            stats.entries = n().map_err(bad)?;
            stats.pending = n().map_err(bad)?;
        }
        stats.rev = work.rev;
        for g in snap.iter(&sp.events) {
            let (_, v) = g.into_inner().map_err(open_err("events"))?;
            let e = Dec::new(&v).event(shard).map_err(bad)?;
            work.events.list.insert(e.pos(), Arc::new(e));
        }
        for g in snap.iter(&sp.subs) {
            let (_, v) = g.into_inner().map_err(open_err("subs"))?;
            let (name, st) = Dec::new(&v).sub_state(shard).map_err(bad)?;
            work.subs.insert(name, Arc::new(st));
        }
        let d2 = db.clone();
        let sync = ExternalSync::new(format!("loop-flush-{shard}"), work.rev, move || {
            d2.persist(PersistMode::SyncData)
                .map_err(std::io::Error::other)
        });
        let view = Arc::new(ArcSwap::from_pointee(view_of(
            &sp,
            db,
            &work,
            stats,
            Nanos(i64::MIN),
        )));
        let report = RecoveryReport {
            rev: work.rev,
            ..RecoveryReport::default()
        };
        tracing::info!(
            shard,
            rev = work.rev,
            keys = stats.keys,
            "fjall shard opened"
        );
        Ok((
            Self {
                db: db.clone(),
                sp,
                work,
                stats,
                limits,
                published: view,
                sync,
                shard,
            },
            report,
        ))
    }

    #[must_use]
    pub fn durability(&self) -> Durability {
        self.sync.durability()
    }

    pub(crate) fn published(&self) -> Arc<ArcSwap<FjallView>> {
        self.published.clone()
    }

    /// The current published view.
    #[must_use]
    pub fn view(&self) -> super::ShardView {
        super::ShardView::Fjall(self.published.load_full())
    }

    #[must_use]
    pub fn rev(&self) -> u64 {
        self.work.rev
    }

    fn floor(&self) -> Nanos {
        self.published.load().floor
    }

    /// Applies a batch and commits it as one `WriteBatch`; returns the rev.
    pub fn apply(
        &mut self,
        ops: &mut Vec<Op>,
        now: Nanos,
        results: &mut Vec<Result<OpResult, Error>>,
    ) -> u64 {
        let start = results.len();
        if let Some(why) = self.sync.failed() {
            results.extend(ops.drain(..).map(|_| {
                Err(Error::Unavailable(format!(
                    "shard {} stopped after a storage failure: {why}",
                    self.shard
                )))
            }));
            return self.rev();
        }
        self.work.keys = FjallKeys::new(self.sp.clone(), self.db.snapshot());
        self.work.idx = FjallIdx::default();
        let before = self.work.clone(); // O(1): persistent collections
        for op in ops.drain(..) {
            results.push(apply_one(&mut self.work, &self.limits, op, now));
        }
        if self.work.rev == before.rev {
            return self.rev();
        }
        let failed = match self.work.keys.err.get() {
            Some(e) => Err(e.clone()),
            None => self.commit(&before).map_err(|e| e.to_string()),
        };
        if let Err(e) = failed {
            tracing::warn!(shard = self.shard, error = %e, "fjall commit failed; batch rolled back");
            self.work = before;
            for r in &mut results[start..] {
                if r.is_ok() {
                    *r = Err(Error::Unavailable(format!("storage write failed: {e}")));
                }
            }
            return self.rev();
        }
        self.sync.written(self.work.rev);
        // Removals only raise the head; new pending entries may lower it.
        let added = self
            .work
            .idx
            .due
            .iter()
            .find(|(_, on)| **on)
            .map(|(c, _)| c.0);
        let floor = added.map_or(self.floor(), |a| a.min(self.floor()));
        self.published.store(Arc::new(view_of(
            &self.sp, &self.db, &self.work, self.stats, floor,
        )));
        self.rev()
    }

    fn commit(&mut self, before: &Work) -> fjall::Result<()> {
        fail::fail_point!("fjall-commit", |_| Err(fjall::Error::Io(
            std::io::Error::from_raw_os_error(28)
        )));
        let (w, sp) = (&self.work, &self.sp);
        let mut b = self.db.batch();
        for (k, (v, dirty)) in &w.keys.loaded {
            match (v, dirty) {
                (_, false) => {}
                (Some(ke), true) => b.insert(&sp.keys, k.as_bytes(), enc_key_entry(k, ke)),
                (None, true) => b.remove(&sp.keys, k.as_bytes()),
            }
        }
        for (id, k) in &w.keys.ids {
            match k {
                Some(k) => b.insert(&sp.ids, id.to_be_bytes(), k.as_bytes()),
                None => b.remove(&sp.ids, id.to_be_bytes()),
            }
        }
        for (space, m) in [(&sp.time, &w.idx.time), (&sp.due, &w.idx.due)] {
            for (c, on) in m {
                if *on {
                    b.insert(space, cur_key(*c), b"".as_slice());
                } else {
                    b.remove(space, cur_key(*c));
                }
            }
        }
        let new = (Bound::Excluded(before.events.last()), Bound::Unbounded);
        for (p, e) in w.events.list.range(new) {
            let mut v = Vec::new();
            codec::put_event(&mut v, e);
            b.insert(&sp.events, pos_key(*p), v);
        }
        for p in before
            .events
            .list
            .range(..=w.events.trimmed)
            .map(|(p, _)| p)
        {
            b.remove(&sp.events, pos_key(*p));
        }
        for (name, st) in &w.subs {
            if before.subs.get(name).is_none_or(|o| !Arc::ptr_eq(o, st)) {
                let mut v = Vec::new();
                codec::put_sub_state(&mut v, name, st);
                b.insert(&sp.subs, name.as_bytes(), v);
            }
        }
        for name in before.subs.keys().filter(|n| !w.subs.contains_key(*n)) {
            b.remove(&sp.subs, name.as_bytes());
        }
        let add = |n: usize, d: i64| n.saturating_add_signed(isize::try_from(d).unwrap_or(0));
        let stats = Stats {
            rev: w.rev,
            keys: add(self.stats.keys, w.keys.added),
            entries: add(self.stats.entries, w.idx.entries),
            pending: add(self.stats.pending, w.idx.pending),
        };
        b.insert(&sp.meta, "state", enc_meta(w, &stats));
        b.commit()?;
        self.stats = stats;
        Ok(())
    }

    /// Writes a whole snapshot into this shard, which must be empty (restore).
    ///
    /// # Errors
    /// The shard is not empty, or the commit or sync failed.
    pub(crate) fn ingest(&mut self, snap: &super::Snapshot) -> Result<(), OpenError> {
        if self.work.rev != 0 || self.stats.keys != 0 {
            return Err(OpenError::Corrupt(format!(
                "shard {} is not empty",
                self.shard
            )));
        }
        self.work.keys = FjallKeys::new(self.sp.clone(), self.db.snapshot());
        self.work.idx = FjallIdx::default();
        let before = self.work.clone();
        let (rev, next_id, keys) = snap.parts();
        for (k, ke) in keys {
            for e in ke.iter() {
                self.work.idx.add(ke.id, e);
            }
            self.work.keys.insert(k.clone(), ke.clone());
        }
        let x = snap.extras();
        self.work.events = x.events;
        self.work.subs = x.subs;
        self.work.rev = rev;
        self.work.next_id = next_id;
        self.commit(&before).map_err(open_err("restore"))?;
        self.snapshot_now()
            .map(|_| ())
            .map_err(|err| OpenError::Io {
                what: "syncing the restored shard".into(),
                err,
            })
    }

    /// Makes everything written so far durable (fjall has no snapshots to write).
    ///
    /// # Errors
    /// The journal could not be synced.
    pub fn snapshot_now(&mut self) -> std::io::Result<u64> {
        self.db
            .persist(PersistMode::SyncAll)
            .map_err(std::io::Error::other)?;
        Ok(self.rev())
    }
}

fn view_of(sp: &Arc<Spaces>, db: &Database, w: &Work, stats: Stats, floor: Nanos) -> FjallView {
    let snap = db.snapshot();
    let first_due = snap
        .range(&sp.due, cur_key((floor, 0, 0))..)
        .next()
        .and_then(|g| logged(g.key(), "due"))
        .and_then(|k| cur_of(&k))
        .map(|c| c.0);
    FjallView {
        sp: sp.clone(),
        snap,
        rev: w.rev,
        stats: Stats {
            rev: w.rev,
            ..stats
        },
        first_due,
        floor: first_due.unwrap_or(floor),
        events: w.events.clone(),
        subs: w.subs.clone(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cursor_keys_sort_like_tuples() {
        let cs = [
            (Nanos(i64::MIN), 0, 0),
            (Nanos(-5), 9, 1),
            (Nanos(-1), 0, 0),
            (Nanos(0), 0, 0),
            (Nanos(0), 0, 1),
            (Nanos(0), 1, 0),
            (Nanos(7), u64::MAX, u32::MAX),
            (Nanos(i64::MAX), 0, 0),
        ];
        for w in cs.windows(2) {
            assert!(cur_key(w[0]) < cur_key(w[1]), "{w:?}");
        }
        for c in cs {
            assert_eq!(cur_of(&cur_key(c)), Some(c));
        }
    }
}
