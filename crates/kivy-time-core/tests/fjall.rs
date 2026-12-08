//! The fjall engine against the memory engine: the same random ops with the
//! same `now`, then every read compared, also after reopening fjall.

use std::sync::Arc;

use kivy_time_core::schedule::{CatchUp, Limits as SLimits, ScheduleSpec};
use kivy_time_core::time::{Nanos, TimeRange};
use kivy_time_core::{
    Check, Cond, Error, FjallStore, HistoryQuery, Limits, MemoryEngine, Mode, Op, OpResult,
    ShardView, SubConfig, Value,
};
use proptest::prelude::*;

const KEYS: [&str; 4] = ["a", "b", "c/d", "c/e"];

fn key() -> impl Strategy<Value = Arc<str>> {
    prop::sample::select(KEYS.to_vec()).prop_map(Arc::<str>::from)
}

fn mode() -> impl Strategy<Value = Option<Mode>> {
    prop_oneof![
        Just(None),
        Just(Some(Mode::Single)),
        Just(Some(Mode::HISTORY)),
        (1u64..4, prop::option::of(1i64..30)).prop_map(|(n, age)| Some(Mode::History {
            max_entries: Some(n),
            max_age_ns: age,
        })),
    ]
}

/// What a step does; `Fire` picks its items from the due entries at run time.
#[derive(Clone, Debug)]
#[allow(clippy::large_enum_variant)]
enum Step {
    Op(Op),
    Fire,
    Tick(i64),
    Reopen,
}

fn simple() -> impl Strategy<Value = Op> {
    prop_oneof![
        4 => (key(), 0i64..40, 0i64..4, any::<bool>(), mode())
            .prop_map(|(key, t, v, fire, mode)| Op::Set { key, time: Nanos(t), value: Value::Int(v), fire, mode }),
        3 => (key(), 0i64..40, 0i64..4, any::<bool>())
            .prop_map(|(key, t, v, fire)| Op::Append { key, time: Nanos(t), value: Value::Int(v), fire }),
        1 => key().prop_map(|key| Op::Del { key }),
        2 => (key(), 0i64..40, 0u32..6).prop_map(|(key, t, seq)| Op::DelEntry { key, time: Nanos(t), seq }),
        1 => (key(), 0i64..60).prop_map(|(key, t)| Op::Defer { key, to: Nanos(t) }),
        1 => (key(), prop::option::of(Just(Some(Mode::HISTORY))).prop_map(Option::flatten), prop::option::of(1u64..4))
            .prop_map(|(key, mode, count)| Op::Repeat {
                key,
                value: Value::Int(9),
                mode,
                spec: ScheduleSpec::parse("every 7ns", "UTC").unwrap(),
                limits: SLimits { until: None, count },
                catch_up: CatchUp::One,
                start: None,
            }),
    ]
}

fn step() -> impl Strategy<Value = Step> {
    let cond = (
        key(),
        prop_oneof![
            (0u64..12).prop_map(Check::ModRev),
            (0i64..4).prop_map(|v| Check::Value(Value::Int(v)))
        ],
    )
        .prop_map(|(key, check)| Cond { key, check });
    prop_oneof![
        8 => simple().prop_map(Step::Op),
        1 => (prop::collection::vec(cond, 0..2), prop::collection::vec(simple(), 0..4))
            .prop_map(|(conds, ops)| Step::Op(Op::Txn { conds, ops })),
        1 => Just(Step::Op(Op::RetentionSweep)),
        1 => prop::sample::select(vec!["s1", "s2"]).prop_map(|n| Step::Op(Op::SubCreate { name: n.into(), cfg: SubConfig::default() })),
        1 => Just(Step::Op(Op::SubDelete { name: "s2".into() })),
        3 => Just(Step::Fire),
        2 => (1i64..15).prop_map(Step::Tick),
        1 => Just(Step::Reopen),
    ]
}

/// Results without the parts that legitimately differ (none should).
fn res(r: &Result<OpResult, Error>) -> String {
    format!("{r:?}")
}

fn check_same(m: &ShardView, f: &ShardView, now: Nanos) -> Result<(), TestCaseError> {
    prop_assert_eq!(m.rev(), f.rev());
    prop_assert_eq!(m.stats(), f.stats());
    prop_assert_eq!(m.first_due(), f.first_due());
    let keys = m.keys("", None, 100).items;
    prop_assert_eq!(&keys, &f.keys("", None, 100).items);
    for p in ["c/", "c/d", "b", "zz"] {
        prop_assert_eq!(m.keys(p, None, 1), f.keys(p, None, 1));
        prop_assert_eq!(m.keys("", Some(p), 2), f.keys("", Some(p), 2));
    }
    for k in &keys {
        prop_assert_eq!(m.get(k), f.get(k), "{}", k);
        for reverse in [false, true] {
            let q = HistoryQuery {
                limit: 2,
                reverse,
                ..HistoryQuery::default()
            };
            prop_assert_eq!(m.history(k, &q), f.history(k, &q));
        }
    }
    prop_assert!(f.get("missing").is_none());
    let (mut cm, mut cf) = (None, None);
    loop {
        let a = view_range(m, cm.clone());
        let b = view_range(f, cf.clone());
        prop_assert_eq!(&a, &b);
        if a.next.is_none() {
            break;
        }
        (cm, cf) = (a.next, b.next);
    }
    prop_assert_eq!(m.next_due(50), f.next_due(50));
    prop_assert_eq!(due(m, now), due(f, now));
    let ev = |v: &ShardView| {
        v.events()
            .after((0, 0))
            .map(|e| (**e).clone())
            .collect::<Vec<_>>()
    };
    prop_assert_eq!(ev(m), ev(f));
    prop_assert_eq!(m.events().trimmed(), f.events().trimmed());
    prop_assert_eq!(m.subs(), f.subs());
    Ok(())
}

fn view_range(
    v: &ShardView,
    after: Option<kivy_time_core::RangeCursor>,
) -> kivy_time_core::Page<(kivy_time_core::Key, kivy_time_core::Entry), kivy_time_core::RangeCursor>
{
    let db_view = kivy_time_core::View::from_shards(vec![v.clone()]);
    db_view.range(TimeRange::ALL, after, 3)
}

fn due(v: &ShardView, now: Nanos) -> Vec<(kivy_time_core::Key, Nanos, u32)> {
    v.next_due(1000)
        .into_iter()
        .filter(|(_, e)| e.time <= now)
        .map(|(k, e)| (k, e.time, e.seq))
        .collect()
}

proptest! {
    #[test]
    fn fjall_matches_memory(steps in prop::collection::vec(step(), 1..50)) {
        let dir = tempfile::tempdir().unwrap();
        let limits = Limits { event_window_ns: 20, event_max: 6, ..Limits::default() };
        let mut db = FjallStore::open_db(dir.path()).unwrap();
        let mut f = FjallStore::open(&db, 0, limits).unwrap().0;
        let mut m = MemoryEngine::new(limits);
        let mut now = Nanos(10);
        for s in steps {
            let op = match s {
                Step::Op(op) => op,
                Step::Tick(d) => { now = Nanos(now.0 + d); continue }
                Step::Reopen => {
                    drop(f);
                    drop(db);
                    db = FjallStore::open_db(dir.path()).unwrap();
                    f = FjallStore::open(&db, 0, limits).unwrap().0;
                    check_same(&ShardView::Mem(m.reader().load_full()), &f.view(), now)?;
                    continue;
                }
                Step::Fire => {
                    let items = due(&ShardView::Mem(m.reader().load_full()), now);
                    Op::Fire { items, catch_up: None, at: now }
                }
            };
            let (mut rm, mut rf) = (Vec::new(), Vec::new());
            m.apply(&mut vec![op.clone()], now, &mut rm);
            f.apply(&mut vec![op.clone()], now, &mut rf);
            prop_assert_eq!(res(&rm[0]), res(&rf[0]), "{:?}", op);
            check_same(&ShardView::Mem(m.reader().load_full()), &f.view(), now)?;
        }
    }
}

/// Many ops in one batch commit as one `WriteBatch`, keys created and
/// deleted inside it included.
#[test]
fn one_batch_many_ops() {
    let dir = tempfile::tempdir().unwrap();
    let db = FjallStore::open_db(dir.path()).unwrap();
    let mut f = FjallStore::open(&db, 0, Limits::default()).unwrap().0;
    let mut m = MemoryEngine::new(Limits::default());
    let k = |s: &str| Arc::<str>::from(s);
    let mut ops: Vec<Op> = (0..500)
        .map(|i| Op::Set {
            key: k(&format!("k{}", i % 37)),
            time: Nanos(i),
            value: Value::Int(i),
            fire: true,
            mode: Some(Mode::HISTORY),
        })
        .collect();
    ops.push(Op::Del { key: k("k3") });
    ops.push(Op::Set {
        key: k("k3"),
        time: Nanos(1),
        value: Value::None,
        fire: false,
        mode: None,
    });
    let (mut rm, mut rf) = (Vec::new(), Vec::new());
    m.apply(&mut ops.clone(), Nanos(0), &mut rm);
    f.apply(&mut ops, Nanos(0), &mut rf);
    assert_eq!(format!("{rm:?}"), format!("{rf:?}"));
    check_same(&ShardView::Mem(m.reader().load_full()), &f.view(), Nanos(0)).unwrap();
}

/// `cargo test --release -p kivy-time-core --test fjall bench -- --ignored --nocapture`
#[test]
#[ignore = "benchmark"]
fn bench_db_writes() {
    use kivy_time_core::{Db, DbConfig, DurabilityMode, Engine};
    for engine in [Engine::Memory, Engine::Fjall] {
        let dir = tempfile::tempdir().unwrap();
        let mut cfg = DbConfig::default();
        cfg.store.engine = engine;
        let (db, _) = Db::open(dir.path(), 4, &cfg).unwrap();
        let (n, batch) = (400_000u32, 1000u32);
        let t = std::time::Instant::now();
        for b in 0..n / batch {
            let ops = (0..batch)
                .map(|i| Op::Set {
                    key: format!("k{}", (b * batch + i) % 100_000).into(),
                    time: Nanos(i64::from(b * batch + i)),
                    value: Value::Str("x".repeat(100).into()),
                    fire: true,
                    mode: None,
                })
                .collect();
            for r in db.submit_blocking(ops, DurabilityMode::Async) {
                r.unwrap();
            }
        }
        let s = t.elapsed();
        eprintln!(
            "{engine:?}: {n} sets in {s:?}: {:.0} ops/s",
            f64::from(n) / s.as_secs_f64()
        );
    }
}
