use std::process::{Command, Output};

fn run(args: &[&str], envs: &[(&str, &str)]) -> Output {
    let mut c = Command::new(env!("CARGO_BIN_EXE_loop"));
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
    let p = d.path().join("loop.toml");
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
        &[("LOOP_LOG_FORMAT", "json"), ("XDG_DATA_HOME", "/srv")],
    );
    let out = String::from_utf8(o.stdout).unwrap();
    assert!(
        out.contains("list_max = 5")
            && out.contains("format = \"json\"")
            && out.contains("data_dir = \"/srv/loop\""),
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
