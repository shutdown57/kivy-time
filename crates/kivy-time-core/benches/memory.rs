//! Resident memory per entry. Run: `cargo bench -p kivy-time-core --bench memory`.
//! Linux only (reads /proc/self/statm).

use std::sync::Arc;

use kivy_time_core::time::Nanos;
use kivy_time_core::{Limits, MemoryEngine, Op, Value};

fn rss_bytes() -> u64 {
    let statm = std::fs::read_to_string("/proc/self/statm").expect("Linux /proc");
    let pages: u64 = statm.split_whitespace().nth(1).unwrap().parse().unwrap();
    pages * 4096
}

fn main() {
    if std::env::args().any(|a| a == "--list") {
        return; // `cargo bench -- --list` / nextest probing
    }
    for n in [1_000_000usize, 10_000_000] {
        let before = rss_bytes();
        let mut e = MemoryEngine::new(Limits::default());
        let mut out = Vec::new();
        let mut ops = Vec::with_capacity(10_000);
        for i in 0..n {
            let t = Nanos(i64::try_from(i).unwrap() * 1000);
            ops.push(Op::Set {
                key: Arc::from(format!("key:{i:08}")),
                time: t,
                value: Value::Int(1),
                fire: true,
                mode: None,
            });
            if ops.len() == 10_000 {
                e.apply(&mut ops, Nanos(0), &mut out);
                out.clear();
            }
        }
        e.apply(&mut ops, Nanos(0), &mut out);
        let used = rss_bytes().saturating_sub(before);
        let s = e.snapshot().stats();
        println!(
            "{n:>10} single keys (pending, int value, 12-byte key): {} MiB RSS, {} B/entry",
            used >> 20,
            used / n as u64
        );
        assert_eq!(s.entries, n);
        drop(e);
    }
}
