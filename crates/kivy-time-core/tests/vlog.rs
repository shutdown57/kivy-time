//! The value log: large values move out of RAM at snapshot time, reads see
//! the same values, sparse segments are collected, recovery keeps pointers.

use std::sync::Arc;

use kivy_time_core::time::Nanos;
use kivy_time_core::{
    Check, Cond, DataDir, Entry, Error, Op, OpResult, ShardView, Store, StoreConfig, Value,
};

const NOW: Nanos = Nanos(1_000);

fn cfg() -> StoreConfig {
    StoreConfig {
        vlog_threshold: 100,
        snapshots_keep: 2,
        ..StoreConfig::default()
    }
}

fn big(i: u64) -> Value {
    Value::str(&format!("{i:0>500}"))
}

fn set(key: &str, t: i64, value: Value) -> Op {
    Op::Set {
        key: Arc::from(key),
        time: Nanos(t),
        value,
        fire: true,
        mode: None,
    }
}

fn apply(s: &mut Store, ops: Vec<Op>) -> Vec<Result<OpResult, Error>> {
    let mut r = Vec::new();
    s.apply(&mut ops.clone(), NOW, &mut r);
    r
}

/// The raw (unresolved) value of `key` in the writer's published snapshot.
fn raw(s: &Store, key: &str) -> Value {
    s.reader().load().get(key).unwrap().latest().value.clone()
}

/// What reads return.
fn read(s: &Store, key: &str) -> Entry {
    ShardView::Mem(s.reader().load_full())
        .get(key)
        .unwrap()
        .latest()
        .clone()
}

fn segments(dir: &std::path::Path) -> Vec<String> {
    let mut v: Vec<String> = std::fs::read_dir(dir.join("shard-0/vlog"))
        .unwrap()
        .map(|e| e.unwrap().file_name().into_string().unwrap())
        .collect();
    v.sort();
    v
}

#[test]
fn large_values_move_and_survive_reopen() {
    let t = tempfile::tempdir().unwrap();
    let dd = DataDir::open(t.path(), 1).unwrap();
    let (mut s, _) = Store::open(&dd, 0, cfg()).unwrap();
    apply(
        &mut s,
        vec![set("big", 5, big(1)), set("small", 5, Value::str("s"))],
    );
    assert!(matches!(raw(&s, "big"), Value::Str(_)));
    s.snapshot_now().unwrap();
    assert!(
        matches!(raw(&s, "big"), Value::Ref(_)),
        "moved after the snapshot"
    );
    assert!(
        matches!(raw(&s, "small"), Value::Str(_)),
        "small stays inline"
    );
    assert_eq!(read(&s, "big").value, big(1));
    assert_eq!(segments(t.path()).len(), 1);
    // Written after the snapshot: inline, in the WAL.
    apply(&mut s, vec![set("later", 5, big(2))]);
    drop(s);
    drop(dd);

    let dd = DataDir::open(t.path(), 1).unwrap();
    let (s, r) = Store::open(&dd, 0, cfg()).unwrap();
    assert!(r.snapshot_rev.is_some());
    assert!(
        matches!(raw(&s, "big"), Value::Ref(_)),
        "the snapshot holds the pointer"
    );
    assert!(
        matches!(raw(&s, "later"), Value::Str(_)),
        "replayed from the WAL"
    );
    assert_eq!(read(&s, "big").value, big(1));
    assert_eq!(read(&s, "later").value, big(2));
}

#[test]
fn moved_values_fire_and_compare() {
    let t = tempfile::tempdir().unwrap();
    let dd = DataDir::open(t.path(), 1).unwrap();
    let (mut s, _) = Store::open(&dd, 0, cfg()).unwrap();
    apply(&mut s, vec![set("k", 2_000, big(7))]);
    s.snapshot_now().unwrap();
    assert!(matches!(raw(&s, "k"), Value::Ref(_)));
    // A txn condition on the value compares content.
    let r = apply(
        &mut s,
        vec![Op::Txn {
            conds: vec![Cond {
                key: Arc::from("k"),
                check: Check::Value(big(7)),
            }],
            ops: vec![set("other", 1, Value::Int(1))],
        }],
    );
    assert!(r[0].is_ok(), "{r:?}");
    let mut res = Vec::new();
    s.apply(
        &mut vec![Op::Fire {
            items: vec![(Arc::from("k"), Nanos(2_000), 0)],
            catch_up: None,
            at: Nanos(2_000),
        }],
        Nanos(2_000),
        &mut res,
    );
    let Ok(OpResult::Fired { events, .. }) = &res[0] else {
        panic!("{res:?}")
    };
    assert_eq!(
        events[0].value,
        big(7),
        "events carry the value, not a pointer"
    );
    assert!(matches!(events[0].value, Value::Str(_)));
}

#[test]
fn sparse_segments_are_collected() {
    let t = tempfile::tempdir().unwrap();
    let dd = DataDir::open(t.path(), 1).unwrap();
    let (mut s, _) = Store::open(&dd, 0, cfg()).unwrap();
    let keys: Vec<String> = (0..10).map(|i| format!("k{i}")).collect();
    apply(&mut s, keys.iter().map(|k| set(k, 5, big(1))).collect());
    s.snapshot_now().unwrap();
    let first = segments(t.path());
    assert_eq!(first.len(), 1);
    // Replace 8 of 10: the first segment is 20% live.
    apply(
        &mut s,
        keys[..8].iter().map(|k| set(k, 5, big(2))).collect(),
    );
    s.snapshot_now().unwrap();
    // The two live values were copied forward; the old segment is still
    // referenced by the older retained snapshot.
    assert!(segments(t.path()).contains(&first[0]));
    for k in &keys[8..] {
        let Value::Ref(r) = raw(&s, k) else { panic!() };
        assert_ne!(
            format!("{:020}.vlog", r.loc.seg),
            first[0],
            "{k} moved forward"
        );
    }
    // Two more snapshots: no kept snapshot references it any more.
    apply(&mut s, vec![set("x", 5, Value::Int(1))]);
    s.snapshot_now().unwrap();
    apply(&mut s, vec![set("y", 5, Value::Int(1))]);
    s.snapshot_now().unwrap();
    assert!(
        !segments(t.path()).contains(&first[0]),
        "{:?}",
        segments(t.path())
    );
    for (i, k) in keys.iter().enumerate() {
        assert_eq!(read(&s, k).value, big(if i < 8 { 2 } else { 1 }), "{k}");
    }
    drop(s);
    drop(dd);
    let dd = DataDir::open(t.path(), 1).unwrap();
    let (s, _) = Store::open(&dd, 0, cfg()).unwrap();
    for (i, k) in keys.iter().enumerate() {
        assert_eq!(read(&s, k).value, big(if i < 8 { 2 } else { 1 }), "{k}");
    }
    // verify wants a stopped store: this one prepares its spare segment in
    // the background, and verify must not see it half-created.
    drop(s);
    let report = kivy_time_core::store::verify(&dd).unwrap();
    assert!(report.iter().all(|l| !l.starts_with("WARN")), "{report:#?}");
}
