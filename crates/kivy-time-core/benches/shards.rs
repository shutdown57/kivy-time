//! Write throughput vs shard count.
//! `cargo bench -p kivy-time-core --bench shards`
//! Env: KIVY_TIME_BENCH_DIR (default target/tmp/bench-data, use a real disk),
//! KIVY_TIME_BENCH_OPS (default 4M), KIVY_TIME_BENCH_KEYS (1M), KIVY_TIME_BENCH_CLIENTS (8),
//! KIVY_TIME_BENCH_BATCH (ops per client call, 16), KIVY_TIME_BENCH_SHARDS ("1,2,4,8,16"),
//! KIVY_TIME_BENCH_MODE (async|group), KIVY_TIME_BENCH_WINDOW (calls in flight per client, 2048).

use std::sync::Arc;
use std::time::Instant;

use kivy_time_core::time::Nanos;
use kivy_time_core::{Db, DbConfig, DurabilityMode, Op, Request, Value};
use tokio::sync::oneshot;

fn env<T: std::str::FromStr>(k: &str, d: T) -> T {
    std::env::var(k)
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(d)
}

fn main() {
    let dir = std::path::PathBuf::from(
        std::env::var("KIVY_TIME_BENCH_DIR")
            .unwrap_or_else(|_| concat!(env!("CARGO_TARGET_TMPDIR"), "/bench-data").into()),
    );
    let total: u64 = env("KIVY_TIME_BENCH_OPS", 4_000_000);
    let keys: u64 = env("KIVY_TIME_BENCH_KEYS", 1_000_000);
    let clients: u64 = env("KIVY_TIME_BENCH_CLIENTS", 8);
    let batch: u64 = env("KIVY_TIME_BENCH_BATCH", 16);
    let mode = match std::env::var("KIVY_TIME_BENCH_MODE").as_deref() {
        Ok("group") => DurabilityMode::Group,
        _ => DurabilityMode::Async,
    };
    let shard_list =
        std::env::var("KIVY_TIME_BENCH_SHARDS").unwrap_or_else(|_| "1,2,4,8,16".into());
    println!("ops={total} keys={keys} clients={clients} batch={batch} mode={mode:?}");
    for n in shard_list
        .split(',')
        .map(|s| s.trim().parse::<u16>().unwrap())
    {
        let _ = std::fs::remove_dir_all(&dir);
        let (db, _) = Db::open(&dir, n, &DbConfig::default()).unwrap();
        let db = Arc::new(db);
        let start = Instant::now();
        let hs: Vec<_> = (0..clients)
            .map(|c| {
                let db = db.clone();
                std::thread::spawn(move || client(&db, c, total / clients, keys, batch, mode))
            })
            .collect();
        for h in hs {
            h.join().unwrap();
        }
        let el = start.elapsed();
        let rate = total as f64 / el.as_secs_f64();
        println!("shards={n:>2}  {:>6.2}M ops/s  ({el:.2?})", rate / 1e6);
        drop(db);
    }
    let _ = std::fs::remove_dir_all(&dir);
}

/// Sends `ops` random-key sets, `batch` per call, keeping up to KIVY_TIME_BENCH_WINDOW calls in flight.
fn client(db: &Db, c: u64, ops: u64, keys: u64, batch: u64, mode: DurabilityMode) {
    let window: usize = env("KIVY_TIME_BENCH_WINDOW", 2048);
    let mut x = 0x9E37_79B9_7F4A_7C15u64 ^ (c + 1);
    let mut inflight = std::collections::VecDeque::new();
    let mut per: Vec<Vec<Op>> = vec![Vec::new(); db.shards().into()];
    let mut sent = 0;
    while sent < ops {
        for _ in 0..batch {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            let key: Arc<str> = Arc::from(format!("key-{}", x % keys));
            let s = db.shard_for(&key);
            // Far-future, firing: the worst case (every entry stays in `due`).
            per[s].push(Op::Set {
                key,
                time: Nanos(4_000_000_000_000_000_000),
                value: Value::Int(1),
                fire: true,
                mode: None,
            });
        }
        sent += batch;
        for (s, ops) in per.iter_mut().enumerate() {
            if ops.is_empty() {
                continue;
            }
            let (reply, rx) = oneshot::channel();
            db.sender(s)
                .blocking_send(Request {
                    ops: std::mem::take(ops),
                    durability: mode,
                    reply,
                })
                .unwrap();
            inflight.push_back(rx);
        }
        while inflight.len() > window {
            inflight.pop_front().unwrap().blocking_recv().unwrap();
        }
    }
    for rx in inflight {
        rx.blocking_recv().unwrap();
    }
}
