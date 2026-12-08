//! On-disk format compatibility: every build must open the data directories
//! of earlier formats (`tests/fixtures/v<N>/`), and refuse newer ones.
//!
//! Regenerate a fixture only when adding a new format version:
//! `cargo test -p kivy-time-core --test format make_fixture -- --ignored`

use std::path::Path;
use std::sync::Arc;

use kivy_time_core::schedule::{CatchUp, Limits, ScheduleSpec};
use kivy_time_core::time::Nanos;
use kivy_time_core::{
    Db, DbConfig, DurabilityMode, Filter, Mode, Op, StoreConfig, SubConfig, Value,
};

const T0: i64 = 4_000_000_000_000_000_000;

fn cfg() -> DbConfig {
    DbConfig {
        store: StoreConfig {
            segment_bytes: 16 << 10,
            vlog_threshold: 64,
            ..StoreConfig::default()
        },
        ..DbConfig::default()
    }
}

fn set(k: &str, t: i64, value: Value) -> Op {
    Op::Set {
        key: Arc::from(k),
        time: Nanos(T0 + t),
        value,
        fire: true,
        mode: None,
    }
}

fn fixture() -> std::path::PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/v1")
}

fn copy_dir(from: &Path, to: &Path) {
    std::fs::create_dir_all(to).unwrap();
    for e in std::fs::read_dir(from).unwrap() {
        let e = e.unwrap();
        let dst = to.join(e.file_name());
        if e.file_type().unwrap().is_dir() {
            copy_dir(&e.path(), &dst);
        } else {
            std::fs::copy(e.path(), dst).unwrap();
        }
    }
}

#[test]
#[ignore = "writes tests/fixtures/v1"]
fn make_fixture() {
    let dir = fixture();
    let _ = std::fs::remove_dir_all(&dir);
    let rt = tokio::runtime::Runtime::new().unwrap();
    let (db, _) = Db::open(&dir, 2, &cfg()).unwrap();
    let w = |ops: Vec<Op>| {
        let r = db.submit_blocking(ops, DurabilityMode::Group);
        assert!(r.iter().all(Result::is_ok), "{r:?}");
    };
    w(vec![
        set("s", 1, Value::str("single")),
        set("big", 2, Value::str(&"x".repeat(200))),
        set("bytes", 3, Value::Bytes(vec![0, 1, 255].into())),
        Op::Append {
            key: Arc::from("h"),
            time: Nanos(T0 + 10),
            value: Value::Int(1),
            fire: true,
        },
        Op::Append {
            key: Arc::from("h"),
            time: Nanos(T0 + 20),
            value: Value::Float(2.5),
            fire: true,
        },
        Op::Repeat {
            key: Arc::from("r"),
            value: Value::str("tick"),
            mode: Some(Mode::History {
                max_entries: Some(5),
                max_age_ns: None,
            }),
            spec: ScheduleSpec::parse("every 1h", "UTC").unwrap(),
            limits: Limits {
                until: None,
                count: Some(3),
            },
            catch_up: CatchUp::All,
            start: Some(Nanos(T0 + 100)),
        },
    ]);
    let sub = SubConfig {
        filter: Filter::Prefix("".into()),
        ..SubConfig::default()
    };
    rt.block_on(db.sub_create("jobs", sub)).unwrap();
    // "big" moves to the value log in the snapshot; later writes stay in the WAL.
    rt.block_on(db.snapshot()).unwrap();
    w(vec![
        set("after", 30, Value::Int(42)),
        Op::Del {
            key: Arc::from("s"),
        },
    ]);
}

#[test]
fn v1_fixture_opens() {
    let t = tempfile::tempdir().unwrap();
    copy_dir(&fixture(), t.path());
    let (db, reports) = Db::open(t.path(), 0, &cfg()).unwrap();
    assert_eq!(reports.len(), 2);
    let v = db.view();
    assert!(v.get("s").is_none(), "deleted in the WAL");
    assert_eq!(v.get("after").unwrap().latest().value, Value::Int(42));
    assert_eq!(
        v.get("big").unwrap().latest().value,
        Value::str(&"x".repeat(200))
    );
    assert_eq!(
        v.get("bytes").unwrap().latest().value,
        Value::Bytes(vec![0, 1, 255].into())
    );
    let h: Vec<Value> = v
        .get("h")
        .unwrap()
        .iter()
        .map(|e| e.value.clone())
        .collect();
    assert_eq!(h, [Value::Int(1), Value::Float(2.5)]);
    let r = v.get("r").unwrap();
    let sched = r.sched.as_ref().unwrap();
    assert_eq!(
        (sched.spec.text(), sched.limits.count, sched.catch_up),
        ("every 1h", Some(3), CatchUp::All)
    );
    let subs: usize = (0..2).map(|s| v.shard(s).subs().len()).sum();
    assert_eq!(subs, 2, "the subscription exists on each shard");
    assert!(
        reports.iter().any(|r| r.replayed > 0),
        "the WAL was replayed"
    );
}

#[test]
fn newer_formats_are_refused() {
    let t = tempfile::tempdir().unwrap();
    copy_dir(&fixture(), t.path());
    let m = t.path().join("MANIFEST");
    let j = std::fs::read_to_string(&m).unwrap();
    let j2 = j.replace("\"format_version\": 1", "\"format_version\": 2");
    assert_ne!(j, j2);
    std::fs::write(&m, j2).unwrap();
    let e = Db::open(t.path(), 0, &cfg()).unwrap_err();
    assert!(e.to_string().contains("newer than this version"), "{e}");
}
