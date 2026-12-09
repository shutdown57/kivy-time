//! End to end: the `kivy-time` binary against a real `kivy-time serve`.

use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

const BIN: &str = env!("CARGO_BIN_EXE_kivy-time");

/// The binary, with paths from `HOME` only: CI runners set `XDG_*`, which
/// would point config, data and socket lookups outside the test dir.
fn kt() -> Command {
    let mut c = Command::new(BIN);
    for v in [
        "XDG_CONFIG_HOME",
        "XDG_DATA_HOME",
        "XDG_STATE_HOME",
        "XDG_RUNTIME_DIR",
    ] {
        c.env_remove(v);
    }
    c
}

struct Server {
    child: Child,
    dir: tempfile::TempDir,
}

impl Server {
    fn start(extra: &[&str]) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let d = dir.path();
        let mut args = vec![
            "serve".to_owned(),
            "--set".into(),
            format!("server.data_dir=\"{}\"", d.join("data").display()),
            "--set".into(),
            format!("unix.path=\"{}\"", d.join("s.sock").display()),
            "--set".into(),
            "storage.shards=2".into(),
            "--set".into(),
            "storage.wal_segment_bytes=1048576".into(),
            "--set".into(),
            "http.listen=\"\"".into(),
        ];
        // `KIVY_TIME_TEST_ENGINE=fjall` runs the suite on the fjall engine.
        if let Ok(e) = std::env::var("KIVY_TIME_TEST_ENGINE") {
            args.extend(["--set".to_owned(), format!("storage.engine=\"{e}\"")]);
        }
        for e in extra {
            args.extend(["--set".to_owned(), (*e).to_owned()]);
        }
        let child = kt()
            .args(&args)
            .env("HOME", d)
            .stdout(Stdio::null())
            .stderr(std::fs::File::create(d.join("stderr.log")).unwrap())
            .spawn()
            .unwrap();
        let s = Self { child, dir };
        let t = Instant::now();
        while !s.sock().exists() {
            assert!(
                t.elapsed() < Duration::from_secs(10),
                "server did not start"
            );
            std::thread::sleep(Duration::from_millis(10));
        }
        s
    }

    fn sock(&self) -> PathBuf {
        self.dir.path().join("s.sock")
    }

    /// (exit code, stdout, stderr)
    fn run(&self, args: &[&str]) -> (i32, String, String) {
        run_with(self.dir.path(), &self.sock(), args)
    }

    fn ok(&self, args: &[&str]) -> String {
        let (c, out, err) = self.run(args);
        assert_eq!(c, 0, "{args:?}: {err}");
        out
    }

    fn json(&self, args: &[&str]) -> serde_json::Value {
        let mut a = args.to_vec();
        a.extend(["-o", "json"]);
        serde_json::from_str(&self.ok(&a)).unwrap()
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        let _ = Command::new("kill")
            .arg(self.child.id().to_string())
            .status();
        let _ = self.child.wait();
    }
}

fn run_with(home: &Path, sock: &Path, args: &[&str]) -> (i32, String, String) {
    let o = kt()
        .args(args)
        .env("HOME", home)
        .env("KIVY_TIME_SOCKET", sock)
        .env("TZ", "UTC")
        .output()
        .unwrap();
    (
        o.status.code().unwrap_or(-1),
        String::from_utf8(o.stdout).unwrap(),
        String::from_utf8(o.stderr).unwrap(),
    )
}

#[test]
fn every_command_and_exit_code() {
    let s = Server::start(&[]);
    assert!(s.ok(&["health"]).starts_with("ok"));

    // set / get with an exact nanosecond time.
    s.ok(&[
        "set",
        "a",
        "2026-12-10T15:00:00.000000123Z",
        "--value-json",
        r#"{"x":1}"#,
    ]);
    let g = s.json(&["get", "a", "--time-format", "ns"]);
    assert_eq!(g["latest"]["time"], 1_796_914_800_000_000_123_i64);
    assert_eq!(g["latest"]["value"]["x"], 1);
    let rev = g["mod_rev"].as_u64().unwrap();

    // Value types.
    s.ok(&["set", "i", "+1h", "--int", "-5"]);
    assert_eq!(s.json(&["get", "i"])["latest"]["value"], -5);
    s.ok(&["set", "f", "+1h", "--float", "1.5"]);
    s.ok(&["set", "b", "+1h", "--bool", "true"]);
    s.ok(&["set", "y", "+1h", "--bytes", "hi"]);
    assert_eq!(s.json(&["get", "y"])["latest"]["value"], "6869");

    // cas: right rev, wrong rev (exit 4).
    s.ok(&[
        "cas",
        "a",
        "2026-12-10T15:00:00Z",
        "--rev",
        &rev.to_string(),
        "--value",
        "v2",
    ]);
    assert_eq!(
        s.run(&[
            "cas",
            "a",
            "now",
            "--rev",
            &rev.to_string(),
            "--value",
            "v3"
        ])
        .0,
        4
    );

    // exists / del / not found (exit 3).
    assert_eq!(s.run(&["exists", "a"]).0, 0);
    assert_eq!(s.run(&["exists", "nope"]).0, 3);
    assert_eq!(s.run(&["get", "nope"]).0, 3);
    s.ok(&["set", "gone", "+1h"]);
    s.ok(&["del", "gone"]);
    assert_eq!(s.run(&["del", "gone"]).0, 3);

    // history / append.
    s.ok(&["append", "h", "2026-01-01T00:00:00Z", "--int", "1"]);
    s.ok(&["append", "h", "2026-01-02T00:00:00Z", "--int", "2"]);
    let h = s.json(&["history", "h"]);
    assert_eq!(h.as_array().unwrap().len(), 2);
    let h = s.json(&["history", "h", "--reverse", "--limit", "1"]);
    assert_eq!(h[0]["value"], 2);

    // at / range / next / keys.
    assert_eq!(s.json(&["at", "2026-12-10"]).as_array().unwrap().len(), 1);
    assert_eq!(
        s.json(&["range", "2026-01-01", "2026-01-02"])
            .as_array()
            .unwrap()
            .len(),
        1
    );
    let next = s.json(&["next", "-n", "2"]);
    assert_eq!(next.as_array().unwrap().len(), 2);
    let keys = s.ok(&["keys"]);
    assert!(keys.lines().any(|k| k == "a") && keys.lines().any(|k| k == "h"));

    // defer moves the pending entry.
    s.ok(&["defer", "i", "2030-01-01T00:00:00Z"]);
    assert_eq!(
        s.json(&["get", "i", "--time-format", "s"])["latest"]["time"],
        1_893_456_000
    );
    assert_eq!(s.run(&["defer", "h", "+1h"]).0, 3, "no pending entry");

    // Subscription, then a repeating key; watch gets its events.
    s.ok(&["subs", "create", "jobs", "--prefix", "tick"]);
    assert_eq!(
        s.run(&["subs", "dlq", "jobs", "--purge"]).0,
        2,
        "IDs needed"
    );
    assert!(s.ok(&["subs", "list"]).contains("jobs"));
    s.ok(&[
        "set",
        "tick",
        "+300ms",
        "--every",
        "200ms",
        "--history",
        "--max-entries",
        "10",
        "--count",
        "3",
    ]);
    let w = s.ok(&["watch", "ti*", "--count", "2", "-o", "jsonl"]);
    let evs: Vec<serde_json::Value> = w
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    assert_eq!(evs.len(), 2);
    assert!(evs[0]["late_by_ns"].is_i64() && evs[1]["cursor"].is_string());
    // A subscription gets an event once it is fsynced: poll, a slow disk
    // can take longer than any fixed sleep.
    let t = std::time::Instant::now();
    let f = loop {
        let f = s.json(&["subs", "fetch", "jobs", "--max", "1"]);
        if f.as_array().is_some_and(|a| !a.is_empty()) {
            break f;
        }
        assert!(
            t.elapsed() < Duration::from_secs(10),
            "no event for the subscription"
        );
        std::thread::sleep(Duration::from_millis(50));
    };
    let id = f[0]["id"].as_str().unwrap().to_owned();
    assert_eq!(s.json(&["subs", "info", "jobs"])["inflight"], 1);
    s.ok(&["nack", "jobs", &id, "--delay", "0s"]);
    let again = s.json(&["subs", "fetch", "jobs", "--max", "1"]);
    assert_eq!(again[0]["delivery_count"], 2);
    s.ok(&["ack", "jobs", again[0]["id"].as_str().unwrap()]);
    assert_eq!(
        s.json(&["subs", "claim", "jobs", "--min-idle", "0s"])
            .as_array()
            .unwrap()
            .len(),
        0
    );
    assert_eq!(
        s.json(&["subs", "dlq", "jobs"]).as_array().unwrap().len(),
        0
    );
    s.ok(&["subs", "dlq", "jobs", "--purge", &id]);
    s.ok(&["subs", "delete", "jobs"]);
    assert_eq!(s.run(&["subs", "info", "jobs"]).0, 3);

    // Usage errors: exit 2.
    assert_eq!(s.run(&["set", "x", "not a time"]).0, 2);
    assert_eq!(s.run(&["set", "x", "+1h", "--every", "zz"]).0, 2);
    assert_eq!(s.run(&["ack", "s", "bad-id"]).0, 2);
    assert_eq!(s.run(&["set", "x", "+1h", "--count", "2"]).0, 2);
    assert_eq!(s.run(&["set", "x", "+1h", "--value-json", "{"]).0, 2);
    assert_eq!(
        s.run(&["set", "x", "+1h", "--int", "1", "--value", "a"]).0,
        2,
        "one value flag"
    );
    // Unprocessable (exit 2): over the key size limit.
    assert_eq!(s.run(&["set", &"k".repeat(5000), "+1h"]).0, 2);

    // Offline commands need no server.
    let (c, out, _) = run_with(
        s.dir.path(),
        Path::new("/nonexistent"),
        &[
            "time",
            "convert",
            "2026-12-10T15:00:00Z",
            "--time-format",
            "s",
        ],
    );
    assert_eq!((c, out.trim()), (0, "1796914800"));
    assert_eq!(
        run_with(
            s.dir.path(),
            Path::new("/nonexistent"),
            &["cron", "explain", "0 9 * * mon"]
        )
        .0,
        0
    );
    // No server: UNAVAILABLE (exit 6).
    assert_eq!(
        run_with(s.dir.path(), Path::new("/nonexistent/s.sock"), &["health"]).0,
        6
    );
}

#[test]
fn admin_tokens_completions_profiles() {
    let s = Server::start(&[]);
    s.ok(&["set", "jobs/a", "+1h"]);
    s.ok(&["set", "jobs/b", "+1h"]);
    s.ok(&["set", "other", "+1h"]);

    // Online admin.
    assert_eq!(s.json(&["admin", "flush"])["flushed"], true);
    assert_eq!(
        s.json(&["admin", "snapshot"])["revs"]
            .as_array()
            .unwrap()
            .len(),
        2
    );
    // Snapshot files are the memory engine's (fjall only syncs its journal).
    if std::env::var("KIVY_TIME_TEST_ENGINE").is_err() {
        assert!(
            std::fs::read_dir(s.dir.path().join("data/shard-0/snap"))
                .unwrap()
                .next()
                .is_some()
        );
    }
    assert_eq!(s.json(&["admin", "stats"])["keys"], 3);
    assert_eq!(s.json(&["admin", "info"])["protocol"], 1);

    // Tokens: shape + config snippet; bad scope is a usage error.
    let out = s.ok(&[
        "token",
        "create",
        "--name",
        "ci",
        "--scopes",
        "read,write:jobs/",
    ]);
    let tok = out.lines().next().unwrap();
    assert!(kivy_time_server::tokens::well_formed(tok), "{tok}");
    assert!(out.contains(&format!(
        "sha256 = \"{}\"",
        kivy_time_server::tokens::hash(tok)
    )));
    assert_eq!(s.run(&["token", "create", "--scopes", "root"]).0, 2);

    // Completion script, man pages, dynamic key completion (asks the server).
    assert!(
        s.ok(&["completions", "bash"])
            .contains("_clap_complete_kivy_time")
    );
    assert!(s.ok(&["man"]).contains(".TH kivy-time 1"));
    let o = kt()
        .args(["--", "kivy-time", "get", "jobs/"])
        .env("HOME", s.dir.path())
        .env("KIVY_TIME_SOCKET", s.sock())
        .env("COMPLETE", "bash")
        .env("_CLAP_COMPLETE_INDEX", "2")
        .env("_CLAP_COMPLETE_COMP_TYPE", "9")
        .env("_CLAP_COMPLETE_SPACE", "true")
        .env("_CLAP_IFS", "\n")
        .output()
        .unwrap();
    let got = String::from_utf8(o.stdout).unwrap();
    assert_eq!(
        got.split_whitespace().collect::<Vec<_>>(),
        ["jobs/a", "jobs/b"],
        "{got:?}"
    );

    // Profiles: default applies, a named one overrides, flags override both.
    let cfg = s.dir.path().join(".config/kivy-time");
    std::fs::create_dir_all(&cfg).unwrap();
    std::fs::write(
        cfg.join("cli.toml"),
        "[profiles.default]\noutput = \"jsonl\"\n[profiles.t]\noutput = \"text\"\n\
         [profiles.far]\nsocket = \"/nonexistent/kivy-time.sock\"\n",
    )
    .unwrap();
    assert!(s.ok(&["keys", "jobs/"]).starts_with("\"jobs/a\""));
    assert!(
        s.ok(&["--profile", "t", "keys", "jobs/"])
            .starts_with("jobs/a")
    );
    assert!(s.ok(&["keys", "jobs/", "-o", "text"]).starts_with("jobs/a"));
    assert_eq!(s.run(&["--profile", "nope", "keys"]).0, 2);
    // $KIVY_TIME_SOCKET (set by `run`) beats the profile's socket.
    assert!(s.ok(&["--profile", "far", "health"]).starts_with("ok"));
}

#[test]
fn refused_peer_exits_5() {
    let s = Server::start(&["unix.peer_uids=[4000000000]"]);
    let (c, out, err) = s.run(&["health"]);
    assert_eq!(c, 5, "stdout {out:?}, stderr {err:?}");
}

#[test]
fn backup_then_restore() {
    let t = tempfile::tempdir().unwrap();
    let (bdir, restored) = (t.path().join("backup"), t.path().join("restored"));
    {
        let s = Server::start(&[]);
        for k in ["a", "b", "c"] {
            s.ok(&["set", k, "+1h", "--value", k]);
        }
        let j = s.json(&["admin", "backup", bdir.to_str().unwrap()]);
        assert_eq!(j["revs"].as_array().unwrap().len(), 2, "{j}");
        let (code, _, err) = s.run(&["admin", "backup", bdir.to_str().unwrap()]);
        assert_ne!(code, 0, "an existing directory is refused");
        assert!(
            err.contains("File exists") || err.contains("exists"),
            "{err}"
        );
        s.ok(&["set", "after", "+1h", "--value", "x"]);
    }
    let home = t.path();
    let (code, out, err) = run_with(
        home,
        &home.join("none.sock"),
        &[
            "admin",
            "restore",
            bdir.to_str().unwrap(),
            "--data-dir",
            restored.to_str().unwrap(),
        ],
    );
    assert_eq!(code, 0, "{err}");
    assert!(out.contains("restored 3 keys"), "{out}");
    let s = Server::start(&[&format!("server.data_dir=\"{}\"", restored.display())]);
    assert_eq!(s.json(&["get", "b"])["latest"]["value"], "b");
    let (code, _, _) = s.run(&["get", "after"]);
    assert_ne!(code, 0, "written after the backup");
}

#[test]
fn export_import_round_trip() {
    let t = tempfile::tempdir().unwrap();
    let (dump, again) = (t.path().join("dump.jsonl"), t.path().join("again.jsonl"));
    let a = Server::start(&[]);
    a.ok(&["set", "s", "+1h", "--value", "text"]);
    a.ok(&["set", "y", "+1h", "--bytes", "hi"]);
    a.ok(&["set", "j", "+1h", "--value-json", r#"{"x":[1,2]}"#]);
    a.ok(&["append", "h", "2026-01-01T00:00:00Z", "--int", "1"]);
    a.ok(&["append", "h", "2026-01-02T00:00:00Z", "--float", "2.5"]);
    a.ok(&["set", "past", "+50ms", "--value", "fired"]);
    a.ok(&[
        "set",
        "r",
        "+1h",
        "--every",
        "1h",
        "--history",
        "--count",
        "5",
    ]);
    a.ok(&["set", "other/x", "+1h"]);
    let export = |s: &Server, to: &Path, extra: &[&str]| {
        let mut args = vec!["admin", "export"];
        args.extend(extra);
        std::fs::write(to, s.ok(&args)).unwrap();
        std::fs::read_to_string(to).unwrap()
    };
    // Wait until "past" has fired so both exports agree on its state.
    let t0 = Instant::now();
    while a.json(&["get", "past"])["latest"]["state"] != "fired" {
        assert!(
            t0.elapsed() < Duration::from_secs(5),
            "{}",
            a.json(&["get", "past"])
        );
        std::thread::sleep(Duration::from_millis(10));
    }
    let first = export(&a, &dump, &[]);
    assert_eq!(first.lines().count(), 7, "{first}");
    assert_eq!(
        export(&a, &again, &["--prefix", "other/"]).lines().count(),
        1
    );

    let b = Server::start(&[]);
    let j = b.json(&["admin", "import", dump.to_str().unwrap()]);
    assert_eq!(j["imported"], 7);
    assert_eq!(
        export(&b, &again, &[]),
        first,
        "export → import → export is identical"
    );
    assert_eq!(b.json(&["get", "h"])["entries"], 2);

    // CSV: key,time[,value]; errors name the line.
    let csv = t.path().join("in.csv");
    std::fs::write(&csv, "c1,2030-01-01T00:00:00Z,hello, world\nc2,+1h\n").unwrap();
    assert_eq!(
        b.json(&["admin", "import", csv.to_str().unwrap(), "--format", "csv"])["imported"],
        2
    );
    assert_eq!(b.json(&["get", "c1"])["latest"]["value"], "hello, world");
    std::fs::write(&csv, "ok,+1h\nbad\n").unwrap();
    let (code, _, err) = b.run(&["admin", "import", csv.to_str().unwrap(), "--format", "csv"]);
    assert_ne!(code, 0);
    assert!(err.contains("line 2"), "{err}");
}

#[test]
fn time_optional_and_add() {
    let s = Server::start(&[]);
    // No time: now, already past, so stored silently.
    s.ok(&["set", "n", "--int", "1"]);
    s.ok(&["append", "h", "--int", "2"]);
    s.ok(&["cas", "c", "--rev", "0"]);
    for k in ["n", "h", "c"] {
        assert_eq!(s.json(&["get", k])["latest"]["state"], "silent", "{k}");
    }
    // add: generated key (default rfc3339:9 UTC), printed; collisions get -1.
    let k = s.ok(&["add", "--prefix", "ev/", "--int", "7"]);
    let k = k.trim();
    assert!(
        k.starts_with("ev/") && k.ends_with('Z') && k.len() == 33,
        "{k}"
    );
    assert_eq!(s.json(&["get", k])["latest"]["value"], 7);
    let at = ["add", "--at", "2030-01-01T00:00:00Z", "--key-format", "s"];
    assert_eq!(s.ok(&at).trim(), "1893456000");
    assert_eq!(s.json(&at)["key"], "1893456000-1");
    assert_eq!(s.run(&["add", "--key-format", "relative"]).0, 2);
    // The default format comes from the server config's [time].
    let cfg = s.dir.path().join(".config/kivy-time");
    std::fs::create_dir_all(&cfg).unwrap();
    std::fs::write(cfg.join("kivy-time.toml"), "[time]\nkey_format = \"ns\"\n").unwrap();
    let k = s.ok(&["add", "--prefix", "ns/"]);
    assert!(k.trim()[3..].bytes().all(|b| b.is_ascii_digit()), "{k}");
    // CSV import: an empty time is now.
    let f = s.dir.path().join("in.csv");
    std::fs::write(&f, "csv/a,,x\n").unwrap();
    s.ok(&["admin", "import", f.to_str().unwrap(), "--format", "csv"]);
    assert_eq!(s.json(&["get", "csv/a"])["latest"]["value"], "x");
}

#[test]
fn memory_budget_refuses_growth() {
    let s = Server::start(&["limits.memory_budget_bytes=1"]);
    std::thread::sleep(Duration::from_millis(300)); // a sample
    let (c, _, err) = s.run(&["set", "k", "+1h"]);
    assert_eq!(c, 6, "{err}");
    assert!(err.contains("OVERLOADED"), "{err}");
    assert_eq!(
        s.run(&["del", "k"]).0,
        3,
        "deletes still run (k is missing)"
    );
    assert!(s.ok(&["health"]).starts_with("ok"));
}

/// One HTTP/1.1 request; returns the whole response.
fn http(port: u16, method: &str, path: &str, body: &str) -> String {
    use std::io::{Read, Write};
    let mut c = std::net::TcpStream::connect(("127.0.0.1", port)).unwrap();
    write!(
        c,
        "{method} {path} HTTP/1.1\r\nhost: x\r\ncontent-type: application/json\r\n\
         content-length: {}\r\nconnection: close\r\n\r\n{body}",
        body.len()
    )
    .unwrap();
    let mut out = String::new();
    c.read_to_string(&mut out).unwrap();
    out
}

#[test]
fn access_and_slow_request_logs() {
    let port = std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port();
    let listen = format!("http.listen=\"127.0.0.1:{port}\"");
    let s = Server::start(&[
        &listen,
        "log.access_log=true",
        "log.slow_op_ms=100",
        "log.format=\"json\"",
    ]);
    let t = std::time::Instant::now();
    while std::net::TcpStream::connect(("127.0.0.1", port)).is_err() {
        assert!(t.elapsed() < Duration::from_secs(10), "no HTTP listener");
        std::thread::sleep(Duration::from_millis(10));
    }
    s.ok(&["set", "a", "+1h"]);
    assert!(http(port, "POST", "/v1/subs", r#"{"name":"s"}"#).starts_with("HTTP/1.1 201"));
    // Nothing to read: the long poll takes the whole 300 ms.
    let r = http(port, "POST", "/v1/subs/s/read", r#"{"wait":"300ms"}"#);
    assert!(r.starts_with("HTTP/1.1 200"), "{r}");
    // A read: no fsync in it (creating a subscription syncs every shard's WAL,
    // which a CI disk can stretch past slow_op_ms).
    assert!(http(port, "GET", "/v1/keys/a", "").starts_with("HTTP/1.1 200"));
    std::thread::sleep(Duration::from_millis(100));
    let log = std::fs::read_to_string(s.dir.path().join("stderr.log")).unwrap();
    let lines: Vec<serde_json::Value> = log
        .lines()
        .filter_map(|l| serde_json::from_str(l).ok())
        .collect();
    let has = |target: &str, f: &dyn Fn(&serde_json::Value) -> bool| {
        lines.iter().any(|v| v["target"] == target && f(v))
    };
    assert!(
        has("kivy_time::access", &|v| v["frontend"] == "unix"
            && v["op"] == "Write"),
        "{log}"
    );
    assert!(
        has("kivy_time::access", &|v| v["path"] == "/v1/subs"
            && v["token"] == "anonymous"),
        "{log}"
    );
    // The access log has the whole time; the wait is not slowness.
    assert!(
        has("kivy_time::access", &|v| v["path"] == "/v1/subs/s/read"
            && v["us"]
                .as_str()
                .and_then(|us| us.parse::<u64>().ok())
                .is_some_and(|us| us >= 300_000)),
        "{log}"
    );
    assert!(
        !has("kivy_time::slow", &|v| v["path"] == "/v1/subs/s/read"),
        "a long poll's wait is not slow: {log}"
    );
    assert!(
        !has("kivy_time::slow", &|v| v["path"] == "/v1/keys/a"),
        "fast requests aren't slow: {log}"
    );
}

#[test]
fn periodic_retention_sweep() {
    let s = Server::start(&["storage.retention_sweep_secs=1"]);
    // Written already past its max age: a write never drops its own entry.
    s.ok(&["set", "old", "10s ago", "--history", "--max-age", "1s"]);
    assert_eq!(s.run(&["get", "old"]).0, 0);
    let t = std::time::Instant::now();
    while s.run(&["get", "old"]).0 == 0 {
        assert!(t.elapsed() < Duration::from_secs(5), "never swept");
        std::thread::sleep(Duration::from_millis(100));
    }
    assert_eq!(s.run(&["get", "old"]).0, 3);
}

#[test]
fn fresh_watch_after_trim_does_not_warn() {
    let s = Server::start(&["storage.shards=1", "events.replay_max_events=1"]);
    for i in 0..3 {
        s.ok(&["set", &format!("t{i}"), "+100ms", "--value", "x"]);
    }
    std::thread::sleep(Duration::from_millis(800));
    let (code, out, err) = s.run(&["watch", "--count", "1"]);
    assert_eq!(code, 0, "{err}");
    assert!(out.contains("t2"), "the oldest retained event: {out}");
    assert!(
        !err.contains("warning"),
        "a new watch missed nothing: {err}"
    );
}
