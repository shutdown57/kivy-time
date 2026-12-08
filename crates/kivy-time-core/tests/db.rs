use std::collections::BTreeSet;
use std::sync::Arc;

use kivy_time_core::time::{Nanos, TimeRange};
use kivy_time_core::{
    Check, Cond, Db, DbConfig, DurabilityMode, Entry, Error, Key, Limits, MemoryEngine, Op,
    OpResult, StoreConfig, Value,
};
use proptest::prelude::*;

/// Far in the future: entries stay `Pending` whatever the clock says.
const T0: i64 = 4_000_000_000_000_000_000;

/// `KIVY_TIME_TEST_ENGINE=fjall` runs these tests on the fjall engine.
fn engine() -> kivy_time_core::Engine {
    if std::env::var("KIVY_TIME_TEST_ENGINE").as_deref() == Ok("fjall") {
        kivy_time_core::Engine::Fjall
    } else {
        kivy_time_core::Engine::Memory
    }
}

fn cfg() -> DbConfig {
    DbConfig {
        store: StoreConfig {
            segment_bytes: 64 << 10,
            engine: engine(),
            ..StoreConfig::default()
        },
        ..DbConfig::default()
    }
}

fn set(k: &str, t: i64, v: i64) -> Op {
    Op::Set {
        key: Arc::from(k),
        time: Nanos(T0 + t),
        value: Value::Int(v),
        fire: true,
        mode: None,
    }
}

#[test]
fn routes_writes_and_persists() {
    let d = tempfile::tempdir().unwrap();
    {
        let (db, reports) = Db::open(d.path(), 4, &cfg()).unwrap();
        assert_eq!(reports.len(), 4);
        let ops: Vec<Op> = (0..200).map(|i| set(&format!("k{i}"), i, i)).collect();
        let res = db.submit_blocking(ops, DurabilityMode::Group);
        assert!(res.iter().all(Result::is_ok));
        let v = db.view();
        assert_eq!(v.stats().keys, 200);
        assert!(
            (0..4).all(|s| v.shard(s).stats().keys > 20),
            "keys spread over shards"
        );
        assert_eq!(v.get("k7").unwrap().latest().value, Value::Int(7));
        // Async writes are durable once the Db is dropped (writers drain, flushers sync).
        let res = db.submit_blocking(vec![set("late", 1, 1)], DurabilityMode::Async);
        assert!(res[0].is_ok());
    }
    let (db, _) = Db::open(d.path(), 0, &cfg()).unwrap();
    assert_eq!(db.shards(), 4, "0 = keep the directory's shard count");
    let v = db.view();
    assert_eq!(v.stats().keys, 201);
    assert!(v.get("late").is_some());
}

#[test]
fn transactions_stay_in_one_shard() {
    let d = tempfile::tempdir().unwrap();
    let (db, _) = Db::open(d.path(), 8, &cfg()).unwrap();
    let (a, b) = (0..)
        .map(|i| (format!("a{i}"), format!("b{i}")))
        .find(|(a, b)| db.shard_for(a) != db.shard_for(b))
        .unwrap();
    let txn = |x: &str, y: &str| Op::Txn {
        conds: vec![Cond {
            key: Arc::from(x),
            check: Check::ModRev(0),
        }],
        ops: vec![set(x, 1, 1), set(y, 2, 2)],
    };
    let r = db.submit_blocking(vec![txn(&a, &b)], DurabilityMode::Group);
    assert!(
        matches!(&r[0], Err(Error::Unprocessable(m)) if m.starts_with("CROSS_SHARD")),
        "{r:?}"
    );
    let r = db.submit_blocking(vec![txn("user:{7}:a", "user:{7}:b")], DurabilityMode::Group);
    assert!(matches!(r[0], Ok(OpResult::Txn { .. })), "{r:?}");
    let r = db.submit_blocking(vec![Op::RetentionSweep], DurabilityMode::Group);
    assert!(matches!(r[0], Err(Error::InvalidArgument(_))));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn async_submit_from_many_tasks() {
    let d = tempfile::tempdir().unwrap();
    let (db, _) = Db::open(d.path(), 4, &cfg()).unwrap();
    let db = Arc::new(db);
    let mut hs = Vec::new();
    for t in 0..32 {
        let db = db.clone();
        hs.push(tokio::spawn(async move {
            for i in 0..50 {
                let r = db
                    .submit(vec![set(&format!("t{t}-{i}"), i, i)], DurabilityMode::Group)
                    .await;
                assert!(r[0].is_ok());
            }
        }));
    }
    for h in hs {
        h.await.unwrap();
    }
    assert_eq!(db.view().stats().keys, 32 * 50);
}

fn row((k, e): &(Key, Entry)) -> (Key, i64, u32, Value) {
    (k.clone(), e.time.0, e.seq, e.value.clone())
}

#[derive(Debug, Clone)]
enum W {
    Set(u8, i16),
    Append(u8, i16),
    Del(u8),
}

fn w() -> impl Strategy<Value = W> {
    prop_oneof![
        (0u8..40, 0i16..50).prop_map(|(k, t)| W::Set(k, t)),
        (0u8..40, 0i16..50).prop_map(|(k, t)| W::Append(k, t)),
        (0u8..40).prop_map(W::Del),
    ]
}

fn to_op(w: &W, i: usize) -> Op {
    let key = |k: u8| -> Key {
        Arc::from(format!(
            "{}key{k}",
            if k.is_multiple_of(3) { "p/" } else { "" }
        ))
    };
    let v = Value::Int(i64::try_from(i).unwrap());
    match *w {
        W::Set(k, t) => Op::Set {
            key: key(k),
            time: Nanos(T0 + i64::from(t)),
            value: v,
            fire: true,
            mode: None,
        },
        W::Append(k, t) => Op::Append {
            key: key(k),
            time: Nanos(T0 + i64::from(t)),
            value: v,
            fire: true,
        },
        W::Del(k) => Op::Del { key: key(k) },
    }
}

proptest! {
    #![proptest_config(ProptestConfig { cases: 48, ..ProptestConfig::default() })]

    /// Merged reads over shards equal one engine holding everything, and
    /// paging returns every entry exactly once.
    #[test]
    fn merged_reads_match_single_engine(ws in prop::collection::vec(w(), 1..150), shards in 1u16..6, page in 1usize..9) {
        let ops: Vec<Op> = ws.iter().enumerate().map(|(i, w)| to_op(w, i)).collect();
        let mut model = MemoryEngine::new(Limits::default());
        let mut res = Vec::new();
        // One op per batch in the model too, so append/history behave alike.
        for op in &ops {
            model.apply(&mut vec![op.clone()], Nanos::now(), &mut res);
        }
        let m = model.snapshot();

        let d = tempfile::tempdir().unwrap();
        let (db, _) = Db::open(d.path(), shards, &cfg()).unwrap();
        for op in &ops {
            // Appends on missing keys fail the same way in both.
            let _ = db.submit_blocking(vec![op.clone()], DurabilityMode::Async);
        }
        let v = db.view();
        let all = TimeRange { start: Nanos(T0), end: Nanos(T0 + 100) };

        let want: Vec<_> = m.range(all, None, usize::MAX).items.iter().map(row).collect();
        let mut got = Vec::new();
        let mut cur = None;
        loop {
            let p = v.range(all, cur, page);
            prop_assert!(p.items.len() <= page);
            got.extend(p.items.iter().map(row));
            match p.next { Some(c) => cur = Some(c), None => break }
        }
        prop_assert_eq!(&got, &want);

        let mut keys = Vec::new();
        let mut after: Option<Key> = None;
        loop {
            let p = v.keys("", after.as_deref(), page);
            keys.extend(p.items.iter().cloned());
            match p.next { Some(c) => after = Some(c), None => break }
        }
        prop_assert_eq!(&keys, &m.keys("", None, usize::MAX).items);
        prop_assert_eq!(keys.iter().collect::<BTreeSet<_>>().len(), keys.len());
        prop_assert_eq!(v.keys("p/", None, usize::MAX).items, m.keys("p/", None, usize::MAX).items);

        let due: Vec<_> = v.next_due(10).iter().map(row).collect();
        let mdue: Vec<_> = m.range(all, None, 10).items.iter().map(row).collect();
        prop_assert_eq!(due, mdue, "all entries are pending, so next_due = first of range");
        prop_assert_eq!(v.stats().entries, m.stats().entries);
    }
}

#[test]
fn load_replaces_validates_and_replays() {
    use kivy_time_core::entry::Entries;
    let d = tempfile::tempdir().unwrap();
    let e = |t: i64, seq: u32, v: i64| Entry {
        time: Nanos(T0 + t),
        seq,
        value: Value::Int(v),
        state: kivy_time_core::EntryState::Pending,
    };
    let ke = |mode, entries, next_seq| kivy_time_core::KeyEntry {
        id: 99,
        mode,
        entries,
        next_seq,
        create_rev: 99,
        mod_rev: 99,
        version: 99,
        created: Nanos(1),
        updated: Nanos(2),
        sched: None,
    };
    let hist = kivy_time_core::Mode::History {
        max_entries: None,
        max_age_ns: None,
    };
    let load = |ke| Op::Load {
        key: Arc::from("k"),
        ke: Box::new(ke),
    };
    {
        let (db, _) = Db::open(d.path(), 2, &cfg()).unwrap();
        let r = db.submit_blocking(vec![set("k", 50, 1)], DurabilityMode::Group);
        assert!(r[0].is_ok());
        let good = ke(
            hist,
            Entries::History(
                [e(10, 3, 7), e(20, 5, 8)]
                    .into_iter()
                    .map(|x| ((x.time, x.seq), x))
                    .collect(),
            ),
            6,
        );
        let bad = [
            ke(hist, Entries::Single(e(1, 0, 1)), 1),
            ke(kivy_time_core::Mode::Single, Entries::Single(e(1, 4, 1)), 4),
        ];
        let mut ops = vec![load(good)];
        ops.extend(bad.into_iter().map(load));
        let r = db.submit_blocking(ops, DurabilityMode::Group);
        assert!(r[0].is_ok(), "{r:?}");
        assert!(
            matches!(&r[1], Err(Error::InvalidArgument(m)) if m.contains("disagree")),
            "{r:?}"
        );
        assert!(
            matches!(&r[2], Err(Error::InvalidArgument(m)) if m.contains("next_seq")),
            "{r:?}"
        );
    }
    let (db, _) = Db::open(d.path(), 2, &cfg()).unwrap();
    let v = db.view();
    let k = v.get("k").unwrap();
    assert_eq!(
        k.iter().map(|x| x.seq).collect::<Vec<_>>(),
        [3, 5],
        "replayed from the WAL"
    );
    assert_eq!(
        (k.version, k.create_rev, k.next_seq, k.created),
        (2, 1, 6, Nanos(1))
    );
    // The old entry left the index, the loaded ones joined it.
    let due: Vec<i64> = v.next_due(10).iter().map(|(_, x)| x.time.0 - T0).collect();
    assert_eq!(due, [10, 20]);
}
