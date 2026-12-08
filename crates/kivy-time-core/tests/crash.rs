//! SIGKILL crash test: the test binary re-runs itself as a writer child, which
//! is killed at a random moment; then recovery must find every acknowledged
//! write and exactly a prefix of the workload.
//!
//! Process crash only: SIGKILL keeps the page cache, so this does not test
//! power loss (that needs LazyFS, not installed here).
//! `KIVY_TIME_CRASH_RUNS=200` for the full run (default 40 per mode, half for fjall).

use std::io::{BufRead, BufReader, Write};
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::time::Duration;

use kivy_time_core::time::Nanos;
use kivy_time_core::{
    DataDir, Durability, Engine, Error, FjallStore, Limits, MemoryEngine, Op, OpResult,
    RecoveryReport, ShardView, Store, StoreConfig, Value,
};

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
        // Half the sets are large: the `vlog` modes move them out of RAM.
        _ => Op::Set {
            key: Arc::from(format!("k{}", i % 101)),
            time: Nanos(i * 10),
            value: if i % 2 == 0 {
                Value::Int(i)
            } else {
                Value::str(&format!("{i:0>300}"))
            },
            fire: true,
            mode: None,
        },
    }
}

fn ops(from: u64, to: u64) -> Vec<Op> {
    (from..to).map(op).collect()
}

fn cfg(mode: &str) -> StoreConfig {
    // Small segments and frequent snapshots: crashes land in rotation and
    // retention too (and in value-log moves and GC for `vlog` modes).
    StoreConfig {
        segment_bytes: 32 << 10,
        snapshot_wal_bytes: 48 << 10,
        io_uring: mode.starts_with("uring"),
        vlog_threshold: if mode.starts_with("vlog") {
            64
        } else {
            usize::MAX
        },
        ..StoreConfig::default()
    }
}

fn fingerprint(s: &ShardView) -> String {
    let mut out = format!("rev={}\n", s.rev());
    for k in s.keys("", None, usize::MAX).items {
        out += &format!("{k}: {:?}\n", s.get(&k).unwrap());
    }
    out
}

/// Shard 0 of either engine (the data directory stays locked while it lives).
#[allow(dead_code, clippy::large_enum_variant)] // `DataDir`: held for its lock
enum Shard {
    Mem(Store, DataDir),
    Fjall(FjallStore, DataDir),
}

impl Shard {
    fn open(
        dir: &std::path::Path,
        mode: &str,
    ) -> Result<(Self, RecoveryReport), kivy_time_core::OpenError> {
        let engine = engine_of(mode);
        let dd = DataDir::open_engine(dir, 1, engine)?;
        Ok(match engine {
            Engine::Memory => {
                let (s, r) = Store::open(&dd, 0, cfg(mode))?;
                (Self::Mem(s, dd), r)
            }
            Engine::Fjall => {
                let db = FjallStore::open_db(dir)?;
                let (s, r) = FjallStore::open(&db, 0, Limits::default())?;
                (Self::Fjall(s, dd), r)
            }
        })
    }

    fn apply(&mut self, ops: &mut Vec<Op>, res: &mut Vec<Result<OpResult, Error>>) -> u64 {
        match self {
            Self::Mem(s, _) => s.apply(ops, NOW, res),
            Self::Fjall(s, _) => s.apply(ops, NOW, res),
        }
    }

    fn durability(&self) -> Durability {
        match self {
            Self::Mem(s, _) => s.durability(),
            Self::Fjall(s, _) => s.durability(),
        }
    }

    fn view(&self) -> ShardView {
        match self {
            Self::Mem(s, _) => ShardView::Mem(s.reader().load_full()),
            Self::Fjall(s, _) => s.view(),
        }
    }
}

fn engine_of(mode: &str) -> Engine {
    if mode.starts_with("fjall") {
        Engine::Fjall
    } else {
        Engine::Memory
    }
}

#[test]
fn crash_child() {
    let (Ok(dir), Ok(mode)) = (
        std::env::var("KIVY_TIME_CRASH_DIR"),
        std::env::var("KIVY_TIME_CRASH_MODE"),
    ) else {
        return;
    };
    let (mut s, r) = Shard::open(dir.as_ref(), &mode).unwrap();
    let mut out = std::io::stdout().lock();
    writeln!(out, "ready").unwrap();
    out.flush().unwrap();
    let mut i = r.rev;
    let mut batch = 1;
    loop {
        let end = i + batch;
        let mut res = Vec::new();
        let rev = s.apply(&mut ops(i, end), &mut res);
        assert!(res.iter().all(Result::is_ok));
        if mode.ends_with("group") {
            s.durability().wait(rev).unwrap();
            writeln!(out, "{rev}").unwrap();
            out.flush().unwrap();
        }
        i = end;
        batch = batch % 37 + 1;
    }
}

fn runs() -> usize {
    std::env::var("KIVY_TIME_CRASH_RUNS")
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
    // fjall reopens slowly in debug builds (journal replay): fewer runs.
    let n = if mode.starts_with("fjall") {
        runs() / 2
    } else {
        runs()
    };
    for run in 0..n {
        seed ^= seed << 13;
        seed ^= seed >> 7;
        seed ^= seed << 17;
        let mut child = Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "crash_child", "--nocapture", "--test-threads=1"])
            .env("KIVY_TIME_CRASH_DIR", t.path())
            .env("KIVY_TIME_CRASH_MODE", mode)
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let stdout = child.stdout.take().unwrap();
        let (ready_tx, ready) = std::sync::mpsc::channel();
        let reader = std::thread::spawn(move || {
            BufReader::new(stdout)
                .lines()
                .map_while(Result::ok)
                .inspect(|l| {
                    if l.ends_with("ready") {
                        let _ = ready_tx.send(());
                    }
                })
                .filter_map(|l| l.trim().parse::<u64>().ok())
                .max()
        });
        // Crash during writes (recovery itself is slow in debug builds).
        let _ = ready.recv_timeout(Duration::from_secs(60));
        std::thread::sleep(Duration::from_millis(5 + seed % 120));
        child.kill().unwrap(); // SIGKILL
        child.wait().unwrap();
        if let Some(a) = reader.join().unwrap() {
            last_acked = last_acked.max(a);
        }

        let (s, r) = Shard::open(t.path(), mode)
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
            fingerprint(&s.view()),
            fingerprint(&ShardView::Mem(model.reader().load_full())),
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

#[test]
fn crash_vlog_group_mode() {
    crash_runs("vlog-group");
}

#[test]
fn crash_vlog_async_mode() {
    crash_runs("vlog-async");
}

#[cfg(feature = "io-uring")]
#[test]
fn crash_uring_group_mode() {
    crash_runs("uring-group");
}

#[test]
fn crash_fjall_group_mode() {
    crash_runs("fjall-group");
}

#[test]
fn crash_fjall_async_mode() {
    crash_runs("fjall-async");
}
