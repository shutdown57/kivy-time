//! Client against an in-process server on a temporary socket.

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use kivy_time_client::{Client, Code, Durability, Response};
use kivy_time_core::time::{Nanos, TimeRange};
use kivy_time_core::{Db, Filter, Op, OpResult, RecoveryMode, SubConfig, Value};
use kivy_time_proto::{Frame, Hello, Request, VERSION, check_len};
use kivy_time_server::config::Config;
use kivy_time_server::unix;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::UnixStream;
use tokio::sync::watch;

const MS: i64 = 1_000_000;

struct Server {
    _dir: Option<tempfile::TempDir>,
    path: PathBuf,
    stop: watch::Sender<bool>,
    task: tokio::task::JoinHandle<()>,
    db: Arc<Db>,
}

async fn server(tweak: impl FnOnce(&mut Config)) -> Server {
    let dir = tempfile::tempdir().unwrap();
    let mut s = server_at(dir.path(), tweak).await;
    s._dir = Some(dir);
    s
}

/// A server on `root` (data and socket inside), e.g. to restart it.
async fn server_at(root: &std::path::Path, tweak: impl FnOnce(&mut Config)) -> Server {
    let mut cfg = Config::default();
    cfg.server.data_dir = Some(root.join("data"));
    cfg.unix.path = Some(root.join("kivy-time.sock"));
    cfg.storage.shards = 2;
    cfg.storage.wal_segment_bytes = 1 << 20; // no 64 MiB zero-fill per test
    tweak(&mut cfg);
    let c = cfg.clone();
    let db = Arc::new(
        tokio::task::spawn_blocking(move || {
            kivy_time_server::db::open(&c, RecoveryMode::default())
                .unwrap()
                .0
        })
        .await
        .unwrap(),
    );
    let path = cfg.unix.path.clone().unwrap();
    let l = unix::bind(&path, &cfg.unix).unwrap();
    let (stop, rx) = watch::channel(false);
    let task = tokio::spawn(unix::run(l, Arc::new(unix::Ctx::new(db.clone(), &cfg)), rx));
    Server {
        _dir: None,
        path,
        stop,
        task,
        db,
    }
}

fn set(key: &str, t: i64, fire: bool) -> Op {
    Op::Set {
        key: Arc::from(key),
        time: Nanos(t),
        value: Value::Int(1),
        fire,
        mode: None,
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn requests_and_errors() {
    let s = server(|_| {}).await;
    let c = Client::connect(&s.path, None).await.unwrap();
    assert_eq!(c.health().await.unwrap(), env!("CARGO_PKG_VERSION"));
    assert_eq!(c.welcome().ver, VERSION);
    let r = c
        .write_one(set("a", 10, false), Durability::Default)
        .await
        .unwrap();
    let OpResult::Put { rev, .. } = r else {
        panic!("{r:?}")
    };
    c.write_one(set("b", 20, false), Durability::Sync)
        .await
        .unwrap();
    assert_eq!(c.get("a").await.unwrap().unwrap().latest().time, Nanos(10));
    assert!(c.get("zz").await.unwrap().is_none());
    let (items, next) = c
        .range(
            TimeRange {
                start: Nanos(0),
                end: Nanos(100),
            },
            None,
            1,
        )
        .await
        .unwrap();
    assert_eq!((items.len(), next.is_some()), (1, true));
    let (keys, _) = c.keys("", None, 10).await.unwrap();
    assert_eq!(keys.len(), 2);
    assert_eq!(c.stats().await.unwrap().keys, 2);
    let (h, _) = c.history("a", None, None, 10, false).await.unwrap();
    assert_eq!(h.len(), 1);

    // Error codes.
    assert_eq!(
        c.history("zz", None, None, 10, false)
            .await
            .unwrap_err()
            .code(),
        Code::NotFound
    );
    let cas = Op::cas(Arc::from("a"), rev + 100, set("a", 1, false));
    assert_eq!(
        c.write_one(cas, Durability::Default)
            .await
            .unwrap_err()
            .code(),
        Code::Conflict
    );
    let cross = Op::Txn {
        conds: vec![],
        ops: (0..20).map(|i| set(&format!("x{i}"), 1, false)).collect(),
    };
    assert_eq!(
        c.write_one(cross, Durability::Default)
            .await
            .unwrap_err()
            .code(),
        Code::Unprocessable
    );
    assert_eq!(c.sub_info("nope").await.unwrap_err().code(), Code::NotFound);

    // Subscriptions through the socket.
    c.sub_create("s", SubConfig::default()).await.unwrap();
    assert_eq!(c.subs().await.unwrap().len(), 1);
    c.write_one(set("e", Nanos::now().0 + 2 * MS, true), Durability::Default)
        .await
        .unwrap();
    let mut got = vec![];
    for _ in 0..500 {
        got = c.fetch("s", "w", 10).await.unwrap();
        if !got.is_empty() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(2)).await;
    }
    assert_eq!(got.len(), 1);
    assert!(c.ack("s", got[0].id).await.unwrap());
    assert!(!c.ack("s", got[0].id).await.unwrap());
    c.sub_delete("s").await.unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn pipelining_and_watch() {
    let s = server(|_| {}).await;
    let c = Client::connect(&s.path, None).await.unwrap();
    // 2000 requests in flight at once on one connection.
    let calls: Vec<_> = (0..2000)
        .map(|i| {
            let c = c.clone();
            tokio::spawn(async move {
                c.write_one(set(&format!("p{i}"), 5, false), Durability::Async)
                    .await
            })
        })
        .collect();
    for h in calls {
        h.await.unwrap().unwrap();
    }
    assert_eq!(c.stats().await.unwrap().keys, 2000);

    let mut w = c.watch(Filter::Prefix("w/".into()), None, 4).unwrap();
    let t = Nanos::now().0 + 5 * MS;
    let ops = (0..10).map(|i| set(&format!("w/{i}"), t, true)).collect();
    c.write(ops, Durability::Default).await.unwrap();
    let mut n = 0;
    while n < 10 {
        match tokio::time::timeout(Duration::from_secs(5), w.next())
            .await
            .unwrap()
            .unwrap()
        {
            Some(Response::Event(_)) => n += 1,
            other => panic!("{other:?}"),
        }
    }
    w.cancel();
    assert!(w.next().await.unwrap().is_none(), "End after cancel");
}

async fn raw(path: &std::path::Path) -> UnixStream {
    let mut s = UnixStream::connect(path).await.unwrap();
    s.write_all(
        &Request::Hello(Hello {
            min_ver: 1,
            max_ver: 1,
            features: 0,
            token: None,
        })
        .encode(0),
    )
    .await
    .unwrap();
    let w = read(&mut s).await.unwrap();
    assert!(matches!(w.1, Response::Welcome(_)));
    s
}

async fn read(s: &mut UnixStream) -> Option<(u32, Response)> {
    let mut len = [0u8; 4];
    tokio::time::timeout(Duration::from_millis(300), s.read_exact(&mut len))
        .await
        .ok()?
        .ok()?;
    let n = check_len(u32::from_le_bytes(len), 1 << 24).unwrap();
    let mut rest = vec![0; n];
    s.read_exact(&mut rest).await.unwrap();
    let f = Frame::parse(&rest).unwrap();
    Some((f.req_id, Response::decode(&f).unwrap()))
}

#[tokio::test(flavor = "multi_thread")]
async fn flow_control_and_protocol_errors() {
    let s = server(|c| c.unix.max_connections = 2).await;
    let mut r = raw(&s.path).await;
    r.write_all(
        &Request::Watch {
            filter: Filter::Prefix("".into()),
            from: None,
            credit: 2,
        }
        .encode(7),
    )
    .await
    .unwrap();
    let t = Nanos::now().0 + 3 * MS;
    let ops = (0..5).map(|i| set(&format!("f{i}"), t, true)).collect();
    assert!(
        s.db.submit(ops, kivy_time_core::DurabilityMode::Async)
            .await
            .iter()
            .all(Result::is_ok)
    );
    // Exactly the credit, then silence.
    for _ in 0..2 {
        assert!(matches!(read(&mut r).await, Some((7, Response::Event(_)))));
    }
    assert!(read(&mut r).await.is_none(), "no events beyond the credit");
    r.write_all(&Request::Credit { n: 3 }.encode(7))
        .await
        .unwrap();
    for _ in 0..3 {
        assert!(matches!(read(&mut r).await, Some((7, Response::Event(_)))));
    }
    // A req_id still in flight can't be reused.
    r.write_all(&Request::Stats.encode(7)).await.unwrap();
    let (id, resp) = read(&mut r).await.unwrap();
    assert!(
        id == 7 && matches!(resp, Response::Error(ref e) if e.code == Code::InvalidArgument),
        "{resp:?}"
    );
    r.write_all(&Request::Cancel.encode(7)).await.unwrap();
    assert_eq!(read(&mut r).await, Some((7, Response::End)));
    r.write_all(&Request::Stats.encode(7)).await.unwrap();
    assert!(
        matches!(read(&mut r).await, Some((7, Response::Stats(_)))),
        "free again after End"
    );

    // Reserved flags must be 0.
    let mut b = Request::Stats.encode(8);
    b[5] = 1;
    r.write_all(&b).await.unwrap();
    assert!(
        matches!(read(&mut r).await, Some((8, Response::Error(ref e))) if e.code == Code::InvalidArgument)
    );
    // Clients can't put events into a DLQ.
    let id = kivy_time_core::EventId {
        shard: 0,
        rev: 1,
        idx: 0,
    };
    let add = Request::DlqApply {
        name: "s".into(),
        ids: vec![id],
        action: kivy_time_core::DlqAction::Add,
    };
    r.write_all(&add.encode(9)).await.unwrap();
    assert!(
        matches!(read(&mut r).await, Some((9, Response::Error(ref e))) if e.code == Code::InvalidArgument)
    );

    // A frame over the limit is refused before reading it.
    r.write_all(&(u32::MAX).to_le_bytes()).await.unwrap();
    assert!(
        matches!(read(&mut r).await, Some((0, Response::Error(ref e))) if e.code == Code::TooLarge)
    );

    // No Hello first.
    let mut n = UnixStream::connect(&s.path).await.unwrap();
    n.write_all(&Request::Stats.encode(1)).await.unwrap();
    assert!(
        matches!(read(&mut n).await, Some((0, Response::Error(ref e))) if e.code == Code::InvalidArgument)
    );
}

/// On its own server: the connections the server just closed above free
/// their slots a moment after the client sees the close.
#[tokio::test(flavor = "multi_thread")]
async fn connection_limit() {
    let s = server(|c| c.unix.max_connections = 2).await;
    let _a = raw(&s.path).await;
    let _b = raw(&s.path).await;
    let mut third = UnixStream::connect(&s.path).await.unwrap();
    assert!(
        matches!(read(&mut third).await, Some((0, Response::Error(ref e))) if e.code == Code::Overloaded)
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn graceful_drain_ends_streams() {
    let s = server(|_| {}).await;
    let c = Client::connect(&s.path, None).await.unwrap();
    let mut w = c.watch(Filter::Prefix("".into()), None, 8).unwrap();
    c.health().await.unwrap(); // the watch is registered by now
    s.stop.send(true).unwrap();
    let end = tokio::time::timeout(Duration::from_secs(5), w.next())
        .await
        .unwrap();
    assert!(matches!(end, Ok(None) | Err(_)), "{end:?}");
    tokio::time::timeout(Duration::from_secs(5), s.task)
        .await
        .unwrap()
        .unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn resume_survives_a_restart() {
    use kivy_time_client::{Backoff, Resume};
    let root = tempfile::tempdir().unwrap();
    let now = || Nanos::now().0;
    let s = server_at(root.path(), |_| {}).await;
    let c = Client::connect(&s.path, None).await.unwrap();
    let mut r = Resume::new(
        &s.path,
        None,
        Filter::Prefix("".into()),
        kivy_time_core::Cursor::default(),
        8,
    )
    .with_backoff(Backoff {
        first: Duration::from_millis(20),
        max: Duration::from_millis(100),
        tries: 100,
    });
    c.write_one(set("a", now() + 10 * MS, true), Durability::Group)
        .await
        .unwrap();
    let Response::Event(e) = r.next().await.unwrap() else {
        panic!()
    };
    assert_eq!(&*e.key, "a");

    // Stop the server; the watch reconnects in the background meanwhile.
    s.stop.send(true).unwrap();
    s.task.await.unwrap();
    drop((c, s.db));
    let h = tokio::spawn(async move { r.next().await.map(|x| (x, r)) });
    tokio::time::sleep(Duration::from_millis(300)).await;
    let s = server_at(root.path(), |_| {}).await;
    let c = Client::connect(&s.path, None).await.unwrap();
    c.write_one(set("b", now() + 10 * MS, true), Durability::Group)
        .await
        .unwrap();
    let (got, r) = tokio::time::timeout(Duration::from_secs(10), h)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    let Response::Event(e) = got else {
        panic!("{got:?}")
    };
    assert_eq!(&*e.key, "b", "resumed after a, without repeating it");
    assert!(!r.cursor().to_string().is_empty());
}

#[tokio::test(flavor = "multi_thread")]
async fn retry_gives_up_on_permanent_errors() {
    use kivy_time_client::{Backoff, retry};
    let s = server(|_| {}).await;
    let c = Client::connect(&s.path, None).await.unwrap();
    let mut calls = 0;
    let b = Backoff {
        first: Duration::from_millis(1),
        max: Duration::from_millis(2),
        tries: 5,
    };
    // INVALID_ARGUMENT: not retried.
    let e = retry(b, || {
        calls += 1;
        c.write_one(set("", 1, false), Durability::Default)
    })
    .await
    .unwrap_err();
    assert_eq!((e.code(), calls), (Code::InvalidArgument, 1));
    // A connection to nothing: transient, retried `tries` times.
    let mut calls = 0;
    let gone = s.path.with_file_name("nothing.sock");
    let e = retry(b, || {
        calls += 1;
        Client::connect(&gone, None)
    })
    .await
    .unwrap_err();
    assert!(e.is_transient());
    assert_eq!(calls, 5);
    let r = c
        .write_retry(
            vec![set("x", 1, false), set("", 1, false)],
            Durability::Default,
            b,
        )
        .await
        .unwrap();
    assert!(r[0].is_ok() && r[1].is_err());
}

/// Many writes in flight on one connection, some with invalid ops: each
/// request gets exactly its own results, in order.
#[tokio::test(flavor = "multi_thread")]
async fn pipelined_writes_get_their_own_results() {
    let s = server(|_| {}).await;
    let c = Arc::new(Client::connect(&s.path, None).await.unwrap());
    let too_long = "x".repeat(4096); // over limits.key_max_bytes
    let calls = (0..300usize).map(|i| {
        let (c, too_long) = (c.clone(), too_long.clone());
        tokio::spawn(async move {
            // Request i: i % 5 + 1 ops; the second op of every third request is invalid.
            let n = i % 5 + 1;
            let ops: Vec<Op> = (0..n)
                .map(|j| {
                    let key = if j == 1 && i % 3 == 0 {
                        too_long.clone()
                    } else {
                        format!("m/{i}/{j}")
                    };
                    set(&key, 4_000_000_000_000_000_000, false)
                })
                .collect();
            (i, n, c.write(ops, Durability::Async).await.unwrap())
        })
    });
    for call in calls.collect::<Vec<_>>() {
        let (i, n, rs) = call.await.unwrap();
        assert_eq!(rs.len(), n, "request {i}");
        for (j, r) in rs.iter().enumerate() {
            assert_eq!(
                r.is_err(),
                j == 1 && i % 3 == 0,
                "request {i} op {j}: {r:?}"
            );
        }
    }
    let v = s.db.view();
    assert!(v.get("m/299/3").is_some() && v.get("m/3/1").is_none());
}

#[tokio::test(flavor = "multi_thread")]
async fn socket_uses_configured_limits() {
    let s = server(|c| {
        c.limits.batch_max_ops = 3;
        c.limits.txn_max_ops = 2;
        c.limits.list_max = 2;
    })
    .await;
    let c = Client::connect(&s.path, None).await.unwrap();
    let ops = |n: usize| {
        (0..n)
            .map(|i| set(&format!("{{t}}{i}"), 1, false))
            .collect::<Vec<_>>()
    };
    c.write(ops(3), Durability::Default).await.unwrap();
    assert_eq!(
        c.write(ops(4), Durability::Default)
            .await
            .unwrap_err()
            .code(),
        Code::TooLarge
    );
    let txn = Op::Txn {
        conds: vec![],
        ops: ops(3),
    };
    assert_eq!(
        c.write_one(txn, Durability::Default)
            .await
            .unwrap_err()
            .code(),
        Code::TooLarge
    );
    let (keys, next) = c.keys("", None, 100).await.unwrap();
    assert_eq!(
        (keys.len(), next.is_some()),
        (2, true),
        "capped at list_max"
    );
}
