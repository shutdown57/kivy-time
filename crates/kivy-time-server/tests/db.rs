use std::sync::Arc;

use kivy_time_core::time::Nanos;
use kivy_time_core::{Op, RecoveryMode, Value};
use kivy_time_server::config::{Config, Env, Sources};

#[test]
fn opens_the_configured_data_dir() {
    let d = tempfile::tempdir().unwrap();
    let env = Env::from([("HOME".to_owned(), "/nonexistent".to_owned())]);
    let set = vec![
        format!("server.data_dir={:?}", d.path().to_str().unwrap()),
        "storage.shards=3".to_owned(),
        "storage.wal_segment_bytes=1048576".to_owned(),
        "durability.default=\"async\"".to_owned(),
    ];
    let cfg = Config::load(&Sources {
        config_file: None,
        env: &env,
        overrides: &set,
        skip_system_files: true,
    })
    .unwrap();
    assert_eq!(
        kivy_time_server::db::durability(&cfg),
        kivy_time_core::DurabilityMode::Async
    );
    let dbc = kivy_time_server::db::db_config(&cfg, RecoveryMode::PointInTime);
    assert_eq!(
        (dbc.store.segment_bytes, dbc.store.recovery),
        (1 << 20, RecoveryMode::PointInTime)
    );
    let (db, reports) = kivy_time_server::db::open(&cfg, RecoveryMode::default()).unwrap();
    assert_eq!((db.shards(), reports.len()), (3, 3));
    let op = Op::Set {
        key: Arc::from("k"),
        time: Nanos(1),
        value: Value::Int(1),
        fire: false,
        mode: None,
    };
    assert!(db.submit_blocking(vec![op], kivy_time_server::db::durability(&cfg))[0].is_ok());
    assert!(d.path().join("MANIFEST").exists());
}
