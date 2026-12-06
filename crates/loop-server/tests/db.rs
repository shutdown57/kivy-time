use std::sync::Arc;

use loop_core::time::Nanos;
use loop_core::{Op, RecoveryMode, Value};
use loop_server::config::{Config, Env, Sources};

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
        loop_server::db::durability(&cfg),
        loop_core::DurabilityMode::Async
    );
    let dbc = loop_server::db::db_config(&cfg, RecoveryMode::PointInTime);
    assert_eq!(
        (dbc.store.segment_bytes, dbc.store.recovery),
        (1 << 20, RecoveryMode::PointInTime)
    );
    let (db, reports) = loop_server::db::open(&cfg, RecoveryMode::default()).unwrap();
    assert_eq!((db.shards(), reports.len()), (3, 3));
    let op = Op::Set {
        key: Arc::from("k"),
        time: Nanos(1),
        value: Value::Int(1),
        fire: false,
        mode: None,
    };
    assert!(db.submit_blocking(vec![op], loop_server::db::durability(&cfg))[0].is_ok());
    assert!(d.path().join("MANIFEST").exists());
}
