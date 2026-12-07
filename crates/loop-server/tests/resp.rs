//! The Redis protocol frontend: raw bytes, redis-rs, and redis-py when available.

use std::io::{BufRead, BufReader, Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::sync::Arc;
use std::time::{Duration, Instant};

use loop_core::RecoveryMode;
use loop_core::time::Nanos;
use loop_server::config::{Config, Token};
use loop_server::http;
use redis::{Value as V, cmd};
use tokio::sync::watch;

struct Server {
    rt: tokio::runtime::Runtime,
    addr: SocketAddr,
    app: http::St,
    _stop: watch::Sender<bool>,
    _dir: tempfile::TempDir,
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
    let (addr, app) = rt.block_on(async {
        let c = cfg.clone();
        let db = Arc::new(
            tokio::task::spawn_blocking(move || {
                loop_server::db::open(&c, RecoveryMode::default())
                    .unwrap()
                    .0
            })
            .await
            .unwrap(),
        );
        let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = l.local_addr().unwrap();
        let app = http::App::new(db, &cfg, rx.clone(), None).unwrap();
        tokio::spawn(loop_server::resp::run(
            l,
            app.clone(),
            rx,
            Duration::from_secs(1),
        ));
        (addr, app)
    });
    Server {
        rt,
        addr,
        app,
        _stop: stop,
        _dir: dir,
    }
}

fn token(name: &str, scopes: &[&str]) -> (String, Token) {
    let t = loop_server::tokens::generate();
    let cfg = Token {
        name: name.into(),
        sha256: loop_server::tokens::hash(&t),
        scopes: scopes.iter().map(|s| (*s).to_owned()).collect(),
        rate_per_sec: 0,
        burst: 0,
    };
    (t, cfg)
}

/// A raw connection: send bytes, read whole replies back as text.
struct Raw {
    r: BufReader<TcpStream>,
}

impl Raw {
    fn new(addr: SocketAddr) -> Self {
        let s = TcpStream::connect(addr).unwrap();
        s.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        Self {
            r: BufReader::new(s),
        }
    }
    fn send(&mut self, b: &[u8]) {
        self.r.get_mut().write_all(b).unwrap();
    }
    fn cmd(&mut self, args: &[&str]) -> String {
        let mut b = format!("*{}\r\n", args.len());
        for a in args {
            b.push_str(&format!("${}\r\n{a}\r\n", a.len()));
        }
        self.send(b.as_bytes());
        self.reply()
    }
    /// One reply, aggregates included, as its raw text.
    fn reply(&mut self) -> String {
        let mut line = String::new();
        self.r.read_line(&mut line).unwrap();
        let (t, rest) = line.split_at(1);
        let n: i64 = rest.trim().parse().unwrap_or(0);
        let mut out = line.clone();
        match t {
            "$" | "=" if n >= 0 => {
                let mut b = vec![0; usize::try_from(n).unwrap() + 2];
                self.r.read_exact(&mut b).unwrap();
                out.push_str(&String::from_utf8_lossy(&b));
            }
            "*" | ">" | "~" => (0..n).for_each(|_| out.push_str(&self.reply())),
            "%" => (0..2 * n).for_each(|_| out.push_str(&self.reply())),
            _ => {}
        }
        out
    }
    fn closed(&mut self) -> bool {
        let mut b = [0u8; 64];
        matches!(self.r.read(&mut b), Ok(0) | Err(_))
    }
}

fn soon(ms: i64) -> String {
    (Nanos::now().0 + ms * 1_000_000).to_string()
}

#[test]
fn handshake_and_compat_commands() {
    let s = server(|_| {});
    let mut c = Raw::new(s.addr);
    assert_eq!(c.cmd(&["PING"]), "+PONG\r\n");
    assert_eq!(c.cmd(&["ping", "hi"]), "$2\r\nhi\r\n");
    c.send(b"PING inline\r\n");
    assert_eq!(c.reply(), "$6\r\ninline\r\n");
    assert_eq!(c.cmd(&["ECHO", "x y"]), "$3\r\nx y\r\n");
    let h = c.cmd(&["HELLO", "3", "SETNAME", "me"]);
    assert!(
        h.starts_with("%7\r\n")
            && h.contains("standalone")
            && h.contains("master")
            && h.contains("proto\r\n:3"),
        "{h}"
    );
    assert_eq!(
        c.cmd(&["HELLO", "4"]),
        "-NOPROTO unsupported protocol version\r\n"
    );
    assert_eq!(
        c.cmd(&["CLIENT", "SETINFO", "LIB-NAME", "redis-py"]),
        "+OK\r\n"
    );
    assert_eq!(c.cmd(&["CLIENT", "SETINFO", "lib-ver", "5.2"]), "+OK\r\n");
    assert_eq!(c.cmd(&["CLIENT", "GETNAME"]), "$2\r\nme\r\n");
    assert!(
        c.cmd(&["CLIENT", "INFO"])
            .contains("lib-name=redis-py lib-ver=5.2")
    );
    assert!(c.cmd(&["CLIENT", "ID"]).starts_with(':'));
    assert_eq!(c.cmd(&["SELECT", "0"]), "+OK\r\n");
    assert!(c.cmd(&["SELECT", "1"]).starts_with("-ERR DB index"));
    let info = c.cmd(&["INFO"]);
    assert!(
        info.contains("redis_version:")
            && info.contains("loading:0")
            && info.contains("# Keyspace"),
        "{info}"
    );
    assert!(c.cmd(&["COMMAND", "COUNT"]).starts_with(':'));
    assert_eq!(c.cmd(&["COMMAND", "DOCS"]), "%0\r\n");
    assert!(
        c.cmd(&["COMMAND", "INFO", "get", "nope"])
            .ends_with("_\r\n")
    );
    assert_eq!(c.cmd(&["CONFIG", "GET", "*"]), "%0\r\n");
    assert_eq!(c.cmd(&["DBSIZE"]), ":0\r\n");
    assert!(c.cmd(&["TIME"]).starts_with("*2\r\n"));
    assert!(
        c.cmd(&["FLUSHALL"])
            .starts_with("-ERR unknown command 'flushall'")
    );
    assert_eq!(c.cmd(&["RESET"]), "+RESET\r\n");
    assert_eq!(c.cmd(&["CONFIG", "GET", "*"]), "*0\r\n", "back to RESP2");
    assert_eq!(c.cmd(&["QUIT"]), "+OK\r\n");
    assert!(c.closed());
    // Cross-protocol: an HTTP request is cut off without a reply.
    let mut h = Raw::new(s.addr);
    h.send(b"POST / HTTP/1.1\r\nHost: x\r\n\r\n");
    assert!(h.closed());
    // Protocol errors and limits close the connection.
    let mut p = Raw::new(s.addr);
    p.send(b"*99999999\r\n");
    assert!(
        p.reply()
            .starts_with("-ERR Protocol error: invalid multibulk length")
    );
    assert!(p.closed());
}

#[test]
fn auth_and_scopes() {
    let (admin, ca) = token("admin", &["admin"]);
    let (ro, cr) = token("ro", &["read"]);
    let s = server(|c| c.auth.tokens = vec![ca, cr]);
    let mut c = Raw::new(s.addr);
    assert!(c.cmd(&["PING"]).starts_with("-NOAUTH"));
    assert!(c.cmd(&["GET", "k"]).starts_with("-NOAUTH"));
    assert!(c.cmd(&["HELLO", "3"]).starts_with("-NOAUTH"));
    assert!(c.cmd(&["AUTH", "loop_bad"]).starts_with("-WRONGPASS"));
    assert_eq!(c.cmd(&["AUTH", "default", &ro]), "+OK\r\n");
    assert!(
        c.cmd(&["LOOP.SET", "k", "now"]).starts_with("-NOPERM"),
        "read-only token can't write"
    );
    assert!(
        c.cmd(&["LOOP.SET", "k", "now", "COUNT", "-1"])
            .starts_with("-NOPERM"),
        "the scope check comes before body errors"
    );
    assert!(
        c.cmd(&["LOOP.DEL", "k"]).starts_with("-NOPERM"),
        "routed commands carry the token"
    );
    assert_eq!(c.cmd(&["GET", "k"]), "$-1\r\n");
    assert_eq!(c.cmd(&["RESET"]), "+RESET\r\n");
    assert!(
        c.cmd(&["GET", "k"]).starts_with("-NOAUTH"),
        "RESET forgets the login"
    );
    assert!(
        c.cmd(&["HELLO", "3", "AUTH", "u", &admin])
            .starts_with("%7")
    );
    assert!(c.cmd(&["LOOP.SET", "k", "now"]).starts_with("%3"));
    assert!(
        c.cmd(&["LOOP.SET", "k", "now", "DURABILITY", "x", "COUNT", "-1"])
            .starts_with("-ERR bad durability"),
        "durability is checked before the body"
    );
    assert_eq!(
        c.cmd(&["LOOP.SET", "k", "now", "MAXENTRIES", "-1", "COUNT", "-2"]),
        "-ERR invalid value: integer `-2`, expected u64\r\n",
        "body errors as before: the first bad field in sorted order"
    );
}

fn rs(s: &Server, resp3: bool) -> redis::Connection {
    let url = format!(
        "redis://{}/{}",
        s.addr,
        if resp3 { "?protocol=resp3" } else { "" }
    );
    redis::Client::open(url).unwrap().get_connection().unwrap()
}

fn map(v: &V) -> std::collections::HashMap<String, V> {
    let pairs: Vec<(V, V)> = match v {
        V::Map(m) => m.clone(),
        V::Array(a) => a.chunks(2).map(|p| (p[0].clone(), p[1].clone())).collect(),
        other => panic!("not a map: {other:?}"),
    };
    pairs
        .into_iter()
        .map(|(k, v)| (redis::from_redis_value(k).unwrap(), v))
        .collect()
}

#[test]
fn native_commands() {
    let s = server(|_| {});
    for resp3 in [false, true] {
        let mut c = rs(&s, resp3);
        let k = format!("jobs/{resp3}");
        let r: V = cmd("LOOP.SET")
            .arg(&k)
            .arg("2030-01-01T00:00:00Z")
            .arg("VALUE")
            .arg("42")
            .arg("TYPE")
            .arg("int")
            .arg("HISTORY")
            .query(&mut c)
            .unwrap();
        let rev: i64 = redis::from_redis_value(map(&r)["rev"].clone()).unwrap();
        let g: V = cmd("LOOP.GET").arg(&k).query(&mut c).unwrap();
        let g = map(&g);
        assert_eq!(map(&g["latest"])["value"], V::Int(42));
        assert_eq!(g["mod_rev"], V::Int(rev));
        cmd("LOOP.APPEND")
            .arg(&k)
            .arg("2030-01-02T00:00:00Z")
            .arg("VALUE")
            .arg("{\"a\":1}")
            .arg("TYPE")
            .arg("json")
            .exec(&mut c)
            .unwrap();
        let h: V = cmd("LOOP.HISTORY")
            .arg(&k)
            .arg("REV")
            .arg("LIMIT")
            .arg("5")
            .query(&mut c)
            .unwrap();
        let items = match &map(&h)["items"] {
            V::Array(a) => a.clone(),
            o => panic!("{o:?}"),
        };
        assert_eq!(items.len(), 2);
        // CAS: a stale mod_rev conflicts; 0 creates only.
        let e = cmd("LOOP.CAS")
            .arg(&k)
            .arg(rev)
            .arg("now")
            .query::<V>(&mut c)
            .unwrap_err();
        assert_eq!(e.code(), Some("CONFLICT"), "{e}");
        let e = cmd("LOOP.CAS")
            .arg(&k)
            .arg(0)
            .arg("now")
            .query::<V>(&mut c)
            .unwrap_err();
        assert_eq!(e.code(), Some("CONFLICT"));
        cmd("LOOP.CAS")
            .arg(format!("{k}/new"))
            .arg(0)
            .arg("+1h")
            .exec(&mut c)
            .unwrap();
        let e = cmd("LOOP.GET")
            .arg("missing")
            .query::<V>(&mut c)
            .unwrap_err();
        assert_eq!(e.code(), Some("NOTFOUND"));
        let e = cmd("LOOP.SET")
            .arg("k")
            .arg("not a time")
            .query::<V>(&mut c)
            .unwrap_err();
        assert_eq!(e.code(), Some("ERR"), "{e}");
        let e = cmd("LOOP.SET")
            .arg("k")
            .arg("now")
            .arg("BOGUS")
            .query::<V>(&mut c)
            .unwrap_err();
        assert!(e.to_string().contains("syntax error"), "{e}");
        let r: V = cmd("LOOP.RANGE")
            .arg("2029-12-31T00:00:00Z")
            .arg("2030-01-03T00:00:00Z")
            .query(&mut c)
            .unwrap();
        assert!(matches!(&map(&r)["items"], V::Array(a) if a.len() >= 2));
        let _: V = cmd("LOOP.NEXT").arg(3).query(&mut c).unwrap();
        let ks: V = cmd("LOOP.KEYS").arg("jobs/").query(&mut c).unwrap();
        assert!(matches!(&map(&ks)["items"], V::Array(a) if !a.is_empty()));
        let cv: V = cmd("LOOP.CONVERT")
            .arg("2030-01-01T00:00:00Z")
            .arg("FORMAT")
            .arg("s")
            .query(&mut c)
            .unwrap();
        assert!(format!("{cv:?}").contains("1893456000"), "{cv:?}");
        let _: V = cmd("LOOP.DEFER")
            .arg(format!("{k}/new"))
            .arg("+2h")
            .query(&mut c)
            .unwrap();
        assert_eq!(
            cmd("LOOP.DEL")
                .arg(format!("{k}/new"))
                .query::<i64>(&mut c)
                .unwrap(),
            1
        );
        assert_eq!(
            cmd("LOOP.DEL")
                .arg(format!("{k}/new"))
                .query::<i64>(&mut c)
                .unwrap(),
            0
        );
    }
}

#[test]
fn redis_aliases() {
    let s = server(|_| {});
    let mut c = rs(&s, false);
    let _: () = cmd("SET")
        .arg("a")
        .arg("2030-01-01T00:00:00Z")
        .query(&mut c)
        .unwrap();
    assert_eq!(
        cmd("GET").arg("a").query::<String>(&mut c).unwrap(),
        "2030-01-01T00:00:00Z"
    );
    assert!(
        cmd("SET")
            .arg("a")
            .arg("x")
            .arg("EX")
            .arg("5")
            .query::<V>(&mut c)
            .is_err()
    );
    assert_eq!(
        cmd("EXISTS")
            .arg("a")
            .arg("b")
            .query::<i64>(&mut c)
            .unwrap(),
        1
    );
    assert_eq!(
        cmd("TYPE").arg("a").query::<String>(&mut c).unwrap(),
        "string"
    );
    assert_eq!(
        cmd("TYPE").arg("b").query::<String>(&mut c).unwrap(),
        "none"
    );
    let t0 = 1_900_000_000_000_000_000_i64;
    assert_eq!(
        cmd("ZADD")
            .arg("loop:due")
            .arg(t0)
            .arg("z1")
            .arg(t0 + 10)
            .arg("z2")
            .query::<i64>(&mut c)
            .unwrap(),
        2
    );
    assert_eq!(
        cmd("ZADD")
            .arg("loop:due")
            .arg("NX")
            .arg(t0 + 5)
            .arg("z1")
            .query::<i64>(&mut c)
            .unwrap(),
        0
    );
    assert_eq!(
        cmd("ZADD")
            .arg("loop:due")
            .arg("XX")
            .arg("CH")
            .arg(t0 + 1)
            .arg("z1")
            .query::<i64>(&mut c)
            .unwrap(),
        1
    );
    assert_eq!(
        cmd("ZSCORE")
            .arg("loop:due")
            .arg("z1")
            .query::<String>(&mut c)
            .unwrap(),
        (t0 + 1).to_string()
    );
    let r: Vec<String> = cmd("ZRANGEBYSCORE")
        .arg("loop:due")
        .arg(t0)
        .arg(t0 + 10)
        .arg("WITHSCORES")
        .query(&mut c)
        .unwrap();
    assert_eq!(
        r,
        vec![
            "z1".to_owned(),
            (t0 + 1).to_string(),
            "z2".to_owned(),
            (t0 + 10).to_string()
        ]
    );
    let r: Vec<String> = cmd("ZRANGE")
        .arg("loop:time")
        .arg(format!("({t0}"))
        .arg("+inf")
        .arg("BYSCORE")
        .arg("LIMIT")
        .arg(1)
        .arg(5)
        .query(&mut c)
        .unwrap();
    assert_eq!(r, vec!["z2".to_owned()]);
    assert!(
        cmd("ZRANGE")
            .arg("loop:due")
            .arg(0)
            .arg(-1)
            .query::<V>(&mut c)
            .is_err(),
        "rank ranges unsupported"
    );
    assert!(
        cmd("ZADD")
            .arg("other")
            .arg(1)
            .arg("x")
            .query::<V>(&mut c)
            .is_err()
    );
    assert_eq!(
        cmd("ZCARD").arg("loop:due").query::<i64>(&mut c).unwrap(),
        3
    );
    let mut keys: Vec<String> = cmd("KEYS").arg("z*").query(&mut c).unwrap();
    keys.sort();
    assert_eq!(keys, vec!["z1", "z2"]);
    let (mut cur, mut seen) = ("0".to_owned(), Vec::<String>::new());
    loop {
        let (next, ks): (String, Vec<String>) = cmd("SCAN")
            .arg(&cur)
            .arg("COUNT")
            .arg(1)
            .query(&mut c)
            .unwrap();
        seen.extend(ks);
        if next == "0" {
            break;
        }
        cur = next;
    }
    seen.sort();
    assert_eq!(seen, vec!["a", "z1", "z2"]);
    assert_eq!(
        cmd("ZREM")
            .arg("loop:due")
            .arg("z1")
            .arg("nope")
            .query::<i64>(&mut c)
            .unwrap(),
        1
    );
    assert_eq!(
        cmd("DEL").arg("a").arg("z2").query::<i64>(&mut c).unwrap(),
        2
    );
    assert_eq!(cmd("DBSIZE").query::<i64>(&mut c).unwrap(), 0);
}

#[test]
fn durable_subscriptions() {
    let s = server(|_| {});
    let mut c = rs(&s, true);
    cmd("LOOP.SUB.CREATE")
        .arg("work")
        .arg("FILTER")
        .arg("w/*")
        .arg("ACKWAIT")
        .arg("30s")
        .exec(&mut c)
        .unwrap();
    for i in 0..3 {
        cmd("LOOP.SET")
            .arg(format!("w/{i}"))
            .arg(soon(50))
            .exec(&mut c)
            .unwrap();
    }
    let t = Instant::now();
    let r: V = cmd("LOOP.SUB.READ")
        .arg("work")
        .arg("CONSUMER")
        .arg("c1")
        .arg("COUNT")
        .arg(2)
        .arg("BLOCK")
        .arg(3000)
        .query(&mut c)
        .unwrap();
    let evs = match &map(&r)["items"] {
        V::Array(a) => a.clone(),
        o => panic!("{o:?}"),
    };
    assert!(!evs.is_empty() && evs.len() <= 2 && t.elapsed() < Duration::from_secs(3));
    let id: String = redis::from_redis_value(map(&evs[0])["id"].clone()).unwrap();
    cmd("LOOP.ACK").arg("work").arg(&id).exec(&mut c).unwrap();
    if let Some(e2) = evs.get(1) {
        let id2: String = redis::from_redis_value(map(e2)["id"].clone()).unwrap();
        cmd("LOOP.NACK")
            .arg("work")
            .arg(&id2)
            .arg("DELAY")
            .arg("0s")
            .exec(&mut c)
            .unwrap();
    }
    let info: V = cmd("LOOP.SUB.INFO").arg("work").query(&mut c).unwrap();
    assert!(map(&info).contains_key("pending"), "{info:?}");
    let _: V = cmd("LOOP.SUB.DLQ").arg("work").query(&mut c).unwrap();
    let _: V = cmd("LOOP.SUB.DLQ")
        .arg("work")
        .arg("PURGE")
        .arg(&id)
        .query(&mut c)
        .unwrap();
    let _: V = cmd("LOOP.CLAIM")
        .arg("work")
        .arg("c2")
        .arg("0s")
        .query(&mut c)
        .unwrap();
    assert_eq!(
        cmd("LOOP.SUB.DEL")
            .arg("work")
            .query::<i64>(&mut c)
            .unwrap(),
        1
    );
    assert_eq!(
        cmd("LOOP.SUB.DEL")
            .arg("work")
            .query::<i64>(&mut c)
            .unwrap(),
        0
    );
}

#[test]
fn pubsub() {
    let s = server(|c| c.events.subscriber_queue = 4);
    let mut w = Raw::new(s.addr);
    // RESP2: subscribed connections take only (P)(UN)SUBSCRIBE / PING / QUIT / RESET.
    let mut c = Raw::new(s.addr);
    assert_eq!(
        c.cmd(&["SUBSCRIBE", "loop:due:k1"]),
        "*3\r\n$9\r\nsubscribe\r\n$11\r\nloop:due:k1\r\n:1\r\n"
    );
    assert!(c.cmd(&["PSUBSCRIBE", "loop:due:p/*"]).ends_with(":2\r\n"));
    assert!(c.cmd(&["GET", "x"]).starts_with("-ERR Can't execute 'get'"));
    assert_eq!(c.cmd(&["PING"]), "*2\r\n$4\r\npong\r\n$0\r\n\r\n");
    assert!(
        c.cmd(&["SUBSCRIBE", "other"])
            .starts_with("-ERR only loop:due:")
    );
    assert!(
        c.cmd(&["PSUBSCRIBE", "loop:due:a*b"])
            .starts_with("-ERR patterns")
    );
    w.cmd(&["LOOP.SET", "k1", &soon(50), "VALUE", "hi"]);
    w.cmd(&["LOOP.SET", "p/1", &soon(60)]);
    let m = c.reply();
    assert!(
        m.starts_with("*3\r\n$7\r\nmessage\r\n$11\r\nloop:due:k1\r\n")
            && m.contains("\"value\":\"hi\""),
        "{m}"
    );
    let pm = c.reply();
    assert!(
        pm.starts_with("*4\r\n$8\r\npmessage\r\n$12\r\nloop:due:p/*\r\n$12\r\nloop:due:p/1\r\n"),
        "{pm}"
    );
    assert!(c.cmd(&["UNSUBSCRIBE"]).ends_with(":1\r\n"));
    assert!(c.cmd(&["PUNSUBSCRIBE"]).ends_with(":0\r\n"));
    assert!(c.cmd(&["GET", "x"]).starts_with("$-1"), "normal mode again");
    // RESP3: pushes, and other commands keep working.
    let mut c3 = Raw::new(s.addr);
    c3.cmd(&["HELLO", "3"]);
    assert!(c3.cmd(&["SUBSCRIBE", "loop:due:k3"]).starts_with(">3\r\n"));
    assert_eq!(c3.cmd(&["GET", "x"]), "_\r\n");
    w.cmd(&["LOOP.SET", "k3", &soon(30)]);
    assert!(c3.reply().starts_with(">3\r\n$7\r\nmessage\r\n"));
    // A subscriber that stops reading is disconnected once it falls behind.
    let mut slow = Raw::new(s.addr);
    slow.cmd(&["PSUBSCRIBE", "loop:due:burst/*"]);
    let mut pipe = Vec::new();
    let at = soon(200);
    for i in 0..20_000 {
        let k = format!("burst/{i:05}-{}", "x".repeat(200));
        pipe.extend(
            format!(
                "*3\r\n$8\r\nLOOP.SET\r\n${}\r\n{k}\r\n${}\r\n{at}\r\n",
                k.len(),
                at.len()
            )
            .bytes(),
        );
    }
    w.send(&pipe);
    for _ in 0..20_000 {
        w.reply();
    }
    std::thread::sleep(Duration::from_secs(1));
    let mut n = 0u64;
    let mut buf = vec![0u8; 1 << 16];
    loop {
        match slow.r.get_mut().read(&mut buf) {
            Ok(0) => break,
            Ok(k) => n += k as u64,
            Err(e) => panic!("still open after {n} bytes: {e}"),
        }
    }
    assert!(
        n < 20_000 * 250,
        "disconnected before getting everything ({n} bytes)"
    );
}

#[test]
fn pipelining_keeps_order() {
    let s = server(|_| {});
    let mut c = Raw::new(s.addr);
    let mut pipe = String::new();
    for i in 0..500 {
        pipe.push_str(&format!(
            "*3\r\n$8\r\nLOOP.SET\r\n$1\r\nk\r\n${}\r\n{}\r\n",
            (2_000_000_000 + i).to_string().len(),
            2_000_000_000 + i
        ));
        if i % 100 == 99 {
            pipe.push_str("*2\r\n$3\r\nGET\r\n$1\r\nk\r\n*1\r\n$5\r\nBOGUS\r\n");
        }
    }
    c.send(pipe.as_bytes());
    let mut revs = Vec::new();
    for i in 0..500 {
        let r = c.reply();
        assert!(r.starts_with("*6\r\n"), "{i}: {r}");
        revs.push(r);
        if i % 100 == 99 {
            let g = c.reply();
            let want = jiff::Timestamp::from_second(2_000_000_000 + i)
                .unwrap()
                .to_string();
            assert!(
                g.contains(&want),
                "GET sees the writes before it: {g} (want {want})"
            );
            assert!(c.reply().starts_with("-ERR unknown command"));
        }
    }
    // The same key, written in order: seq strictly increases.
    let seqs: Vec<u64> = revs
        .iter()
        .map(|r| {
            r.split("seq\r\n:")
                .nth(1)
                .unwrap()
                .split("\r\n")
                .next()
                .unwrap()
                .parse()
                .unwrap()
        })
        .collect();
    assert!(seqs.windows(2).all(|w| w[0] < w[1]), "{seqs:?}");
}

#[test]
fn tls_listener() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let dir = tempfile::tempdir().unwrap();
    let ck = rcgen::generate_simple_self_signed(vec!["localhost".into()]).unwrap();
    let (cert, key) = (dir.path().join("c.pem"), dir.path().join("k.pem"));
    std::fs::write(&cert, ck.cert.pem()).unwrap();
    std::fs::write(&key, ck.signing_key.serialize_pem()).unwrap();
    let s = server(|c| {
        c.resp.tls_cert = Some(cert);
        c.resp.tls_key = Some(key);
    });
    let got = s.rt.block_on(async {
        use tokio_rustls::rustls;
        let mut roots = rustls::RootCertStore::empty();
        roots.add(ck.cert.der().clone()).unwrap();
        let cfg = rustls::ClientConfig::builder()
            .with_root_certificates(roots)
            .with_no_client_auth();
        let tcp = tokio::net::TcpStream::connect(s.addr).await.unwrap();
        let mut t = tokio_rustls::TlsConnector::from(Arc::new(cfg))
            .connect(
                rustls_pki_types::ServerName::try_from("localhost").unwrap(),
                tcp,
            )
            .await
            .unwrap();
        t.write_all(b"*1\r\n$4\r\nPING\r\n").await.unwrap();
        let mut b = [0u8; 7];
        t.read_exact(&mut b).await.unwrap();
        b
    });
    assert_eq!(&got, b"+PONG\r\n");
}

/// Real client: redis-py (`REDIS_PY_PYTHON=/path/to/venv/bin/python` with `redis` installed).
#[test]
fn redis_py() {
    let Ok(py) = std::env::var("REDIS_PY_PYTHON") else {
        eprintln!("REDIS_PY_PYTHON not set: redis-py check skipped");
        return;
    };
    let s = server(|_| {});
    let script = r#"
import sys, time, json, redis
host, port = sys.argv[1].split(":")
for proto in (2, 3):
    r = redis.Redis(host=host, port=int(port), protocol=proto, decode_responses=True)
    assert r.ping()
    r.set("py", "2030-01-01T00:00:00Z")
    assert r.get("py") == "2030-01-01T00:00:00Z", r.get("py")
    res = r.execute_command("LOOP.SET", "py/x", "+1h", "VALUE", "7", "TYPE", "int")
    got = r.execute_command("LOOP.GET", "py/x")
    latest = got["latest"] if isinstance(got, dict) else dict(zip(got[::2], got[1::2]))["latest"]
    p = r.pubsub()
    p.subscribe("loop:due:py/ev")
    p.get_message(timeout=1)
    r.execute_command("LOOP.SET", "py/ev", str(time.time_ns() + 100_000_000))
    m = None
    for _ in range(50):
        m = p.get_message(timeout=0.1)
        if m and m["type"] == "message":
            break
    assert m and json.loads(m["data"])["key"] == "py/ev", m
    p.close()
    info = r.client_info()
    assert info.get("lib-name") == "redis-py", info
print("ok")
"#;
    let out = std::process::Command::new(py)
        .args(["-I", "-c", script, &s.addr.to_string()])
        .output()
        .unwrap();
    let text = format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(text.trim().ends_with("ok"), "{text}");
}

/// `cargo test --release -p loop-server --test resp bench -- --ignored --nocapture`
#[test]
#[ignore = "benchmark"]
fn bench_pipelined_set() {
    let s = server(|c| c.durability.default = loop_server::config::DurabilityMode::Async);
    let (conns, depth, rounds): (usize, usize, usize) = (
        std::env::var("B_CONNS").map_or(32, |v| v.parse().unwrap()),
        std::env::var("B_DEPTH").map_or(16, |v| v.parse().unwrap()),
        4000,
    );
    let t = Instant::now();
    std::thread::scope(|sc| {
        for c in 0..conns {
            let addr = s.addr;
            sc.spawn(move || {
                let mut r = Raw::new(addr);
                for round in 0..rounds {
                    let mut p = Vec::new();
                    for i in 0..depth {
                        let k = format!("b/{c}/{}", (round * depth + i) % 1000);
                        p.extend(
                            format!(
                                "*3\r\n$8\r\nLOOP.SET\r\n${}\r\n{k}\r\n$10\r\n2000000000\r\n",
                                k.len()
                            )
                            .bytes(),
                        );
                    }
                    r.send(&p);
                    // Count replies (each a `*6` map) without parsing them.
                    let mut seen = 0;
                    let mut buf = [0u8; 1 << 14];
                    let mut tail = Vec::new();
                    while seen < depth {
                        let n = r.r.get_mut().read(&mut buf).unwrap();
                        tail.extend_from_slice(&buf[..n]);
                        seen += tail.windows(4).filter(|w| w == b"*6\r\n").count();
                        let keep = tail.len().saturating_sub(3);
                        tail.drain(..keep);
                    }
                }
            });
        }
    });
    let n = conns * depth * rounds;
    println!(
        "{n} pipelined LOOP.SET in {:?}: {:.0} ops/s",
        t.elapsed(),
        n as f64 / t.elapsed().as_secs_f64()
    );
}

#[test]
fn time_optional_and_add() {
    let s = server(|_| {});
    let mut c = rs(&s, true);
    let s_of = |m: &std::collections::HashMap<String, V>, k: &str| -> String {
        redis::from_redis_value(m[k].clone()).unwrap()
    };
    // No time: now (already past, so silent).
    for (cmdn, k) in [("LOOP.SET", "t/set"), ("LOOP.APPEND", "t/app")] {
        cmd(cmdn).arg(k).arg("VALUE").arg("1").exec(&mut c).unwrap();
        let g: V = cmd("LOOP.GET").arg(k).query(&mut c).unwrap();
        assert_eq!(s_of(&map(&map(&g)["latest"]), "state"), "silent", "{cmdn}");
    }
    cmd("LOOP.SET").arg("t/bare").exec(&mut c).unwrap();
    cmd("LOOP.CAS")
        .arg("t/cas")
        .arg(0)
        .arg("fire")
        .exec(&mut c)
        .unwrap();
    let e = cmd("LOOP.CAS")
        .arg("t/cas")
        .arg(0)
        .query::<V>(&mut c)
        .unwrap_err();
    assert_eq!(e.code(), Some("CONFLICT"));
    // A time is still taken when given.
    cmd("LOOP.SET")
        .arg("t/later")
        .arg("+1h")
        .arg("VALUE")
        .arg("x")
        .exec(&mut c)
        .unwrap();
    let g: V = cmd("LOOP.GET").arg("t/later").query(&mut c).unwrap();
    assert_eq!(s_of(&map(&map(&g)["latest"]), "state"), "pending");

    // LOOP.ADD: generated keys, collisions suffixed.
    let add = |c: &mut redis::Connection| -> String {
        let r: V = cmd("LOOP.ADD")
            .arg("PREFIX")
            .arg("ev/")
            .arg("AT")
            .arg("2030-01-01T00:00:00Z")
            .arg("KEYFORMAT")
            .arg("ns")
            .arg("VALUE")
            .arg("7")
            .arg("TYPE")
            .arg("int")
            .query(c)
            .unwrap();
        s_of(&map(&r), "key")
    };
    assert_eq!(add(&mut c), "ev/1893456000000000000");
    assert_eq!(add(&mut c), "ev/1893456000000000000-1");
    let g: V = cmd("LOOP.GET")
        .arg("ev/1893456000000000000")
        .query(&mut c)
        .unwrap();
    assert_eq!(map(&map(&g)["latest"])["value"], V::Int(7));
    let r: V = cmd("LOOP.ADD").arg("VALUE").arg("x").query(&mut c).unwrap();
    assert!(s_of(&map(&r), "key").ends_with('Z'));
    let e = cmd("LOOP.ADD")
        .arg("KEYFORMAT")
        .arg("relative")
        .query::<V>(&mut c)
        .unwrap_err();
    assert!(e.to_string().contains("relative"), "{e}");
}

#[test]
fn scoped_counts_and_token_reload() {
    let (admin, ca) = token("admin", &["admin"]);
    let (ro, cr) = token("ro", &["read:a/"]);
    let mut cfg = Config::default();
    cfg.auth.tokens = vec![ca.clone(), cr];
    let s = server(|c| c.auth.tokens.clone_from(&cfg.auth.tokens));
    let mut a = Raw::new(s.addr);
    assert_eq!(a.cmd(&["AUTH", &admin]), "+OK\r\n");
    for k in ["a/1", "a/2", "b/1"] {
        assert!(a.cmd(&["LOOP.SET", k, "+1h"]).starts_with('*'), "{k}");
    }
    let mut r = Raw::new(s.addr);
    assert_eq!(r.cmd(&["AUTH", &ro]), "+OK\r\n");
    let mut sub = Raw::new(s.addr);
    assert_eq!(sub.cmd(&["AUTH", &ro]), "+OK\r\n");
    assert!(sub.cmd(&["SUBSCRIBE", "loop:due:a/x"]).ends_with(":1\r\n"));
    assert_eq!(a.cmd(&["DBSIZE"]), ":3\r\n");
    assert_eq!(r.cmd(&["DBSIZE"]), ":2\r\n", "only keys it can read");
    assert_eq!(r.cmd(&["ZCARD", "loop:due"]), ":2\r\n");
    assert!(r.cmd(&["INFO"]).contains("db0:keys=2,"));

    // SIGHUP drops the `ro` token: its open connection loses access.
    cfg.auth.tokens = vec![ca];
    s.app.reload(&cfg);
    assert!(r.cmd(&["GET", "a/1"]).starts_with("-NOAUTH"));
    assert!(a.cmd(&["GET", "a/1"]).starts_with('$'), "admin stays");
    // A listening-only subscriber gets nothing more either.
    assert!(a.cmd(&["LOOP.SET", "a/x", &soon(20)]).starts_with('*'));
    sub.r
        .get_ref()
        .set_read_timeout(Some(Duration::from_millis(500)))
        .unwrap();
    let mut line = String::new();
    assert!(
        sub.r.read_line(&mut line).is_err() || line.is_empty(),
        "revoked subscriber got {line:?}"
    );

    // Tokens added while a connection was anonymous: it must log in now.
    let open = server(|_| {});
    let mut n = Raw::new(open.addr);
    assert_eq!(n.cmd(&["PING"]), "+PONG\r\n");
    open.app.reload(&cfg);
    assert!(n.cmd(&["PING"]).starts_with("-NOAUTH"));
}
