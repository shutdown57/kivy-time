//! The Unix socket frontend (protocol: `kivy-time-proto`, docs/protocol.md).

use std::collections::HashMap;
use std::io;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use kivy_time_core::{Cursor, Db, DurabilityMode, Error, HistoryQuery, Op, Overflow, Results};
use kivy_time_proto::{
    Code, Durability, Frame, Request, Response, VERSION, Welcome, WireError, check_len,
};
use tokio::io::{AsyncReadExt, AsyncWriteExt, BufReader, BufWriter};
use tokio::net::unix::{OwnedReadHalf, OwnedWriteHalf};
use tokio::net::{UnixListener, UnixStream};
use tokio::sync::{Semaphore, mpsc, watch};
use tokio::task::{AbortHandle, JoinSet};

use crate::config::{Config, Env, Unix};

/// Everything a connection needs.
#[derive(Debug)]
pub struct Ctx {
    pub db: Arc<Db>,
    pub cfg: Unix,
    /// For `Durability::Default`.
    pub durability: DurabilityMode,
    pub key_max: u32,
    pub value_max: u32,
    /// Plain-watch queue per stream (`[events] subscriber_queue`).
    pub queue: usize,
    /// `[limits] list_max`, `batch_max_ops`, `txn_max_ops`.
    pub list_max: u32,
    pub batch_max: u32,
    pub txn_max: u32,
    /// `[log] access_log`.
    pub access_log: bool,
    /// `[log] slow_op_ms` (0 = off).
    pub slow_op: Option<Duration>,
}

impl Ctx {
    #[must_use]
    pub fn new(db: Arc<Db>, cfg: &Config) -> Self {
        Self {
            db,
            cfg: cfg.unix.clone(),
            durability: crate::db::durability(cfg),
            key_max: cfg.limits.key_max_bytes,
            value_max: cfg.limits.value_max_bytes,
            queue: cfg.events.subscriber_queue.max(1) as usize,
            list_max: cfg.limits.list_max,
            batch_max: cfg.limits.batch_max_ops,
            txn_max: cfg.limits.txn_max_ops,
            access_log: cfg.log.access_log,
            slow_op: (cfg.log.slow_op_ms > 0).then(|| Duration::from_millis(cfg.log.slow_op_ms)),
        }
    }
}

/// The socket path from `[unix] path` or the environment.
#[must_use]
pub fn socket_path(cfg: &Config, env: &Env) -> PathBuf {
    if let Some(p) = &cfg.unix.path {
        return p.clone();
    }
    if let Some(d) = env.get("RUNTIME_DIRECTORY").filter(|d| !d.is_empty()) {
        return Path::new(d.split(':').next().unwrap_or(d)).join("kivy-time.sock");
    }
    if let Some(d) = env.get("XDG_RUNTIME_DIR").filter(|d| !d.is_empty()) {
        return Path::new(d).join("kivy-time/kivy-time.sock");
    }
    cfg.data_dir().join("kivy-time.sock")
}

/// Binds `path` with `[unix]` permissions. A stale socket file (nobody
/// listening) is replaced; a live one is an error.
///
/// # Errors
/// Another server is listening, or the bind / chmod / chown failed.
pub fn bind(path: &Path, cfg: &Unix) -> io::Result<UnixListener> {
    if let Some(dir) = path.parent().filter(|d| !d.as_os_str().is_empty()) {
        std::fs::create_dir_all(dir)?;
    }
    if path.exists() {
        if std::os::unix::net::UnixStream::connect(path).is_ok() {
            return Err(io::Error::new(
                io::ErrorKind::AddrInUse,
                format!("another server is listening on {}", path.display()),
            ));
        }
        std::fs::remove_file(path)?;
    }
    // ponytail: chmod after bind leaves a short window with umask permissions;
    // put the socket in a 0700 directory if that matters.
    let l = UnixListener::bind(path)?;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(cfg.mode))?;
    if let Some(gid) = cfg.gid {
        std::os::unix::fs::chown(path, None, Some(gid))?;
    }
    Ok(l)
}

/// Accepts connections until `stop` turns true, then waits for them to
/// drain (in-flight requests finish, streams end).
pub async fn run(listener: UnixListener, ctx: Arc<Ctx>, mut stop: watch::Receiver<bool>) {
    let slots = Arc::new(Semaphore::new(ctx.cfg.max_connections as usize));
    let mut conns = JoinSet::new();
    loop {
        tokio::select! {
            r = listener.accept() => match r {
                Ok((s, _)) => {
                    let Ok(slot) = slots.clone().try_acquire_owned() else {
                        tracing::warn!("connection limit reached ({})", ctx.cfg.max_connections);
                        conns.spawn(refuse(s, WireError::new(Code::Overloaded, "max number of clients reached")));
                        continue;
                    };
                    let (ctx, stop) = (ctx.clone(), stop.clone());
                    conns.spawn(async move {
                        if let Err(e) = conn(s, &ctx, stop).await {
                            tracing::debug!("connection closed: {e}");
                        }
                        drop(slot);
                    });
                }
                Err(e) => tracing::warn!("accept: {e}"),
            },
            _ = stop.changed() => break,
            Some(_) = conns.join_next(), if !conns.is_empty() => {}
        }
    }
    while conns.join_next().await.is_some() {}
}

async fn refuse(mut s: UnixStream, e: WireError) {
    let _ = s.write_all(&Response::Error(e).encode(0)).await;
}

fn allowed(s: &UnixStream, cfg: &Unix) -> bool {
    let Ok(c) = s.peer_cred() else { return false };
    let me = rustix::process::getuid().as_raw();
    let by_uid = if cfg.peer_uids.is_empty() {
        c.uid() == me || c.uid() == 0
    } else {
        cfg.peer_uids.contains(&c.uid())
    };
    by_uid || cfg.peer_gid.is_some_and(|g| g == c.gid())
}

async fn read_frame(rd: &mut BufReader<OwnedReadHalf>, max: u32) -> Result<Frame, WireError> {
    let mut len = [0u8; 4];
    rd.read_exact(&mut len)
        .await
        .map_err(|e| WireError::new(Code::Unavailable, e.to_string()))?;
    let n = check_len(u32::from_le_bytes(len), max)?;
    let mut rest = vec![0; n];
    rd.read_exact(&mut rest)
        .await
        .map_err(|e| WireError::new(Code::Unavailable, e.to_string()))?;
    Frame::parse(&rest)
}

async fn write_loop(wr: OwnedWriteHalf, mut rx: mpsc::Receiver<Vec<u8>>) {
    let mut w = BufWriter::new(wr);
    while let Some(b) = rx.recv().await {
        if w.write_all(&b).await.is_err() {
            return;
        }
        // Batch whatever is queued, then flush once.
        while let Ok(b) = rx.try_recv() {
            if w.write_all(&b).await.is_err() {
                return;
            }
        }
        if w.flush().await.is_err() {
            return;
        }
    }
}

type Tx = mpsc::Sender<Vec<u8>>;

/// Per connection: requests in flight (by req_id) and stream credit.
#[derive(Default)]
struct Inflight {
    ids: HashMap<u32, (AbortHandle, Option<Arc<Semaphore>>)>,
}

async fn conn(
    s: UnixStream,
    ctx: &Arc<Ctx>,
    mut stop: watch::Receiver<bool>,
) -> Result<(), WireError> {
    if !allowed(&s, &ctx.cfg) {
        tracing::warn!(peer = ?s.peer_cred().ok(), "unix peer refused");
        refuse(s, WireError::new(Code::Forbidden, "peer not allowed")).await;
        return Ok(());
    }
    let uid = s.peer_cred().ok().map(|c| c.uid());
    let (rd, wr) = s.into_split();
    let mut rd = BufReader::new(rd);
    let (tx, rx) = mpsc::channel::<Vec<u8>>(1024);
    let writer = tokio::spawn(write_loop(wr, rx));
    let max = ctx.cfg.max_frame_bytes;
    let idle =
        (ctx.cfg.idle_timeout_secs > 0).then(|| Duration::from_secs(ctx.cfg.idle_timeout_secs));

    // Handshake.
    let hello = read_frame(&mut rd, max).await?;
    match Request::decode(&hello) {
        Ok(Request::Hello(h)) if h.min_ver <= VERSION && VERSION <= h.max_ver.max(h.min_ver) => {
            let w = Welcome {
                ver: VERSION,
                features: 0,
                max_frame: max,
                key_max: ctx.key_max,
                value_max: ctx.value_max,
                server_version: env!("CARGO_PKG_VERSION").into(),
            };
            let _ = tx.send(Response::Welcome(w).encode(0)).await;
        }
        Ok(Request::Hello(h)) => {
            let e = WireError::new(
                Code::Unprocessable,
                format!(
                    "protocol versions {}..={} not supported (server speaks {VERSION})",
                    h.min_ver, h.max_ver
                ),
            );
            let _ = tx.send(Response::Error(e).encode(0)).await;
            drop(tx);
            let _ = writer.await;
            return Ok(());
        }
        _ => {
            let _ = tx
                .send(
                    Response::Error(WireError::new(
                        Code::InvalidArgument,
                        "the first frame must be Hello",
                    ))
                    .encode(0),
                )
                .await;
            drop(tx);
            let _ = writer.await;
            return Ok(());
        }
    }

    let inflight = Arc::new(Mutex::new(Inflight::default()));
    let mut tasks = JoinSet::new();
    let result = loop {
        let next = async {
            match idle {
                Some(d) => tokio::time::timeout(d, read_frame(&mut rd, max))
                    .await
                    .unwrap_or_else(|_| Err(WireError::new(Code::Timeout, "idle timeout"))),
                None => read_frame(&mut rd, max).await,
            }
        };
        let f = tokio::select! {
            f = next => f,
            _ = stop.changed() => break Ok(()),
            Some(_) = tasks.join_next(), if !tasks.is_empty() => continue,
        };
        let f = match f {
            Ok(f) => f,
            Err(e) if e.code == Code::Unavailable => break Ok(()), // closed
            Err(e) => {
                let _ = tx.send(Response::Error(e.clone()).encode(0)).await;
                break Err(e);
            }
        };
        let id = f.req_id;
        if f.flags != 0 {
            let e = WireError::new(
                Code::InvalidArgument,
                "frame flags are reserved and must be 0",
            );
            let _ = tx.send(Response::Error(e).encode(id)).await;
            continue;
        }
        let req = match Request::decode(&f) {
            Ok(r) => r,
            Err(e) => {
                let _ = tx.send(Response::Error(e).encode(id)).await;
                continue;
            }
        };
        match req {
            Request::Credit { n } => {
                if let Some((_, Some(sem))) = inflight.lock().expect("inflight").ids.get(&id) {
                    sem.add_permits(n as usize);
                }
            }
            Request::Cancel => {
                let gone = inflight.lock().expect("inflight").ids.remove(&id);
                if let Some((h, _)) = gone {
                    h.abort();
                    let _ = tx.send(Response::End.encode(id)).await;
                }
            }
            Request::Hello(_) => {
                let e = WireError::new(Code::InvalidArgument, "Hello after the handshake");
                let _ = tx.send(Response::Error(e).encode(id)).await;
            }
            req => {
                let busy = inflight.lock().expect("inflight").ids.contains_key(&id);
                if busy {
                    let e = WireError::new(
                        Code::InvalidArgument,
                        format!("req_id {id} is still in flight"),
                    );
                    let _ = tx.send(Response::Error(e).encode(id)).await;
                    continue;
                }
                let sem = matches!(req, Request::Watch { .. }).then(|| Arc::new(Semaphore::new(0)));
                let (ctx, tx, infl, s) = (ctx.clone(), tx.clone(), inflight.clone(), sem.clone());
                // Held across spawn + insert, so the task's own removal comes after.
                let mut g = inflight.lock().expect("inflight");
                let kind = f.kind;
                let h = tasks.spawn(async move {
                    let t = std::time::Instant::now();
                    handle(&ctx, id, req, &tx, s).await;
                    infl.lock().expect("inflight").ids.remove(&id);
                    log_request(&ctx, kind, uid, t.elapsed());
                });
                g.ids.insert(id, (h, sem));
            }
        }
    };
    // Drain: requests finish, streams end.
    for (id, (h, sem)) in inflight.lock().expect("inflight").ids.drain() {
        if sem.is_some() {
            h.abort();
            let _ = tx.try_send(Response::End.encode(id));
        }
    }
    while tasks.join_next().await.is_some() {}
    drop(tx);
    let _ = writer.await;
    result
}

/// `[limits] batch_max_ops` per `Write`, `txn_max_ops` per transaction
/// (ops plus conditions), as the HTTP API checks them.
fn write_limits(ctx: &Ctx, ops: &[Op]) -> Result<(), WireError> {
    if ops.len() > ctx.batch_max as usize {
        return Err(WireError::new(
            Code::TooLarge,
            format!(
                "{} ops in one write; limits.batch_max_ops is {}",
                ops.len(),
                ctx.batch_max
            ),
        ));
    }
    for op in ops {
        if let Op::Txn { conds, ops } = op
            && conds.len() + ops.len() > ctx.txn_max as usize
        {
            return Err(WireError::new(
                Code::TooLarge,
                format!(
                    "{} ops and conditions in one transaction; limits.txn_max_ops is {}",
                    conds.len() + ops.len(),
                    ctx.txn_max
                ),
            ));
        }
    }
    Ok(())
}

/// The access log (`log.access_log`) and slow-request log (`log.slow_op_ms`).
fn log_request(ctx: &Ctx, kind: u8, uid: Option<u32>, took: Duration) {
    let op = kivy_time_proto::request_name(kind);
    if ctx.access_log {
        tracing::info!(target: "kivy_time::access", frontend = "unix", op, uid, us = took.as_micros());
    }
    // Watch streams stay open by design.
    if let Some(slow) = ctx.slow_op
        && took >= slow
        && op != "Watch"
    {
        tracing::warn!(target: "kivy_time::slow", frontend = "unix", op, uid, ms = took.as_millis(), "slow request");
    }
}

fn err(e: &Error) -> Response {
    Response::Error(WireError::from(e))
}

fn results(rs: Results) -> Response {
    Response::Results(
        rs.iter()
            .map(|r| r.as_ref().cloned().map_err(WireError::from))
            .collect(),
    )
}

async fn handle(ctx: &Ctx, id: u32, req: Request, tx: &Tx, credit: Option<Arc<Semaphore>>) {
    let db = &ctx.db;
    let lim = |n: u32| (n as usize).clamp(1, ctx.list_max.max(1) as usize);
    let resp = match req {
        Request::Write { durability, ops } => {
            let d = match durability {
                Durability::Default => ctx.durability,
                Durability::Async => DurabilityMode::Async,
                Durability::Group => DurabilityMode::Group,
                Durability::Sync => DurabilityMode::Sync,
            };
            match write_limits(ctx, &ops) {
                Err(e) => Response::Error(e),
                Ok(()) => results(db.submit(ops, d).await),
            }
        }
        Request::Get { key } => {
            Response::Key(db.view().get(&key).map(|ke| (key.clone(), (*ke).clone())))
        }
        Request::History {
            key,
            range,
            after,
            limit,
            reverse,
        } => {
            match db.view().history(
                &key,
                &HistoryQuery {
                    range,
                    after,
                    limit: lim(limit),
                    reverse,
                },
            ) {
                Ok(p) => Response::Entries {
                    items: p.items,
                    next: p.next,
                },
                Err(e) => err(&e),
            }
        }
        Request::Range {
            range,
            after,
            limit,
        } => {
            let p = db.view().range(range, after, lim(limit));
            Response::KeyedEntries {
                items: p.items,
                next: p.next,
            }
        }
        Request::Next { n } => Response::KeyedEntries {
            items: db.view().next_due(lim(n)),
            next: None,
        },
        Request::Keys {
            prefix,
            after,
            limit,
        } => {
            let p = db.view().keys(&prefix, after.as_deref(), lim(limit));
            Response::Keys {
                items: p.items,
                next: p.next,
            }
        }
        Request::Stats => Response::Stats(db.view().stats()),
        Request::Health => Response::Ok {
            server_version: env!("CARGO_PKG_VERSION").into(),
        },
        Request::Watch {
            filter,
            from,
            credit: first,
        } => {
            let credit = credit.expect("watch has credit");
            credit.add_permits(first as usize);
            let mut sub = db.watch(
                filter,
                ctx.queue,
                Overflow::Disconnect,
                &from.unwrap_or_else(Cursor::default),
            );
            loop {
                let Ok(p) = credit.acquire().await else { break };
                p.forget();
                let r = match sub.recv().await {
                    Some(kivy_time_core::Delivery::Event(e)) => Response::Event(e),
                    Some(kivy_time_core::Delivery::Lagged(n)) => Response::Lagged(n),
                    Some(kivy_time_core::Delivery::Reset { shard }) => Response::Reset { shard },
                    None => break,
                };
                if tx.send(r.encode(id)).await.is_err() {
                    return;
                }
            }
            Response::End
        }
        Request::SubCreate { name, cfg } => db
            .sub_create(&name, cfg)
            .await
            .map_or_else(|e| err(&e), |()| Response::Bool(true)),
        Request::SubDelete { name } => db
            .sub_delete(&name)
            .await
            .map_or_else(|e| err(&e), |()| Response::Bool(true)),
        Request::SubList => Response::Subs(
            db.subs()
                .into_iter()
                .map(|(n, c)| (n.to_string(), c))
                .collect(),
        ),
        Request::SubInfo { name } => {
            let i = db.sub_info(&name);
            if i.config.is_none() {
                err(&Error::NotFound(format!("subscription {name:?}")))
            } else {
                Response::SubInfo(i)
            }
        }
        Request::Fetch {
            name,
            consumer,
            max,
        } => db
            .fetch(&name, &consumer, lim(max))
            .await
            .map_or_else(|e| err(&e), Response::Events),
        Request::Ack { name, id: eid } => db
            .ack(&name, eid)
            .await
            .map_or_else(|e| err(&e), Response::Bool),
        Request::Nack {
            name,
            id: eid,
            delay,
        } => Response::Bool(db.nack(&name, eid, delay)),
        Request::Claim {
            name,
            consumer,
            min_idle,
            max,
        } => Response::Events(db.claim(&name, &consumer, min_idle, lim(max))),
        Request::Dlq { name } => Response::Events(db.dlq(&name)),
        // Events reach the DLQ only by running out of deliveries.
        Request::DlqApply {
            action: kivy_time_core::DlqAction::Add,
            ..
        } => Response::Error(WireError::new(
            Code::InvalidArgument,
            "DlqApply: only replay (1) and purge (2); events reach the DLQ after max_deliveries",
        )),
        Request::DlqApply { name, ids, action } => db
            .dlq_apply(&name, &ids, action)
            .await
            .map_or_else(|e| err(&e), Response::Count),
        Request::Flush => db
            .flush()
            .await
            .map_or_else(|e| err(&e), |()| Response::Bool(true)),
        Request::Snapshot => db.snapshot().await.map_or_else(|e| err(&e), Response::Revs),
        Request::Backup { dir } => db
            .backup(dir.into())
            .await
            .map_or_else(|e| err(&e), |i| Response::Revs(i.revs)),
        Request::Hello(_) | Request::Credit { .. } | Request::Cancel => {
            unreachable!("handled by the connection")
        }
    };
    let _ = tx.send(resp.encode(id)).await;
}
