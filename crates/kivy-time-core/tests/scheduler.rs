//! The scheduler thread end to end: timing, clock jumps, startup catch-up,
//! bursts, lateness.

use std::sync::Arc;
use std::time::{Duration, Instant};

use kivy_time_core::schedule::{CatchUp, Limits as SLimits, ScheduleSpec};
use kivy_time_core::time::Nanos;
use kivy_time_core::{
    Db, DbConfig, Delivery, DurabilityMode, EntryState, Event, Filter, Op, Overflow,
    SchedulerConfig, Subscription, TestClock, Value,
};

const MS: i64 = 1_000_000;

/// `KIVY_TIME_TEST_ENGINE=fjall` runs these tests on the fjall engine.
/// These tests measure lateness: under plain `cargo test` (threads within
/// one binary) they run one at a time, not beside each other. nextest runs
/// each in its own process and isolates the timing ones (.config/nextest.toml).
fn alone() -> std::sync::MutexGuard<'static, ()> {
    static LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
    LOCK.lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// A data dir on tmpfs (`/dev/shm`) when there is one. These tests time the
/// scheduler, not the disk: on a CI runner's disk one fsync can pass
/// `durability.max_unflushed_age_ms` (100 ms), and then writers (fires too)
/// stall behind it. Disk stalls are covered by the durability tests.
fn tmp() -> tempfile::TempDir {
    tempfile::tempdir_in("/dev/shm")
        .or_else(|_| tempfile::tempdir())
        .unwrap()
}

fn engine() -> kivy_time_core::Engine {
    if std::env::var("KIVY_TIME_TEST_ENGINE").as_deref() == Ok("fjall") {
        kivy_time_core::Engine::Fjall
    } else {
        kivy_time_core::Engine::Memory
    }
}

fn cfg(sc: Option<SchedulerConfig>) -> DbConfig {
    let mut c = DbConfig {
        scheduler: sc,
        ..DbConfig::default()
    };
    c.store.engine = engine();
    // Timing tests: don't zero-fill 64 MiB segments while measuring (slow
    // on a real disk, free on tmpfs).
    c.store.segment_bytes = 1 << 20;
    c
}

fn set(key: &str, t: i64) -> Op {
    Op::Set {
        key: Arc::from(key),
        time: Nanos(t),
        value: Value::Int(1),
        fire: true,
        mode: None,
    }
}

fn write(db: &Db, ops: Vec<Op>) {
    for chunk in ops.chunks(4096) {
        let r = db.submit_blocking(chunk.to_vec(), DurabilityMode::Async);
        assert!(r.iter().all(Result::is_ok), "{r:?}");
    }
}

/// Events until `n` arrived or `wait` passed.
fn collect(sub: &mut Subscription, n: usize, wait: Duration) -> Vec<Arc<Event>> {
    let end = Instant::now() + wait;
    let mut out = Vec::new();
    while out.len() < n && Instant::now() < end {
        match sub.try_recv() {
            Some(Delivery::Event(e)) => out.push(e),
            Some(d @ (Delivery::Lagged(_) | Delivery::Reset { .. })) => panic!("{d:?}"),
            None => std::thread::sleep(Duration::from_micros(200)),
        }
    }
    out
}

#[test]
fn fires_on_time_and_repeats() {
    let _alone = alone();
    let dir = tmp();
    let (db, _) = Db::open(dir.path(), 2, &cfg(Some(SchedulerConfig::default()))).unwrap();
    let mut sub = db.subscribe(Filter::Prefix("".into()), 1024, Overflow::Disconnect);
    let now = Nanos::now().0;
    write(&db, vec![set("a", now + 30 * MS), set("b", now + 10 * MS)]);
    write(
        &db,
        vec![Op::Repeat {
            key: Arc::from("r"),
            value: Value::Int(2),
            mode: None,
            spec: ScheduleSpec::parse("every 20ms", "UTC").unwrap(),
            limits: SLimits {
                until: None,
                count: Some(3),
            },
            catch_up: CatchUp::One,
            start: None,
        }],
    );
    let evs = collect(&mut sub, 5, Duration::from_secs(5));
    let keys: Vec<&str> = evs.iter().map(|e| &*e.key).collect();
    assert_eq!(evs.len(), 5, "{keys:?}");
    assert_eq!(keys.iter().filter(|k| **k == "r").count(), 3);
    assert!(keys.iter().position(|k| *k == "b") < keys.iter().position(|k| *k == "a"));
    for e in &evs {
        assert!(e.late_by_ns >= 0 && e.fired_at.0 >= e.time.0, "{e:?}");
        assert!(e.late_by_ns < 50 * MS, "late by {} ms", e.late_by_ns / MS);
    }
    let v = db.view();
    assert_eq!(v.get("a").unwrap().latest().state, EntryState::Fired);
    assert!(
        v.next_due(10).is_empty(),
        "count limit reached, nothing pending"
    );
}

#[test]
fn clock_jumps() {
    let _alone = alone();
    let dir = tmp();
    let t0 = Nanos::now().0;
    let clock = Arc::new(TestClock::new(Nanos(t0)));
    let sc = SchedulerConfig {
        test_clock: Some(clock.clone()),
        ..SchedulerConfig::default()
    };
    let (db, _) = Db::open(dir.path(), 1, &cfg(Some(sc))).unwrap();
    let mut sub = db.subscribe(Filter::Prefix("".into()), 64, Overflow::Disconnect);
    let s = 1000 * MS;
    write(&db, vec![set("x", t0 + 10 * s), set("y", t0 + 20 * s)]);
    let quiet = Duration::from_millis(50);
    assert!(collect(&mut sub, 1, quiet).is_empty());

    // Forward jump past x only: x fires once, 5 s late.
    clock.set(Nanos(t0 + 15 * s));
    db.wake_scheduler();
    let e = collect(&mut sub, 2, Duration::from_millis(500));
    assert_eq!(e.len(), 1);
    assert_eq!((&*e[0].key, e[0].late_by_ns), ("x", 5 * s));

    // Backward jump: nothing fires early.
    clock.set(Nanos(t0));
    db.wake_scheduler();
    assert!(collect(&mut sub, 1, quiet).is_empty());

    clock.set(Nanos(t0 + 20 * s));
    db.wake_scheduler();
    let e = collect(&mut sub, 2, Duration::from_millis(500));
    assert_eq!(e.iter().map(|e| &*e.key).collect::<Vec<_>>(), ["y"]);
    assert_eq!(e[0].late_by_ns, 0);
}

#[test]
fn startup_catch_up() {
    let _alone = alone();
    let dir = tmp();
    let now = Nanos::now().0;
    {
        let (db, _) = Db::open(dir.path(), 1, &cfg(None)).unwrap();
        let rep = |key: &str, catch_up| Op::Repeat {
            key: Arc::from(key),
            value: Value::Int(0),
            mode: None,
            spec: ScheduleSpec::parse("every 100ms", "UTC").unwrap(),
            limits: SLimits::default(),
            catch_up,
            start: Some(Nanos(now)),
        };
        write(
            &db,
            vec![
                set("once", now + MS),
                rep("all", CatchUp::All),
                rep("one", CatchUp::One),
                rep("skip", CatchUp::Skip),
            ],
        );
        std::thread::sleep(Duration::from_millis(550));
    }
    // Restart: the batch policy (skip) applies to the plain entry, keys use their own.
    let sc = SchedulerConfig {
        catch_up: CatchUp::Skip,
        ..SchedulerConfig::default()
    };
    let (db, _) = Db::open(dir.path(), 1, &cfg(Some(sc))).unwrap();
    let mut sub = db.subscribe(Filter::Prefix("".into()), 1024, Overflow::Disconnect);
    // The scheduler may fire before we subscribe; wait for state instead of events.
    let end = Instant::now() + Duration::from_secs(5);
    while db.view().get("once").unwrap().latest().state == EntryState::Pending
        && Instant::now() < end
    {
        std::thread::sleep(Duration::from_millis(5));
    }
    let v = db.view();
    assert_eq!(v.get("once").unwrap().latest().state, EntryState::Silent);
    let fired = |k: &str| v.get(k).unwrap().sched.as_ref().unwrap().fired;
    // Same grid and anchor: a regular fire right after the startup pass
    // counts for all three, so compare with `skip` (regular fires only).
    let base = fired("skip");
    assert!(base <= 1, "skip fired {base}");
    assert!(
        fired("all") - base >= 5,
        "all: {:?} now {now}",
        v.get("all").unwrap()
    );
    assert_eq!(fired("one") - base, 1);
    // All three continue on their 100 ms grid after now.
    for k in ["all", "one", "skip"] {
        let next = v.get(k).unwrap().latest().time.0;
        assert!(
            next > now + 500 * MS && (next - now) % (100 * MS) == 0,
            "{k}"
        );
    }
    drop(sub.try_recv());
}

#[test]
fn burst_same_nanosecond() {
    let _alone = alone();
    let n = 100_000;
    let dir = tmp();
    let (db, _) = Db::open(dir.path(), 4, &cfg(Some(SchedulerConfig::default()))).unwrap();
    let mut sub = db.subscribe(Filter::Prefix("".into()), n + 1, Overflow::Disconnect);
    // Every write must land before the due time. Debug builds on shared CI
    // runners (and under coverage) need far more than a local run; fjall more.
    let lead = if engine() == kivy_time_core::Engine::Fjall {
        20_000
    } else {
        8000
    };
    let t = Nanos::now().0 + lead * MS;
    write(&db, (0..n).map(|i| set(&format!("k{i}"), t)).collect());
    assert!(Nanos::now().0 < t, "writing took too long for the test");
    let evs = collect(&mut sub, n, Duration::from_secs(60));
    let delivered = Nanos::now().0 - t;
    assert_eq!(evs.len(), n);
    let mut ids: Vec<_> = evs.iter().map(|e| e.id).collect();
    ids.sort_unstable();
    ids.dedup();
    assert_eq!(ids.len(), n, "event ids are unique");
    let max = evs.iter().map(|e| e.late_by_ns).max().unwrap();
    eprintln!(
        "burst of {n}: fire decision {max} ns late, all delivered {:.1} ms after the due time",
        delivered as f64 / 1e6
    );
    assert!(db.view().next_due(1).is_empty());
}

/// Fire-decision lateness for `n` events at random nanosecond times.
fn lateness(n: usize, spread_ms: i64) -> (i64, i64, i64) {
    let dir = tmp();
    let (db, _) = Db::open(dir.path(), 2, &cfg(Some(SchedulerConfig::default()))).unwrap();
    let mut sub = db.subscribe(Filter::Prefix("".into()), n + 1, Overflow::Disconnect);
    let start = Nanos::now().0 + 300 * MS;
    let mut x = 0x9e37_79b9_7f4a_7c15u64;
    let ops = (0..n)
        .map(|i| {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            set(
                &format!("l{i}"),
                start + i64::try_from(x % (spread_ms as u64 * 1_000_000)).unwrap(),
            )
        })
        .collect();
    write(&db, ops);
    // Events already due when the write finished were late because of the
    // write (slow under a loaded disk), not the scheduler: leave them out.
    let written = Nanos::now();
    let all = collect(
        &mut sub,
        n,
        Duration::from_secs(30) + Duration::from_millis(spread_ms as u64),
    );
    assert_eq!(all.len(), n);
    let mut late: Vec<i64> = all
        .iter()
        .filter(|e| e.time > written)
        .map(|e| e.late_by_ns)
        .collect();
    assert!(
        late.len() >= n / 2,
        "only {} of {n} written in time",
        late.len()
    );
    late.sort_unstable();
    let p = |per_mille: usize| late[(late.len() - 1) * per_mille / 1000];
    (p(500), p(990), *late.last().unwrap())
}

#[test]
fn lateness_smoke() {
    let _alone = alone();
    let (p50, p99, max) = lateness(1000, 1000);
    eprintln!("lateness (1k): p50 {p50} ns, p99 {p99} ns, max {max} ns");
    // A smoke test: catches a scheduler that is tens of milliseconds late.
    // On tmpfs p99 is ~0.1 ms; on btrfs (COW) a write can wait behind the
    // flusher's fsync of the same file, ~30 ms once in a few runs. Precise
    // numbers: the `--ignored` benchmark below.
    assert!(p99 < 50 * MS, "p99 {p99} ns");
}

/// `cargo test --release -p kivy-time-core --test scheduler -- --ignored --nocapture`
#[test]
#[ignore = "timing report; run in release"]
fn lateness_10k() {
    let _alone = alone();
    let (p50, p99, max) = lateness(10_000, 5000);
    eprintln!("lateness (10k over 5 s): p50 {p50} ns, p99 {p99} ns, max {max} ns");
}

/// Writers keep adding entries earlier than the armed deadline while the
/// scheduler peeks and re-arms: a lost wake would fire ~10 s late.
#[test]
fn no_lost_wakeups() {
    let _alone = alone();
    let dir = tmp();
    let (db, _) = Db::open(dir.path(), 4, &cfg(Some(SchedulerConfig::default()))).unwrap();
    let n = 4 * 500;
    let mut sub = db.subscribe(Filter::Prefix("w".into()), n + 1, Overflow::Disconnect);
    write(&db, vec![set("far", Nanos::now().0 + 10_000 * MS)]);
    std::thread::scope(|s| {
        for t in 0..4 {
            let db = &db;
            s.spawn(move || {
                for i in 0..500 {
                    let due = Nanos::now().0 + (1 + (i * 7 + t) % 20) * MS;
                    write(db, vec![set(&format!("w{t}-{i}"), due)]);
                    if i % 50 == 0 {
                        std::thread::sleep(Duration::from_millis(3));
                    }
                }
            });
        }
    });
    let evs = collect(&mut sub, n, Duration::from_secs(5));
    assert_eq!(evs.len(), n);
    let worst = evs.iter().map(|e| e.late_by_ns).max().unwrap();
    assert!(worst < 50 * MS, "worst {} ms", worst / MS);
}
