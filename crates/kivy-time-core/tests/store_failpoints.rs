//! `cargo test -p kivy-time-core --features failpoints --test store_failpoints`
#![cfg(feature = "failpoints")]

use std::sync::Arc;

use kivy_time_core::time::Nanos;
use kivy_time_core::{DataDir, Error, Op, Store, StoreConfig, Value};

fn set(i: i64) -> Op {
    Op::Set {
        key: Arc::from(format!("k{i}")),
        time: Nanos(i),
        value: Value::Int(i),
        fire: false,
        mode: None,
    }
}

fn apply(s: &mut Store, op: Op) -> (u64, Result<kivy_time_core::OpResult, Error>) {
    let mut out = Vec::new();
    let rev = s.apply(&mut vec![op], Nanos(1), &mut out);
    (rev, out.pop().unwrap())
}

// One test: the failpoint registry is global to the process.
#[test]
fn storage_failures() {
    let scenario = fail::FailScenario::setup();
    let t = tempfile::tempdir().unwrap();
    {
        let dd = DataDir::open(t.path(), 1).unwrap();
        let (mut s, _) = Store::open(&dd, 0, StoreConfig::default()).unwrap();
        let (rev, r) = apply(&mut s, set(1));
        assert!(r.is_ok());
        s.durability().wait(rev).unwrap();

        // write() fails (ENOSPC): the batch is rolled back and never visible.
        fail::cfg("wal-write", "return").unwrap();
        let (rev, r) = apply(&mut s, set(2));
        assert!(matches!(r, Err(Error::Unavailable(_))), "{r:?}");
        assert_eq!(rev, 1);
        assert!(s.reader().load().get("k2").is_none());
        fail::remove("wal-write");

        // Space is back: writing continues with the next rev.
        let (rev, r) = apply(&mut s, set(3));
        assert!(r.is_ok());
        assert_eq!(rev, 2);
        s.durability().wait(rev).unwrap();

        // fdatasync fails: waiters fail, the shard stops taking writes.
        fail::cfg("wal-fsync", "return").unwrap();
        let (rev, r) = apply(&mut s, set(4));
        assert!(r.is_ok(), "write() itself succeeded");
        assert!(matches!(
            s.durability().wait(rev),
            Err(Error::Unavailable(_))
        ));
        fail::remove("wal-fsync");
        let (_, r) = apply(&mut s, set(5));
        assert!(
            matches!(r, Err(Error::Unavailable(_))),
            "never retried: {r:?}"
        );
        assert!(s.durability().failed().is_some());
    }
    // Snapshot rename / WAL unlink / dir fsync fail: the snapshot attempt
    // errors, writes go on, and a restart still recovers everything.
    {
        let dd = DataDir::open(t.path(), 1).unwrap();
        let cfg = StoreConfig {
            segment_bytes: 4096,
            ..StoreConfig::default()
        };
        let (mut s, _) = Store::open(&dd, 0, cfg).unwrap();
        for i in 10..400 {
            assert!(apply(&mut s, set(i)).1.is_ok());
        }
        for fp in ["snap-rename", "fsync-dir"] {
            fail::cfg(fp, "return").unwrap();
            assert!(s.snapshot_now().is_err(), "{fp}");
            fail::remove(fp);
            let (rev, r) = apply(&mut s, set(1000));
            assert!(r.is_ok(), "{fp}: {r:?}");
            s.durability().wait(rev).unwrap();
        }
        s.snapshot_now().unwrap();
        for i in 400..800 {
            assert!(apply(&mut s, set(i)).1.is_ok());
        }
        s.snapshot_now().unwrap();
        for i in 800..1200 {
            assert!(apply(&mut s, set(i)).1.is_ok());
        }
        // Retention now has segments to delete (oldest kept snapshot moves up).
        fail::cfg("wal-unlink", "return").unwrap();
        assert!(s.snapshot_now().is_err(), "wal-unlink");
        fail::remove("wal-unlink");
        let (rev, _) = apply(&mut s, set(2000));
        s.durability().wait(rev).unwrap();
    }

    // After a restart, everything acknowledged as durable is there.
    let dd = DataDir::open(t.path(), 1).unwrap();
    let (s, _) = Store::open(&dd, 0, StoreConfig::default()).unwrap();
    let tmp = std::fs::read_dir(t.path().join("shard-0/snap"))
        .unwrap()
        .filter(|e| {
            e.as_ref()
                .unwrap()
                .path()
                .extension()
                .is_some_and(|x| x == "tmp")
        })
        .count();
    assert_eq!(tmp, 0, "stale snapshot tmp files are removed at open");
    let snap = s.reader().load();
    assert!(snap.get("k1").is_some() && snap.get("k3").is_some());
    assert!(snap.get("k2").is_none() && snap.get("k5").is_none());
    assert!(snap.get("k1199").is_some() && snap.get("k2000").is_some());

    // A crash in the middle of the reshard swap: the next open rolls forward.
    let d = tempfile::tempdir().unwrap();
    {
        let (db, _) =
            kivy_time_core::Db::open(d.path(), 2, &kivy_time_core::DbConfig::default()).unwrap();
        let ops: Vec<Op> = (0..100).map(set).collect();
        let _ = db.submit_blocking(ops, kivy_time_core::DurabilityMode::Group);
    }
    fail::cfg("reshard-swap", "return").unwrap();
    assert!(kivy_time_core::reshard(d.path(), 3, &StoreConfig::default()).is_err());
    fail::remove("reshard-swap");
    assert!(
        !d.path().join("shard-0").exists(),
        "old shards moved out, new not yet in"
    );
    let (db, _) =
        kivy_time_core::Db::open(d.path(), 0, &kivy_time_core::DbConfig::default()).unwrap();
    assert_eq!(db.shards(), 3);
    assert_eq!(db.view().stats().keys, 100);
    scenario.teardown();
}
