//! Webhooks and hooks against real receivers / commands.

use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use axum::body::Bytes;
use axum::extract::State;
use axum::http::{HeaderMap, StatusCode, Uri};
use axum::response::IntoResponse;
use kivy_time_core::time::Nanos;
use kivy_time_core::{Db, DurabilityMode, Op, RecoveryMode, Value};
use kivy_time_server::config::{Config, Endpoint, Hook};
use tokio::sync::watch;

const SECRET: &str = "whsec_MfKQ9r8GKYqrTwjUPD8ILPZIo2LaLaSw";
const SECRET2: &str = "whsec_dGhpcyBpcyB0aGUgc2Vjb25kIHNlY3JldCEh";

/// (status, Retry-After)
type Reply = (u16, Option<&'static str>);

#[derive(Default)]
struct Rx {
    /// (path, headers, body, when)
    got: Mutex<Vec<(String, HeaderMap, Bytes, Instant)>>,
    /// Responses per path: (status, Retry-After); then 200.
    script: Mutex<HashMap<String, VecDeque<Reply>>>,
}

impl Rx {
    fn hits(&self, path: &str) -> Vec<(HeaderMap, Bytes, Instant)> {
        self.got
            .lock()
            .unwrap()
            .iter()
            .filter(|g| g.0 == path)
            .map(|g| (g.1.clone(), g.2.clone(), g.3))
            .collect()
    }
}

async fn receive(
    State(rx): State<Arc<Rx>>,
    uri: Uri,
    h: HeaderMap,
    body: Bytes,
) -> axum::response::Response {
    let path = uri.path().to_owned();
    rx.got
        .lock()
        .unwrap()
        .push((path.clone(), h, body, Instant::now()));
    let next = rx
        .script
        .lock()
        .unwrap()
        .get_mut(&path)
        .and_then(VecDeque::pop_front);
    match next {
        Some((302, _)) => (StatusCode::FOUND, [("location", "/target")]).into_response(),
        Some((s, Some(ra))) => {
            (StatusCode::from_u16(s).unwrap(), [("retry-after", ra)]).into_response()
        }
        Some((s, None)) => StatusCode::from_u16(s).unwrap().into_response(),
        None => StatusCode::OK.into_response(),
    }
}

struct Env {
    rt: tokio::runtime::Runtime,
    db: Arc<Db>,
    rx: Arc<Rx>,
    port: u16,
    stop: watch::Sender<bool>,
    _dir: tempfile::TempDir,
}

fn env() -> Env {
    let dir = tempfile::tempdir().unwrap();
    let mut cfg = Config::default();
    cfg.server.data_dir = Some(dir.path().join("data"));
    cfg.storage.shards = 2;
    cfg.storage.wal_segment_bytes = 1 << 20; // no 64 MiB zero-fill per test
    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .unwrap();
    let rx = Arc::new(Rx::default());
    let (db, port) = rt.block_on(async {
        let db = tokio::task::spawn_blocking(move || {
            kivy_time_server::db::open(&cfg, RecoveryMode::default())
                .unwrap()
                .0
        })
        .await
        .unwrap();
        let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = l.local_addr().unwrap().port();
        let app = axum::Router::new().fallback(receive).with_state(rx.clone());
        tokio::spawn(async move { axum::serve(l, app).await });
        (Arc::new(db), port)
    });
    Env {
        rt,
        db,
        rx,
        port,
        stop: watch::channel(false).0,
        _dir: dir,
    }
}

impl Env {
    fn start(
        &self,
        tweak: impl FnOnce(&mut Config),
    ) -> Result<Vec<tokio::task::JoinHandle<()>>, String> {
        let mut cfg = Config::default();
        cfg.webhooks.allow_private = true;
        tweak(&mut cfg);
        cfg.validate().map_err(|e| e.to_string())?;
        self.rt.block_on(kivy_time_server::webhooks::start(
            &self.db,
            &cfg,
            &self.stop.subscribe(),
        ))
    }

    fn url(&self, path: &str) -> String {
        format!("http://127.0.0.1:{}{path}", self.port)
    }

    /// Fires `key` in `ms` milliseconds.
    fn fire(&self, key: &str, ms: i64) {
        let op = Op::Set {
            key: key.into(),
            time: Nanos(Nanos::now().0 + ms * 1_000_000),
            value: Value::Int(7),
            fire: false,
            mode: None,
        };
        let r = self
            .rt
            .block_on(self.db.submit(vec![op], DurabilityMode::Group));
        assert!(r.iter().all(Result::is_ok), "{r:?}");
    }

    fn wait(&self, what: &str, secs: u64, mut f: impl FnMut() -> bool) {
        let end = Instant::now() + Duration::from_secs(secs);
        while !f() {
            assert!(Instant::now() < end, "timed out waiting for {what}");
            std::thread::sleep(Duration::from_millis(20));
        }
    }
}

fn endpoint(name: &str, url: String, filter: &str) -> Endpoint {
    Endpoint {
        name: name.into(),
        url,
        filter: filter.into(),
        secrets: vec![SECRET.into()],
    }
}

fn schedule(v: &[&str]) -> Vec<String> {
    v.iter().map(|s| (*s).to_owned()).collect()
}

/// The official `standardwebhooks` Python package, if installed:
/// `STANDARDWEBHOOKS_PYTHON=/path/to/venv/bin/python`, or the system python.
fn official_verify(secret: &str, h: &HeaderMap, body: &[u8]) -> Option<bool> {
    let py = std::env::var("STANDARDWEBHOOKS_PYTHON").unwrap_or_else(|_| "python3".into());
    let script = "import sys,json\nfrom standardwebhooks.webhooks import Webhook\na=json.loads(sys.stdin.read())\ntry:\n  Webhook(a['s']).verify(a['b'].encode(), a['h'])\n  print('ok')\nexcept Exception as e:\n  print('bad', e)\n";
    let headers: HashMap<&str, &str> = ["webhook-id", "webhook-timestamp", "webhook-signature"]
        .iter()
        .map(|k| (*k, h[*k].to_str().unwrap()))
        .collect();
    let input =
        serde_json::json!({"s": secret, "b": std::str::from_utf8(body).unwrap(), "h": headers})
            .to_string();
    let mut c = std::process::Command::new(py)
        .args(["-I", "-c", script])
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null())
        .spawn()
        .ok()?;
    use std::io::Write;
    c.stdin.take().unwrap().write_all(input.as_bytes()).unwrap();
    let out = String::from_utf8(c.wait_with_output().ok()?.stdout).unwrap();
    match out.trim() {
        "ok" => Some(true),
        o if o.starts_with("bad") => Some(false),
        // Not installed: skip, unless CI asked for the check explicitly.
        o => {
            assert!(
                std::env::var_os("STANDARDWEBHOOKS_PYTHON").is_none(),
                "STANDARDWEBHOOKS_PYTHON is set but `standardwebhooks` didn't run: {o:?}"
            );
            None
        }
    }
}

#[test]
fn signed_deliveries() {
    let e = env();
    e.start(|c| {
        let mut ep = endpoint("signed", e.url("/in"), "s/*");
        ep.secrets.push(SECRET2.into()); // rotation: both sign
        c.webhooks.endpoints = vec![ep];
    })
    .unwrap();
    e.fire("other", 50);
    e.fire("s/1", 100);
    e.wait("delivery", 5, || !e.rx.hits("/in").is_empty());
    std::thread::sleep(Duration::from_millis(200));
    let hits = e.rx.hits("/in");
    assert_eq!(hits.len(), 1, "filter applies");
    let (h, body, _) = &hits[0];
    let j: serde_json::Value = serde_json::from_slice(body).unwrap();
    assert_eq!(j["type"], "kivy-time.due");
    assert_eq!(j["data"]["key"], "s/1");
    assert_eq!(
        h["webhook-id"].to_str().unwrap(),
        j["data"]["id"].as_str().unwrap()
    );
    assert_eq!(h["content-type"], "application/json");
    let ts: i64 = h["webhook-timestamp"].to_str().unwrap().parse().unwrap();
    assert!((jiff::Timestamp::now().as_second() - ts).abs() < 5);
    let sigs: Vec<&str> = h["webhook-signature"]
        .to_str()
        .unwrap()
        .split(' ')
        .collect();
    assert_eq!(sigs.len(), 2);
    assert!(sigs.iter().all(|s| s.starts_with("v1,")));
    let tp = h["traceparent"].to_str().unwrap();
    assert!(tp.starts_with("00-") && tp.len() == 55, "{tp}");
    match (
        official_verify(SECRET, h, body),
        official_verify(SECRET2, h, body),
    ) {
        (Some(a), Some(b)) => assert!(a && b, "the official verifier accepts both secrets"),
        _ => eprintln!("standardwebhooks not installed: official verification skipped"),
    }
    assert_eq!(
        official_verify("whsec_AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA", h, body),
        official_verify(SECRET, h, body).map(|_| false)
    );
    e.wait("ack", 5, || e.db.sub_info("webhook/signed").inflight == 0);
    assert_eq!(e.db.sub_info("webhook/signed").pending, 0);
}

#[test]
fn retries_retry_after_gone_and_dlq() {
    let e = env();
    {
        let mut s = e.rx.script.lock().unwrap();
        s.insert(
            "/a".into(),
            [(500, None), (503, Some("1")), (200, None)].into(),
        );
        s.insert("/b".into(), [(500, None); 10].into());
        s.insert("/c".into(), [(410, None)].into());
    }
    let tasks = e
        .start(|c| {
            c.webhooks.retry_schedule = schedule(&["0s", "100ms", "100ms", "100ms"]);
            c.webhooks.endpoints = vec![
                endpoint("a", e.url("/a"), "a"),
                endpoint("b", e.url("/b"), "b"),
                endpoint("c", e.url("/c"), "c*"),
            ];
        })
        .unwrap();
    for k in ["a", "b", "c1"] {
        e.fire(k, 50);
    }
    // a: 500, then 503 with Retry-After: 1, then 200.
    e.wait("a delivered", 8, || e.rx.hits("/a").len() == 3);
    let a = e.rx.hits("/a");
    let (g1, g2) = (a[1].2 - a[0].2, a[2].2 - a[1].2);
    assert!(
        g1 >= Duration::from_millis(70) && g1 < Duration::from_millis(900),
        "schedule step: {g1:?}"
    );
    assert!(
        g2 >= Duration::from_millis(950),
        "Retry-After honoured: {g2:?}"
    );
    assert!(
        a.iter().all(|h| h.0["webhook-id"] == a[0].0["webhook-id"]),
        "same id on retries"
    );
    e.wait("a acked", 5, || {
        e.db.sub_info("webhook/a").inflight == 0 && e.db.sub_info("webhook/a").pending == 0
    });
    // b: 4 attempts, then the DLQ.
    e.wait("b dead-lettered", 8, || e.db.dlq("webhook/b").len() == 1);
    assert_eq!(e.rx.hits("/b").len(), 4);
    // c: 410 stops the endpoint for good.
    e.wait("c stopped", 5, || tasks[2].is_finished());
    e.fire("c2", 10);
    std::thread::sleep(Duration::from_millis(400));
    assert_eq!(e.rx.hits("/c").len(), 1);
    assert!(!tasks[0].is_finished() && !tasks[1].is_finished());
    e.stop.send(true).unwrap();
    e.wait("tasks stop", 5, || {
        tasks.iter().all(tokio::task::JoinHandle::is_finished)
    });
}

#[test]
fn ssrf_and_redirects() {
    let e = env();
    let deny = |c: &mut Config| c.webhooks.allow_private = false;
    // IP literals are refused up front.
    for url in [
        e.url("/x"),
        format!("http://[::ffff:127.0.0.1]:{}/x", e.port),
        format!("http://[::1]:{}/x", e.port),
        "http://169.254.169.254/latest".into(),
    ] {
        let err = e
            .start(|c| {
                deny(c);
                c.webhooks.endpoints = vec![endpoint("lit", url.clone(), "")];
            })
            .unwrap_err();
        assert!(err.contains("private or special"), "{url}: {err}");
    }
    // Names are checked when resolved: nothing reaches the receiver.
    e.start(|c| {
        deny(c);
        c.webhooks.retry_schedule = schedule(&["0s", "50ms"]);
        c.webhooks.endpoints = vec![endpoint(
            "name",
            format!("http://localhost:{}/name", e.port),
            "n",
        )];
    })
    .unwrap();
    e.fire("n", 20);
    e.wait("refused → DLQ", 5, || e.db.dlq("webhook/name").len() == 1);
    assert!(e.rx.hits("/name").is_empty());
    // allow_hosts exempts a host; redirects are not followed.
    e.rx.script
        .lock()
        .unwrap()
        .insert("/r".into(), [(302, None); 4].into());
    e.start(|c| {
        deny(c);
        c.webhooks.allow_hosts = vec!["127.0.0.1".into()];
        c.webhooks.retry_schedule = schedule(&["0s", "50ms"]);
        c.webhooks.endpoints = vec![endpoint("redir", e.url("/r"), "r")];
    })
    .unwrap();
    e.fire("r", 20);
    e.wait("redirect → DLQ", 5, || {
        e.db.dlq("webhook/redir").len() == 1
    });
    assert_eq!(e.rx.hits("/r").len(), 2);
    assert!(e.rx.hits("/target").is_empty(), "redirect not followed");
    // https_only refuses http URLs at config time.
    let err = e
        .start(|c| {
            c.webhooks.https_only = true;
            c.webhooks.endpoints = vec![endpoint("h", e.url("/h"), "")];
        })
        .unwrap_err();
    assert!(err.contains("https_only"), "{err}");
}

fn hook(name: &str, filter: &str, script: &str) -> Hook {
    Hook {
        name: name.into(),
        filter: filter.into(),
        command: vec!["sh".into(), "-c".into(), script.into()],
        timeout_secs: 5,
        max_concurrency: 1,
        max_attempts: 5,
    }
}

#[test]
fn hooks_run_with_limits() {
    let e = env();
    let d = e._dir.path().to_str().unwrap().to_owned();
    let read = |f: &str| std::fs::read_to_string(format!("{d}/{f}")).unwrap_or_default();
    e.start(|c| {
        let mut par = hook(
            "par",
            "p*",
            &format!("echo s >> {d}/par; sleep 0.3; echo e >> {d}/par"),
        );
        par.max_concurrency = 2;
        let io = hook(
            "io",
            "io",
            &format!(
                "cat > {d}/io.json; echo \"$KIVY_TIME_HOOK $KIVY_TIME_KEY $KIVY_TIME_DELIVERY_COUNT\" > {d}/io.env"
            ),
        );
        let mut slow = hook(
            "slow",
            "slow",
            &format!("sleep 30 & echo $! >> {d}/slow; wait"),
        );
        slow.timeout_secs = 1;
        slow.max_attempts = 2;
        c.hooks = vec![par, io, slow];
    })
    .unwrap();
    for i in 0..6 {
        e.fire(&format!("p{i}"), 50);
    }
    e.fire("io", 50);
    e.fire("slow", 50);
    // Concurrency: at most 2 at once, and 2 reached.
    e.wait("par runs", 10, || read("par").matches('e').count() == 6);
    let (mut cur, mut max) = (0, 0);
    for l in read("par").lines() {
        cur += if l == "s" { 1 } else { -1 };
        max = max.max(cur);
    }
    assert_eq!(max, 2, "{}", read("par"));
    // stdin and env.
    e.wait("io", 5, || !read("io.env").is_empty());
    let j: serde_json::Value = serde_json::from_str(&read("io.json")).unwrap();
    assert_eq!(
        (j["key"].as_str(), j["value"].as_i64()),
        (Some("io"), Some(7))
    );
    assert_eq!(read("io.env").trim(), "io io 1");
    // Timeout: killed (with its children), retried once, then the DLQ.
    e.wait("slow dead-lettered", 10, || {
        e.db.dlq("hook/slow").len() == 1
    });
    let pids: Vec<i32> = read("slow").lines().map(|l| l.parse().unwrap()).collect();
    assert_eq!(pids.len(), 2);
    e.wait("children killed", 3, || {
        pids.iter().all(|p| {
            !std::path::Path::new(&format!("/proc/{p}")).exists()
                || std::fs::read_to_string(format!("/proc/{p}/stat"))
                    .is_ok_and(|s| s.contains(") Z "))
        })
    });
    // Removing a hook from the config removes its subscription.
    e.start(|c| c.hooks = vec![hook("io", "io", "true")])
        .unwrap();
    let names: Vec<String> =
        e.db.subs()
            .into_iter()
            .map(|(n, _)| n.to_string())
            .collect();
    assert_eq!(names, vec!["hook/io".to_owned()]);
}

#[test]
fn restart_keeps_the_subscription() {
    let e = env();
    e.rx.script
        .lock()
        .unwrap()
        .insert("/k".into(), [(500, None); 3].into());
    let cfg = |c: &mut Config| {
        c.webhooks.retry_schedule = schedule(&["0s", "300ms", "300ms", "300ms", "300ms"]);
        c.webhooks.endpoints = vec![endpoint("keep", e.url("/k"), "k")];
    };
    e.start(cfg).unwrap();
    e.fire("k", 20);
    e.wait("first attempt", 5, || !e.rx.hits("/k").is_empty());
    // Same config again (a restart): the pending event survives and is delivered.
    e.start(cfg).unwrap();
    e.wait("delivered", 8, || e.rx.hits("/k").len() >= 4);
    e.wait("acked", 5, || {
        e.db.sub_info("webhook/keep").inflight == 0 && e.db.sub_info("webhook/keep").pending == 0
    });
}
