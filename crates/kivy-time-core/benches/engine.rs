//! P3 benches: point reads, batched writes, scans.
//! Run: `cargo bench -p kivy-time-core --bench engine`; `KIVY_TIME_BENCH_KEYS=62500` sets the
//! key count (default 1M; 62.5K ≈ 1M spread over 16 shards).

use std::hint::black_box;
use std::sync::Arc;

use criterion::{BatchSize, Criterion, Throughput, criterion_group, criterion_main};
use kivy_time_core::time::{Nanos, TimeRange};
use kivy_time_core::{Key, Limits, MemoryEngine, Mode, Op, Value};

const NOW: Nanos = Nanos(1_000_000_000);

fn key(i: usize) -> Key {
    Arc::from(format!("key:{i:08}"))
}

fn set(key: Key, i: usize) -> Op {
    let t = Nanos(i64::try_from(i).unwrap() * 1000);
    Op::Set {
        key,
        time: t,
        value: Value::Int(1),
        fire: true,
        mode: None,
    }
}

fn n() -> usize {
    std::env::var("KIVY_TIME_BENCH_KEYS")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(1_000_000)
}

fn loaded(n: usize) -> (MemoryEngine, Vec<Key>) {
    let mut e = MemoryEngine::new(Limits::default());
    let keys: Vec<Key> = (0..n).map(key).collect();
    let mut out = Vec::new();
    for chunk in keys.chunks(10_000).enumerate() {
        let mut ops: Vec<Op> = chunk
            .1
            .iter()
            .enumerate()
            .map(|(j, k)| set(k.clone(), chunk.0 * 10_000 + j))
            .collect();
        e.apply(&mut ops, NOW, &mut out);
        out.clear();
    }
    (e, keys)
}

fn benches(c: &mut Criterion) {
    let n = n();
    let (mut e, keys) = loaded(n);
    let r = e.reader();
    // a fixed pseudo-random order so lookups miss the cache like real traffic
    let order: Vec<usize> = (0..n).map(|i| i.wrapping_mul(2_654_435_761) % n).collect();

    let mut g = c.benchmark_group(format!("read_{n}_keys"));
    let mut i = 0;
    g.bench_function("get", |b| {
        b.iter(|| {
            i = (i + 1) % n;
            let s = r.load();
            black_box(s.get(&keys[order[i]]).map(|k| k.latest().time));
        });
    });
    g.bench_function("next_due_100", |b| {
        b.iter(|| black_box(r.load().next_due(100).len()));
    });
    g.bench_function("range_page_100", |b| {
        let s = r.load_full();
        let tr = TimeRange {
            start: Nanos(i64::try_from(n / 2).unwrap() * 1000),
            end: Nanos(i64::MAX),
        };
        b.iter(|| black_box(s.range(tr, None, 100).items.len()));
    });
    g.bench_function("keys_prefix_page_100", |b| {
        let s = r.load_full();
        b.iter(|| black_box(s.keys("key:0000", None, 100).items.len()));
    });
    g.finish();

    let mut g = c.benchmark_group(format!("write_{n}_keys"));
    g.throughput(Throughput::Elements(1000));
    let mut round = 0usize;
    let mut out = Vec::with_capacity(1000);
    g.bench_function("batch_1000_updates", |b| {
        b.iter_batched(
            || {
                round += 1;
                (0..1000)
                    .map(|j| set(keys[order[(round * 1000 + j) % n]].clone(), j))
                    .collect::<Vec<_>>()
            },
            |mut ops| {
                out.clear();
                e.apply(&mut ops, NOW, &mut out);
            },
            BatchSize::SmallInput,
        );
    });
    let hist = Mode::History {
        max_entries: Some(10),
        max_age_ns: None,
    };
    let hkeys: Vec<Key> = (0..1000).map(|i| Arc::from(format!("h:{i}"))).collect();
    g.bench_function("batch_1000_history_appends_max10", |b| {
        b.iter_batched(
            || {
                round += 1;
                hkeys
                    .iter()
                    .enumerate()
                    .map(|(j, k)| Op::Set {
                        key: k.clone(),
                        time: Nanos(i64::try_from(round * 1000 + j).unwrap()),
                        value: Value::Int(1),
                        fire: true,
                        mode: Some(hist),
                    })
                    .collect::<Vec<_>>()
            },
            |mut ops| {
                out.clear();
                e.apply(&mut ops, NOW, &mut out);
            },
            BatchSize::SmallInput,
        );
    });
    g.finish();
}

criterion_group!(engine, benches);
criterion_main!(engine);
