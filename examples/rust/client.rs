//! A client of a running server over its Unix socket: a write that is
//! retried on transient errors, then a watch that survives reconnects.
//!
//! `LOOP_SOCKET=/run/loop/loop.sock cargo run -p loop-client --example client`

use std::path::PathBuf;
use std::time::Duration;

use loop_client::loop_core::time::Nanos;
use loop_client::loop_core::{Cursor, Filter, Op, Value};
use loop_client::{Backoff, Client, Durability, Response, Resume};

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let sock = PathBuf::from(std::env::var("LOOP_SOCKET").unwrap_or("/run/loop/loop.sock".into()));
    let token = std::env::var("LOOP_TOKEN").ok();
    let c =
        loop_client::retry(Backoff::default(), || Client::connect(&sock, token.clone())).await?;
    println!("connected to loop {}", c.welcome().server_version);

    // Start watching first, so the event can't be missed.
    let mut w = Resume::new(
        &sock,
        token,
        Filter::Prefix("examples/rust/".into()),
        Cursor::default(),
        16,
    );
    let set = Op::Set {
        key: "examples/rust/ping".into(),
        time: Nanos(Nanos::now().0 + 200_000_000), // in 200 ms
        value: Value::str("pong"),
        fire: true,
        mode: None,
    };
    let r = c
        .write_retry(vec![set], Durability::Group, Backoff::default())
        .await?;
    println!("written: {:?}", r[0]);

    loop {
        match tokio::time::timeout(Duration::from_secs(10), w.next()).await?? {
            Response::Event(e) if &*e.key == "examples/rust/ping" => {
                println!(
                    "due: {} = {:?}; resume cursor {}",
                    e.key,
                    e.value,
                    w.cursor()
                );
                return Ok(());
            }
            other => println!("({other:?})"),
        }
    }
}
