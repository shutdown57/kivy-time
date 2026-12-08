//! Round-trip latency of a single `get`, one request at a time, against the
//! real `kivy-time serve`: over the Unix socket (`kivy-time-client`) and over HTTP
//! (a raw keep-alive connection, so no client library is measured).
//!
//! `cargo test --release -p kivy-time-cli --test latency -- --ignored --nocapture`

use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpStream;
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::time::{Duration, Instant};

use kivy_time_client::{Client, Durability};
use kivy_time_core::time::Nanos;
use kivy_time_core::{Op, Value};

const BIN: &str = env!("CARGO_BIN_EXE_kivy-time");
const KEYS: u64 = 10_000;

fn free_port() -> u16 {
    std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port()
}

fn report(name: &str, mut ns: Vec<u64>) {
    ns.sort_unstable();
    let p = |q: usize| Duration::from_nanos(ns[(ns.len() - 1) * q / 1000]);
    eprintln!(
        "{name}: n {} p50 {:?} p99 {:?} p99.9 {:?} max {:?}",
        ns.len(),
        p(500),
        p(990),
        p(999),
        Duration::from_nanos(*ns.last().unwrap())
    );
}

fn key(i: u64) -> String {
    format!("lat/{i:05}")
}

#[allow(clippy::cast_possible_truncation)] // a round trip is far below 584 years
fn elapsed_ns(t: Instant) -> u64 {
    t.elapsed().as_nanos() as u64
}

#[test]
#[ignore = "benchmark"]
fn get_round_trip() {
    let dir = tempfile::tempdir().unwrap();
    let (sock, port) = (dir.path().join("s.sock"), free_port());
    let mut child = Command::new(BIN)
        .args(["serve", "--set"])
        .arg(format!(
            "server.data_dir=\"{}\"",
            dir.path().join("d").display()
        ))
        .args(["--set"])
        .arg(format!("unix.path=\"{}\"", sock.display()))
        .args(["--set"])
        .arg(format!("http.listen=\"127.0.0.1:{port}\""))
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    rt.block_on(async {
        let t = Instant::now();
        let c = loop {
            if let Ok(c) = Client::connect(&sock, None).await {
                break c;
            }
            assert!(
                t.elapsed() < Duration::from_secs(10),
                "server did not start"
            );
            tokio::time::sleep(Duration::from_millis(20)).await;
        };
        let ops = (0..KEYS)
            .map(|i| Op::Set {
                key: Arc::from(key(i)),
                time: Nanos(4_000_000_000_000_000_000),
                value: Value::Int(i.cast_signed()),
                fire: false,
                mode: None,
            })
            .collect();
        c.write(ops, Durability::Sync).await.unwrap();
        let mut x = 0x9e37_79b9_7f4a_7c15u64;
        let mut next = || {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            key(x % KEYS)
        };
        for _ in 0..10_000 {
            c.get(&next()).await.unwrap().unwrap(); // warm-up
        }
        let mut ns = Vec::with_capacity(100_000);
        for _ in 0..100_000 {
            let k = next();
            let t = Instant::now();
            c.get(&k).await.unwrap().unwrap();
            ns.push(elapsed_ns(t));
        }
        report("socket get", ns);
    });

    let s = TcpStream::connect(("127.0.0.1", port)).unwrap();
    s.set_nodelay(true).unwrap();
    let mut w = s.try_clone().unwrap();
    let mut r = BufReader::new(s);
    let mut get = |k: &str| {
        write!(
            w,
            "GET /v1/keys/{} HTTP/1.1\r\nHost: l\r\n\r\n",
            k.replace('/', "%2F")
        )
        .unwrap();
        let (mut line, mut len) = (String::new(), 0usize);
        r.read_line(&mut line).unwrap();
        assert!(line.starts_with("HTTP/1.1 200"), "{line}");
        loop {
            line.clear();
            r.read_line(&mut line).unwrap();
            if line == "\r\n" {
                break;
            }
            if let Some(v) = line.to_ascii_lowercase().strip_prefix("content-length:") {
                len = v.trim().parse().unwrap();
            }
        }
        let mut body = vec![0; len];
        r.read_exact(&mut body).unwrap();
    };
    for i in 0..10_000 {
        get(&key(i % KEYS));
    }
    let mut ns = Vec::with_capacity(50_000);
    for i in 0..50_000u64 {
        let k = key(i.wrapping_mul(7919) % KEYS);
        let t = Instant::now();
        get(&k);
        ns.push(elapsed_ns(t));
    }
    report("HTTP get", ns);
    let _ = child.kill();
    let _ = child.wait();
}
