use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use kivy_time_core::time::Nanos;
use kivy_time_core::{
    DataDir, Limits, MemoryEngine, Mode, Op, OpenError, RecoveryMode, Snapshot, Store, StoreConfig,
    Value,
};

const NOW: Nanos = Nanos(1_000_000_000);

/// Op `i` of a deterministic workload; every op changes state, so op `i`
/// gets rev `i + 1` when applied from empty.
fn op(i: u64) -> Op {
    let key: Arc<str> = Arc::from(format!("k{}", i % 97));
    match i % 7 {
        0 => Op::Del { key },
        1 | 2 => Op::Append {
            key: Arc::from(format!("h{}", i % 13)),
            time: Nanos(i.cast_signed()),
            value: Value::Int(i.cast_signed()),
            fire: i.is_multiple_of(2),
        },
        _ => Op::Set {
            key,
            time: Nanos((i * 1000).cast_signed()),
            value: Value::str(&format!("value-{i}")),
            fire: true,
            mode: i.is_multiple_of(11).then_some(Mode::History {
                max_entries: Some(3),
                max_age_ns: None,
            }),
        },
    }
}

/// Deletes of missing keys don't change state; skip them so rev == ops applied.
fn workload(n: u64) -> Vec<Op> {
    let mut e = MemoryEngine::new(Limits::default());
    let mut out = Vec::new();
    let mut i = 0;
    while (out.len() as u64) < n {
        let o = op(i);
        let before = e.snapshot().rev();
        let mut r = Vec::new();
        e.apply(&mut vec![o.clone()], NOW, &mut r);
        if e.snapshot().rev() != before {
            out.push(o);
        }
        i += 1;
    }
    out
}

fn fingerprint(s: &Snapshot) -> String {
    let mut out = format!("rev={}\n", s.rev());
    for k in s.keys("", None, usize::MAX).items {
        out += &format!("{k}: {:?}\n", s.get(&k).unwrap());
    }
    out
}

fn model(ops: &[Op]) -> String {
    let mut e = MemoryEngine::new(Limits::default());
    let mut r = Vec::new();
    e.apply(&mut ops.to_vec(), NOW, &mut r);
    fingerprint(e.snapshot())
}

fn cfg() -> StoreConfig {
    StoreConfig {
        segment_bytes: 64 << 10,
        snapshot_interval: Duration::from_secs(3600),
        snapshot_wal_bytes: u64::MAX,
        ..StoreConfig::default()
    }
}

fn open(
    dir: &Path,
    c: StoreConfig,
) -> Result<(DataDir, Store, kivy_time_core::RecoveryReport), OpenError> {
    let dd = DataDir::open(dir, 1)?;
    let (s, r) = Store::open(&dd, 0, c)?;
    Ok((dd, s, r))
}

fn write(s: &mut Store, ops: &[Op], batch: usize) {
    for chunk in ops.chunks(batch) {
        let mut out = Vec::new();
        let rev = s.apply(&mut chunk.to_vec(), NOW, &mut out);
        assert!(out.iter().all(Result::is_ok), "{out:?}");
        s.durability().wait(rev).unwrap();
    }
}

fn state(s: &Store) -> String {
    fingerprint(&s.reader().load())
}

fn wal_dir(dir: &Path) -> PathBuf {
    dir.join("shard-0/wal")
}

fn segments(dir: &Path) -> Vec<PathBuf> {
    let mut v: Vec<_> = fs::read_dir(wal_dir(dir))
        .unwrap()
        .map(|e| e.unwrap().path())
        .filter(|p| p.extension().is_some_and(|x| x == "log"))
        .collect();
    v.sort();
    v
}

/// Offset just past the last non-zero byte of a file.
fn data_end(p: &Path) -> usize {
    let b = fs::read(p).unwrap();
    b.iter().rposition(|&x| x != 0).map_or(0, |i| i + 1)
}

fn patch(p: &Path, at: usize, bytes: &[u8]) {
    let mut b = fs::read(p).unwrap();
    b[at..at + bytes.len()].copy_from_slice(bytes);
    fs::write(p, b).unwrap();
}

#[test]
fn reopen_restores_state() {
    let t = tempfile::tempdir().unwrap();
    let ops = workload(3000);
    {
        let (_dd, mut s, r) = open(t.path(), cfg()).unwrap();
        assert_eq!(r.rev, 0);
        write(&mut s, &ops, 17);
        assert_eq!(state(&s), model(&ops));
    }
    let (_dd, s, r) = open(t.path(), cfg()).unwrap();
    assert_eq!(r.rev, 3000);
    assert_eq!(r.replayed, 3000);
    assert!(r.segments > 1, "small segments rotate");
    assert_eq!(state(&s), model(&ops));
    assert_eq!(s.durability().durable_rev(), 3000);
}

#[test]
fn restarts_do_not_pile_up_segments() {
    let t = tempfile::tempdir().unwrap();
    let ops = workload(50);
    {
        let (_dd, mut s, _) = open(t.path(), cfg()).unwrap();
        write(&mut s, &ops, 10);
    }
    let after_first = segments(t.path()).len();
    for _ in 0..5 {
        let (_dd, s, r) = open(t.path(), cfg()).unwrap();
        assert_eq!(state(&s), model(&ops));
        assert_eq!(r.rev, 50);
    }
    assert!(
        segments(t.path()).len() <= after_first,
        "{} segments after 5 idle restarts, {after_first} before",
        segments(t.path()).len()
    );
    // Writes after the restarts still land and replay.
    {
        let (_dd, mut s, _) = open(t.path(), cfg()).unwrap();
        write(&mut s, &workload(80)[50..], 10);
    }
    let (_dd, s, r) = open(t.path(), cfg()).unwrap();
    assert_eq!(r.rev, 80);
    assert_eq!(state(&s), model(&workload(80)));
}

#[test]
fn snapshot_plus_wal_and_retention() {
    let t = tempfile::tempdir().unwrap();
    let ops = workload(6000);
    {
        let (_dd, mut s, _) = open(t.path(), cfg()).unwrap();
        write(&mut s, &ops[..2000], 50);
        assert_eq!(s.snapshot_now().unwrap(), 2000);
        write(&mut s, &ops[2000..4000], 50);
        assert_eq!(s.snapshot_now().unwrap(), 4000);
        write(&mut s, &ops[4000..5000], 50);
        let before = segments(t.path()).len();
        assert_eq!(s.snapshot_now().unwrap(), 5000);
        assert!(
            segments(t.path()).len() < before,
            "WAL older than the oldest kept snapshot (now 4000) is deleted"
        );
        write(&mut s, &ops[5000..], 50);
    }
    let snaps = fs::read_dir(t.path().join("shard-0/snap"))
        .unwrap()
        .filter(|e| {
            e.as_ref()
                .unwrap()
                .path()
                .extension()
                .is_some_and(|x| x == "snap")
        })
        .count();
    assert_eq!(snaps, 2, "keep 2 snapshots");
    let (_dd, s, r) = open(t.path(), cfg()).unwrap();
    assert_eq!(r.snapshot_rev, Some(5000));
    assert_eq!(r.replayed, 1000);
    assert_eq!(state(&s), model(&ops));
}

#[test]
fn bad_newest_snapshot_falls_back_to_older() {
    let t = tempfile::tempdir().unwrap();
    let ops = workload(1000);
    {
        let (_dd, mut s, _) = open(t.path(), cfg()).unwrap();
        write(&mut s, &ops[..400], 50);
        s.snapshot_now().unwrap();
        write(&mut s, &ops[400..800], 50);
        s.snapshot_now().unwrap();
        write(&mut s, &ops[800..], 50);
    }
    let newest = t.path().join("shard-0/snap/00000000000000000800.snap");
    patch(&newest, 100, b"\xde\xad");
    let (_dd, s, r) = open(t.path(), cfg()).unwrap();
    assert_eq!(r.snapshot_rev, Some(400));
    assert_eq!(r.bad_snapshots.len(), 1);
    assert_eq!(state(&s), model(&ops));
}

#[test]
fn torn_tail_is_quarantined_and_writing_continues() {
    let t = tempfile::tempdir().unwrap();
    let ops = workload(500);
    {
        let (_dd, mut s, _) = open(t.path(), cfg()).unwrap();
        write(&mut s, &ops[..300], 10);
    }
    // The last segment holding frames (after it: the pre-allocated empty one).
    let last = segments(t.path())
        .into_iter()
        .rev()
        .find(|p| data_end(p) > 32)
        .unwrap();
    let end = data_end(&last);
    // Damage the last frame (a partial write) and add garbage after it.
    patch(&last, end - 3, b"\x01\x02\x03\x04\x05\x06\x07");
    let (_dd, mut s, r) = open(t.path(), cfg()).unwrap();
    assert_eq!(r.rev, 299, "the torn last record is dropped");
    assert!(r.quarantined_bytes > 0);
    assert_eq!(
        fs::read_dir(t.path().join("quarantine")).unwrap().count(),
        1
    );
    assert_eq!(state(&s), model(&ops[..299]));
    write(&mut s, &ops[299..], 10);
    drop((s, _dd));
    let (_dd, s, r) = open(t.path(), cfg()).unwrap();
    assert_eq!(r.quarantined_bytes, 0, "nothing left to repair");
    assert_eq!(state(&s), model(&ops));
}

#[test]
fn middle_corruption_refuses_unless_told() {
    let t = tempfile::tempdir().unwrap();
    let ops = workload(3000);
    {
        let (_dd, mut s, _) = open(t.path(), cfg()).unwrap();
        write(&mut s, &ops, 20);
    }
    let segs = segments(t.path());
    assert!(segs.len() >= 3);
    // Flip a payload byte in the first frame of the second segment.
    let bad = &segs[1];
    let mut b = fs::read(bad).unwrap();
    b[32 + 40] ^= 0xff;
    fs::write(bad, &b).unwrap();
    let copy = |name: &str| {
        let d = t.path().parent().unwrap().join(format!(
            "{}-{name}",
            t.path().file_name().unwrap().to_str().unwrap()
        ));
        let _ = fs::remove_dir_all(&d);
        copy_dir(t.path(), &d);
        d
    };
    let (pit, skip) = (copy("pit"), copy("skip"));

    let err = open(t.path(), cfg()).unwrap_err();
    assert!(matches!(err, OpenError::Corrupt(_)), "{err}");
    assert!(err.to_string().contains("--wal-recovery"), "{err}");

    let (_dd, s, r) = open(
        &pit,
        StoreConfig {
            recovery: RecoveryMode::PointInTime,
            ..cfg()
        },
    )
    .unwrap();
    let rev = r.rev;
    assert!(rev > 0 && rev < 3000);
    assert_eq!(state(&s), model(&ops[..usize::try_from(rev).unwrap()]));
    drop((s, _dd));
    let (_dd, s, r) = open(&pit, cfg()).unwrap();
    assert_eq!(r.rev, rev, "repaired directory opens normally");
    drop((s, _dd));

    let (_dd, s, r) = open(
        &skip,
        StoreConfig {
            recovery: RecoveryMode::SkipCorrupted,
            ..cfg()
        },
    )
    .unwrap();
    assert_eq!(r.rev, 3000);
    assert_eq!(
        r.dropped.len(),
        2,
        "the bad record, then the rev gap: {:?}",
        r.dropped
    );
    assert_eq!(s.rev(), 3000);
    drop((s, _dd));
    let (dd, s, r) = open(&skip, cfg()).unwrap();
    assert_eq!(r.rev, 3000, "repaired directory opens normally");
    // Closed first: its background threads may still write into it.
    drop((s, dd));
    for d in [pit, skip] {
        fs::remove_dir_all(d).unwrap();
    }
}

fn copy_dir(from: &Path, to: &Path) {
    fs::create_dir_all(to).unwrap();
    for e in fs::read_dir(from).unwrap() {
        let p = e.unwrap().path();
        let dst = to.join(p.file_name().unwrap());
        if p.is_dir() {
            copy_dir(&p, &dst);
        } else if p.file_name().unwrap() != "LOCK" {
            fs::copy(&p, &dst).unwrap();
        }
    }
}

#[test]
fn lock_and_manifest_checks() {
    let t = tempfile::tempdir().unwrap();
    let dd = DataDir::open(t.path(), 1).unwrap();
    assert!(
        DataDir::open(t.path(), 1)
            .unwrap_err()
            .to_string()
            .contains("in use")
    );
    drop(dd);
    let e = DataDir::open(t.path(), 4).unwrap_err().to_string();
    assert!(e.contains("1 shards but 4"), "{e}");
    let m = t.path().join("MANIFEST");
    let text = fs::read_to_string(&m)
        .unwrap()
        .replace(r#""incompat": []"#, r#""incompat": ["zstd-segments"]"#);
    fs::write(&m, text).unwrap();
    let e = DataDir::open(t.path(), 1).unwrap_err().to_string();
    assert!(e.contains("zstd-segments"), "{e}");
}

#[test]
fn async_writes_become_durable() {
    let t = tempfile::tempdir().unwrap();
    let (_dd, mut s, _) = open(t.path(), cfg()).unwrap();
    let mut out = Vec::new();
    let rev = s.apply(&mut workload(100), NOW, &mut out);
    assert_eq!(rev, 100);
    let d = s.durability();
    let start = Instant::now();
    d.wait(rev).unwrap();
    assert!(start.elapsed() < Duration::from_secs(5));
    assert_eq!(d.durable_rev(), 100);
}

/// Release-mode measurement: `cargo test --release -p kivy-time-core --test store -- --ignored --nocapture`.
#[test]
#[ignore = "slow in debug builds; run in release"]
fn recovery_speed() {
    let t = tempfile::tempdir().unwrap();
    let n = 1_000_000u64;
    let ops: Vec<Op> = (0..n)
        .map(|i| Op::Set {
            key: Arc::from(format!("key-{}", i % 100_000)),
            time: Nanos(i.cast_signed()),
            value: Value::Int(1),
            fire: false,
            mode: None,
        })
        .collect();
    {
        let (_dd, mut s, _) = open(
            t.path(),
            StoreConfig {
                snapshot_wal_bytes: u64::MAX,
                ..StoreConfig::default()
            },
        )
        .unwrap();
        write(&mut s, &ops, 1000);
    }
    let start = Instant::now();
    let (_dd, _s, r) = open(t.path(), StoreConfig::default()).unwrap();
    let el = start.elapsed();
    assert_eq!(r.replayed, n);
    let rate = n as f64 / el.as_secs_f64();
    println!("replayed {n} records in {el:?}: {rate:.0} records/s");
}

#[test]
fn relative_data_dir() {
    let t = tempfile::tempdir().unwrap();
    let rel = PathBuf::from(format!("target-reltest-{}", std::process::id()));
    let cwd = std::env::current_dir().unwrap();
    std::env::set_current_dir(t.path()).unwrap();
    let r = DataDir::open(&rel, 1).map(|_| ());
    std::env::set_current_dir(cwd).unwrap();
    r.unwrap();
    assert!(t.path().join(rel).join("MANIFEST").exists());
}
