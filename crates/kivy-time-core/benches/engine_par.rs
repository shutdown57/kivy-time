//! In-memory engine only (no WAL, no channels): N independent engines on N
//! threads, worst-case random updates. Shows how ops per publish (batch size)
//! and core count limit write throughput.
//! `cargo bench -p kivy-time-core --bench engine_par`; env KIVY_TIME_BENCH_BATCH (ops per
//! apply, default "1024,65536"), KIVY_TIME_BENCH_THREADS (default "1,4,16").

use std::sync::Arc;
use std::time::Instant;

use kivy_time_core::time::Nanos;
use kivy_time_core::{Limits, MemoryEngine, Op, Value};

fn list(k: &str, d: &str) -> Vec<u64> {
    std::env::var(k)
        .unwrap_or_else(|_| d.into())
        .split(',')
        .map(|s| s.trim().parse().unwrap())
        .collect()
}

fn main() {
    const OPS: u64 = 4_000_000;
    const KEYS: u64 = 1_000_000;
    for batch in list("KIVY_TIME_BENCH_BATCH", "1024,65536") {
        for n in list("KIVY_TIME_BENCH_THREADS", "1,4,16") {
            let start = Instant::now();
            let hs: Vec<_> = (0..n)
                .map(|t| {
                    std::thread::spawn(move || {
                        let mut e = MemoryEngine::new(Limits::default());
                        let mut x = 0x9E37_79B9_7F4A_7C15u64 ^ (t + 1);
                        let (mut res, mut done) = (Vec::new(), 0);
                        while done < OPS / n {
                            let mut ops: Vec<Op> = (0..batch)
                                .map(|_| {
                                    x ^= x << 13;
                                    x ^= x >> 7;
                                    x ^= x << 17;
                                    let key = Arc::from(format!("key-{}", x % (KEYS / n)));
                                    Op::Set {
                                        key,
                                        time: Nanos(4_000_000_000_000_000_000),
                                        value: Value::Int(1),
                                        fire: true,
                                        mode: None,
                                    }
                                })
                                .collect();
                            res.clear();
                            e.apply(&mut ops, Nanos(1), &mut res);
                            done += batch;
                        }
                    })
                })
                .collect();
            for h in hs {
                h.join().unwrap();
            }
            let rate = OPS as f64 / start.elapsed().as_secs_f64();
            println!("batch={batch:>6} threads={n:>2} {:>5.2}M ops/s", rate / 1e6);
        }
    }
}
