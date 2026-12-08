use std::process::{Command, Output};

fn run(args: &[&str], envs: &[(&str, &str)]) -> Output {
    let mut c = Command::new(env!("CARGO_BIN_EXE_kivy-time"));
    c.args(args).env_clear().env("HOME", "/nonexistent-home");
    for (k, v) in envs {
        c.env(k, v);
    }
    c.output().unwrap()
}

fn ok(args: &[&str]) -> String {
    let o = run(args, &[]);
    assert!(
        o.status.success(),
        "{args:?}: {}",
        String::from_utf8_lossy(&o.stderr)
    );
    String::from_utf8(o.stdout).unwrap()
}

#[test]
fn print_default_then_check() {
    let d = tempfile::tempdir().unwrap();
    let p = d.path().join("kivy-time.toml");
    std::fs::write(&p, ok(&["config", "print-default"])).unwrap();
    assert!(ok(&["config", "check", p.to_str().unwrap()]).ends_with(": ok\n"));
}

#[test]
fn check_rejects_unknown_key_with_exit_2() {
    let d = tempfile::tempdir().unwrap();
    let p = d.path().join("bad.toml");
    std::fs::write(&p, "[storage]\nshardz = 4\n").unwrap();
    let o = run(&["config", "check", p.to_str().unwrap()], &[]);
    assert_eq!(o.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&o.stderr).contains("shardz"));
}

#[test]
fn show_applies_env_and_set() {
    let o = run(
        &["config", "show", "--set", "limits.list_max=5"],
        &[("KIVY_TIME_LOG_FORMAT", "json"), ("XDG_DATA_HOME", "/srv")],
    );
    let out = String::from_utf8(o.stdout).unwrap();
    assert!(
        out.contains("list_max = 5")
            && out.contains("format = \"json\"")
            && out.contains("data_dir = \"/srv/kivy-time\""),
        "{out}"
    );
}

#[test]
fn time_convert() {
    let out = ok(&[
        "time",
        "convert",
        "2026-12-06T10:30:00+03:30",
        "--time-format",
        "ns",
    ]);
    assert_eq!(out, "1796540400000000000\n");
    let out = ok(&["time", "convert", "jd:2440587.5", "--tz", "UTC"]);
    assert_eq!(out, "1970-01-01T00:00:00Z\n");
    let out = ok(&[
        "time",
        "convert",
        "2026-12-06",
        "--tz",
        "Asia/Tehran",
        "--range",
    ]);
    assert!(
        out.contains("range [2026-12-06T00:00:00+03:30, 2026-12-07T00:00:00+03:30) precision Day"),
        "{out}"
    );
    let all = ok(&[
        "time",
        "convert",
        "@0",
        "--time-format",
        "all",
        "--tz",
        "UTC",
    ]);
    assert!(
        all.contains("mjd          40587") && all.contains("tai          (TAI/GPS/TT"),
        "{all}"
    );
}

#[test]
fn time_errors_exit_2() {
    assert_eq!(
        run(&["time", "convert", "not a time"], &[]).status.code(),
        Some(2)
    );
    assert_eq!(
        run(&["time", "convert", "now", "--time-format", "bogus"], &[])
            .status
            .code(),
        Some(2)
    );
    assert_eq!(
        run(&["time", "nope"], &[]).status.code(),
        Some(2),
        "clap usage errors are 2 too"
    );
}

#[test]
fn admin_verify() {
    use std::sync::Arc;

    use kivy_time_core::time::Nanos;
    use kivy_time_core::{DataDir, Op, Store, StoreConfig, Value};

    let d = tempfile::tempdir().unwrap();
    let cfg = StoreConfig {
        segment_bytes: 16 << 10,
        ..StoreConfig::default()
    };
    {
        let dd = DataDir::open(d.path(), 1).unwrap();
        let (mut s, _) = Store::open(&dd, 0, cfg).unwrap();
        let mut ops: Vec<Op> = (0..2000)
            .map(|i| Op::Set {
                key: Arc::from(format!("k{i}")),
                time: Nanos(i),
                value: Value::Int(i),
                fire: false,
                mode: None,
            })
            .collect();
        let rev = s.apply(&mut ops, Nanos(1), &mut Vec::new());
        s.durability().wait(rev).unwrap();
    }
    let dir = d.path().to_str().unwrap();
    let out = ok(&["admin", "verify", "--data-dir", dir]);
    assert!(out.contains("2000 records, last rev 2000"), "{out}");

    // Corrupt a record in the first segment: valid ones follow.
    let seg = d.path().join("shard-0/wal/00000000000000000001.log");
    let mut b = std::fs::read(&seg).unwrap();
    b[32 + 30] ^= 0xff;
    std::fs::write(&seg, b).unwrap();
    let o = run(&["admin", "verify", "--data-dir", dir], &[]);
    assert_eq!(o.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&o.stdout).contains("ERROR shard 0: segment 1 offset 32"));
}

#[test]
fn admin_reshard() {
    use std::sync::Arc;

    use kivy_time_core::time::Nanos;
    use kivy_time_core::{Db, DbConfig, DurabilityMode, Op, Value};

    let d = tempfile::tempdir().unwrap();
    {
        let (db, _) = Db::open(d.path(), 2, &DbConfig::default()).unwrap();
        let ops: Vec<Op> = (0..300)
            .map(|i| Op::Set {
                key: Arc::from(format!("k{i}")),
                time: Nanos(i),
                value: Value::Int(i),
                fire: false,
                mode: None,
            })
            .collect();
        assert!(
            db.submit_blocking(ops, DurabilityMode::Group)
                .iter()
                .all(Result::is_ok)
        );
    }
    let dir = d.path().to_str().unwrap();
    let out = ok(&["admin", "reshard", "--shards", "3", "--data-dir", dir]);
    assert!(out.contains("300 keys moved from 2 to 3 shards"), "{out}");
    assert!(ok(&["admin", "verify", "--data-dir", dir]).contains("shard 2:"));
    let gone = d.path().join("nope");
    let o = run(
        &[
            "admin",
            "reshard",
            "--shards",
            "2",
            "--data-dir",
            gone.to_str().unwrap(),
        ],
        &[],
    );
    assert!(
        !o.status.success() && !gone.exists(),
        "no data dir: refused, nothing created"
    );
}

#[test]
fn cron_explain() {
    let out = ok(&[
        "cron",
        "explain",
        "30 2 * * *",
        "--tz",
        "America/New_York",
        "--after",
        "2026-03-07T00:00:00-05:00",
        "--next",
        "3",
    ]);
    assert!(out.contains("minute        30"), "{out}");
    assert!(out.contains("DST           fixed time"), "{out}");
    assert!(out.contains("2026-03-08T03:00:00-04:00"), "{out}");
    assert!(out.contains("2026-03-09T02:30:00-04:00"), "{out}");
    let o = run(&["cron", "explain", "0 25 * * *"], &[]);
    assert_eq!(o.status.code(), Some(2));
    let err = String::from_utf8_lossy(&o.stderr);
    assert!(
        err.contains("hour must be 0-23") && err.contains("    ^"),
        "{err}"
    );
}

#[test]
fn serve_wal_recovery() {
    use std::process::Stdio;
    use std::sync::Arc;
    use std::time::{Duration, Instant};

    use kivy_time_core::time::Nanos;
    use kivy_time_core::{DataDir, Op, Store, StoreConfig, Value};

    let d = tempfile::tempdir().unwrap();
    let data = d.path().join("data");
    {
        let dd = DataDir::open(&data, 1).unwrap();
        let cfg = StoreConfig {
            segment_bytes: 16 << 10,
            ..StoreConfig::default()
        };
        let (mut s, _) = Store::open(&dd, 0, cfg).unwrap();
        let mut ops: Vec<Op> = (0..2000)
            .map(|i| Op::Set {
                key: Arc::from(format!("k{i}")),
                time: Nanos(i),
                value: Value::Int(i),
                fire: false,
                mode: None,
            })
            .collect();
        let rev = s.apply(&mut ops, Nanos(1), &mut Vec::new());
        s.durability().wait(rev).unwrap();
    }
    // Corrupt a record in the first segment: valid ones follow.
    let seg = data.join("shard-0/wal/00000000000000000001.log");
    let mut b = std::fs::read(&seg).unwrap();
    b[32 + 30] ^= 0xff;
    std::fs::write(&seg, b).unwrap();

    let sock = d.path().join("s.sock");
    let serve = |extra: &[&str]| {
        let mut c = Command::new(env!("CARGO_BIN_EXE_kivy-time"));
        c.env_clear()
            .env("HOME", d.path())
            .args([
                "serve",
                "--set",
                &format!("server.data_dir=\"{}\"", data.display()),
                "--set",
                &format!("unix.path=\"{}\"", sock.display()),
                "--set",
                "storage.shards=1",
                "--set",
                "http.listen=\"\"",
            ])
            .args(extra);
        c
    };
    let o = serve(&[]).output().unwrap();
    assert_eq!(o.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&o.stderr).contains("--wal-recovery"));

    let mut child = serve(&["--wal-recovery", "point-in-time"])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let t = Instant::now();
    while !sock.exists() {
        assert!(
            t.elapsed() < Duration::from_secs(10),
            "server did not start"
        );
        assert!(child.try_wait().unwrap().is_none(), "server exited");
        std::thread::sleep(Duration::from_millis(10));
    }
    // A second server on the same directory: one clear message, not two.
    let o = serve(&[]).output().unwrap();
    let err = String::from_utf8_lossy(&o.stderr);
    assert_eq!(
        err.matches("in use by another kivy-time server").count(),
        1,
        "{err}"
    );
    let _ = Command::new("kill").arg(child.id().to_string()).status();
    let _ = child.wait();
}

#[test]
fn admin_verify_fjall() {
    use std::sync::Arc;

    use kivy_time_core::time::Nanos;
    use kivy_time_core::{Db, DbConfig, DurabilityMode, Engine, Op, StoreConfig, Value};

    let d = tempfile::tempdir().unwrap();
    {
        let cfg = DbConfig {
            store: StoreConfig {
                engine: Engine::Fjall,
                ..StoreConfig::default()
            },
            ..DbConfig::default()
        };
        let (db, _) = Db::open(d.path(), 2, &cfg).unwrap();
        let ops: Vec<Op> = (0..50)
            .map(|i| Op::Set {
                key: Arc::from(format!("k{i}")),
                time: Nanos(i),
                value: Value::Int(i),
                fire: false,
                mode: None,
            })
            .collect();
        assert!(
            db.submit_blocking(ops, DurabilityMode::Group)
                .iter()
                .all(Result::is_ok)
        );
    }
    let out = ok(&["admin", "verify", "--data-dir", d.path().to_str().unwrap()]);
    assert!(
        out.contains("shard 0: rev") && out.contains("shard 1: rev"),
        "{out}"
    );
    let keys: usize = out
        .lines()
        .filter_map(|l| {
            l.strip_suffix(" keys")?
                .rsplit(' ')
                .next()?
                .parse::<usize>()
                .ok()
        })
        .sum();
    assert_eq!(keys, 50, "{out}");
    assert!(out.trim_end().ends_with(": ok"), "{out}");
}

#[test]
fn bad_zone_or_engine_is_a_usage_error() {
    for args in [
        &["time", "now", "--tz", "Bogus/Zone"][..],
        &["--tz", "Bogus/Zone", "get", "k"],
        &[
            "admin",
            "restore",
            "/nonexistent",
            "--data-dir",
            "/nonexistent2",
            "--engine",
            "x",
        ],
    ] {
        let o = run(args, &[]);
        assert_eq!(
            o.status.code(),
            Some(2),
            "{args:?}: {}",
            String::from_utf8_lossy(&o.stderr)
        );
    }
    let o = run(&["time", "now"], &[("LOOP_SOCKET", "/x")]);
    assert!(o.status.success());
    assert!(String::from_utf8_lossy(&o.stderr).contains("ignored LOOP_SOCKET"));
}
