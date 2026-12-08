use std::path::{Path, PathBuf};

use kivy_time_server::config::{Config, ConfigError, DurabilityMode, Env, LogFormat, Sources};

fn env(pairs: &[(&str, &str)]) -> Env {
    let mut e: Env = pairs
        .iter()
        .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
        .collect();
    e.entry("HOME".into())
        .or_insert_with(|| "/home/test".into());
    e
}

fn load(file: Option<&Path>, env: &Env, set: &[&str]) -> Result<Config, ConfigError> {
    let overrides: Vec<String> = set.iter().map(|s| (*s).to_owned()).collect();
    Config::load(&Sources {
        config_file: file,
        env,
        overrides: &overrides,
        skip_system_files: true,
    })
}

fn file(dir: &tempfile::TempDir, text: &str) -> PathBuf {
    let p = dir.path().join("kivy-time.toml");
    std::fs::write(&p, text).unwrap();
    p
}

#[test]
fn defaults() {
    let c = load(None, &env(&[]), &[]).unwrap();
    assert_eq!(c.log.level, "info");
    assert_eq!(c.durability.default, DurabilityMode::Async);
    assert_eq!(c.data_dir(), Path::new("/home/test/.local/share/kivy-time"));
}

#[test]
fn priority_file_then_env_then_set() {
    let d = tempfile::tempdir().unwrap();
    let f = file(
        &d,
        "[log]\nlevel = \"warn\"\nformat = \"json\"\n[limits]\ntxn_max_ops = 5\n",
    );
    let c = load(Some(&f), &env(&[]), &[]).unwrap();
    assert_eq!(
        (c.log.level.as_str(), c.log.format, c.limits.txn_max_ops),
        ("warn", LogFormat::Json, 5)
    );

    let e = env(&[
        ("KIVY_TIME_LOG_LEVEL", "debug,kivy_time_core=trace"),
        ("KIVY_TIME_LIMITS_TXN_MAX_OPS", "7"),
    ]);
    let c = load(Some(&f), &e, &[]).unwrap();
    assert_eq!(c.log.level, "debug,kivy_time_core=trace");
    assert_eq!(c.limits.txn_max_ops, 7);
    assert_eq!(
        c.log.format,
        LogFormat::Json,
        "untouched keys keep the file value"
    );

    let c = load(
        Some(&f),
        &e,
        &["limits.txn_max_ops=9", "durability.default=sync"],
    )
    .unwrap();
    assert_eq!(c.limits.txn_max_ops, 9);
    assert_eq!(c.durability.default, DurabilityMode::Sync);
}

#[test]
fn system_file_layers() {
    let d = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(d.path().join("kivy-time")).unwrap();
    std::fs::write(
        d.path().join("kivy-time/kivy-time.toml"),
        "[time]\ndefault_tz = \"Asia/Tehran\"\n",
    )
    .unwrap();
    let e = env(&[("XDG_CONFIG_HOME", d.path().to_str().unwrap())]);
    let c = Config::load(&Sources {
        config_file: None,
        env: &e,
        overrides: &[],
        skip_system_files: false,
    })
    .unwrap();
    assert_eq!(c.time.default_tz, "Asia/Tehran");
    let c = Config::load(&Sources {
        config_file: None,
        env: &e,
        overrides: &[],
        skip_system_files: true,
    })
    .unwrap();
    assert_eq!(c.time.default_tz, "UTC");
}

#[test]
fn data_dir_resolution() {
    let c = load(None, &env(&[("XDG_DATA_HOME", "/xdg")]), &[]).unwrap();
    assert_eq!(c.data_dir(), Path::new("/xdg/kivy-time"));
    let c = load(None, &env(&[("XDG_DATA_HOME", "relative")]), &[]).unwrap();
    assert_eq!(
        c.data_dir(),
        Path::new("/home/test/.local/share/kivy-time"),
        "relative XDG paths are ignored"
    );
    let c = load(
        None,
        &env(&[("STATE_DIRECTORY", "/var/lib/kivy-time:/other")]),
        &[],
    )
    .unwrap();
    assert_eq!(c.data_dir(), Path::new("/var/lib/kivy-time"));
    let c = load(None, &env(&[]), &["server.data_dir=/data"]).unwrap();
    assert_eq!(c.data_dir(), Path::new("/data"));
}

#[test]
fn unknown_keys_rejected() {
    let d = tempfile::tempdir().unwrap();
    let err = load(Some(&file(&d, "[log]\nlevle = \"x\"\n")), &env(&[]), &[])
        .unwrap_err()
        .to_string();
    assert!(err.contains("levle"), "{err}");
    assert!(load(Some(&file(&d, "[nope]\n")), &env(&[]), &[]).is_err());
    assert!(load(None, &env(&[("KIVY_TIME_LOG_LEVLE", "x")]), &[]).is_err());
    assert!(load(None, &env(&[]), &["nope.x=1"]).is_err());
    assert!(load(None, &env(&[]), &["noequals"]).is_err());
    // not config: KIVY_TIME_TOKEN belongs to the CLI
    assert!(load(None, &env(&[("KIVY_TIME_TOKEN", "secret")]), &[]).is_ok());
}

#[test]
fn invalid_values_rejected() {
    for (set, needle) in [
        ("time.default_tz=Mars/Base", "default_tz"),
        ("time.key_tz=Mars/Base", "key_tz"),
        ("time.key_format=relative", "key_format"),
        ("time.key_format=nope", "key_format"),
        ("time.key_format=strftime:", "key_format"),
        ("scheduler.spin_window_us=51", "spin_window_us"),
        ("scheduler.realtime_priority=0", "realtime_priority"),
        ("log.level=[[[", "log.level"),
        ("durability.default=fast", "durability"),
        ("storage.snapshots_keep=0", "snapshots_keep"),
        ("limits.txn_max_ops=-1", "txn_max_ops"),
    ] {
        let err = load(None, &env(&[]), &[set]).unwrap_err().to_string();
        assert!(err.contains(needle), "{set}: {err}");
    }
}

#[test]
fn missing_explicit_file_is_an_error() {
    assert!(matches!(
        load(
            Some(Path::new("/nonexistent/kivy-time.toml")),
            &env(&[]),
            &[]
        ),
        Err(ConfigError::Read { .. })
    ));
}

#[test]
fn print_default_passes_check() {
    let d = tempfile::tempdir().unwrap();
    let f = file(&d, &Config::default_toml());
    let mut c = load(Some(&f), &env(&[]), &[]).unwrap();
    c.server.data_dir = None;
    assert_eq!(c, Config::default());
}

#[test]
fn every_key_documented() {
    let doc = include_str!("../../../docs/config.md");
    let table: toml::Table = Config::default_toml().parse().unwrap();
    for (section, keys) in &table {
        assert!(
            doc.contains(&format!("[{section}]")),
            "[{section}] missing from docs/config.md"
        );
        let Some(keys) = keys.as_table() else {
            continue; // `[[hooks]]`, checked below
        };
        for key in keys.keys() {
            assert!(
                doc.contains(&format!("`{key}`")),
                "{section}.{key} missing from docs/config.md"
            );
        }
    }
    for opt in [
        "data_dir",
        "realtime_priority",
        "cpu",
        "file_dir",
        "[[hooks]]",
        "[[webhooks.endpoints]]",
        "secrets",
        "command",
        "timeout_secs",
        "max_concurrency",
        "max_attempts",
    ] {
        assert!(
            doc.contains(&format!("`{opt}`")),
            "{opt} missing from docs/config.md"
        );
    }
}

#[test]
fn old_prefix_variables_are_reported() {
    let e = env(&[
        ("LOOP_HTTP_LISTEN", "0.0.0.0:1"),
        ("LOOP_TOKEN", "x"),
        ("KIVY_TIME_TOKEN", "y"),
        ("LOOPBACK", "z"),
    ]);
    assert_eq!(
        kivy_time_server::config::old_env_vars(&e),
        ["LOOP_HTTP_LISTEN", "LOOP_TOKEN"]
    );
    // Not read: the default stays.
    assert_eq!(
        load(None, &e, &[]).unwrap().http.listen,
        Config::default().http.listen
    );
}
