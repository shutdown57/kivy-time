use std::sync::Arc;

use kivy_time_core::time::Nanos;
use kivy_time_core::{Db, DbConfig, DurabilityMode, Mode, Op, StoreConfig, Value, View, reshard};

fn cfg() -> DbConfig {
    DbConfig {
        store: StoreConfig {
            segment_bytes: 64 << 10,
            ..StoreConfig::default()
        },
        ..DbConfig::default()
    }
}

/// Everything a client can see, ignoring key ids and shard layout.
pub fn dump(v: &View) -> String {
    let mut out = String::new();
    for k in v.keys("", None, usize::MAX).items {
        let ke = v.get(&k).unwrap();
        out += &format!("{k} rev={}/{}/{} ", ke.create_rev, ke.mod_rev, ke.version);
        for e in ke.iter() {
            out += &format!("({},{},{:?},{:?})", e.time.0, e.seq, e.value, e.state);
        }
        out.push('\n');
    }
    out
}

fn fill(path: &std::path::Path, shards: u16) -> String {
    let (db, _) = Db::open(path, shards, &cfg()).unwrap();
    let mut ops = Vec::new();
    for i in 0..500i64 {
        let key: Arc<str> = Arc::from(format!("k{}", i % 120));
        ops.push(if i % 4 == 0 {
            Op::Set {
                key,
                time: Nanos(4_000_000_000_000_000_000 + i),
                value: Value::Int(i),
                fire: true,
                mode: Some(Mode::HISTORY),
            }
        } else {
            Op::Append {
                key,
                time: Nanos(i),
                value: Value::str(&format!("v{i}")),
                fire: false,
            }
        });
    }
    for op in ops {
        let _ = db.submit_blocking(vec![op], DurabilityMode::Group);
    }
    dump(&db.view())
}

#[test]
fn reshard_keeps_every_entry() {
    let d = tempfile::tempdir().unwrap();
    let before = fill(d.path(), 3);
    let r = reshard(d.path(), 5, &StoreConfig::default()).unwrap();
    assert_eq!((r.from, r.to, r.keys), (3, 5, 120));
    let (db, _) = Db::open(d.path(), 5, &cfg()).unwrap();
    assert_eq!(dump(&db.view()), before);
    // Writes after a reshard continue past every old revision.
    let res = db.submit_blocking(
        vec![Op::Del {
            key: Arc::from("k1"),
        }],
        DurabilityMode::Group,
    );
    assert!(res[0].is_ok());
    drop(db);
    reshard(d.path(), 1, &StoreConfig::default()).unwrap();
    let (db, _) = Db::open(d.path(), 1, &cfg()).unwrap();
    assert_eq!(db.view().stats().keys, 119);
    assert!(!d.path().join("reshard.tmp").exists() && !d.path().join("reshard.old").exists());
    assert!(!d.path().join("shard-1").exists());
}

#[test]
fn unfinished_staging_is_discarded() {
    let d = tempfile::tempdir().unwrap();
    let before = fill(d.path(), 2);
    std::fs::create_dir_all(d.path().join("reshard.tmp/shard-0/snap")).unwrap();
    let (db, _) = Db::open(d.path(), 2, &cfg()).unwrap();
    assert_eq!(dump(&db.view()), before);
    assert!(!d.path().join("reshard.tmp").exists());
}
