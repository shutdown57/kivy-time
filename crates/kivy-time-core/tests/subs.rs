//! Retained events, watch resume, and durable subscriptions.

use std::collections::HashMap;
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant};

use kivy_time_core::time::Nanos;
use kivy_time_core::{
    Cursor, Db, DbConfig, Deliver, Delivery, DlqAction, DurabilityMode, Event, EventId, Filter,
    Limits, Op, Overflow, SchedulerConfig, SubConfig, Value,
};

const MS: i64 = 1_000_000;

/// `KIVY_TIME_TEST_ENGINE=fjall` runs these tests on the fjall engine.
fn engine() -> kivy_time_core::Engine {
    if std::env::var("KIVY_TIME_TEST_ENGINE").as_deref() == Ok("fjall") {
        kivy_time_core::Engine::Fjall
    } else {
        kivy_time_core::Engine::Memory
    }
}

fn open(dir: &Path, limits: Limits) -> Db {
    let mut cfg = DbConfig {
        scheduler: Some(SchedulerConfig::default()),
        ..DbConfig::default()
    };
    cfg.store.limits = limits;
    cfg.store.engine = engine();
    cfg.store.segment_bytes = 1 << 20; // no 64 MiB zero-fill per test
    Db::open(dir, 1, &cfg).unwrap().0
}

/// Writes `keys` due in 2 ms and waits until they fired and are durable.
async fn fire(db: &Db, keys: &[&str]) {
    let t = Nanos::now().0 + 2 * MS;
    let ops = keys
        .iter()
        .map(|k| Op::Set {
            key: Arc::from(*k),
            time: Nanos(t),
            value: Value::Int(1),
            fire: true,
            mode: None,
        })
        .collect();
    let r = db.submit(ops, DurabilityMode::Group).await;
    assert!(r.iter().all(Result::is_ok), "{r:?}");
    let end = Instant::now() + Duration::from_secs(5);
    loop {
        let v = db.view();
        let fired = keys
            .iter()
            .all(|k| v.get(k).unwrap().latest().state != kivy_time_core::EntryState::Pending);
        let last = v.shard(0).events().last().0;
        if fired && db.durability(0).durable_rev() >= last {
            return;
        }
        assert!(Instant::now() < end, "events did not fire");
        tokio::time::sleep(Duration::from_millis(1)).await;
    }
}

fn keys(evs: &[Arc<Event>]) -> Vec<String> {
    evs.iter()
        .map(|e| format!("{}#{}", e.key, e.delivery_count))
        .collect()
}

fn cfg(ack_wait_ms: u64) -> SubConfig {
    SubConfig {
        ack_wait: Duration::from_millis(ack_wait_ms),
        ..SubConfig::default()
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn watch_resume_and_reset() {
    let dir = tempfile::tempdir().unwrap();
    let db = open(
        dir.path(),
        Limits {
            event_max: 3,
            ..Limits::default()
        },
    );
    fire(&db, &["a"]).await;
    fire(&db, &["b"]).await;
    let mut seen = Cursor::default();
    let first = db
        .view()
        .shard(0)
        .events()
        .after((0, 0))
        .next()
        .unwrap()
        .clone();
    seen.advance(&first);
    fire(&db, &["c"]).await;

    let mut w = db.watch(Filter::Prefix("".into()), 16, Overflow::Disconnect, &seen);
    fire(&db, &["d"]).await; // live, after the replay
    // Routing to watchers runs after publish: wait for the live event.
    let mut got = Vec::new();
    let end = Instant::now() + Duration::from_secs(5);
    while got.len() < 3 && Instant::now() < end {
        match w.try_recv() {
            Some(d) => got.push(d),
            None => tokio::time::sleep(Duration::from_millis(1)).await,
        }
    }
    got.extend(std::iter::from_fn(|| w.try_recv()));
    let names: Vec<String> = got
        .iter()
        .map(|d| match d {
            Delivery::Event(e) => e.key.to_string(),
            other => format!("{other:?}"),
        })
        .collect();
    assert_eq!(names, ["b", "c", "d"], "replayed then live, no duplicates");

    // Only 3 events are retained now (b, c, d): resuming from the start resets.
    let mut w = db.watch(
        Filter::Prefix("".into()),
        16,
        Overflow::Disconnect,
        &Cursor::default(),
    );
    assert_eq!(w.try_recv(), Some(Delivery::Reset { shard: 0 }));
    let rest: Vec<_> = std::iter::from_fn(|| w.try_recv()).collect();
    assert_eq!(rest.len(), 3);
}

#[tokio::test(flavor = "multi_thread")]
async fn ack_redeliver_dlq() {
    let dir = tempfile::tempdir().unwrap();
    let db = open(dir.path(), Limits::default());
    let c = SubConfig {
        max_deliveries: 2,
        ..cfg(300)
    };
    db.sub_create("s", c.clone()).await.unwrap();
    db.sub_create("s", c).await.unwrap(); // same config: fine
    assert!(db.sub_create("s", cfg(301)).await.is_err());
    fire(&db, &["a", "b", "c"]).await;

    let got = db.fetch("s", "w1", 10).await.unwrap();
    assert_eq!(keys(&got), ["a#1", "b#1", "c#1"]);
    assert!(db.ack("s", got[0].id).await.unwrap());
    assert!(!db.ack("s", got[0].id).await.unwrap(), "acked once only");
    assert!(
        db.fetch("s", "w1", 10).await.unwrap().is_empty(),
        "rest still in flight"
    );

    tokio::time::sleep(Duration::from_millis(400)).await;
    let again = db.fetch("s", "w2", 10).await.unwrap();
    assert_eq!(keys(&again), ["b#2", "c#2"]);
    assert!(db.ack("s", again[0].id).await.unwrap());

    // c reached max_deliveries: it goes to the DLQ instead of a third delivery.
    tokio::time::sleep(Duration::from_millis(400)).await;
    assert!(db.fetch("s", "w2", 10).await.unwrap().is_empty());
    let dead = db.dlq("s");
    assert_eq!(dead.iter().map(|e| &*e.key).collect::<Vec<_>>(), ["c"]);
    assert_eq!(db.sub_info("s").dlq, 1);

    // Replay: delivered again, then acked.
    assert_eq!(
        db.dlq_apply("s", &[dead[0].id], DlqAction::Replay)
            .await
            .unwrap(),
        1
    );
    let r = db.fetch("s", "w3", 10).await.unwrap();
    assert_eq!(keys(&r), ["c#1"]);
    assert!(db.ack("s", r[0].id).await.unwrap());
    let info = db.sub_info("s");
    assert_eq!((info.pending, info.inflight, info.dlq), (0, 0, 0));
    assert_eq!(
        db.view().shard(0).subs()["s"].floor,
        r[0].pos(),
        "floor moved past everything"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn nack_claim_ordering() {
    let dir = tempfile::tempdir().unwrap();
    let db = open(dir.path(), Limits::default());
    let c = SubConfig {
        ordered_per_key: true,
        backoff: vec![Duration::from_millis(20)],
        ..cfg(60_000)
    };
    db.sub_create("o", c).await.unwrap();
    fire(&db, &["k"]).await;
    fire(&db, &["k", "j"]).await;

    // One in flight per key: the second k waits behind the first.
    let got = db.fetch("o", "w1", 10).await.unwrap();
    assert_eq!(
        keys(&got),
        ["k#1"],
        "nothing later from the shard while k is busy"
    );

    // Nack without a delay: the backoff (20 ms) applies.
    assert!(db.nack("o", got[0].id, None));
    assert!(db.fetch("o", "w1", 10).await.unwrap().is_empty());
    tokio::time::sleep(Duration::from_millis(30)).await;
    let got = db.fetch("o", "w1", 10).await.unwrap();
    assert_eq!(keys(&got), ["k#2"]);

    // w1 goes quiet; w2 claims it after 10 ms idle.
    assert!(db.claim("o", "w2", Duration::from_secs(60), 10).is_empty());
    tokio::time::sleep(Duration::from_millis(15)).await;
    let claimed = db.claim("o", "w2", Duration::from_millis(10), 10);
    assert_eq!(keys(&claimed), ["k#3"]);
    assert!(db.ack("o", claimed[0].id).await.unwrap());
    assert_eq!(
        keys(&db.fetch("o", "w1", 10).await.unwrap()),
        ["k#1", "j#1"]
    );
    assert!(!db.nack(
        "o",
        EventId {
            shard: 0,
            rev: 999,
            idx: 0
        },
        None
    ));
}

#[tokio::test(flavor = "multi_thread")]
async fn restart_redelivers_unacked_and_keeps_events() {
    let dir = tempfile::tempdir().unwrap();
    // A zero window: events stay only while the subscription needs them.
    let lim = Limits {
        event_window_ns: 0,
        ..Limits::default()
    };
    let ids = {
        let db = open(dir.path(), lim);
        db.sub_create("s", cfg(60_000)).await.unwrap();
        fire(&db, &["a", "b", "c", "d"]).await;
        let got = db.fetch("s", "w", 10).await.unwrap();
        assert_eq!(got.len(), 4);
        assert!(db.ack("s", got[0].id).await.unwrap());
        assert!(db.ack("s", got[2].id).await.unwrap());
        got.iter().map(|e| e.id).collect::<Vec<_>>()
    };
    let db = open(dir.path(), lim);
    assert_eq!(db.subs().len(), 1);
    let got = db.fetch("s", "w", 10).await.unwrap();
    assert_eq!(
        keys(&got),
        ["b#1", "d#1"],
        "unacked ones come back after a restart"
    );
    assert!(
        !db.ack("s", ids[0]).await.unwrap(),
        "still acked exactly once"
    );
    for e in &got {
        assert!(db.ack("s", e.id).await.unwrap());
    }
    // Everything acked: the next fire trims them all (window 0).
    fire(&db, &["e"]).await;
    let v = db.view();
    assert!(v.shard(0).events().after((0, 0)).all(|e| &*e.key == "e"));
    db.sub_delete("s").await.unwrap();
    assert!(db.fetch("s", "w", 1).await.is_err());
}

#[tokio::test(flavor = "multi_thread")]
async fn deliver_new_and_filters() {
    let dir = tempfile::tempdir().unwrap();
    let db = open(dir.path(), Limits::default());
    fire(&db, &["old"]).await;
    db.sub_create(
        "new",
        SubConfig {
            deliver: Deliver::New,
            ..cfg(60_000)
        },
    )
    .await
    .unwrap();
    db.sub_create("all", cfg(60_000)).await.unwrap();
    let only_x = SubConfig {
        filter: Filter::Prefix("x/".into()),
        ..cfg(60_000)
    };
    db.sub_create("x", only_x).await.unwrap();
    fire(&db, &["x/1", "y"]).await;
    assert_eq!(
        keys(&db.fetch("new", "w", 10).await.unwrap()),
        ["x/1#1", "y#1"]
    );
    assert_eq!(
        keys(&db.fetch("all", "w", 10).await.unwrap()),
        ["old#1", "x/1#1", "y#1"]
    );
    assert_eq!(keys(&db.fetch("x", "w", 10).await.unwrap()), ["x/1#1"]);
}

/// Stand-in for a stateright model: random fetch / ack / nack / claim /
/// wait / restart, then drain. Every event ends acked exactly once or
/// dead-lettered, and no ack succeeds twice.
#[tokio::test(flavor = "multi_thread")]
async fn random_ack_nack_claim_restart() {
    let mut x = 0x2545_f491_4f6c_dd1du64;
    let mut rnd = |n: usize| {
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        usize::try_from(x % n as u64).unwrap()
    };
    for round in 0..12 {
        let dir = tempfile::tempdir().unwrap();
        let mut db = open(dir.path(), Limits::default());
        let c = SubConfig {
            max_deliveries: 3,
            ordered_per_key: round % 2 == 0,
            backoff: vec![Duration::from_millis(1)],
            ..cfg(5)
        };
        db.sub_create("s", c).await.unwrap();
        let names: Vec<String> = (0..12).map(|i| format!("k{}", i % 5)).collect();
        for chunk in names.chunks(4) {
            // Same-key entries in one Fire op would overwrite each other: one per write.
            for k in chunk {
                fire(&db, &[k]).await;
            }
        }
        let total = db.view().shard(0).events().len();
        let mut acked: HashMap<EventId, u32> = HashMap::new();
        let mut held: Vec<EventId> = Vec::new();
        for _ in 0..60 {
            match rnd(6) {
                0 | 1 => held.extend(
                    db.fetch("s", &format!("c{}", rnd(3)), 1 + rnd(4))
                        .await
                        .unwrap()
                        .iter()
                        .map(|e| e.id),
                ),
                2 if !held.is_empty() => {
                    let id = held.swap_remove(rnd(held.len()));
                    if db.ack("s", id).await.unwrap() {
                        *acked.entry(id).or_default() += 1;
                    }
                }
                3 if !held.is_empty() => {
                    let _ = db.nack("s", held[rnd(held.len())], Some(Duration::ZERO));
                }
                4 => held.extend(
                    db.claim("s", "c9", Duration::from_millis(2), 2)
                        .iter()
                        .map(|e| e.id),
                ),
                5 if rnd(8) == 0 => {
                    drop(db);
                    db = open(dir.path(), Limits::default());
                    held.clear();
                }
                _ => tokio::time::sleep(Duration::from_millis(2)).await,
            }
        }
        // Drain: ack everything that is still delivered.
        let end = Instant::now() + Duration::from_secs(10);
        loop {
            let got = db.fetch("s", "drain", 100).await.unwrap();
            for e in &got {
                if db.ack("s", e.id).await.unwrap() {
                    *acked.entry(e.id).or_default() += 1;
                }
            }
            let info = db.sub_info("s");
            if got.is_empty() && info.pending == 0 && info.inflight == 0 {
                break;
            }
            assert!(Instant::now() < end, "round {round}: no progress: {info:?}");
            tokio::time::sleep(Duration::from_millis(6)).await;
        }
        assert!(
            acked.values().all(|n| *n == 1),
            "round {round}: an ack succeeded twice"
        );
        let dead = db.dlq("s").len();
        assert_eq!(
            acked.len() + dead,
            total,
            "round {round}: every event acked or dead-lettered"
        );
    }
}

/// Retained events and subscription state come back from a snapshot.
#[test]
fn snapshot_roundtrip() {
    use kivy_time_core::{DataDir, Store, StoreConfig};
    let dir = tempfile::tempdir().unwrap();
    let k = |s: &str| -> kivy_time_core::Key { Arc::from(s) };
    let state = |s: &Store| {
        let snap = s.reader().load_full();
        format!("{:?} {:?}", snap.events(), snap.subs())
    };
    let before = {
        let dd = DataDir::open(dir.path(), 1).unwrap();
        let (mut s, _) = Store::open(&dd, 0, StoreConfig::default()).unwrap();
        let set = |key: &str| Op::Set {
            key: k(key),
            time: Nanos(10),
            value: Value::Int(1),
            fire: true,
            mode: None,
        };
        let mut out = Vec::new();
        let sub = SubConfig {
            filter: Filter::Key(k("b")),
            deliver: Deliver::From(Nanos(5)),
            ..SubConfig::default()
        };
        let mut ops = vec![
            set("a"),
            set("b"),
            set("c"),
            Op::SubCreate {
                name: k("s"),
                cfg: SubConfig::default(),
            },
            Op::SubCreate {
                name: k("t"),
                cfg: sub,
            },
            Op::Fire {
                items: vec![
                    (k("a"), Nanos(10), 0),
                    (k("b"), Nanos(10), 0),
                    (k("c"), Nanos(10), 0),
                ],
                catch_up: None,
                at: Nanos(20),
            },
        ];
        let rev = s.apply(&mut ops, Nanos(1), &mut out);
        s.durability().wait(rev).unwrap();
        let fired = s.reader().load().events().last();
        let mut ops = vec![
            Op::SubAck {
                name: k("s"),
                ids: vec![(fired.0, 1)],
            },
            Op::SubDlq {
                name: k("s"),
                ids: vec![(fired.0, 2)],
                action: DlqAction::Add,
            },
        ];
        let rev = s.apply(&mut ops, Nanos(30), &mut out);
        s.durability().wait(rev).unwrap();
        assert!(out.iter().all(Result::is_ok), "{out:?}");
        s.snapshot_now().unwrap();
        state(&s)
    };
    let dd = DataDir::open(dir.path(), 1).unwrap();
    let (s, report) = Store::open(&dd, 0, StoreConfig::default()).unwrap();
    assert!(report.snapshot_rev.is_some());
    assert_eq!(state(&s), before);
    assert!(
        before.contains("dlq: {(") && before.contains("acked: {("),
        "{before}"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn reshard_keeps_subscriptions() {
    if engine() == kivy_time_core::Engine::Fjall {
        return; // reshard is memory-engine only
    }
    let dir = tempfile::tempdir().unwrap();
    {
        let db = open(dir.path(), Limits::default());
        db.sub_create("s", cfg(1234)).await.unwrap();
        fire(&db, &["a"]).await;
    }
    kivy_time_core::reshard(dir.path(), 3, &kivy_time_core::StoreConfig::default()).unwrap();
    let (db, _) = Db::open(dir.path(), 0, &DbConfig::default()).unwrap();
    let v = db.view();
    for i in 0..3 {
        let st = &v.shard(i).subs()["s"];
        assert_eq!(st.cfg, cfg(1234));
        assert!(v.shard(i).events().is_empty(), "the event log starts over");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn sweep_trims_events_without_a_fire() {
    let dir = tempfile::tempdir().unwrap();
    let lim = Limits {
        event_window_ns: 0,
        ..Limits::default()
    };
    let count = |db: &Db| db.view().shard(0).events().after((0, 0)).count();
    {
        let db = open(dir.path(), lim);
        db.sub_create("s", cfg(60_000)).await.unwrap();
        fire(&db, &["a", "b"]).await;
        for e in db.fetch("s", "w", 10).await.unwrap() {
            assert!(db.ack("s", e.id).await.unwrap());
        }
        assert_eq!(count(&db), 2, "acked, but nothing fired since");
        let r = db
            .submit_to(0, vec![Op::RetentionSweep], DurabilityMode::Group)
            .await;
        assert!(r[0].is_ok(), "{r:?}");
        assert_eq!(count(&db), 0, "the sweep trims them");
    }
    let db = open(dir.path(), lim);
    assert_eq!(count(&db), 0, "and the trim was logged");
}
