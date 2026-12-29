//! The HTTP API against an in-process server (raw HTTP/1.1 over TCP).

use std::io::{Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::sync::Arc;
use std::time::{Duration, Instant};

use kivy_time_core::RecoveryMode;
use kivy_time_server::config::{Config, Token};
use kivy_time_server::http;
use serde_json::{Value as J, json};
use tokio::sync::watch;

struct Server {
    addr: SocketAddr,
    stop: watch::Sender<bool>,
    _dir: tempfile::TempDir,
    rt: tokio::runtime::Runtime,
}

impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.stop.send(true);
        std::thread::sleep(Duration::from_millis(20));
        let _ = &self.rt;
    }
}

fn server(tweak: impl FnOnce(&mut Config)) -> Server {
    let dir = tempfile::tempdir().unwrap();
    let mut cfg = Config::default();
    cfg.server.data_dir = Some(dir.path().join("data"));
    cfg.storage.shards = 2;
    cfg.storage.wal_segment_bytes = 1 << 20; // no 64 MiB zero-fill per test
    tweak(&mut cfg);
    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .unwrap();
    let (stop, rx) = watch::channel(false);
    let addr = rt.block_on(async {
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
        let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = l.local_addr().unwrap();
        let app = http::App::new(db, &cfg, rx.clone(), None).unwrap();
        tokio::spawn(http::run(l, app, rx, Duration::from_secs(1)));
        addr
    });
    Server {
        addr,
        stop,
        _dir: dir,
        rt,
    }
}

#[derive(Debug)]
struct Resp {
    status: u16,
    headers: Vec<(String, String)>,
    body: String,
}

impl Resp {
    fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
    }

    fn json(&self) -> J {
        serde_json::from_str(&self.body).unwrap_or_else(|e| panic!("{e}: {:?}", self.body))
    }

    /// RFC 9457 body with this code.
    fn problem(&self, status: u16, code: &str) {
        assert_eq!(self.status, status, "{self:?}");
        assert_eq!(
            self.header("content-type"),
            Some("application/problem+json")
        );
        let j = self.json();
        assert_eq!(
            (j["code"].as_str(), j["status"].as_u64()),
            (Some(code), Some(u64::from(status))),
            "{j}"
        );
        assert!(j["request_id"].is_string() && j["title"].is_string());
    }
}

fn dechunk(mut b: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    while let Some(p) = b.windows(2).position(|w| w == b"\r\n") {
        let n = usize::from_str_radix(String::from_utf8_lossy(&b[..p]).trim(), 16).unwrap_or(0);
        if n == 0 {
            break;
        }
        out.extend_from_slice(&b[p + 2..p + 2 + n]);
        b = &b[p + 4 + n..];
    }
    out
}

impl Server {
    fn req(&self, method: &str, path: &str, headers: &[(&str, &str)], body: Option<&str>) -> Resp {
        let mut s = TcpStream::connect(self.addr).unwrap();
        s.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
        let mut r = format!("{method} {path} HTTP/1.1\r\nHost: x\r\nConnection: close\r\n");
        for (k, v) in headers {
            r.push_str(&format!("{k}: {v}\r\n"));
        }
        if let Some(b) = body {
            if !headers
                .iter()
                .any(|(k, _)| k.eq_ignore_ascii_case("content-type"))
            {
                r.push_str("Content-Type: application/json\r\n");
            }
            r.push_str(&format!("Content-Length: {}\r\n\r\n{b}", b.len()));
        } else {
            r.push_str("\r\n");
        }
        s.write_all(r.as_bytes()).unwrap();
        let mut raw = Vec::new();
        s.read_to_end(&mut raw).unwrap();
        let split = raw
            .windows(4)
            .position(|w| w == b"\r\n\r\n")
            .map_or(raw.len(), |p| p + 4);
        let head = String::from_utf8_lossy(&raw[..split]).to_string();
        let body = &raw[split..];
        let mut lines = head.lines();
        let status = lines
            .next()
            .unwrap()
            .split(' ')
            .nth(1)
            .unwrap()
            .parse()
            .unwrap();
        let headers: Vec<(String, String)> = lines
            .filter_map(|l| l.split_once(':'))
            .map(|(k, v)| (k.trim().to_owned(), v.trim().to_owned()))
            .collect();
        let chunked = headers
            .iter()
            .any(|(k, v)| k.eq_ignore_ascii_case("transfer-encoding") && v == "chunked");
        Resp {
            status,
            body: String::from_utf8_lossy(&if chunked {
                dechunk(body)
            } else {
                body.to_vec()
            })
            .to_string(),
            headers,
        }
    }

    fn get(&self, path: &str) -> Resp {
        self.req("GET", path, &[], None)
    }

    fn put(&self, path: &str, body: &J) -> Resp {
        self.req("PUT", path, &[], Some(&body.to_string()))
    }

    fn post(&self, path: &str, body: &J) -> Resp {
        self.req("POST", path, &[], Some(&body.to_string()))
    }

    /// Opens an SSE stream and reads until `until` matches or `wait` passes.
    fn sse(
        &self,
        path: &str,
        headers: &[(&str, &str)],
        wait: Duration,
        until: impl Fn(&str) -> bool,
    ) -> String {
        let mut s = TcpStream::connect(self.addr).unwrap();
        let mut r = format!("GET {path} HTTP/1.1\r\nHost: x\r\n");
        for (k, v) in headers {
            r.push_str(&format!("{k}: {v}\r\n"));
        }
        r.push_str("\r\n");
        s.write_all(r.as_bytes()).unwrap();
        s.set_read_timeout(Some(Duration::from_millis(50))).unwrap();
        let (mut got, mut buf, end) = (String::new(), [0u8; 4096], Instant::now() + wait);
        while Instant::now() < end && !until(&got) {
            if let Ok(n) = s.read(&mut buf) {
                if n == 0 {
                    break;
                }
                got.push_str(&String::from_utf8_lossy(&buf[..n]));
            }
        }
        got
    }
}

fn soon(ms: i64) -> String {
    format!("+{ms}ms")
}

#[test]
fn keys_etags_and_odd_names() {
    let s = server(|_| {});
    // Keys with / : % { } (percent-encoded in the path).
    for key in ["a/b", "c:d", "p%q", "{x}", "sp ace"] {
        let path = format!("/v1/keys/{}", http_pct(key));
        let r = s.put(
            &path,
            &json!({"time": "2030-01-01T00:00:00Z", "value": key}),
        );
        assert_eq!(r.status, 200, "{key}: {r:?}");
        let g = s.get(&path);
        assert_eq!(g.json()["key"], key);
        assert_eq!(g.json()["latest"]["value"], key);
    }
    let r = s.put(
        "/v1/keys/k",
        &json!({"time": "2030-01-01T00:00:00.000000123Z", "value": {"x": 1}}),
    );
    let tag = r.header("etag").unwrap().to_owned();
    let g = s.get("/v1/keys/k?time_format=ns");
    assert_eq!(g.json()["latest"]["time"], 1_893_456_000_000_000_123_i64);
    assert_eq!(g.header("etag"), Some(tag.as_str()));
    // HEAD: headers, no body.
    let h = s.req("HEAD", "/v1/keys/k", &[], None);
    assert_eq!(
        (h.status, h.body.as_str(), h.header("etag")),
        (200, "", Some(tag.as_str()))
    );
    // If-Match: wrong → 412, right → 200; If-None-Match: * on an existing key → 412.
    let body = json!({"value": 2}).to_string();
    s.req("PUT", "/v1/keys/k", &[("If-Match", "\"999\"")], Some(&body))
        .problem(412, "CONFLICT");
    assert_eq!(
        s.req("PUT", "/v1/keys/k", &[("If-Match", &tag)], Some(&body))
            .status,
        200
    );
    s.req("PUT", "/v1/keys/k", &[("If-None-Match", "*")], Some(&body))
        .problem(412, "CONFLICT");
    assert_eq!(
        s.req(
            "PUT",
            "/v1/keys/new",
            &[("If-None-Match", "*")],
            Some(&body)
        )
        .status,
        200
    );
    s.req("DELETE", "/v1/keys/k", &[("If-Match", &tag)], None)
        .problem(412, "CONFLICT");
    // Value types.
    s.put(
        "/v1/keys/b",
        &json!({"value": "6869", "type": "bytes", "time": "+1h"}),
    );
    assert_eq!(s.get("/v1/keys/b").json()["latest"]["type"], "bytes");
    s.put("/v1/keys/b", &json!({"value": "x", "type": "int"}))
        .problem(400, "INVALID_ARGUMENT");
    // Defer, delete.
    s.put("/v1/keys/d", &json!({"time": "+1h"}));
    assert_eq!(
        s.post("/v1/keys/d/defer", &json!({"to": "2031-01-01T00:00:00Z"}))
            .status,
        200
    );
    assert_eq!(
        s.get("/v1/keys/d?time_format=s").json()["latest"]["time"],
        1_924_992_000
    );
    assert_eq!(s.req("DELETE", "/v1/keys/d", &[], None).status, 204);
    s.req("DELETE", "/v1/keys/d", &[], None)
        .problem(404, "NOT_FOUND");
    s.get("/v1/keys/d").problem(404, "NOT_FOUND");
}

fn http_pct(s: &str) -> String {
    s.bytes()
        .map(|b| {
            if b.is_ascii_alphanumeric() {
                char::from(b).to_string()
            } else {
                format!("%{b:02X}")
            }
        })
        .collect()
}

#[test]
fn entries_queries_and_paging() {
    let s = server(|_| {});
    for d in 1..=5 {
        let r = s.post(
            "/v1/keys/h/entries",
            &json!({"time": format!("2026-01-0{d}T00:00:00Z"), "value": d}),
        );
        assert_eq!(r.status, 201, "{r:?}");
    }
    let p1 = s.get("/v1/keys/h/entries?limit=2");
    let j = p1.json();
    assert_eq!(j["items"].as_array().unwrap().len(), 2);
    let link = p1.header("link").unwrap();
    assert!(
        link.contains("rel=\"next\"") && link.contains("limit=2"),
        "{link}"
    );
    let url = link.trim_start_matches('<').split('>').next().unwrap();
    let p2 = s.get(url).json();
    assert_eq!(p2["items"][0]["value"], 3);
    let rev = s.get("/v1/keys/h/entries?reverse=true&limit=1").json();
    assert_eq!(rev["items"][0]["value"], 5);
    let ranged = s
        .get("/v1/keys/h/entries?from=2026-01-02&to=2026-01-04")
        .json();
    assert_eq!(ranged["items"].as_array().unwrap().len(), 2);
    let id = j["items"][0]["entry_id"].as_str().unwrap().to_owned();
    assert_eq!(
        s.req("DELETE", &format!("/v1/keys/h/entries/{id}"), &[], None)
            .status,
        204
    );
    s.req("DELETE", &format!("/v1/keys/h/entries/{id}"), &[], None)
        .problem(404, "NOT_FOUND");
    s.req("DELETE", "/v1/keys/h/entries/bad", &[], None)
        .problem(400, "INVALID_ARGUMENT");

    // at (a whole day), range with paging, next, keys.
    assert_eq!(
        s.get("/v1/at?t=2026-01-03").json()["items"]
            .as_array()
            .unwrap()
            .len(),
        1
    );
    let r1 = s.get("/v1/range?from=2026-01-01&to=2026-02-01&limit=3");
    assert_eq!(r1.json()["items"].as_array().unwrap().len(), 3);
    let c = r1.json()["next_cursor"].as_str().unwrap().to_owned();
    let r2 = s
        .get(&format!(
            "/v1/range?from=2026-01-01&to=2026-02-01&limit=3&cursor={c}"
        ))
        .json();
    assert_eq!(r2["items"].as_array().unwrap().len(), 1);
    s.put("/v1/keys/later", &json!({"time": "+1h"}));
    assert_eq!(s.get("/v1/next?n=1").json()["items"][0]["key"], "later");
    for k in ["p/1", "p/2", "p/3"] {
        s.put(&format!("/v1/keys/{}", http_pct(k)), &json!({}));
    }
    let k1 = s.get("/v1/keys?prefix=p%2F&limit=2").json();
    assert_eq!(k1["items"], json!(["p/1", "p/2"]));
    let k2 = s
        .get(&format!(
            "/v1/keys?prefix=p%2F&limit=2&cursor={}",
            http_pct(k1["next_cursor"].as_str().unwrap())
        ))
        .json();
    assert_eq!(k2["items"], json!(["p/3"]));
    s.get("/v1/range?from=x&to=y")
        .problem(400, "INVALID_ARGUMENT");
    s.get("/v1/range").problem(400, "INVALID_ARGUMENT");
    let t = s.get("/v1/time/convert?t=2026-12-10&format=ns").json();
    assert_eq!(
        (t["ns"].as_i64(), t["precision"].as_str()),
        (Some(1_796_860_800_000_000_000), Some("day"))
    );
}

#[test]
fn txn_batch_and_idempotency() {
    let s = server(|c| c.limits.batch_max_ops = 3);
    let t = s.post("/v1/txn", &json!({"conds": [{"key": "a", "mod_rev": 0}], "ops": [{"op": "set", "key": "a", "value": 1}]}));
    assert_eq!(t.status, 200, "{t:?}");
    // Same cond again: the key exists now → conflict.
    s.post(
        "/v1/txn",
        &json!({"conds": [{"key": "a", "mod_rev": 0}], "ops": [{"op": "set", "key": "a"}]}),
    )
    .problem(409, "CONFLICT");
    let b = s.post("/v1/batch", &json!({"ops": [{"op": "set", "key": "x", "value": 1}, {"op": "defer", "key": "nope", "to": "+1h"}]}));
    let j = b.json();
    assert!(j["results"][0]["ok"]["rev"].is_u64());
    assert_eq!(j["results"][1]["error"]["code"], "NOT_FOUND");
    s.post("/v1/batch", &json!({"ops": [{"op": "del", "key": "a"}, {"op": "del", "key": "b"}, {"op": "del", "key": "c"}, {"op": "del", "key": "d"}]}))
        .problem(413, "TOO_LARGE");
    s.post("/v1/batch", &json!({"ops": [{"op": "zap", "key": "a"}]}))
        .problem(400, "INVALID_ARGUMENT");

    // Idempotency-Key: replay, then a different body → 422.
    let body = json!({"ops": [{"op": "append", "key": "log", "value": 1}]}).to_string();
    let h = [("Idempotency-Key", "k1")];
    let r1 = s.req("POST", "/v1/batch", &h, Some(&body));
    let r2 = s.req("POST", "/v1/batch", &h, Some(&body));
    assert_eq!((r1.status, r2.status), (200, 200));
    assert_eq!(r1.body, r2.body);
    assert_eq!(r2.header("idempotent-replayed"), Some("true"));
    assert_eq!(s.get("/v1/keys/log").json()["entries"], 1, "applied once");
    s.req(
        "POST",
        "/v1/batch",
        &h,
        Some(&json!({"ops": []}).to_string()),
    )
    .problem(422, "UNPROCESSABLE");
}

#[test]
fn errors_are_problems() {
    let s = server(|c| c.http.body_max_bytes = 1024);
    s.req("PUT", "/v1/keys/a", &[], Some("{bad"))
        .problem(400, "INVALID_ARGUMENT");
    s.req("PUT", "/v1/keys/a", &[], Some(r#"{"fire": "yes"}"#))
        .problem(422, "UNPROCESSABLE");
    s.req(
        "PUT",
        "/v1/keys/a",
        &[("Content-Type", "text/plain")],
        Some("{}"),
    )
    .problem(415, "UNSUPPORTED_MEDIA");
    s.req(
        "PUT",
        "/v1/keys/a",
        &[],
        Some(&format!("{{\"value\": \"{}\"}}", "x".repeat(2000))),
    )
    .problem(413, "TOO_LARGE");
    s.put(&format!("/v1/keys/{}", "k".repeat(2000)), &json!({}))
        .problem(413, "TOO_LARGE");
    s.put("/v1/keys/r", &json!({"every": "nonsense"}))
        .problem(422, "UNPROCESSABLE");
    s.get("/v1/nope").problem(404, "NOT_FOUND");
    s.req("PATCH", "/v1/keys/a", &[], None)
        .problem(405, "INVALID_ARGUMENT");
    s.get("/v1/keys/a?tz=Mars/Base")
        .problem(400, "INVALID_ARGUMENT");
    // A client request id is echoed and used in problems.
    let r = s.req("GET", "/v1/nope", &[("X-Request-Id", "abc-123")], None);
    assert_eq!(
        (r.header("x-request-id"), r.json()["request_id"].as_str()),
        (Some("abc-123"), Some("abc-123"))
    );
    assert_eq!(s.get("/health").json()["status"], "ok");
    assert_eq!(s.get("/readyz").status, 200);
}

fn token(name: &str, scopes: &[&str], rate: u32) -> (String, Token) {
    let t = kivy_time_server::tokens::generate();
    let cfg = Token {
        name: name.into(),
        sha256: kivy_time_server::tokens::hash(&t),
        scopes: scopes.iter().map(|s| (*s).to_owned()).collect(),
        rate_per_sec: rate,
        burst: 0,
    };
    (format!("Bearer {t}"), cfg)
}

#[test]
fn auth_scopes_and_rate_limits() {
    let (admin, ca) = token("admin", &["admin"], 0);
    let (jobs, cj) = token("jobs", &["read:jobs/", "write:jobs/"], 0);
    let (slow, cs) = token("slow", &["read"], 1);
    let s = server(|c| c.auth.tokens = vec![ca, cj, cs]);
    s.get("/v1/keys").problem(401, "UNAUTHENTICATED");
    let r = s.req(
        "GET",
        "/v1/keys",
        &[("Authorization", "Bearer kt_wrong")],
        None,
    );
    r.problem(401, "WRONG_CREDENTIALS");
    assert_eq!(r.header("www-authenticate"), Some("Bearer"));
    assert_eq!(s.get("/health").status, 200, "health needs no token");

    let a = [("Authorization", admin.as_str())];
    let j = [("Authorization", jobs.as_str())];
    let body = json!({"time": "+1h"}).to_string();
    assert_eq!(s.req("PUT", "/v1/keys/other", &a, Some(&body)).status, 200);
    assert_eq!(
        s.req("PUT", "/v1/keys/jobs%2F1", &j, Some(&body)).status,
        200
    );
    s.req("PUT", "/v1/keys/other", &j, Some(&body))
        .problem(403, "FORBIDDEN");
    s.req("GET", "/v1/keys/other", &j, None)
        .problem(403, "FORBIDDEN");
    // Listings are filtered to the token's prefix.
    assert_eq!(
        s.req("GET", "/v1/keys", &j, None).json()["items"],
        json!(["jobs/1"])
    );
    assert_eq!(
        s.req("GET", "/v1/next?n=10", &j, None).json()["items"]
            .as_array()
            .unwrap()
            .len(),
        1
    );
    s.req("GET", "/v1/watch?filter=*", &j, None)
        .problem(403, "FORBIDDEN");
    s.req("POST", "/v1/admin/flush", &j, None)
        .problem(403, "FORBIDDEN");
    assert_eq!(s.req("POST", "/v1/admin/flush", &a, None).status, 200);
    assert_eq!(
        s.req("POST", "/v1/admin/snapshot", &a, None).json()["revs"]
            .as_array()
            .unwrap()
            .len(),
        2
    );
    let bk = tempfile::tempdir().unwrap();
    let body = json!({"dir": bk.path().join("b")}).to_string();
    s.req("POST", "/v1/admin/backup", &j, Some(&body))
        .problem(403, "FORBIDDEN");
    let b = s.req("POST", "/v1/admin/backup", &a, Some(&body)).json();
    assert_eq!(
        (b["shards"].as_u64(), b["keys"].as_u64()),
        (Some(2), Some(2)),
        "{b}"
    );
    s.req("POST", "/v1/admin/backup", &a, Some(&body))
        .problem(400, "INVALID_ARGUMENT");
    assert_eq!(s.req("GET", "/v1/admin/info", &a, None).json()["shards"], 2);
    let st = s.req("GET", "/v1/admin/stats", &a, None).json();
    assert_eq!(st["keys"], 2);
    let sh = st["shards"].as_array().unwrap();
    assert_eq!(sh.len(), 2);
    assert_eq!(
        sh.iter().map(|x| x["keys"].as_u64().unwrap()).sum::<u64>(),
        2,
        "{st}"
    );
    let cfg = s.req("GET", "/v1/admin/config", &a, None);
    assert!(cfg.body.contains("[http]") && !cfg.body.contains(admin.trim_start_matches("Bearer ")));
    // Rate limit: 1/s, burst 1.
    let w = [("Authorization", slow.as_str())];
    assert_eq!(s.req("GET", "/v1/keys", &w, None).status, 200);
    let r = s.req("GET", "/v1/keys", &w, None);
    r.problem(429, "RATE_LIMITED");
    assert_eq!(r.header("retry-after"), Some("1"));
}

#[test]
fn non_loopback_without_tokens_is_refused() {
    let mut c = Config::default();
    c.http.listen = "0.0.0.0:7170".into();
    assert!(c.validate().unwrap_err().to_string().contains("loopback"));
    c.auth.tokens.push(token("t", &["read"], 0).1);
    assert!(c.validate().is_ok());
}

#[test]
fn sse_watch_resume_reset_keepalive() {
    let s = server(|c| {
        c.http.sse_keepalive_secs = 1;
        c.events.replay_max_events = 2;
    });
    // Keep-alive comments and the retry field arrive with no events.
    let idle = s.sse(
        "/v1/watch?filter=none",
        &[],
        Duration::from_millis(1600),
        |g| g.matches("\n:").count() >= 2,
    );
    assert!(
        idle.contains("retry: 3000")
            && idle.contains("text/event-stream")
            && idle.contains("x-accel-buffering: no"),
        "{idle}"
    );
    assert!(idle.matches("\n:").count() >= 2, "keep-alive: {idle}");

    s.put(
        "/v1/keys/t",
        &json!({"time": soon(300), "every": "200ms", "count": 2}),
    );
    let got = s.sse("/v1/watch?filter=t", &[], Duration::from_secs(5), |g| {
        g.matches("event: due").count() >= 2
    });
    assert_eq!(got.matches("event: due").count(), 2, "{got}");
    let first_id = got
        .lines()
        .find_map(|l| l.strip_prefix("id: "))
        .unwrap()
        .to_owned();
    // Resume after the first event: only the second comes back.
    let again = s.sse(
        "/v1/watch?filter=t",
        &[("Last-Event-ID", &first_id)],
        Duration::from_millis(800),
        |g| g.contains("event: due"),
    );
    assert_eq!(again.matches("event: due").count(), 1, "{again}");
    assert!(again.contains("\"seq\":1"), "{again}");
    // More events than the retention (2): resuming from the start → reset.
    s.put(
        "/v1/keys/u",
        &json!({"time": soon(100), "every": "100ms", "count": 4}),
    );
    std::thread::sleep(Duration::from_millis(900));
    let reset = s.sse(
        "/v1/watch?filter=*&cursor=0.0,0.0",
        &[],
        Duration::from_secs(2),
        |g| g.contains("event: reset"),
    );
    assert!(reset.contains("event: reset"), "{reset}");
    s.get("/v1/watch?cursor=zz")
        .problem(400, "INVALID_ARGUMENT");
}

#[test]
fn stream_cap_and_subscriptions() {
    let s = server(|c| c.http.max_streams = 1);
    assert_eq!(
        s.post(
            "/v1/subs",
            &json!({"name": "s", "filter": "job/*", "ack_wait": "30s"})
        )
        .status,
        201
    );
    s.post("/v1/subs", &json!({"name": "s", "zzz": 1}))
        .problem(422, "UNPROCESSABLE");
    assert_eq!(s.get("/v1/subs").json()["items"][0]["filter"], "job/*");
    // Long poll: the event fires while the read waits.
    s.put("/v1/keys/job%2F1", &json!({"time": soon(200), "value": 7}));
    let t = Instant::now();
    let r = s
        .post("/v1/subs/s/read", &json!({"wait": "10s", "max": 5}))
        .json();
    assert!(
        t.elapsed() < Duration::from_secs(5),
        "returned when the event arrived"
    );
    let id = r["items"][0]["id"].as_str().unwrap().to_owned();
    assert_eq!(s.get("/v1/subs/s").json()["inflight"], 1);
    assert_eq!(
        s.post("/v1/subs/s/nack", &json!({"id": id, "delay": "0s"}))
            .json()["nacked"],
        json!([true])
    );
    let again = s.post("/v1/subs/s/read", &json!({})).json();
    assert_eq!(again["items"][0]["delivery_count"], 2);
    assert_eq!(
        s.post("/v1/subs/s/ack", &json!({"ids": [id]})).json()["acked"],
        json!([true])
    );
    assert_eq!(
        s.post("/v1/subs/s/claim", &json!({"min_idle": "0s"}))
            .json()["items"],
        json!([])
    );
    assert_eq!(s.get("/v1/subs/s/dlq").json()["items"], json!([]));
    assert_eq!(
        s.post("/v1/subs/s/dlq", &json!({"action": "purge", "ids": []}))
            .json()["changed"],
        0
    );
    s.post("/v1/subs/s/ack", &json!({"id": "bad"}))
        .problem(400, "INVALID_ARGUMENT");

    // Subscription events over SSE; a second stream is over the cap.
    s.put("/v1/keys/job%2F2", &json!({"time": soon(300)}));
    let addr = s.addr;
    let other = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(150));
        let mut c = TcpStream::connect(addr).unwrap();
        c.write_all(b"GET /v1/watch HTTP/1.1\r\nHost: x\r\nConnection: close\r\n\r\n")
            .unwrap();
        let mut b = String::new();
        c.read_to_string(&mut b).unwrap();
        b
    });
    let ev = s.sse("/v1/subs/s/events", &[], Duration::from_secs(3), |g| {
        g.contains("event: due")
    });
    assert!(ev.contains("event: due") && ev.contains("job/2"), "{ev}");
    let refused = other.join().unwrap();
    assert!(
        refused.starts_with("HTTP/1.1 503") && refused.contains("OVERLOADED"),
        "{refused}"
    );
    assert_eq!(s.req("DELETE", "/v1/subs/s", &[], None).status, 204);
    s.get("/v1/subs/s").problem(404, "NOT_FOUND");
}

#[test]
fn slowloris_is_cut_off() {
    let s = server(|c| c.http.header_read_timeout_ms = 300);
    let mut c = TcpStream::connect(s.addr).unwrap();
    c.write_all(b"GET /health HTTP/1.1\r\nHost: x\r\n").unwrap(); // never finishes
    c.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
    let t = Instant::now();
    let mut b = Vec::new();
    let _ = c.read_to_end(&mut b);
    assert!(
        t.elapsed() < Duration::from_secs(2),
        "closed after the header timeout"
    );
    // Normal requests still work.
    assert_eq!(s.get("/health").status, 200);
}

#[test]
fn concurrency_limit_and_timeout() {
    let s = server(|c| {
        c.http.max_concurrent_requests = 1;
        c.http.request_timeout_ms = 1500;
    });
    s.post("/v1/subs", &json!({"name": "w"}));
    let addr = s.addr;
    // A long poll holds the only slot...
    let hold = std::thread::spawn(move || {
        let mut c = TcpStream::connect(addr).unwrap();
        let b = r#"{"wait":"10s"}"#;
        c.write_all(format!("POST /v1/subs/w/read HTTP/1.1\r\nHost: x\r\nConnection: close\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{b}", b.len()).as_bytes()).unwrap();
        let mut out = String::new();
        c.read_to_string(&mut out).unwrap();
        out
    });
    std::thread::sleep(Duration::from_millis(200));
    // ...so others get 503, while health (not limited) works.
    let r = s.get("/v1/keys");
    r.problem(503, "OVERLOADED");
    assert_eq!(r.header("retry-after"), Some("1"));
    assert_eq!(s.get("/health").status, 200);
    // The wait is capped under the request timeout: an empty answer, not a 504.
    let held = hold.join().unwrap();
    assert!(held.starts_with("HTTP/1.1 200"), "{held}");
}

#[test]
fn tickets_for_browsers() {
    let (tok, cfg) = token("t", &["read:t/"], 0);
    let s = server(|c| c.auth.tokens = vec![cfg]);
    let auth = [("Authorization", tok.as_str())];
    s.post("/v1/tickets", &json!({}))
        .problem(401, "UNAUTHENTICATED");
    let t = s.req("POST", "/v1/tickets", &auth, None).json()["ticket"]
        .as_str()
        .unwrap()
        .to_owned();
    assert!(t.starts_with("ktt_"), "{t}");
    // A ticket works once, on stream routes only, with the token's scopes.
    s.get(&format!("/v1/keys?ticket={t}"))
        .problem(401, "UNAUTHENTICATED");
    let ok = s.sse(
        &format!("/v1/watch?filter=t/*&ticket={t}"),
        &[],
        Duration::from_millis(300),
        |g| g.contains("retry:"),
    );
    assert!(ok.starts_with("HTTP/1.1 200"), "{ok}");
    s.get(&format!("/v1/watch?filter=t/*&ticket={t}"))
        .problem(401, "WRONG_CREDENTIALS");
    let t2 = s.req("POST", "/v1/tickets", &auth, None).json()["ticket"]
        .as_str()
        .unwrap()
        .to_owned();
    s.get(&format!("/v1/watch?filter=other&ticket={t2}"))
        .problem(403, "FORBIDDEN");
}

#[test]
fn cors_and_compression() {
    let s = server(|c| c.http.allowed_origins = vec!["https://app.example".into()]);
    let pre = s.req(
        "OPTIONS",
        "/v1/keys/a",
        &[
            ("Origin", "https://app.example"),
            ("Access-Control-Request-Method", "PUT"),
            ("Access-Control-Request-Headers", "content-type,if-match"),
        ],
        None,
    );
    assert!(pre.status < 300, "{pre:?}");
    assert_eq!(
        pre.header("access-control-allow-origin"),
        Some("https://app.example")
    );
    assert!(
        pre.header("access-control-allow-headers")
            .unwrap()
            .contains("if-match")
    );
    let other = s.req(
        "GET",
        "/health",
        &[("Origin", "https://evil.example")],
        None,
    );
    assert_eq!(other.header("access-control-allow-origin"), None);
    let got = s.req("GET", "/health", &[("Origin", "https://app.example")], None);
    assert_eq!(
        got.header("access-control-allow-origin"),
        Some("https://app.example")
    );
    assert!(
        got.header("access-control-expose-headers")
            .unwrap()
            .contains("etag")
    );

    // Big JSON is gzipped when asked; event streams never are.
    for i in 0..200 {
        s.put(&format!("/v1/keys/k{i}"), &json!({"value": "x".repeat(50)}));
    }
    let gz = s.req(
        "GET",
        "/v1/keys?limit=200",
        &[("Accept-Encoding", "gzip")],
        None,
    );
    assert_eq!(
        gz.header("content-encoding"),
        Some("gzip"),
        "{:?}",
        gz.headers
    );
    let ev = s.sse(
        "/v1/watch",
        &[("Accept-Encoding", "gzip")],
        Duration::from_millis(300),
        |g| g.contains("retry:"),
    );
    assert!(!ev.to_lowercase().contains("content-encoding"), "{ev}");
}

#[test]
fn websocket_watch() {
    use futures_util::StreamExt;
    use tokio_tungstenite::tungstenite::{Message, client::IntoClientRequest};
    let s = server(|c| {
        c.http.allowed_origins = vec!["https://ok.example".into()];
        c.http.ws_ping_secs = 1;
        c.events.subscriber_queue = 1;
    });
    let url = format!("ws://{}/v1/ws?filter=w/*", s.addr);
    // A browser Origin not in the list is refused.
    let mut bad = url.clone().into_client_request().unwrap();
    bad.headers_mut()
        .insert("origin", "https://evil.example".parse().unwrap());
    let err =
        s.rt.block_on(tokio_tungstenite::connect_async(bad))
            .unwrap_err();
    assert!(err.to_string().contains("403"), "{err}");

    let mut req = url.into_client_request().unwrap();
    req.headers_mut()
        .insert("origin", "https://ok.example".parse().unwrap());
    let (mut ws, _) =
        s.rt.block_on(tokio_tungstenite::connect_async(req))
            .unwrap();
    s.put("/v1/keys/w%2F1", &json!({"time": soon(200), "value": 5}));
    let (msgs, pinged) = s.rt.block_on(async {
        let (mut msgs, mut pinged) = (Vec::new(), false);
        let end = tokio::time::Instant::now() + Duration::from_secs(3);
        while tokio::time::Instant::now() < end && !(pinged && !msgs.is_empty()) {
            match tokio::time::timeout_at(end, ws.next()).await {
                Ok(Some(Ok(Message::Text(t)))) => msgs.push(serde_json::from_str::<J>(&t).unwrap()),
                Ok(Some(Ok(Message::Ping(_)))) => pinged = true,
                _ => {}
            }
        }
        (msgs, pinged)
    });
    assert!(pinged, "server pings");
    assert_eq!(msgs[0]["type"], "due");
    assert_eq!(msgs[0]["event"]["value"], 5);
    assert!(msgs[0]["cursor"].is_string());

    // Overflow: 200 events fired at once into a queue of 1 → lagged, close 1013.
    let ops: Vec<J> = (0..200)
        .map(|i| json!({"op": "set", "key": format!("w/{i}"), "time": soon(300)}))
        .collect();
    assert_eq!(s.post("/v1/batch", &json!({"ops": ops})).status, 200);
    let (lagged, code) = s.rt.block_on(async {
        let mut lagged = false;
        loop {
            match tokio::time::timeout(Duration::from_secs(3), ws.next()).await {
                Ok(Some(Ok(Message::Text(t)))) => lagged |= t.contains("\"lagged\""),
                Ok(Some(Ok(Message::Close(f)))) => return (lagged, f.map(|f| u16::from(f.code))),
                Ok(Some(Ok(_))) => {}
                other => panic!("{other:?}"),
            }
        }
    });
    assert!(lagged);
    assert_eq!(code, Some(1013));
}

#[test]
fn https() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let dir = tempfile::tempdir().unwrap();
    let ck = rcgen::generate_simple_self_signed(vec!["localhost".into()]).unwrap();
    let (cert, key) = (dir.path().join("cert.pem"), dir.path().join("key.pem"));
    std::fs::write(&cert, ck.cert.pem()).unwrap();
    std::fs::write(&key, ck.signing_key.serialize_pem()).unwrap();
    let s = server(|c| {
        c.http.tls_cert = Some(cert.clone());
        c.http.tls_key = Some(key.clone());
    });
    let body = s.rt.block_on(async {
        use tokio_rustls::rustls;
        let mut roots = rustls::RootCertStore::empty();
        roots.add(ck.cert.der().clone()).unwrap();
        let provider = Arc::new(rustls::crypto::aws_lc_rs::default_provider());
        let cfg = rustls::ClientConfig::builder_with_provider(provider)
            .with_safe_default_protocol_versions()
            .unwrap()
            .with_root_certificates(roots)
            .with_no_client_auth();
        let tcp = tokio::net::TcpStream::connect(s.addr).await.unwrap();
        let name = rustls_pki_types::ServerName::try_from("localhost").unwrap();
        let mut t = tokio_rustls::TlsConnector::from(Arc::new(cfg))
            .connect(name, tcp)
            .await
            .unwrap();
        t.write_all(b"GET /health HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n")
            .await
            .unwrap();
        let mut out = String::new();
        let _ = t.read_to_string(&mut out).await;
        out
    });
    assert!(
        body.starts_with("HTTP/1.1 200") && body.contains("\"ok\""),
        "{body}"
    );
    // Plain HTTP on the TLS port fails.
    let mut c = TcpStream::connect(s.addr).unwrap();
    c.write_all(b"GET /health HTTP/1.1\r\nHost: x\r\n\r\n")
        .unwrap();
    c.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
    let mut b = Vec::new();
    let _ = c.read_to_end(&mut b);
    assert!(!String::from_utf8_lossy(&b).contains("200 OK"));
    // Mismatched files are a startup error.
    let mut cfg = Config::default();
    cfg.http.tls_cert = Some(cert);
    cfg.http.tls_key = Some(dir.path().join("missing.pem"));
    assert!(kivy_time_server::http::tls_check(&cfg.http).is_err());
}

/// docs/openapi.json is what the code generates (`UPDATE_OPENAPI=1` rewrites it),
/// and the server serves the same document.
#[test]
fn openapi_is_current() {
    let path = concat!(env!("CARGO_MANIFEST_DIR"), "/../../docs/openapi.json");
    let spec = http::openapi().to_pretty_json().unwrap() + "\n";
    if std::env::var_os("UPDATE_OPENAPI").is_some() {
        std::fs::write(path, &spec).unwrap();
    }
    let file = std::fs::read_to_string(path).unwrap_or_default();
    assert!(
        file == spec,
        "docs/openapi.json is stale: run UPDATE_OPENAPI=1 cargo test -p kivy-time-server --test http openapi"
    );
    let doc: J = serde_json::from_str(&spec).unwrap();
    // Every $ref resolves.
    let text = spec.as_str();
    for r in text.split("\"$ref\": \"#/components/schemas/").skip(1) {
        let name = &r[..r.find('"').unwrap()];
        assert!(
            doc["components"]["schemas"][name].is_object(),
            "dangling $ref {name}"
        );
    }
    assert!(doc["paths"]["/v1/keys/{key}"]["put"]["requestBody"].is_object());
    let s = server(|_| {});
    let served = s.get("/v1/openapi.json").json();
    assert_eq!(served["paths"], doc["paths"]);
}

#[test]
fn value_only_writes_generate_keys() {
    let (logs, cl) = token("logs", &["read:logs/", "write:logs/"], 0);
    let s = server(|c| c.auth.tokens = vec![cl]);
    let l = [("Authorization", logs.as_str())];
    let post = |path: &str, h: &[(&str, &str)], body: &J| {
        let mut h = h.to_vec();
        h.extend(l);
        s.req("POST", path, &h, Some(&body.to_string()))
    };
    // Default key format: rfc3339:9 in UTC; the key is the entry's time.
    let r = post("/v1/keys?prefix=logs/", &[], &json!({"value": 1}));
    assert_eq!(r.status, 201, "{r:?}");
    let key = r.json()["key"].as_str().unwrap().to_owned();
    let t = key.strip_prefix("logs/").unwrap();
    assert!(t.len() == 30 && t.ends_with('Z'), "{key}");
    let g = s.req("GET", &format!("/v1/keys/{}", http_pct(&key)), &l, None);
    // The key pads to 9 digits; output drops trailing zeros: compare instants.
    let ts = |s: &str| s.parse::<jiff::Timestamp>().unwrap();
    assert_eq!(ts(g.json()["latest"]["time"].as_str().unwrap()), ts(t));
    assert_eq!(g.json()["latest"]["value"], 1);
    // Time defaults to now, so the entry is already past and silent.
    assert_eq!(g.json()["latest"]["state"], "silent");
    // A given time names the key; a coarse format collides and gets -1, -2,
    // never overwriting.
    let q = "/v1/keys?prefix=logs/&key_format=s";
    let keys: Vec<String> = (0..3)
        .map(|i| {
            let r = post(q, &[], &json!({"time": "2030-01-01T00:00:00Z", "value": i}));
            assert_eq!(r.status, 201, "{r:?}");
            r.json()["key"].as_str().unwrap().to_owned()
        })
        .collect();
    assert_eq!(
        keys,
        ["logs/1893456000", "logs/1893456000-1", "logs/1893456000-2"]
    );
    let g = s.req("GET", "/v1/keys/logs%2F1893456000", &l, None);
    assert_eq!(g.json()["latest"]["value"], 0);
    // Zone, scope on the final key, bad options.
    let r = post(
        "/v1/keys?prefix=logs/&key_tz=Asia/Tehran",
        &[],
        &json!({"time": "2030-01-01T00:00:00Z"}),
    );
    assert_eq!(r.json()["key"], "logs/2030-01-01T03:30:00.000000000+03:30");
    post("/v1/keys?prefix=jobs/", &[], &json!({})).problem(403, "FORBIDDEN");
    post("/v1/keys", &[], &json!({})).problem(403, "FORBIDDEN");
    post("/v1/keys?prefix=logs/&key_format=relative", &[], &json!({}))
        .problem(400, "INVALID_ARGUMENT");
    post("/v1/keys?prefix=logs/&key_tz=Mars/Base", &[], &json!({}))
        .problem(400, "INVALID_ARGUMENT");
    // Idempotency-Key: a retry replays, it doesn't make a second key.
    let i = [("Idempotency-Key", "abc")];
    let a = post("/v1/keys?prefix=logs/", &i, &json!({"value": 9}));
    let b = post("/v1/keys?prefix=logs/", &i, &json!({"value": 9}));
    assert_eq!((a.status, b.status), (201, 201));
    assert_eq!(a.json()["key"], b.json()["key"]);
    assert_eq!(b.header("idempotent-replayed"), Some("true"));
    post("/v1/keys?prefix=logs/x", &i, &json!({"value": 9})).problem(422, "UNPROCESSABLE");
}

#[test]
fn reload_applies_only_live_settings() {
    let dir = tempfile::tempdir().unwrap();
    let mut cfg = Config::default();
    cfg.server.data_dir = Some(dir.path().join("data"));
    cfg.storage.shards = 1;
    cfg.storage.wal_segment_bytes = 1 << 20;
    let rt = tokio::runtime::Runtime::new().unwrap();
    rt.block_on(async {
        let c = cfg.clone();
        let db = tokio::task::spawn_blocking(move || {
            kivy_time_server::db::open(&c, RecoveryMode::default())
                .unwrap()
                .0
        })
        .await
        .unwrap();
        let (_stop, rx) = watch::channel(false);
        let app = http::App::new(Arc::new(db), &cfg, rx, None).unwrap();
        let mut new = cfg.clone();
        new.auth.tokens.push(token("t", &["read"], 0).1);
        new.log.level = "debug".into();
        new.http.max_concurrent_requests += 1; // needs a restart
        new.storage.shards = 7; // needs a restart
        app.reload(&new);
        let eff = app.config.load();
        assert_eq!(eff.auth.tokens.len(), 1);
        assert_eq!(eff.log.level, "debug");
        assert_eq!(
            eff.http.max_concurrent_requests,
            cfg.http.max_concurrent_requests
        );
        assert_eq!(eff.storage.shards, 1);
    });
}

#[test]
fn sub_stream_ends_after_its_sub_is_deleted() {
    let s = server(|_| {});
    assert_eq!(s.post("/v1/subs", &json!({"name": "d"})).status, 201);
    let addr = s.addr;
    let del = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(300));
        let mut c = TcpStream::connect(addr).unwrap();
        c.write_all(b"DELETE /v1/subs/d HTTP/1.1\r\nHost: x\r\nConnection: close\r\n\r\n")
            .unwrap();
        let mut b = String::new();
        c.read_to_string(&mut b).unwrap();
        b
    });
    let t = Instant::now();
    // The body ends: the last chunk of a chunked response.
    let got = s.sse("/v1/subs/d/events", &[], Duration::from_secs(5), |g| {
        g.ends_with("\r\n0\r\n\r\n")
    });
    assert!(del.join().unwrap().starts_with("HTTP/1.1 204"));
    assert_eq!(got.matches("event: error").count(), 1, "{got}");
    assert!(got.contains("NOT_FOUND"), "{got}");
    assert!(t.elapsed() < Duration::from_secs(4), "the stream ended");
}
