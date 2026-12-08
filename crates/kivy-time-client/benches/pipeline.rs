//! Pipelined writes on one connection (`async` durability).
//! `cargo bench -p kivy-time-client --bench pipeline`; env `OPS` (default 2M),
//! `BATCH` (ops per request, default 1 and 64), `WINDOW` (requests in flight, 4096).

use std::sync::Arc;
use std::time::Instant;

use kivy_time_client::{Client, Durability};
use kivy_time_core::time::Nanos;
use kivy_time_core::{Op, RecoveryMode, Value};
use kivy_time_server::config::Config;
use kivy_time_server::unix;
use tokio::sync::watch;
use tokio::task::JoinSet;

fn env(k: &str, d: usize) -> usize {
    std::env::var(k)
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(d)
}

#[tokio::main(flavor = "multi_thread")]
async fn main() {
    let dir = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap();
    let mut cfg = Config::default();
    cfg.server.data_dir = Some(dir.path().join("data"));
    cfg.unix.path = Some(dir.path().join("kivy-time.sock"));
    let c = cfg.clone();
    let db = Arc::new(
        tokio::task::spawn_blocking(move || {
            kivy_time_server::db::open(&c, RecoveryMode::default())
                .unwrap()
                .0
        })
        .await
        .unwrap(),
    );
    let path = cfg.unix.path.clone().unwrap();
    let (_stop, rx) = watch::channel(false);
    tokio::spawn(unix::run(
        unix::bind(&path, &cfg.unix).unwrap(),
        Arc::new(unix::Ctx::new(db.clone(), &cfg)),
        rx,
    ));
    let client = Client::connect(&path, None).await.unwrap();
    let total = env("OPS", 2_000_000);
    let window = env("WINDOW", 4096);
    let batches = std::env::var("BATCH")
        .ok()
        .and_then(|v| v.parse().ok())
        .map_or(vec![1, 64], |b| vec![b]);
    println!("shards: {}, window: {window} requests", db.shards());
    for batch in batches {
        let reqs = total / batch;
        let start = Instant::now();
        let mut set: JoinSet<Result<_, kivy_time_client::ClientError>> = JoinSet::new();
        for r in 0..reqs {
            if set.len() >= window {
                set.join_next().await.unwrap().unwrap().unwrap();
            }
            let c = client.clone();
            set.spawn(async move {
                let ops = (0..batch)
                    .map(|i| Op::Set {
                        key: Arc::from(format!("k{}", (r * batch + i) % 100_000)),
                        time: Nanos(1),
                        value: Value::Int(1),
                        fire: false,
                        mode: None,
                    })
                    .collect();
                c.write(ops, Durability::Async).await.map(drop)
            });
        }
        while let Some(r) = set.join_next().await {
            r.unwrap().unwrap();
        }
        let s = start.elapsed().as_secs_f64();
        println!(
            "batch {batch:>3}: {:>9.0} ops/s, {:>8.0} requests/s",
            (reqs * batch) as f64 / s,
            reqs as f64 / s
        );
    }
}
