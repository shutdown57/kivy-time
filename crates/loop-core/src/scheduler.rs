//! The scheduler thread: waits for the earliest pending entry of all
//! shards, fires everything due in one batched `Fire` op per shard through
//! the writers' priority lane, then routes `Due` events.
//!
//! Linux: `epoll` on a `timerfd` (`CLOCK_REALTIME`, absolute, cancelled when
//! the clock is set) armed `spin_window` early, plus an `eventfd` the
//! writers signal when their earliest due time moves before the armed one;
//! the last stretch is a spin on the clock. Elsewhere: a condvar sleep.
//!
//! Wake protocol: before peeking, the scheduler sets `armed = MAX`, so any
//! writer that publishes meanwhile signals; after peeking it stores the
//! deadline. Writers publish, then compare their head with `armed`. SeqCst
//! fences on both sides mean one of them always sees the other.

use std::sync::atomic::{AtomicBool, AtomicI64, Ordering, fence};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::Duration;

use tokio::sync::{mpsc, oneshot};

use crate::engine::Reader;
use crate::entry::{Op, OpResult};
use crate::events::{Event, EventId, EventRouter};
use crate::schedule::CatchUp;
use crate::shard::{DurabilityMode, Request};
use crate::time::Nanos;

/// Most entries in one `Fire` op (one WAL record).
const FIRE_CHUNK: usize = 4096;

#[derive(Clone, Debug)]
pub struct SchedulerConfig {
    /// The timer goes off this early; the rest is a spin on the clock.
    pub spin_window: Duration,
    /// Pin the scheduler thread to this CPU.
    pub cpu: Option<usize>,
    /// A fire pass later than this logs a warning.
    pub late_warn: Duration,
    /// Policy for entries overdue at startup (repeating keys use their own).
    pub catch_up: CatchUp,
    /// Tests only: a clock that moves when told to (no timer, no spin).
    #[doc(hidden)]
    pub test_clock: Option<Arc<TestClock>>,
}

impl Default for SchedulerConfig {
    fn default() -> Self {
        Self {
            spin_window: Duration::from_micros(20),
            cpu: None,
            late_warn: Duration::from_millis(1),
            catch_up: CatchUp::One,
            test_clock: None,
        }
    }
}

/// A manually set clock for clock-jump tests. Call `Db::wake_scheduler`
/// after `set`.
#[derive(Debug)]
pub struct TestClock(AtomicI64);

impl TestClock {
    #[must_use]
    pub fn new(t: Nanos) -> Self {
        Self(AtomicI64::new(t.0))
    }

    pub fn set(&self, t: Nanos) {
        self.0.store(t.0, Ordering::SeqCst);
    }

    #[must_use]
    pub fn now(&self) -> Nanos {
        Nanos(self.0.load(Ordering::SeqCst))
    }
}

/// Shared by the scheduler and the writers.
#[derive(Debug)]
pub(crate) struct Wake {
    armed: AtomicI64,
    #[cfg(target_os = "linux")]
    efd: rustix::fd::OwnedFd,
    #[cfg(not(target_os = "linux"))]
    flag: (Mutex<bool>, std::sync::Condvar),
}

impl Wake {
    pub(crate) fn new() -> std::io::Result<Arc<Self>> {
        Ok(Arc::new(Self {
            armed: AtomicI64::new(i64::MAX),
            #[cfg(target_os = "linux")]
            efd: rustix::event::eventfd(
                0,
                rustix::event::EventfdFlags::CLOEXEC | rustix::event::EventfdFlags::NONBLOCK,
            )?,
            #[cfg(not(target_os = "linux"))]
            flag: Default::default(),
        }))
    }

    pub(crate) fn notify(&self) {
        #[cfg(target_os = "linux")]
        let _ = rustix::io::write(&self.efd, &1u64.to_ne_bytes());
        #[cfg(not(target_os = "linux"))]
        {
            *self.flag.0.lock().expect("wake lock") = true;
            self.flag.1.notify_one();
        }
    }

    /// A writer published a snapshot whose earliest due time is `head`.
    pub(crate) fn published(&self, head: Option<Nanos>) {
        if let Some(h) = head {
            fence(Ordering::SeqCst);
            if h.0 < self.armed.load(Ordering::SeqCst) {
                self.notify();
            }
        }
    }
}

/// What the scheduler needs of one shard.
#[derive(Debug)]
pub(crate) struct Lane {
    pub reader: Reader,
    /// Drained by the writer before its normal queue.
    pub prio: Arc<Mutex<Vec<Request>>>,
    /// Only for an empty nudge when the writer is idle.
    pub tx: mpsc::Sender<Request>,
}

#[derive(Debug)]
pub(crate) struct Scheduler {
    stop: Arc<AtomicBool>,
    wake: Arc<Wake>,
    thread: Option<JoinHandle<()>>,
}

impl Scheduler {
    pub(crate) fn start(
        lanes: Vec<Lane>,
        router: Arc<EventRouter>,
        wake: Arc<Wake>,
        cfg: SchedulerConfig,
    ) -> std::io::Result<Self> {
        let stop = Arc::new(AtomicBool::new(false));
        let waiter = sys::Waiter::new(wake.clone())?;
        let (s, w) = (stop.clone(), wake.clone());
        let thread = std::thread::Builder::new()
            .name("loop-scheduler".into())
            .spawn(move || run(&lanes, &router, &w, &waiter, &cfg, &s))?;
        Ok(Self {
            stop,
            wake,
            thread: Some(thread),
        })
    }

    pub(crate) fn wake(&self) {
        self.wake.notify();
    }
}

impl Drop for Scheduler {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        self.wake.notify();
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

fn run(
    lanes: &[Lane],
    router: &EventRouter,
    wake: &Wake,
    waiter: &sys::Waiter,
    cfg: &SchedulerConfig,
    stop: &AtomicBool,
) {
    sys::setup_thread(cfg.cpu);
    let now = || cfg.test_clock.as_ref().map_or_else(Nanos::now, |c| c.now());
    let spin = i64::try_from(cfg.spin_window.as_nanos()).unwrap_or(i64::MAX);
    let mut startup = true;
    while !stop.load(Ordering::SeqCst) {
        let catch_up = std::mem::take(&mut startup).then_some(cfg.catch_up);
        wake.armed.store(i64::MAX, Ordering::SeqCst);
        fence(Ordering::SeqCst);
        let head = lanes
            .iter()
            .filter_map(|l| l.reader.load().first_due())
            .min();
        let t = now();
        match head {
            Some(h) if h <= t => fire(lanes, router, t, catch_up, cfg),
            Some(h) if cfg.test_clock.is_none() && h.0.saturating_sub(t.0) <= spin => {
                while now() < h {
                    std::hint::spin_loop();
                }
                fire(lanes, router, now(), catch_up, cfg);
            }
            Some(h) => {
                wake.armed.store(h.0, Ordering::SeqCst);
                let timer = cfg
                    .test_clock
                    .is_none()
                    .then(|| Nanos(h.0.saturating_sub(spin)));
                waiter.wait(timer);
            }
            None => waiter.wait(None),
        }
    }
}

/// Fires everything due at `now` in every shard and routes the events.
fn fire(
    lanes: &[Lane],
    router: &EventRouter,
    now: Nanos,
    catch_up: Option<CatchUp>,
    cfg: &SchedulerConfig,
) {
    let mut waits = Vec::new();
    for (i, l) in lanes.iter().enumerate() {
        let items = l.reader.load().due_until(now);
        if items.is_empty() {
            continue;
        }
        let ops = items
            .chunks(FIRE_CHUNK)
            .map(|c| Op::Fire {
                items: c.to_vec(),
                catch_up,
                at: now,
            })
            .collect();
        let (reply, rx) = oneshot::channel();
        l.prio.lock().expect("prio lock").push(Request {
            ops,
            durability: DurabilityMode::Async,
            reply,
        });
        let _ = l.tx.try_send(Request {
            ops: vec![],
            durability: DurabilityMode::Async,
            reply: oneshot::channel().0,
        }); // full: the writer is busy and drains `prio` next
        waits.push((i, rx));
    }
    // ponytail: waits for every shard's reply before the next pass (the
    // scheduler must not refire entries still in flight); per-shard
    // in-flight tracking if one slow shard ever delays the others.
    let (mut n, mut late_max) = (0u64, 0i64);
    for (i, rx) in waits {
        let Ok(results) = rx.blocking_recv() else {
            continue;
        }; // shutting down
        let shard = u16::try_from(i).expect("shard index fits u16");
        for r in results {
            match r {
                Ok(OpResult::Fired { rev, fired }) => {
                    for (idx, f) in fired.into_iter().enumerate() {
                        let late_by_ns = now.0.saturating_sub(f.time.0);
                        late_max = late_max.max(late_by_ns);
                        n += 1;
                        router.publish(&Arc::new(Event {
                            id: EventId {
                                shard,
                                rev,
                                idx: u32::try_from(idx).expect("< FIRE_CHUNK"),
                            },
                            key: f.key,
                            seq: f.seq,
                            time: f.time,
                            value: f.value,
                            fired_at: now,
                            late_by_ns,
                            missed: f.missed,
                            delivery_count: 1,
                        }));
                    }
                }
                Ok(_) => {}
                Err(e) => {
                    tracing::error!(shard, "firing failed: {e}; retrying in 100 ms");
                    std::thread::sleep(Duration::from_millis(100));
                }
            }
        }
    }
    if catch_up.is_some() && n > 0 {
        tracing::warn!(events = n, policy = ?cfg.catch_up, "fired entries that were overdue at startup");
    } else if Duration::from_nanos(late_max.unsigned_abs()) > cfg.late_warn {
        tracing::warn!(events = n, late_max_us = late_max / 1000, "late fire");
    }
}

#[cfg(target_os = "linux")]
mod sys {
    use std::num::NonZeroU64;
    use std::sync::Arc;

    use rustix::event::epoll;
    use rustix::fd::OwnedFd;
    use rustix::io::Errno;
    use rustix::time::{
        Itimerspec, TimerfdClockId, TimerfdFlags, TimerfdTimerFlags, Timespec, timerfd_create,
        timerfd_settime,
    };

    use super::Wake;
    use crate::time::Nanos;

    #[derive(Debug)]
    pub(super) struct Waiter {
        ep: OwnedFd,
        tfd: OwnedFd,
        wake: Arc<Wake>,
    }

    impl Waiter {
        pub(super) fn new(wake: Arc<Wake>) -> std::io::Result<Self> {
            let ep = epoll::create(epoll::CreateFlags::CLOEXEC)?;
            let tfd = timerfd_create(
                TimerfdClockId::Realtime,
                TimerfdFlags::CLOEXEC | TimerfdFlags::NONBLOCK,
            )?;
            epoll::add(
                &ep,
                &tfd,
                epoll::EventData::new_u64(0),
                epoll::EventFlags::IN,
            )?;
            epoll::add(
                &ep,
                &wake.efd,
                epoll::EventData::new_u64(1),
                epoll::EventFlags::IN,
            )?;
            Ok(Self { ep, tfd, wake })
        }

        /// Until the eventfd is signalled or the realtime clock reaches
        /// `deadline` (or is set).
        pub(super) fn wait(&self, deadline: Option<Nanos>) {
            let zero = Timespec {
                tv_sec: 0,
                tv_nsec: 0,
            };
            let value = deadline.map_or(zero, |d| {
                let d = d.0.max(1); // all zeros would disarm the timer
                Timespec {
                    tv_sec: d.div_euclid(1_000_000_000),
                    tv_nsec: d.rem_euclid(1_000_000_000),
                }
            });
            let spec = Itimerspec {
                it_interval: zero,
                it_value: value,
            };
            if let Err(e) = timerfd_settime(
                &self.tfd,
                TimerfdTimerFlags::ABSTIME | TimerfdTimerFlags::CANCEL_ON_SET,
                &spec,
            ) {
                tracing::error!("timerfd_settime: {e}");
            }
            let mut evs = Vec::with_capacity(2);
            match epoll::wait(&self.ep, rustix::buffer::spare_capacity(&mut evs), None) {
                Ok(_) | Err(Errno::INTR) => {}
                Err(e) => tracing::error!("epoll_wait: {e}"),
            }
            let mut b = [0u8; 8];
            if rustix::io::read(&self.tfd, &mut b) == Err(Errno::CANCELED) {
                tracing::info!("the realtime clock was set; re-arming the scheduler");
            }
            let _ = rustix::io::read(&self.wake.efd, &mut b);
        }
    }

    pub(super) fn setup_thread(cpu: Option<usize>) {
        // 1 ns slack (0 would mean "the default", 50 µs).
        if let Err(e) = rustix::thread::set_current_timer_slack(NonZeroU64::new(1)) {
            tracing::warn!("PR_SET_TIMERSLACK: {e}");
        }
        if let Some(c) = cpu {
            let mut set = rustix::thread::CpuSet::new();
            set.set(c);
            if let Err(e) = rustix::thread::sched_setaffinity(None, &set) {
                tracing::warn!("pinning the scheduler to CPU {c}: {e}");
            }
        }
    }
}

#[cfg(not(target_os = "linux"))]
mod sys {
    use std::sync::Arc;

    use super::Wake;
    use crate::time::Nanos;

    #[derive(Debug)]
    pub(super) struct Waiter(Arc<Wake>);

    impl Waiter {
        pub(super) fn new(wake: Arc<Wake>) -> std::io::Result<Self> {
            tracing::warn!("no timerfd on this platform: the scheduler uses a plain sleep");
            Ok(Self(wake))
        }

        pub(super) fn wait(&self, deadline: Option<Nanos>) {
            let (m, cv) = &self.0.flag;
            let mut f = m.lock().expect("wake lock");
            if !*f {
                f = match deadline {
                    Some(d) => {
                        let ns = u64::try_from(d.0.saturating_sub(Nanos::now().0)).unwrap_or(0);
                        cv.wait_timeout(f, std::time::Duration::from_nanos(ns))
                            .expect("wake lock")
                            .0
                    }
                    None => cv.wait(f).expect("wake lock"),
                };
            }
            *f = false;
        }
    }

    pub(super) fn setup_thread(cpu: Option<usize>) {
        if cpu.is_some() {
            tracing::warn!("CPU pinning is only supported on Linux");
        }
    }
}
