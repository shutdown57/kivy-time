//! kivy-time inside your own process: no server, no socket.
//!
//! `cargo run -p kivy-time-client --example embedded`

use std::time::Duration;

use kivy_time_client::kivy_time_core::time::Nanos;
use kivy_time_client::kivy_time_core::{
    Db, DbConfig, Delivery, DurabilityMode, Filter, Op, Overflow, SchedulerConfig, Value,
};

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let dir = tempfile::tempdir()?;
    let cfg = DbConfig {
        scheduler: Some(SchedulerConfig::default()), // fire due entries
        ..DbConfig::default()
    };
    let (db, _) = Db::open(dir.path(), 1, &cfg)?;
    let mut due = db.subscribe(Filter::Prefix("jobs/".into()), 64, Overflow::Disconnect);

    let at = Nanos(Nanos::now().0 + 100_000_000); // in 100 ms
    let r = db
        .submit(
            vec![Op::Set {
                key: "jobs/report".into(),
                time: at,
                value: Value::str("send the report"),
                fire: true,
                mode: None,
            }],
            DurabilityMode::Group,
        )
        .await;
    println!("written: {:?}", r[0].as_ref().map_err(ToString::to_string)?);

    match tokio::time::timeout(Duration::from_secs(5), due.recv()).await? {
        Some(Delivery::Event(e)) => {
            println!(
                "due: {} = {:?} (late by {} ns)",
                e.key, e.value, e.late_by_ns
            );
            Ok(())
        }
        other => Err(format!("expected an event, got {other:?}").into()),
    }
}
