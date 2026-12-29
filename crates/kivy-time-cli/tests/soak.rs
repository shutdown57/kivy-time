//! Soak and chaos against the real `kivy-time serve` (ignored: long-running).
//!
//! `soak_steady`: mixed load (writes, scheduled fires, a watch, a durable
//! subscription read + ack, socket and HTTP reads) while the server's RSS,
//! open fds and get latency are sampled. Fails on a growth trend.
//!
//! `soak_sigkill`: the same writers, while the server is SIGKILLed and
//! restarted over and over. Every key has one writer with increasing
//! values; after each restart, no key may be below its last acked value.
//!
//! `KIVY_TIME_SOAK_SECS` (default 60) sets the length:
//! `KIVY_TIME_SOAK_SECS=1800 cargo test --release -p kivy-time-cli --test soak -- --ignored --nocapture`

use std::collections::HashMap;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use kivy_time_client::{Client, Durability, Response, Resume};
use kivy_time_core::time::Nanos;
use kivy_time_core::{Cursor, Filter, Op, SubConfig, Value};

const BIN: &str = env!("CARGO_BIN_EXE_kivy-time");
const WRITERS: u64 = 4;
const KEYS_PER_WRITER: u64 = 2_000;

fn secs() -> u64 {
    std::env::var("KIVY_TIME_SOAK_SECS")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(60)
}

struct Server {
    root: PathBuf,
    http: u16,
    child: Child,
}

impl Server {
    fn start(root: &Path, http: u16) -> Self {
        let set = |s: String| ["--set".to_owned(), s];
        let mut args = vec!["serve".to_owned()];
        for s in [
            format!("server.data_dir=\"{}\"", root.join("data").display()),
            format!("unix.path=\"{}\"", root.join("s.sock").display()),
            format!("http.listen=\"127.0.0.1:{http}\""),
            "storage.shards=4".into(),
            "storage.wal_segment_bytes=4194304".into(),
            // Fired events are kept 10 s (default 1 h), so retained data levels
            // off during the warm-up and any later RSS growth is a leak.
            "events.replay_window_secs=10".into(),
        ] {
            args.extend(set(s));
        }
        let child = Command::new(BIN)
            .args(&args)
            .env("RUST_LOG", "warn")
            .stdout(Stdio::null())
            .stderr(Stdio::inherit())
            .spawn()
            .unwrap();
        Self {
            root: root.to_owned(),
            http,
            child,
        }
    }

    fn sock(&self) -> PathBuf {
        self.root.join("s.sock")
    }

    fn kill(&mut self) {
        let _ = self.child.kill(); // SIGKILL
        let _ = self.child.wait();
    }

    /// (RSS in KiB, open fds) of the server process.
    fn usage(&self) -> (u64, usize) {
        let pid = self.child.id();
        let status = std::fs::read_to_string(format!("/proc/{pid}/status")).unwrap_or_default();
        let rss = status
            .lines()
            .find_map(|l| l.strip_prefix("VmRSS:"))
            .and_then(|v| v.trim().trim_end_matches(" kB").parse().ok())
            .unwrap_or(0);
        let fds = std::fs::read_dir(format!("/proc/{pid}/fd")).map_or(0, Iterator::count);
        (rss, fds)
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        self.kill();
    }
}

fn free_port() -> u16 {
    std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port()
}

async fn connect(path: &Path) -> Client {
    let t = Instant::now();
    loop {
        if let Ok(c) = Client::connect(path, None).await {
            return c;
        }
        assert!(
            t.elapsed() < Duration::from_secs(30),
            "server did not come back"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

fn key(w: u64, k: u64) -> String {
    format!("soak/w{w}/{k:05}")
}

/// Last acked value per key, kept by the key's only writer.
type Acked = Arc<Mutex<HashMap<String, i64>>>;

/// Writes increasing values round-robin over its keys, `Group` durability;
/// every fifth key is due in a second and fires. Such a key is left alone until
/// it has fired: on a fast disk (tmpfs) the next round comes sooner and would
/// push its due time out forever. Retries until acked.
fn writer(
    path: PathBuf,
    w: u64,
    acked: Acked,
    stop: Arc<AtomicBool>,
) -> tokio::task::JoinHandle<u64> {
    tokio::spawn(async move {
        let mut c = connect(&path).await;
        let mut fired_by = HashMap::new();
        let (mut n, mut writes) = (0u64, 0u64);
        while !stop.load(Ordering::Relaxed) {
            n += 1;
            let k = key(w, n % KEYS_PER_WRITER);
            let fire = n.is_multiple_of(5);
            let now = Nanos::now().0;
            if fire && fired_by.get(&k).is_some_and(|t| now < *t) {
                continue;
            }
            let at = if fire {
                fired_by.insert(k.clone(), now + 1_500_000_000); // due + slack
                now + 1_000_000_000
            } else {
                4_000_000_000_000_000_000
            };
            let op = Op::Set {
                key: Arc::from(k.as_str()),
                time: Nanos(at),
                value: Value::Int(n.cast_signed()),
                fire,
                mode: None,
            };
            match c.write(vec![op], Durability::Group).await {
                Ok(r) if r[0].is_ok() => {
                    writes += 1;
                    acked.lock().unwrap().insert(k, n.cast_signed());
                }
                Ok(r) => panic!("write {k}: {:?}", r[0]),
                Err(_) => c = connect(&path).await, // server restarting
            }
        }
        writes
    })
}

#[allow(clippy::cast_possible_truncation)]
fn http_get(port: u16, k: &str) -> Option<u64> {
    let t = Instant::now();
    let mut s = TcpStream::connect(("127.0.0.1", port)).ok()?;
    write!(
        s,
        "GET /v1/keys/{} HTTP/1.1\r\nHost: l\r\nConnection: close\r\n\r\n",
        k.replace('/', "%2F")
    )
    .ok()?;
    let mut r = BufReader::new(s);
    let mut line = String::new();
    r.read_line(&mut line).ok()?;
    let mut rest = Vec::new();
    r.read_to_end(&mut rest).ok()?;
    (line.starts_with("HTTP/1.1 200") || line.starts_with("HTTP/1.1 404"))
        .then(|| t.elapsed().as_nanos() as u64)
}

/// Sum of a gauge over shards, from `/metrics`.
fn gauge(port: u16, name: &str) -> u64 {
    let Ok(mut s) = TcpStream::connect(("127.0.0.1", port)) else {
        return 0;
    };
    let _ = write!(
        s,
        "GET /metrics HTTP/1.1\r\nHost: l\r\nConnection: close\r\n\r\n"
    );
    let mut body = String::new();
    let _ = s.read_to_string(&mut body);
    body.lines()
        .filter(|l| l.starts_with(name) && l[name.len()..].starts_with(['{', ' ']))
        .filter_map(|l| l.rsplit(' ').next()?.parse::<u64>().ok())
        .sum()
}

fn p99(mut v: Vec<u64>) -> u64 {
    if v.is_empty() {
        return 0;
    }
    v.sort_unstable();
    v[(v.len() - 1) * 99 / 100]
}

#[tokio::test(flavor = "multi_thread", worker_threads = 8)]
#[ignore = "soak: minutes long"]
async fn soak_steady() {
    let dir = tempfile::tempdir().unwrap();
    let srv = Server::start(dir.path(), free_port());
    let path = srv.sock();
    let c = connect(&path).await;
    let stop = Arc::new(AtomicBool::new(false));
    let acked: Acked = Arc::default();
    let writers: Vec<_> = (0..WRITERS)
        .map(|w| writer(path.clone(), w, acked.clone(), stop.clone()))
        .collect();

    // A watch and a durable subscription consume every fired event.
    let (watched, consumed) = (Arc::new(AtomicU64::new(0)), Arc::new(AtomicU64::new(0)));
    let mut w = Resume::new(
        &path,
        None,
        Filter::Prefix("soak/".into()),
        Cursor::default(),
        1024,
    );
    let (wc, s1) = (watched.clone(), stop.clone());
    let watcher = tokio::spawn(async move {
        while !s1.load(Ordering::Relaxed) {
            if let Ok(Ok(Response::Event(_))) =
                tokio::time::timeout(Duration::from_millis(200), w.next()).await
            {
                wc.fetch_add(1, Ordering::Relaxed);
            }
        }
    });
    c.sub_create(
        "soak",
        SubConfig {
            filter: Filter::Prefix("soak/".into()),
            ..SubConfig::default()
        },
    )
    .await
    .unwrap();
    let (cc, s2, p2) = (consumed.clone(), stop.clone(), path.clone());
    let consumer = tokio::spawn(async move {
        let c = connect(&p2).await;
        while !s2.load(Ordering::Relaxed) {
            let evs = c.fetch("soak", "c1", 256).await.unwrap();
            if evs.is_empty() {
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
            for e in evs {
                assert!(c.ack("soak", e.id).await.unwrap());
                cc.fetch_add(1, Ordering::Relaxed);
            }
        }
    });

    // Sample every 5 s: RSS, fds, socket and HTTP get p99 over the window.
    let start = Instant::now();
    let mut samples = Vec::new();
    let mut i = 0u64;
    while start.elapsed() < Duration::from_secs(secs()) {
        let window = Instant::now();
        let (mut sock_ns, mut http_ns) = (Vec::new(), Vec::new());
        while window.elapsed() < Duration::from_secs(5) {
            i += 1;
            let k = key(i % WRITERS, i % KEYS_PER_WRITER);
            let t = Instant::now();
            c.get(&k).await.unwrap();
            #[allow(clippy::cast_possible_truncation)]
            sock_ns.push(t.elapsed().as_nanos() as u64);
            if i.is_multiple_of(10) {
                let port = srv.http;
                let kk = k.clone();
                if let Some(ns) = tokio::task::spawn_blocking(move || http_get(port, &kk))
                    .await
                    .unwrap()
                {
                    http_ns.push(ns);
                }
            }
            tokio::time::sleep(Duration::from_micros(200)).await;
        }
        let (rss, fds) = srv.usage();
        let s = (rss, fds, p99(sock_ns), p99(http_ns));
        eprintln!(
            "t={:>4}s rss {:>7} KiB fds {:>3} get p99 socket {:>6} ns http {:>7} ns watched {} consumed {} entries {} events {}",
            start.elapsed().as_secs(),
            s.0,
            s.1,
            s.2,
            s.3,
            watched.load(Ordering::Relaxed),
            consumed.load(Ordering::Relaxed),
            gauge(srv.http, "kivy_time_entries"),
            gauge(srv.http, "kivy_time_events_retained"),
        );
        samples.push(s);
    }
    stop.store(true, Ordering::Relaxed);
    let writes: u64 = futures_join(writers).await.iter().sum();
    watcher.await.unwrap();
    consumer.await.unwrap();
    eprintln!("writes acked: {writes}");

    // No growth trend: the last quarter vs the second quarter (the first is
    // warm-up). RSS may move with allocator noise; fds must not grow.
    let q = samples.len() / 4;
    assert!(q >= 1, "run at least 20 s");
    let mean = |s: &[(u64, usize, u64, u64)]| s.iter().map(|x| x.0).sum::<u64>() / s.len() as u64;
    let (early, late) = (
        mean(&samples[q..2 * q]),
        mean(&samples[samples.len() - q..]),
    );
    assert!(
        late <= early + early / 5 + 16 * 1024,
        "RSS grew: {early} → {late} KiB"
    );
    let max_fds = samples[q..].iter().map(|s| s.1).max().unwrap();
    assert!(
        max_fds <= samples[q].1 + 4,
        "fds grew: {} → {max_fds}",
        samples[q].1
    );
    assert!(consumed.load(Ordering::Relaxed) > 0 && watched.load(Ordering::Relaxed) > 0);
}

async fn futures_join(hs: Vec<tokio::task::JoinHandle<u64>>) -> Vec<u64> {
    let mut out = Vec::new();
    for h in hs {
        out.push(h.await.unwrap());
    }
    out
}

#[tokio::test(flavor = "multi_thread", worker_threads = 8)]
#[ignore = "chaos: minutes long"]
async fn soak_sigkill() {
    let dir = tempfile::tempdir().unwrap();
    let port = free_port();
    let mut srv = Server::start(dir.path(), port);
    let path = srv.sock();
    let stop = Arc::new(AtomicBool::new(false));
    let acked: Acked = Arc::default();
    let writers: Vec<_> = (0..WRITERS)
        .map(|w| writer(path.clone(), w, acked.clone(), stop.clone()))
        .collect();
    let start = Instant::now();
    let mut kills = 0;
    while start.elapsed() < Duration::from_secs(secs()) {
        // Random-ish uptime between kills: 0.5–3 s.
        let up = 500 + u64::from(start.elapsed().subsec_micros() % 2500);
        tokio::time::sleep(Duration::from_millis(up)).await;
        let before = acked.lock().unwrap().clone();
        srv.kill();
        kills += 1;
        srv = Server::start(dir.path(), port);
        let c = connect(&path).await;
        let mut checked = 0;
        for (k, v) in &before {
            let got = c.get(k).await.unwrap().map(|ke| match ke.latest().value {
                Value::Int(x) => x,
                ref x => panic!("{k}: {x:?}"),
            });
            assert!(
                got.is_some_and(|g| g >= *v),
                "kill {kills}: {k} acked {v}, found {got:?}"
            );
            checked += 1;
        }
        eprintln!("kill {kills}: {checked} acked keys intact");
    }
    stop.store(true, Ordering::Relaxed);
    futures_join(writers).await;
    assert!(kills >= 3, "too short to kill a few times");
}
