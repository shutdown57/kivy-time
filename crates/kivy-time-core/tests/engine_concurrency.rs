//! Readers never block the writer and always see a consistent snapshot.
//!
//! The plan asked for a loom model of publish → reply → read. arc-swap is not
//! loom-instrumented, so a loom model would test a stand-in, not this code;
//! these real-thread tests check the same property on the real types.

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, mpsc};
use std::thread;

use kivy_time_core::time::Nanos;
use kivy_time_core::{Limits, MemoryEngine, Mode, Op, Value};

fn key(i: u64) -> Arc<str> {
    Arc::from(format!("k{}", i % 64))
}

fn ops_for(round: u64) -> Vec<Op> {
    (0..32)
        .map(|j| {
            let i = round * 32 + j;
            let t = Nanos(i64::try_from(i % 1000).unwrap());
            match i % 7 {
                0 => Op::Del { key: key(i) },
                1 | 2 => Op::Append {
                    key: Arc::from(format!("h{}", i % 8)),
                    time: t,
                    value: Value::Int(1),
                    fire: false,
                },
                3 => Op::Set {
                    key: Arc::from(format!("h{}", i % 8)),
                    time: t,
                    value: Value::None,
                    fire: true,
                    mode: Some(Mode::History {
                        max_entries: Some(50),
                        max_age_ns: None,
                    }),
                },
                _ => Op::Set {
                    key: key(i),
                    time: t,
                    value: Value::Int(i64::try_from(i).unwrap()),
                    fire: i.is_multiple_of(2),
                    mode: None,
                },
            }
        })
        .collect()
}

#[test]
fn sixteen_readers_one_writer_indexes_agree() {
    let mut e = MemoryEngine::new(Limits::default());
    let stop = Arc::new(AtomicBool::new(false));
    let checks = Arc::new(AtomicU64::new(0));
    let readers: Vec<_> = (0..16)
        .map(|_| {
            let (r, stop, checks) = (e.reader(), stop.clone(), checks.clone());
            thread::spawn(move || {
                let mut last = 0;
                while !stop.load(Ordering::Relaxed) {
                    let s = r.load_full();
                    assert!(s.rev() >= last, "revisions never go backwards");
                    last = s.rev();
                    s.check_invariants().unwrap();
                    checks.fetch_add(1, Ordering::Relaxed);
                }
            })
        })
        .collect();
    let mut out = Vec::new();
    for round in 0..400 {
        let mut ops = ops_for(round);
        e.apply(&mut ops, Nanos(500), &mut out);
    }
    stop.store(true, Ordering::Relaxed);
    for r in readers {
        r.join().unwrap();
    }
    e.snapshot().check_invariants().unwrap();
    assert!(
        checks.load(Ordering::Relaxed) > 16,
        "readers ran while writing"
    );
}

#[test]
fn read_your_writes_across_threads() {
    let mut e = MemoryEngine::new(Limits::default());
    let reader = e.reader();
    let (tx, rx) = mpsc::channel::<i64>();
    let client = thread::spawn(move || {
        // Each message is a "reply": the write it names must already be visible.
        for i in rx {
            let s = reader.load();
            let got = s.get("counter").unwrap().latest().value.clone();
            assert!(
                matches!(got, Value::Int(v) if v >= i),
                "wrote {i}, read {got:?}"
            );
        }
    });
    let mut out = Vec::new();
    for i in 0..20_000 {
        let mut ops = vec![Op::Set {
            key: Arc::from("counter"),
            time: Nanos(i),
            value: Value::Int(i),
            fire: false,
            mode: None,
        }];
        e.apply(&mut ops, Nanos(0), &mut out);
        tx.send(i).unwrap();
    }
    drop(tx);
    client.join().unwrap();
}
