//! Backup under load → restore (both engines) gives the exact cut, and the
//! cut is consistent across shards.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use kivy_time_core::backup::{self, BackupInfo};
use kivy_time_core::time::Nanos;
use kivy_time_core::{Db, DbConfig, DurabilityMode, Engine, Op, StoreConfig, Value, View};

const T0: i64 = 4_000_000_000_000_000_000;

fn engine() -> Engine {
    if std::env::var("KIVY_TIME_TEST_ENGINE").as_deref() == Ok("fjall") {
        Engine::Fjall
    } else {
        Engine::Memory
    }
}

fn cfg(engine: Engine) -> DbConfig {
    DbConfig {
        store: StoreConfig {
            engine,
            vlog_threshold: 64,
            ..StoreConfig::default()
        },
        ..DbConfig::default()
    }
}

fn set(k: &str, v: i64) -> Op {
    Op::Set {
        key: Arc::from(k),
        time: Nanos(T0 + v),
        value: if v % 3 == 0 {
            Value::str(&format!("{v:0>200}")) // moved to the value log
        } else {
            Value::Int(v)
        },
        fire: true,
        mode: None,
    }
}

/// The `<p><i>` keys present: written one at a time, each acknowledged
/// before the next, over all shards. A consistent cut holds `0..n`.
/// `from`: a length already checked in an earlier cut.
fn chain(v: &View, p: &str, from: u64) -> u64 {
    let n = from
        + (from..)
            .take_while(|i| v.get(&format!("{p}{i}")).is_some())
            .count() as u64;
    assert!(
        (1..=4).all(|d| v.get(&format!("{p}{}", n + d)).is_none()),
        "gap in the chain {p} after {n}: the cut is not consistent"
    );
    n
}

/// Writes the chain `<p>0, <p>1, …` until `stop`.
fn spawn_chain(db: &Arc<Db>, p: String, stop: &Arc<AtomicBool>) -> tokio::task::JoinHandle<()> {
    let (db, stop) = (db.clone(), stop.clone());
    tokio::spawn(async move {
        let mut i = 0;
        while !stop.load(Ordering::Relaxed) {
            let r = db
                .submit(vec![set(&format!("{p}{i}"), i)], DurabilityMode::Async)
                .await;
            assert!(r[0].is_ok());
            i += 1;
        }
    })
}

#[tokio::test(flavor = "multi_thread", worker_threads = 8)]
async fn cuts_are_consistent() {
    let t = tempfile::tempdir().unwrap();
    let (db, _) = Db::open(t.path(), 16, &cfg(engine())).unwrap();
    let db = Arc::new(db);
    let stop = Arc::new(AtomicBool::new(false));
    let mut tasks: Vec<_> = (0..6)
        .map(|c| spawn_chain(&db, format!("c{c}-"), &stop))
        .collect();
    // Big batches: a writer busy with one takes its cut late. Without the
    // barrier, the others would apply chain writes meanwhile.
    for w in 0..2 {
        let (db, stop) = (db.clone(), stop.clone());
        tasks.push(tokio::spawn(async move {
            let mut i = 0;
            while !stop.load(Ordering::Relaxed) {
                let ops = (0..2000).map(|j| set(&format!("n{w}-{j}"), i)).collect();
                db.submit(ops, DurabilityMode::Async).await;
                i += 1;
            }
        }));
    }
    tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    let mut seen = [0; 6];
    for _ in 0..300 {
        let v = View::from_shards(db.cut().await.unwrap());
        for (c, n) in seen.iter_mut().enumerate() {
            *n = chain(&v, &format!("c{c}-"), *n);
        }
        tokio::time::sleep(std::time::Duration::from_micros(500)).await;
    }
    stop.store(true, Ordering::Relaxed);
    for t in tasks {
        t.await.unwrap();
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn backup_under_load_restores_the_cut() {
    let t = tempfile::tempdir().unwrap();
    let (db, _) = Db::open(&t.path().join("data"), 4, &cfg(engine())).unwrap();
    let db = Arc::new(db);
    // Some state before: history, events of fired entries, a snapshot (so
    // memory-engine values are in the value log).
    let base: Vec<Op> = (0..300).map(|i| set(&format!("b{i}"), i)).collect();
    assert!(
        db.submit(base, DurabilityMode::Group)
            .await
            .iter()
            .all(Result::is_ok)
    );
    db.snapshot().await.unwrap();

    let stop = Arc::new(AtomicBool::new(false));
    let mut load = Vec::new();
    // A causal chain, and noise on all shards.
    load.push(spawn_chain(&db, "c".into(), &stop));
    for w in 0..3 {
        let (db, stop) = (db.clone(), stop.clone());
        load.push(tokio::spawn(async move {
            let mut i = 0;
            while !stop.load(Ordering::Relaxed) {
                let ops = (0..20)
                    .map(|j| set(&format!("n{w}-{}", (i * 20 + j) % 500), i))
                    .collect();
                db.submit(ops, DurabilityMode::Async).await;
                i += 1;
            }
        }));
    }
    tokio::time::sleep(std::time::Duration::from_millis(200)).await;
    let bdir = t.path().join("backup");
    let info: BackupInfo = db.backup(bdir.clone()).await.unwrap();
    tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    stop.store(true, Ordering::Relaxed);
    for l in load {
        l.await.unwrap();
    }
    assert_eq!(info.shards, 4);
    assert!(info.keys > 300, "{info:?}");
    assert!(
        db.view().stats().keys as u64 > info.keys,
        "writes continued after the cut"
    );
    assert!(db.backup(bdir.clone()).await.is_err(), "won't overwrite");
    drop(db);

    for (name, e) in [("mem", Engine::Memory), ("fjall", Engine::Fjall)] {
        let to = t.path().join(format!("restored-{name}"));
        let got = backup::restore(&bdir, &to, Some(e), &StoreConfig::default()).unwrap();
        assert_eq!(got, info);
        assert!(backup::restore(&bdir, &to, Some(e), &StoreConfig::default()).is_err());
        let (db, _) = Db::open(&to, 0, &cfg(e)).unwrap();
        let v = db.view();
        assert_eq!(v.stats().keys as u64, info.keys, "{name}");
        let revs: Vec<u64> = (0..4).map(|s| v.shard(s).rev()).collect();
        assert_eq!(revs, info.revs, "{name}");
        let n = chain(&v, "c", 0);
        assert!(n > 0, "{name}: the chain was running");
        assert_eq!(
            v.get("b3").unwrap().latest().value,
            Value::str(&format!("{:0>200}", 3)),
            "{name}: value-log values are inlined"
        );
        // The restored data takes writes.
        let r = db
            .submit(vec![set("after", 1)], DurabilityMode::Group)
            .await;
        assert!(r[0].is_ok(), "{name}: {r:?}");
    }
}

#[test]
fn damaged_backups_are_refused() {
    let t = tempfile::tempdir().unwrap();
    let rt = tokio::runtime::Runtime::new().unwrap();
    let bdir = t.path().join("b");
    {
        let (db, _) = Db::open(&t.path().join("d"), 2, &cfg(Engine::Memory)).unwrap();
        let _ = db.submit_blocking(
            (0..50).map(|i| set(&format!("k{i}"), i)).collect(),
            DurabilityMode::Group,
        );
        rt.block_on(db.backup(bdir.clone())).unwrap();
        assert!(
            rt.block_on(db.backup("relative".into())).is_err(),
            "relative paths are refused"
        );
    }
    let info = backup::check(&bdir).unwrap();
    // A flipped byte in a snapshot.
    let f = bdir.join(&info.files[1].path);
    let mut b = std::fs::read(&f).unwrap();
    let mid = b.len() / 2;
    b[mid] ^= 1;
    std::fs::write(&f, &b).unwrap();
    let to = t.path().join("r");
    let e = backup::restore(&bdir, &to, None, &StoreConfig::default()).unwrap_err();
    assert!(e.to_string().contains("damaged"), "{e}");
    assert!(!to.exists());
    // A backup from a newer format.
    let j = std::fs::read_to_string(bdir.join("BACKUP.json")).unwrap();
    std::fs::write(
        bdir.join("BACKUP.json"),
        j.replace("\"format_version\": 1", "\"format_version\": 99"),
    )
    .unwrap();
    let e = backup::check(&bdir).unwrap_err();
    assert!(e.to_string().contains("reads up to"), "{e}");
}
