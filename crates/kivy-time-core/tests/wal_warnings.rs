//! `cargo test -p kivy-time-core --features failpoints --test wal_warnings`
#![cfg(feature = "failpoints")]

use std::io::Write;
use std::sync::{Arc, Mutex};

use kivy_time_core::time::Nanos;
use std::time::Duration;

use kivy_time_core::{DataDir, FlushLimits, Op, Store, StoreConfig, Value};

#[derive(Clone, Default)]
struct Buf(Arc<Mutex<Vec<u8>>>);

impl Write for Buf {
    fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(b);
        Ok(b.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

// One test: the failpoint registry and the subscriber are global.
#[test]
fn slow_fsync_is_logged() {
    let buf = Buf::default();
    let w = buf.clone();
    tracing_subscriber::fmt()
        .with_writer(move || w.clone())
        .with_ansi(false)
        .init();
    let scenario = fail::FailScenario::setup();
    let t = tempfile::tempdir().unwrap();
    let dd = DataDir::open(t.path(), 1).unwrap();
    let cfg = StoreConfig {
        flush: FlushLimits {
            max_unflushed_bytes: 64 << 20,
            max_unflushed_age: Duration::from_millis(10),
        },
        ..StoreConfig::default()
    };
    let (mut s, _) = Store::open(&dd, 0, cfg).unwrap();
    fail::cfg("wal-fsync", "sleep(600)").unwrap();
    let mut out = Vec::new();
    let op = |i: i64| Op::Set {
        key: Arc::from(format!("k{i}")),
        time: Nanos(i),
        value: Value::Int(i),
        fire: false,
        mode: None,
    };
    s.apply(&mut vec![op(1)], Nanos(1), &mut out);
    std::thread::sleep(Duration::from_millis(50));
    // The first write is unsynced for longer than 10 ms: this one stalls.
    let rev = s.apply(&mut vec![op(2)], Nanos(1), &mut out);
    s.durability().wait(rev).unwrap();
    fail::remove("wal-fsync");
    scenario.teardown();
    let log = String::from_utf8(buf.0.lock().unwrap().clone()).unwrap();
    assert!(
        log.contains("WARN") && log.contains("slow WAL fdatasync"),
        "{log}"
    );
    assert!(log.contains("writes stalled"), "{log}");
}
