//! redis-rs over RESP3 (`?protocol=resp3`: HELLO 3 on connect).
fn main() -> redis::RedisResult<()> {
    let url = format!("redis://{}/?protocol=resp3", std::env::var("KIVY_TIME_RESP").unwrap());
    let mut c = redis::Client::open(url)?.get_connection()?;
    let pong: String = redis::cmd("PING").query(&mut c)?;
    assert_eq!(pong, "PONG");
    redis::cmd("KT.SET").arg("clients/redis-rs").arg("+1h").arg("VALUE").arg("rs").exec(&mut c)?;
    let t: String = redis::cmd("GET").arg("clients/redis-rs").query(&mut c)?;
    assert!(t.starts_with("20"), "get: {t}");
    println!("redis-rs ok {t}");
    Ok(())
}
