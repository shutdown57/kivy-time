//! SIGKILL crash test: the test binary re-runs itself as a writer child, which
//! is killed at a random moment; then recovery must find every acknowledged
//! write and exactly a prefix of the workload.
//!
//! Process crash only: SIGKILL keeps the page cache, so this does not test
//! power loss (that needs LazyFS, not installed here).
//! `LOOP_CRASH_RUNS=200` for the full run (default 40 per mode).

use std::io::{BufRead, BufReader, Write};
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::time::Duration;

use loop_core::time::Nanos;
use loop_core::{DataDir, Limits, MemoryEngine, Op, Snapshot, Store, StoreConfig, Value};

const NOW: Nanos = Nanos(1_000_000_000);
/// Op `i` of an endless workload. Every op changes state, so op `i` gets rev `i + 1`.
fn op(i: u64) -> Op {
    let i = i.cast_signed();
    match i % 5 {
        0 if i > 0 => Op::Del {
            key: Arc::from(format!("k{}", (i - 1) % 101)),
        },
        1 | 2 => Op::Append {
            key: Arc::from(format!("h{}", i % 7)),
            time: Nanos(i),
            value: Value::Int(i),
            fire: true,
        },
        _ => Op::Set {
            key: Arc::from(format!("k{}", i % 101)),
            time: Nanos(i * 10),
            value: Value::Int(i),
            fire: true,
            mode: None,
        },
    }
}

fn ops(from: u64, to: u64) -> Vec<Op> {
    (from..to).map(op).collect()
}

fn cfg() -> StoreConfig {
    // Small segments and frequent snapshots: crashes land in rotation and retention too.
    StoreConfig {
        segment_bytes: 32 << 10,
        snapshot_wal_bytes: 48 << 10,
        ..StoreConfig::default()
    }
}

fn fingerprint(s: &Snapshot) -> String {
    let mut out = format!("rev={}\n", s.rev());
    for k in s.keys("", None, usize::MAX).items {
        out += &format!("{k}: {:?}\n", s.get(&k).unwrap());
    }
    out
}

#[test]
fn crash_child() {
    let (Ok(dir), Ok(mode)) = (
        std::env::var("LOOP_CRASH_DIR"),
        std::env::var("LOOP_CRASH_MODE"),
    ) else {
        return;
    };
    let dd = DataDir::open(dir.as_ref(), 1).unwrap();
    let (mut s, r) = Store::open(&dd, 0, cfg()).unwrap();
    let mut out = std::io::stdout().lock();
    let mut i = r.rev;
    let mut batch = 1;
    loop {
        let end = i + batch;
        let mut res = Vec::new();
        let rev = s.apply(&mut ops(i, end), NOW, &mut res);
        assert!(res.iter().all(Result::is_ok));
        if mode == "group" {
            s.durability().wait(rev).unwrap();
            writeln!(out, "{rev}").unwrap();
            out.flush().unwrap();
        }
        i = end;
        batch = batch % 37 + 1;
    }
}

fn runs() -> usize {
    std::env::var("LOOP_CRASH_RUNS")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(40)
}

fn crash_runs(mode: &str) {
    let mut seed = u64::from(std::process::id()) ^ 0x9E37_79B9_7F4A_7C15;
    let t = tempfile::tempdir().unwrap();
    let mut model = MemoryEngine::new(Limits::default());
    let mut model_rev = 0u64;
    let mut last_acked = 0u64;
    for run in 0..runs() {
        seed ^= seed << 13;
        seed ^= seed >> 7;
        seed ^= seed << 17;
        let mut child = Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "crash_child", "--nocapture", "--test-threads=1"])
            .env("LOOP_CRASH_DIR", t.path())
            .env("LOOP_CRASH_MODE", mode)
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let stdout = child.stdout.take().unwrap();
        let reader = std::thread::spawn(move || {
            BufReader::new(stdout)
                .lines()
                .map_while(Result::ok)
                .filter_map(|l| l.trim().parse::<u64>().ok())
                .max()
        });
        std::thread::sleep(Duration::from_millis(5 + seed % 120));
        child.kill().unwrap(); // SIGKILL
        child.wait().unwrap();
        if let Some(a) = reader.join().unwrap() {
            last_acked = last_acked.max(a);
        }

        let dd = DataDir::open(t.path(), 1).unwrap();
        let (s, r) = Store::open(&dd, 0, cfg())
            .unwrap_or_else(|e| panic!("run {run}: recovery failed: {e}"));
        let rev = r.rev;
        eprintln!(
            "{mode} run {run}: recovered rev {rev}, acked {last_acked}, replayed {}, snapshot {:?}",
            r.replayed, r.snapshot_rev
        );
        assert!(
            r.rev >= last_acked,
            "run {run}: lost acknowledged writes: recovered {} < acked {last_acked}",
            r.rev
        );
        assert!(rev >= model_rev, "run {run}: went backwards");
        let mut res = Vec::new();
        model.apply(&mut ops(model_rev, rev), NOW, &mut res);
        model_rev = rev;
        assert_eq!(
            fingerprint(&s.reader().load()),
            fingerprint(model.snapshot()),
            "run {run}: not a prefix of the workload"
        );
    }
}

#[test]
fn crash_group_mode() {
    crash_runs("group");
}

#[test]
fn crash_async_mode() {
    crash_runs("async");
}
