//! Shards and the database: one writer thread per shard, fed by a tokio
//! channel; reads go straight to the shards' published snapshots.

use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;

use tokio::sync::{mpsc, oneshot};

use crate::engine::fjall::FjallStore;
use crate::engine::{HistoryQuery, Page, RangeCursor, ShardReader, ShardView, Stats, range_cursor};
use crate::entry::{Entry, Key, KeyEntry, Op, OpResult};
use crate::error::Error;
use crate::events::{Cursor, EventRouter, Filter, Overflow, Subscription};
use crate::router::shard_for;
use crate::scheduler::{Lane, Scheduler, SchedulerConfig, Wake};
use crate::store::{DataDir, Engine, OpenError, RecoveryReport, Store, StoreConfig};
use crate::time::{Nanos, TimeRange};
use crate::wal::Durability;

/// When a write is acknowledged.
#[derive(Copy, Clone, Debug, Default, PartialEq, Eq)]
pub enum DurabilityMode {
    /// After `write()`: survives a process crash, not a power loss.
    Async,
    /// After the `fdatasync` that covers it.
    #[default]
    Group,
    /// Same as `Group` for now.
    Sync,
}

pub type Results = Vec<Result<OpResult, Error>>;

/// One client call to one shard.
#[derive(Debug)]
pub struct Request {
    pub ops: Vec<Op>,
    pub durability: DurabilityMode,
    pub reply: oneshot::Sender<Results>,
}

#[derive(Clone, Debug)]
pub struct DbConfig {
    pub store: StoreConfig,
    /// Most requests one writer takes per batch.
    pub batch_max: usize,
    /// Queue length per shard.
    pub queue: usize,
    /// `None`: nothing fires (tools, tests).
    pub scheduler: Option<SchedulerConfig>,
}

impl Default for DbConfig {
    fn default() -> Self {
        Self {
            store: StoreConfig::default(),
            batch_max: 4096,
            queue: 8192,
            scheduler: None,
        }
    }
}

/// One shard's writer side, whatever the engine.
#[derive(Debug)]
enum Backend {
    Mem(Box<Store>),
    Fjall(Box<FjallStore>),
}

impl Backend {
    fn reader(&self) -> ShardReader {
        match self {
            Self::Mem(s) => ShardReader::Mem(s.reader()),
            Self::Fjall(s) => ShardReader::Fjall(s.published()),
        }
    }

    fn durability(&self) -> Durability {
        match self {
            Self::Mem(s) => s.durability(),
            Self::Fjall(s) => s.durability(),
        }
    }

    fn apply(&mut self, ops: &mut Vec<Op>, now: Nanos, results: &mut Results) -> u64 {
        match self {
            Self::Mem(s) => s.apply(ops, now, results),
            Self::Fjall(s) => s.apply(ops, now, results),
        }
    }

    fn view(&self) -> ShardView {
        match self {
            Self::Mem(s) => ShardView::Mem(s.reader().load_full()),
            Self::Fjall(s) => s.view(),
        }
    }

    fn snapshot_now(&mut self) -> std::io::Result<u64> {
        match self {
            Self::Mem(s) => s.snapshot_now(),
            Self::Fjall(s) => s.snapshot_now(),
        }
    }
}

#[derive(Debug)]
struct Shard {
    tx: Option<mpsc::Sender<Request>>,
    reader: ShardReader,
    durability: Durability,
    prio: Arc<Mutex<Vec<Request>>>,
    /// `Db::snapshot` callers waiting for the writer.
    snaps: Arc<SnapLane>,
    thread: Option<JoinHandle<()>>,
}

/// Work for the writer between batches.
#[derive(Debug)]
enum Ctl {
    /// Write a snapshot; reply with its rev.
    Snapshot(oneshot::Sender<Result<u64, Error>>),
    /// Reply with the current view, then wait at the barrier: no shard
    /// applies anything until every shard has taken its view.
    Cut(Arc<std::sync::Barrier>, oneshot::Sender<ShardView>),
}

type SnapLane = Mutex<Vec<Ctl>>;

/// An open database: all shards of one data directory.
#[derive(Debug)]
pub struct Db {
    shards: Vec<Shard>,
    n: u16,
    router: Arc<EventRouter>,
    scheduler: Option<Scheduler>,
    pub(crate) live: crate::subs::Live,
    over_budget: Arc<AtomicBool>,
    _dir: DataDir,
}

impl Db {
    /// Opens (or creates) the data directory and recovers all shards in
    /// parallel. `shards = 0`: the directory's count, or the CPU count.
    ///
    /// # Errors
    /// See `DataDir::open` and `Store::open`.
    pub fn open(
        path: &Path,
        shards: u16,
        cfg: &DbConfig,
    ) -> Result<(Self, Vec<RecoveryReport>), OpenError> {
        let dir = DataDir::open_engine(path, shards, cfg.store.engine)?;
        let n = dir.manifest.shards;
        let fj = match cfg.store.engine {
            Engine::Memory => None,
            Engine::Fjall => Some(FjallStore::open_db(path)?),
        };
        let opened: Vec<Result<(Backend, RecoveryReport), OpenError>> = std::thread::scope(|sc| {
            let hs: Vec<_> = (0..n)
                .map(|i| {
                    let (dir, fj) = (&dir, &fj);
                    sc.spawn(move || match fj {
                        None => Store::open(dir, i, cfg.store.clone())
                            .map(|(s, r)| (Backend::Mem(Box::new(s)), r)),
                        Some(db) => FjallStore::open(db, i, cfg.store.limits)
                            .map(|(s, r)| (Backend::Fjall(Box::new(s)), r)),
                    })
                })
                .collect();
            hs.into_iter()
                .map(|h| h.join().expect("recovery thread panicked"))
                .collect()
        });
        let io = |what: &str| {
            let what = what.to_owned();
            move |err| OpenError::Io { what, err }
        };
        let wake = cfg
            .scheduler
            .as_ref()
            .map(|_| Wake::new())
            .transpose()
            .map_err(io("creating the scheduler's eventfd"))?;
        let mut out = Vec::with_capacity(n.into());
        let mut reports = Vec::with_capacity(n.into());
        for (i, r) in opened.into_iter().enumerate() {
            let (store, report) = r?;
            let (tx, rx) = mpsc::channel(cfg.queue);
            let (reader, durability) = (store.reader(), store.durability());
            let prio = Arc::new(Mutex::new(Vec::new()));
            let snaps = Arc::new(Mutex::new(Vec::new()));
            let (batch_max, p, sn, w) = (cfg.batch_max, prio.clone(), snaps.clone(), wake.clone());
            let thread = std::thread::Builder::new()
                .name(format!("loop-writer-{i}"))
                .spawn(move || writer(store, rx, &p, &sn, w.as_deref(), batch_max))
                .expect("spawn writer thread");
            out.push(Shard {
                tx: Some(tx),
                reader,
                durability,
                prio,
                snaps,
                thread: Some(thread),
            });
            reports.push(report);
        }
        let router = Arc::new(EventRouter::default());
        let mut db = Self {
            shards: out,
            n,
            router,
            scheduler: None,
            live: crate::subs::Live::default(),
            over_budget: Arc::default(),
            _dir: dir,
        };
        if let (Some(sc), Some(wake)) = (&cfg.scheduler, wake) {
            let lanes = db
                .shards
                .iter()
                .map(|s| Lane {
                    reader: s.reader.clone(),
                    prio: s.prio.clone(),
                    tx: s.tx.clone().expect("open"),
                })
                .collect();
            db.scheduler = Some(
                Scheduler::start(lanes, db.router.clone(), wake, sc.clone())
                    .map_err(io("starting the scheduler"))?,
            );
        }
        Ok((db, reports))
    }

    /// Waits until everything written so far is on stable storage.
    ///
    /// # Errors
    /// `Unavailable` when an fsync failed.
    pub async fn flush(&self) -> Result<(), Error> {
        let mut waits = Vec::new();
        for s in &self.shards {
            let (tx, rx) = oneshot::channel();
            s.durability.on_durable(
                s.reader.load().rev(),
                Box::new(move |r| {
                    let _ = tx.send(r);
                }),
            );
            waits.push(rx);
        }
        for w in waits {
            w.await
                .map_err(|_| Error::Unavailable("shard closed".into()))??;
        }
        Ok(())
    }

    /// Writes a snapshot of every shard now (and applies WAL retention).
    /// Returns each shard's snapshot rev.
    ///
    /// # Errors
    /// `Unavailable` when a snapshot failed.
    pub async fn snapshot(&self) -> Result<Vec<u64>, Error> {
        let waits = self.control(|| {
            let (tx, rx) = oneshot::channel();
            (Ctl::Snapshot(tx), rx)
        })?;
        let mut revs = Vec::new();
        for w in waits {
            revs.push(w.await.map_err(|_| closed())??);
        }
        Ok(revs)
    }

    /// A consistent cut: every shard's view at one moment. If a write was
    /// acknowledged before another began, a cut with the second has the first.
    ///
    /// # Errors
    /// `Unavailable` when a shard is closed.
    pub async fn cut(&self) -> Result<Vec<ShardView>, Error> {
        let barrier = Arc::new(std::sync::Barrier::new(self.shards.len()));
        let waits = self.control(|| {
            let (tx, rx) = oneshot::channel();
            (Ctl::Cut(barrier.clone(), tx), rx)
        })?;
        let mut views = Vec::new();
        for w in waits {
            views.push(w.await.map_err(|_| closed())?);
        }
        Ok(views)
    }

    /// Writes a backup of a consistent cut into `dir` (absolute, must not
    /// exist). See `backup`.
    ///
    /// # Errors
    /// `InvalidArgument` for a bad directory, `Unavailable` for I/O errors.
    pub async fn backup(
        &self,
        dir: std::path::PathBuf,
    ) -> Result<crate::backup::BackupInfo, Error> {
        let views = self.cut().await?;
        let engine = self._dir.manifest.engine.clone();
        let (tx, rx) = oneshot::channel();
        std::thread::spawn(move || tx.send(crate::backup::write(&dir, &views, &engine)));
        rx.await
            .map_err(|_| Error::Unavailable("backup thread panicked".into()))?
            .map_err(|e| match e {
                crate::store::OpenError::Manifest(m) => Error::InvalidArgument(m),
                e => Error::Unavailable(format!("backup failed: {e}")),
            })
    }

    /// Queues one `Ctl` per shard and wakes the writers (each takes its
    /// lane after the current batch). Never awaits, so a dropped caller
    /// can't leave some shards queued and others not woken (which would
    /// hold a `Cut` barrier until those shards get a request).
    fn control<T>(
        &self,
        mut make: impl FnMut() -> (Ctl, oneshot::Receiver<T>),
    ) -> Result<Vec<oneshot::Receiver<T>>, Error> {
        let mut waits = Vec::new();
        for s in &self.shards {
            let (ctl, rx) = make();
            s.snaps.lock().expect("snap lane").push(ctl);
            waits.push(rx);
        }
        for s in &self.shards {
            let nudge = Request {
                ops: vec![],
                durability: DurabilityMode::Async,
                reply: oneshot::channel().0,
            };
            match s.tx.as_ref().expect("open").try_send(nudge) {
                // Full: the writer has a batch to run, then takes its lane.
                Ok(()) | Err(mpsc::error::TrySendError::Full(_)) => {}
                Err(mpsc::error::TrySendError::Closed(_)) => return Err(closed()),
            }
        }
        Ok(waits)
    }

    #[must_use]
    pub fn shards(&self) -> u16 {
        self.n
    }

    #[must_use]
    pub fn shard_for(&self, key: &str) -> usize {
        shard_for(key, self.n)
    }

    #[must_use]
    pub fn durability(&self, shard: usize) -> &Durability {
        &self.shards[shard].durability
    }

    /// The queue of one shard, for callers that batch per shard themselves.
    #[must_use]
    pub fn sender(&self, shard: usize) -> &mpsc::Sender<Request> {
        self.shards[shard].tx.as_ref().expect("open")
    }

    /// The shard an op belongs to. A transaction must stay in one shard.
    ///
    /// # Errors
    /// `Unprocessable` for a cross-shard transaction; `InvalidArgument` for
    /// ops that are per shard (`RetentionSweep`).
    pub fn route(&self, op: &Op) -> Result<usize, Error> {
        if self.over_budget.load(Ordering::Relaxed) && adds_data(op) {
            return Err(Error::Overloaded(
                "over limits.memory_budget_bytes: only deletes, acks and reads until memory is freed".into(),
            ));
        }
        match op {
            Op::Set { key, .. }
            | Op::Append { key, .. }
            | Op::Del { key }
            | Op::DelEntry { key, .. }
            | Op::Repeat { key, .. }
            | Op::Defer { key, .. }
            | Op::Load { key, .. } => Ok(self.shard_for(key)),
            Op::Txn { conds, ops } => {
                let mut keys = conds
                    .iter()
                    .map(|c| &c.key)
                    .chain(ops.iter().filter_map(op_key));
                let Some(first) = keys.next() else {
                    return Ok(0);
                };
                let s = self.shard_for(first);
                match keys.find(|k| self.shard_for(k) != s) {
                    None => Ok(s),
                    Some(k) => Err(Error::Unprocessable(format!(
                        "CROSS_SHARD: transaction keys {first:?} and {k:?} are in different shards; use a hash tag like {{tag}} to keep them together"
                    ))),
                }
            }
            Op::RetentionSweep
            | Op::Fire { .. }
            | Op::SubCreate { .. }
            | Op::SubDelete { .. }
            | Op::SubAck { .. }
            | Op::SubDlq { .. } => Err(Error::InvalidArgument(
                "per-shard ops (sweep, fire, subscriptions) go through submit_to or the Db subscription methods".into(),
            )),
        }
    }

    /// Set while the process is over its memory budget: `route` then refuses
    /// ops that add data with `Overloaded`. The server samples memory and sets it.
    #[must_use]
    pub fn over_budget(&self) -> &Arc<AtomicBool> {
        &self.over_budget
    }

    /// Applies ops, each in its shard; results come back in input order.
    /// Ops in different shards are not atomic together (use a `Txn`).
    pub async fn submit(&self, ops: Vec<Op>, durability: DurabilityMode) -> Results {
        let n = ops.len();
        let mut per: Vec<(Vec<usize>, Vec<Op>)> =
            (0..self.n).map(|_| (Vec::new(), Vec::new())).collect();
        let mut results: Vec<Option<Result<OpResult, Error>>> = (0..n).map(|_| None).collect();
        for (i, op) in ops.into_iter().enumerate() {
            match self.route(&op) {
                Ok(s) => {
                    per[s].0.push(i);
                    per[s].1.push(op);
                }
                Err(e) => results[i] = Some(Err(e)),
            }
        }
        let mut waits = Vec::new();
        for (s, (idx, ops)) in per.into_iter().enumerate() {
            if !ops.is_empty() {
                waits.push((idx, self.submit_to(s, ops, durability)));
            }
        }
        for (idx, w) in waits {
            for (i, r) in idx.into_iter().zip(w.await) {
                results[i] = Some(r);
            }
        }
        results
            .into_iter()
            .map(|r| r.expect("every op has a result"))
            .collect()
    }

    /// Sends ops to one shard as one request (no routing checks).
    pub fn submit_to(
        &self,
        shard: usize,
        ops: Vec<Op>,
        durability: DurabilityMode,
    ) -> impl Future<Output = Results> + use<> {
        let n = ops.len();
        let (reply, rx) = oneshot::channel();
        let tx = self.sender(shard).clone();
        async move {
            let gone = || {
                (0..n)
                    .map(|_| Err(Error::Unavailable("shard writer stopped".into())))
                    .collect()
            };
            if tx
                .send(Request {
                    ops,
                    durability,
                    reply,
                })
                .await
                .is_err()
            {
                return gone();
            }
            rx.await.unwrap_or_else(|_| gone())
        }
    }

    /// `submit` for non-async callers (tests, CLI). Panics inside a tokio runtime.
    #[must_use]
    pub fn submit_blocking(&self, ops: Vec<Op>, durability: DurabilityMode) -> Results {
        block_on(self.submit(ops, durability))
    }

    /// Due events for keys matching `filter`, into a queue of `queue`.
    #[must_use]
    pub fn subscribe(&self, filter: Filter, queue: usize, overflow: Overflow) -> Subscription {
        self.router.subscribe(filter, queue, overflow)
    }

    /// `subscribe`, resumed after `from`: retained events after the cursor
    /// come first (a `Reset` for a shard whose events from the cursor on
    /// were trimmed), then live ones, without duplicates.
    #[must_use]
    pub fn watch(
        &self,
        filter: Filter,
        queue: usize,
        overflow: Overflow,
        from: &Cursor,
    ) -> Subscription {
        let mut sub = self.router.subscribe(filter.clone(), queue, overflow);
        let v = self.view(); // after subscribing: anything newer arrives live
        sub.replay(
            &filter,
            from,
            (0..usize::from(self.n)).map(|i| v.shard(i).events()),
        );
        sub
    }

    #[must_use]
    pub fn router(&self) -> &Arc<EventRouter> {
        &self.router
    }

    /// Makes the scheduler re-check (after moving a `TestClock`).
    #[doc(hidden)]
    pub fn wake_scheduler(&self) {
        if let Some(s) = &self.scheduler {
            s.wake();
        }
    }

    /// A read view: every shard's current snapshot. Each shard is consistent
    /// in itself; shards are not a single point in time together.
    #[must_use]
    pub fn view(&self) -> View {
        View {
            snaps: self.shards.iter().map(|s| s.reader.load()).collect(),
            n: self.n,
        }
    }
}

impl Drop for Db {
    fn drop(&mut self) {
        self.scheduler = None; // holds senders; must stop first
        for s in &mut self.shards {
            s.tx = None; // writer sees the channel close, drains and exits
        }
        for s in &mut self.shards {
            if let Some(t) = s.thread.take() {
                let _ = t.join();
            }
        }
    }
}

fn op_key(op: &Op) -> Option<&Key> {
    match op {
        Op::Set { key, .. }
        | Op::Append { key, .. }
        | Op::Del { key }
        | Op::DelEntry { key, .. }
        | Op::Repeat { key, .. }
        | Op::Defer { key, .. }
        | Op::Load { key, .. } => Some(key),
        Op::Txn { .. }
        | Op::RetentionSweep
        | Op::Fire { .. }
        | Op::SubCreate { .. }
        | Op::SubDelete { .. }
        | Op::SubAck { .. }
        | Op::SubDlq { .. } => None,
    }
}

/// Polls a future to completion on this thread (the futures here only wait
/// on tokio channels, which need no runtime).
pub(crate) fn block_on<F: Future>(f: F) -> F::Output {
    struct Unpark(std::thread::Thread);
    impl std::task::Wake for Unpark {
        fn wake(self: Arc<Self>) {
            self.0.unpark();
        }
    }
    let waker = std::task::Waker::from(Arc::new(Unpark(std::thread::current())));
    let mut cx = std::task::Context::from_waker(&waker);
    let mut f = std::pin::pin!(f);
    loop {
        if let std::task::Poll::Ready(v) = f.as_mut().poll(&mut cx) {
            return v;
        }
        std::thread::park();
    }
}

/// The writer loop: take a batch of requests, apply them as one batch, then
/// reply. `Group`/`Sync` replies wait for the flusher (via `on_durable`), so
/// the writer never blocks on fsync.
fn writer(
    mut store: Backend,
    mut rx: mpsc::Receiver<Request>,
    prio: &Mutex<Vec<Request>>,
    snaps: &SnapLane,
    wake: Option<&Wake>,
    batch_max: usize,
) {
    let durability = store.durability();
    let (mut reqs, mut ops, mut results, mut counts) =
        (Vec::new(), Vec::new(), Vec::new(), Vec::new());
    while rx.blocking_recv_many(&mut reqs, batch_max) > 0 {
        // The priority lane (scheduler fires) goes first.
        let mut first = std::mem::take(&mut *prio.lock().expect("prio lock"));
        if !first.is_empty() {
            first.append(&mut reqs);
            reqs = first;
        }
        counts.clear();
        for r in &mut reqs {
            counts.push(r.ops.len());
            ops.append(&mut r.ops);
        }
        results.clear();
        let rev = store.apply(&mut ops, Nanos::now(), &mut results);
        if let Some(w) = wake {
            w.published(store.reader().load().first_due());
        }
        let mut it = results.drain(..);
        for (r, &n) in reqs.drain(..).zip(&counts) {
            let res: Results = it.by_ref().take(n).collect();
            let wait = r.durability != DurabilityMode::Async && res.iter().any(Result::is_ok);
            if wait {
                let reply = r.reply;
                durability.on_durable(
                    rev,
                    Box::new(move |d| {
                        let res = match d {
                            Ok(()) => res,
                            Err(e) => res.into_iter().map(|x| x.and(Err(e.clone()))).collect(),
                        };
                        let _ = reply.send(res);
                    }),
                );
            } else {
                let _ = r.reply.send(res);
            }
        }
        let mut snap = None;
        for ctl in std::mem::take(&mut *snaps.lock().expect("snap lane")) {
            match ctl {
                Ctl::Snapshot(w) => {
                    let r = snap.get_or_insert_with(|| {
                        store
                            .snapshot_now()
                            .map_err(|e| Error::Unavailable(format!("snapshot failed: {e}")))
                    });
                    let _ = w.send(r.clone());
                }
                Ctl::Cut(barrier, w) => {
                    let _ = w.send(store.view());
                    barrier.wait();
                }
            }
        }
    }
}

fn closed() -> Error {
    Error::Unavailable("shard closed".into())
}

/// Snapshots of all shards, with reads merged across them.
#[derive(Clone, Debug)]
pub struct View {
    snaps: Vec<ShardView>,
    n: u16,
}

impl View {
    /// A view over these shards, in shard order.
    #[must_use]
    pub fn from_shards(snaps: Vec<ShardView>) -> Self {
        let n = u16::try_from(snaps.len()).expect("at most 65535 shards");
        Self { snaps, n }
    }

    fn of(&self, key: &str) -> &ShardView {
        &self.snaps[shard_for(key, self.n)]
    }

    #[must_use]
    pub fn shard(&self, i: usize) -> &ShardView {
        &self.snaps[i]
    }

    #[must_use]
    pub fn get(&self, key: &str) -> Option<Arc<KeyEntry>> {
        self.of(key).get(key)
    }

    /// # Errors
    /// `NotFound` when the key doesn't exist.
    pub fn history(&self, key: &str, q: &HistoryQuery) -> Result<Page<Entry, (Nanos, u32)>, Error> {
        self.of(key).history(key, q)
    }

    /// Entries with a time in `range`, in `(time, key, seq)` order. Entries
    /// present for the whole scan are returned exactly once across pages.
    #[must_use]
    pub fn range(
        &self,
        range: TimeRange,
        after: Option<RangeCursor>,
        limit: usize,
    ) -> Page<(Key, Entry), RangeCursor> {
        let take = limit.saturating_add(1);
        let mut items: Vec<(Key, Entry)> = self
            .snaps
            .iter()
            .flat_map(|s| s.range_raw(range, after.as_ref(), take))
            .collect();
        // ponytail: concat + sort, O(shards × limit log); a k-way merge if pages get big.
        items.sort_by(|a, b| (a.1.time, &a.0, a.1.seq).cmp(&(b.1.time, &b.0, b.1.seq)));
        items.truncate(take);
        Page::from_extra(items, limit, range_cursor)
    }

    /// The `n` earliest pending entries over all shards.
    #[must_use]
    pub fn next_due(&self, n: usize) -> Vec<(Key, Entry)> {
        let mut items: Vec<(Key, Entry)> = self.snaps.iter().flat_map(|s| s.next_due(n)).collect();
        items.sort_by(|a, b| (a.1.time, &a.0, a.1.seq).cmp(&(b.1.time, &b.0, b.1.seq)));
        items.truncate(n);
        items
    }

    /// Keys with `prefix` after `after`, in key order.
    #[must_use]
    pub fn keys(&self, prefix: &str, after: Option<&str>, limit: usize) -> Page<Key, Key> {
        let mut items: Vec<Key> = self
            .snaps
            .iter()
            .flat_map(|s| s.keys(prefix, after, limit.saturating_add(1)).items)
            .collect();
        items.sort();
        items.truncate(limit.saturating_add(1));
        Page::from_extra(items, limit, Key::clone)
    }

    /// Totals over all shards; `rev` is the sum of the shard revisions.
    #[must_use]
    pub fn stats(&self) -> Stats {
        self.snaps
            .iter()
            .map(ShardView::stats)
            .fold(Stats::default(), |a, b| Stats {
                rev: a.rev + b.rev,
                keys: a.keys + b.keys,
                entries: a.entries + b.entries,
                pending: a.pending + b.pending,
            })
    }
}

/// Ops refused while over the memory budget: they can grow the data.
fn adds_data(op: &Op) -> bool {
    match op {
        Op::Set { .. } | Op::Append { .. } | Op::Repeat { .. } | Op::Load { .. } => true,
        Op::Txn { ops, .. } => ops.iter().any(adds_data),
        _ => false,
    }
}
