//! `cargo test -p kivy-time-core --features io-uring,failpoints --test uring`
#![cfg(feature = "io-uring")]

use std::sync::Arc;

use kivy_time_core::time::Nanos;
use kivy_time_core::{DataDir, Op, Store, StoreConfig, Value};

/// io_uring refused (EPERM, as under Docker's seccomp profile or
/// `kernel.io_uring_disabled`): the WAL falls back to std I/O and works.
#[cfg(feature = "failpoints")]
#[test]
fn falls_back_when_io_uring_is_refused() {
    let scenario = fail::FailScenario::setup();
    fail::cfg("uring-setup", "return").unwrap();
    let t = tempfile::tempdir().unwrap();
    let cfg = StoreConfig {
        io_uring: true,
        ..StoreConfig::default()
    };
    {
        let dd = DataDir::open(t.path(), 1).unwrap();
        let (mut s, _) = Store::open(&dd, 0, cfg.clone()).unwrap();
        let mut out = Vec::new();
        let ops = (0..100)
            .map(|i| Op::Set {
                key: Arc::from(format!("k{i}")),
                time: Nanos(i),
                value: Value::Int(i),
                fire: false,
                mode: None,
            })
            .collect();
        let rev = s.apply(&mut { ops }, Nanos(1), &mut out);
        assert!(out.iter().all(Result::is_ok));
        s.durability().wait(rev).unwrap();
    }
    let dd = DataDir::open(t.path(), 1).unwrap();
    let (_, r) = Store::open(&dd, 0, cfg).unwrap();
    assert_eq!(r.rev, 100);
    scenario.teardown();
}

/// std vs io_uring WAL I/O on a real disk (not tmpfs):
/// `KIVY_TIME_BENCH_DIR=<dir on disk> cargo test --release -p kivy-time-core --features io-uring --test uring bench -- --ignored --nocapture`
#[test]
#[ignore = "benchmark"]
fn bench_wal_io() {
    let base =
        std::env::var("KIVY_TIME_BENCH_DIR").unwrap_or_else(|_| "../../target/uring-bench".into());
    std::fs::create_dir_all(&base).unwrap();
    for round in 0..2 {
        for io_uring in [false, true] {
            let t = tempfile::tempdir_in(&base).unwrap();
            let dd = DataDir::open(t.path(), 1).unwrap();
            let cfg = StoreConfig {
                io_uring,
                ..StoreConfig::default()
            };
            let (mut s, _) = Store::open(&dd, 0, cfg).unwrap();
            let op = |i: i64| Op::Set {
                key: Arc::from(format!("k{}", i % 10_000)),
                time: Nanos(i),
                value: Value::str("0123456789012345678901234567890123456789"),
                fire: false,
                mode: None,
            };
            // Group commit: one client, 64-op batches, each waits for its fsync.
            let start = std::time::Instant::now();
            let mut i = 0;
            while start.elapsed().as_secs_f64() < 2.0 {
                let mut out = Vec::new();
                let rev = s.apply(&mut (i..i + 64).map(op).collect(), Nanos(1), &mut out);
                s.durability().wait(rev).unwrap();
                i += 64;
            }
            let group = i as f64 / start.elapsed().as_secs_f64();
            // Async: 1000-op batches, no waiting (the flusher syncs behind).
            let start = std::time::Instant::now();
            let n = 1_000_000;
            for b in 0..n / 1000 {
                let mut out = Vec::new();
                s.apply(
                    &mut (b * 1000..b * 1000 + 1000).map(op).collect(),
                    Nanos(1),
                    &mut out,
                );
            }
            let rev = s.rev();
            s.durability().wait(rev).unwrap();
            let asy = n as f64 / start.elapsed().as_secs_f64();
            eprintln!(
                "round {round} io_uring={io_uring}: group {group:.0} ops/s, async {asy:.0} ops/s"
            );
        }
    }
}
