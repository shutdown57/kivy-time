//! Repeating keys: `Op::Repeat` + `Op::Fire` (the scheduler's op).

use std::sync::Arc;
use std::time::Duration;

use kivy_time_core::schedule::{CatchUp, Limits as SLimits, ScheduleSpec};
use kivy_time_core::time::Nanos;
use kivy_time_core::{
    DataDir, EntryState, Key, Limits, MemoryEngine, Mode, Op, OpResult, Store, StoreConfig, Value,
};

const NOW: Nanos = Nanos(1_000_000);
const S: i64 = 1_000_000_000;

fn k(s: &str) -> Key {
    Arc::from(s)
}

fn at(e: &mut MemoryEngine, op: Op, now: i64) -> OpResult {
    let mut out = Vec::new();
    e.apply(&mut vec![op], Nanos(now), &mut out);
    e.snapshot().check_invariants().unwrap();
    out.pop().unwrap().unwrap()
}

fn repeat(key: &str, spec: &str, mode: Option<Mode>, count: Option<u64>) -> Op {
    Op::Repeat {
        key: k(key),
        value: Value::Int(7),
        mode,
        spec: ScheduleSpec::parse(spec, "UTC").unwrap(),
        limits: SLimits { until: None, count },
        catch_up: CatchUp::One,
        start: None,
    }
}

fn pending(e: &MemoryEngine, key: &str) -> Vec<(i64, u32)> {
    e.snapshot().get(key).map_or(vec![], |ke| {
        ke.iter()
            .filter(|x| x.state == EntryState::Pending)
            .map(|x| (x.time.0, x.seq))
            .collect()
    })
}

/// Fires the key's pending entries at `now`; returns (due time, missed) per fire.
fn fire(e: &mut MemoryEngine, key: &str, now: i64, catch_up: Option<CatchUp>) -> Vec<(i64, u64)> {
    let items = pending(e, key)
        .into_iter()
        .filter(|(t, _)| *t <= now)
        .map(|(t, q)| (k(key), Nanos(t), q))
        .collect();
    match at(
        e,
        Op::Fire {
            items,
            catch_up,
            at: Nanos(now),
        },
        now,
    ) {
        OpResult::Fired { events, .. } => events.iter().map(|f| (f.time.0, f.missed)).collect(),
        r => panic!("{r:?}"),
    }
}

#[test]
fn single_moves_forward_history_appends() {
    let mut e = MemoryEngine::new(Limits::default());
    let t0 = NOW.0;
    at(&mut e, repeat("s", "every 10s", None, None), t0);
    at(
        &mut e,
        repeat("h", "every 10s", Some(Mode::HISTORY), None),
        t0,
    );
    assert_eq!(pending(&e, "s"), [(t0 + 10 * S, 0)]);

    assert_eq!(fire(&mut e, "s", t0 + 10 * S, None), [(t0 + 10 * S, 0)]);
    assert_eq!(fire(&mut e, "h", t0 + 10 * S, None), [(t0 + 10 * S, 0)]);
    assert_eq!(pending(&e, "s"), [(t0 + 20 * S, 1)]);
    assert_eq!(e.snapshot().get("s").unwrap().len(), 1);
    let h = e.snapshot().get("h").unwrap();
    assert_eq!(h.len(), 2);
    assert_eq!(h.iter().next().unwrap().state, EntryState::Fired);
    assert_eq!(h.latest().value, Value::Int(7));

    // 35 s late: fire the due one; 30, 40 and 50 s are past too (missed).
    assert_eq!(fire(&mut e, "s", t0 + 55 * S, None), [(t0 + 20 * S, 3)]);
    assert_eq!(pending(&e, "s"), [(t0 + 60 * S, 2)]);
}

#[test]
fn count_limit_and_cancel() {
    let mut e = MemoryEngine::new(Limits::default());
    let t0 = NOW.0;
    at(&mut e, repeat("c", "every 1s", None, Some(2)), t0);
    fire(&mut e, "c", t0 + S, None);
    fire(&mut e, "c", t0 + 2 * S, None);
    assert!(pending(&e, "c").is_empty());
    assert!(e.snapshot().get("c").unwrap().sched.is_none());

    // A plain set on a repeating history key: its next occurrence goes silent.
    at(
        &mut e,
        repeat("h", "every 1s", Some(Mode::HISTORY), None),
        t0,
    );
    at(
        &mut e,
        Op::Set {
            key: k("h"),
            time: NOW,
            value: Value::Int(1),
            fire: false,
            mode: None,
        },
        t0,
    );
    assert!(pending(&e, "h").is_empty());
    assert!(e.snapshot().get("h").unwrap().sched.is_none());

    // Deleting the owned entry stops the schedule too.
    at(
        &mut e,
        repeat("d", "every 1s", Some(Mode::HISTORY), None),
        t0,
    );
    at(
        &mut e,
        Op::Append {
            key: k("d"),
            time: NOW,
            value: Value::Int(0),
            fire: false,
        },
        t0,
    );
    let (t, q) = pending(&e, "d")[0];
    at(
        &mut e,
        Op::DelEntry {
            key: k("d"),
            time: Nanos(t),
            seq: q,
        },
        t0,
    );
    assert!(e.snapshot().get("d").unwrap().sched.is_none());
}

#[test]
fn other_pending_entries_fire_once() {
    let mut e = MemoryEngine::new(Limits::default());
    let t0 = NOW.0;
    at(
        &mut e,
        repeat("h", "every 10s", Some(Mode::HISTORY), None),
        t0,
    );
    at(
        &mut e,
        Op::Append {
            key: k("h"),
            time: Nanos(t0 + 5 * S),
            value: Value::Int(1),
            fire: true,
        },
        t0,
    );
    // The appended entry fires alone and does not start a second chain.
    assert_eq!(fire(&mut e, "h", t0 + 5 * S, None), [(t0 + 5 * S, 0)]);
    assert_eq!(pending(&e, "h"), [(t0 + 10 * S, 0)]);
}

#[test]
fn startup_catch_up_and_stale_items() {
    let mut e = MemoryEngine::new(Limits::default());
    let t0 = NOW.0;
    let mut op = repeat("a", "every 10s", None, None);
    if let Op::Repeat { catch_up, .. } = &mut op {
        *catch_up = CatchUp::All;
    }
    at(&mut e, op, t0);
    // The batch policy (skip) is for plain entries; the key's own (all) wins.
    let fired = fire(&mut e, "a", t0 + 35 * S, Some(CatchUp::Skip));
    assert_eq!(
        fired.iter().map(|f| f.0).collect::<Vec<_>>(),
        [t0 + 10 * S, t0 + 20 * S, t0 + 30 * S]
    );
    assert_eq!(pending(&e, "a"), [(t0 + 40 * S, 1)]);
    // Non-repeating entries follow the batch policy: skip → silent.
    at(
        &mut e,
        Op::Set {
            key: k("o"),
            time: Nanos(t0 + S),
            value: Value::Int(1),
            fire: true,
            mode: None,
        },
        t0,
    );
    assert!(fire(&mut e, "o", t0 + 9 * S, Some(CatchUp::Skip)).is_empty());
    assert_eq!(
        e.snapshot().get("o").unwrap().latest().state,
        EntryState::Silent
    );

    // An item the scheduler saw before the entry changed is ignored, rev unchanged.
    let rev = e.snapshot().rev();
    let r = at(
        &mut e,
        Op::Fire {
            items: vec![(k("a"), Nanos(t0 + 10 * S), 0)],
            catch_up: None,
            at: Nanos(t0 + 50 * S),
        },
        t0 + 50 * S,
    );
    assert_eq!(
        r,
        OpResult::Fired {
            rev,
            events: vec![]
        }
    );
}

#[test]
fn schedule_survives_restart() {
    let dir = tempfile::tempdir().unwrap();
    let cfg = StoreConfig {
        snapshot_interval: Duration::from_secs(3600),
        ..StoreConfig::default()
    };
    let state = |s: &Store| {
        format!(
            "{:?}",
            s.reader()
                .load()
                .get("r")
                .map(|ke| (ke.sched.clone(), ke.iter().cloned().collect::<Vec<_>>()))
        )
    };
    let before = {
        let dd = DataDir::open(dir.path(), 1).unwrap();
        let (mut s, _) = Store::open(&dd, 0, cfg.clone()).unwrap();
        let mut out = Vec::new();
        let rev = s.apply(
            &mut vec![repeat("r", "*/5 * * * * *", Some(Mode::HISTORY), Some(9))],
            NOW,
            &mut out,
        );
        s.durability().wait(rev).unwrap();
        s.snapshot_now().unwrap();
        // Cron occurrences keep the anchor's sub-second offset (1 ms).
        let items = vec![(k("r"), Nanos(5 * S + NOW.0), 0)];
        let rev = s.apply(
            &mut vec![Op::Fire {
                items,
                catch_up: None,
                at: Nanos(5 * S + NOW.0),
            }],
            Nanos(5 * S + NOW.0),
            &mut out,
        );
        s.durability().wait(rev).unwrap();
        assert!(out.iter().all(Result::is_ok), "{out:?}");
        state(&s)
    };
    let dd = DataDir::open(dir.path(), 1).unwrap();
    let (s, _) = Store::open(&dd, 0, cfg).unwrap();
    assert_eq!(state(&s), before);
    assert!(before.contains("fired: 1"), "{before}");
}

#[test]
fn defer_moves_the_pending_entry() {
    let mut e = MemoryEngine::new(Limits::default());
    let t0 = NOW.0;
    at(
        &mut e,
        repeat("r", "every 10s", Some(Mode::HISTORY), None),
        t0,
    );
    let r = at(
        &mut e,
        Op::Defer {
            key: k("r"),
            to: Nanos(t0 + 15 * S),
        },
        t0,
    );
    assert!(matches!(r, OpResult::Put { seq: 1, .. }));
    assert_eq!(pending(&e, "r"), [(t0 + 15 * S, 1)]);
    // Firing the deferred entry continues the schedule on its grid.
    assert_eq!(fire(&mut e, "r", t0 + 15 * S, None), [(t0 + 15 * S, 0)]);
    assert_eq!(pending(&e, "r"), [(t0 + 20 * S, 2)]);
    // Nothing pending: NOT_FOUND.
    at(
        &mut e,
        Op::Set {
            key: k("x"),
            time: NOW,
            value: Value::Int(1),
            fire: false,
            mode: None,
        },
        t0,
    );
    let mut out = Vec::new();
    e.apply(
        &mut vec![Op::Defer {
            key: k("x"),
            to: NOW,
        }],
        NOW,
        &mut out,
    );
    assert_eq!(out[0].as_ref().unwrap_err().code(), "NOT_FOUND");
}
