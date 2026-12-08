//! The Redis protocol (RESP2 / RESP3) frontend (docs/resp.md).

pub(crate) mod cmds;

/// Every command name the RESP frontend knows (`COMMAND LIST`).
pub use cmds::NAMES as COMMANDS;
pub mod parser;
mod pubsub;

use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::time::Duration;

use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::net::TcpListener;
use tokio::sync::{Semaphore, watch};
use tokio::task::JoinSet;

use self::cmds::{Conn, Flow, Pending};
use self::parser::{Limits, W};
use crate::http::St;

/// Connected clients (`INFO`).
static CLIENTS: AtomicUsize = AtomicUsize::new(0);
static NEXT_ID: AtomicU64 = AtomicU64::new(1);

pub struct Server {
    pub st: St,
    /// The HTTP API, called in-process by routed commands.
    router: axum::Router,
    limits: Limits,
    query_max: usize,
}

/// Serves until `stop`, then closes connections within `grace`.
///
/// # Errors
/// Unreadable TLS files.
pub async fn run(
    listener: TcpListener,
    st: St,
    mut stop: watch::Receiver<bool>,
    grace: Duration,
) -> Result<(), String> {
    let cfg = st.config.load().resp.clone();
    let tls =
        crate::http::tls::files(cfg.tls_cert.as_deref(), cfg.tls_key.as_deref())?.map(|mut c| {
            c.alpn_protocols.clear();
            tokio_rustls::TlsAcceptor::from(Arc::new(c))
        });
    let srv = Arc::new(Server {
        router: crate::http::router(st.clone()),
        limits: Limits {
            // A bulk holds a key, a value, or an option; values are the biggest.
            bulk: st.config.load().limits.value_max_bytes as usize + 1024,
            items: cfg.multibulk_max as usize,
            inline: cfg.inline_max_bytes as usize,
        },
        query_max: usize::try_from(cfg.query_buffer_max_bytes).unwrap_or(usize::MAX),
        st,
    });
    let conns = Arc::new(Semaphore::new(cfg.max_connections as usize));
    let mut tasks = JoinSet::new();
    loop {
        tokio::select! {
            r = listener.accept() => {
                let Ok((mut s, peer)) = r else { continue };
                let _ = s.set_nodelay(true);
                let Ok(permit) = conns.clone().try_acquire_owned() else {
                    let _ = s.write_all(b"-ERR max number of clients reached\r\n").await;
                    continue;
                };
                let (srv, stop, tls) = (srv.clone(), stop.clone(), tls.clone());
                tasks.spawn(async move {
                    CLIENTS.fetch_add(1, Ordering::Relaxed);
                    match tls {
                        None => conn(s, srv, peer, stop).await,
                        Some(acc) => match tokio::time::timeout(Duration::from_secs(10), acc.accept(s)).await {
                            Ok(Ok(t)) => conn(t, srv, peer, stop).await,
                            _ => tracing::debug!(%peer, "resp: TLS handshake failed"),
                        },
                    }
                    CLIENTS.fetch_sub(1, Ordering::Relaxed);
                    drop(permit);
                });
            }
            Some(_) = tasks.join_next(), if !tasks.is_empty() => {}
            _ = stop.changed() => break,
        }
    }
    drop(listener);
    let _ = tokio::time::timeout(grace, async { while tasks.join_next().await.is_some() {} }).await;
    Ok(())
}

async fn conn<S: AsyncRead + AsyncWrite + Unpin>(
    mut s: S,
    srv: Arc<Server>,
    peer: SocketAddr,
    mut stop: watch::Receiver<bool>,
) {
    let tokens_gen = srv.st.tokens.generation();
    let who = srv.st.tokens.check(None).ok().map(|p| (p, None));
    let mut c = Conn {
        srv: srv.clone(),
        v3: false,
        id: NEXT_ID.fetch_add(1, Ordering::Relaxed),
        peer,
        name: None,
        lib: (None, None),
        who,
        tokens_gen,
        subs: pubsub::Subs::default(),
    };
    let mut buf: Vec<u8> = Vec::with_capacity(16 << 10);
    let batch_max = srv.st.batch_max.max(1) as usize;
    loop {
        // Every complete command in the buffer, in order; runs of writes are
        // submitted together.
        let mut w = W {
            buf: Vec::new(),
            v3: c.v3,
        };
        let mut batch: Vec<Pending> = Vec::new();
        let mut used = 0;
        let mut close = false;
        loop {
            match parser::parse(&buf[used..], &srv.limits) {
                Ok(None) => break,
                Ok(Some((args, n))) => {
                    used += n;
                    let Some(first) = args.first() else { continue };
                    // A browser or HTTP client talking to this port (cross-protocol attack).
                    if first.eq_ignore_ascii_case(b"POST") || first.eq_ignore_ascii_case(b"HOST:") {
                        tracing::warn!(%peer, "resp: HTTP request on the Redis port; closing");
                        return;
                    }
                    c.refresh();
                    if let Some(p) = cmds::batchable(&c, &args) {
                        if batch.first().is_some_and(|b| b.durability != p.durability)
                            || batch.len() >= batch_max
                        {
                            cmds::flush(&srv.st, &mut batch, &mut w).await;
                        }
                        batch.push(p);
                        continue;
                    }
                    cmds::flush(&srv.st, &mut batch, &mut w).await;
                    if let Flow::Close = cmds::run(&mut c, args, &mut w).await {
                        close = true;
                        break;
                    }
                    w.v3 = c.v3;
                }
                Err(e) => {
                    cmds::flush(&srv.st, &mut batch, &mut w).await;
                    w.err(&format!("ERR Protocol error: {e}"));
                    close = true;
                    break;
                }
            }
        }
        cmds::flush(&srv.st, &mut batch, &mut w).await;
        buf.drain(..used);
        if !w.buf.is_empty() && !write(&mut s, &w.buf, &mut stop).await {
            return;
        }
        if close {
            return;
        }
        if buf.len() > srv.query_max {
            let _ = s
                .write_all(b"-ERR Protocol error: query buffer limit reached\r\n")
                .await;
            return;
        }
        tokio::select! {
            r = s.read_buf(&mut buf) => match r {
                Ok(0) | Err(_) => return,
                Ok(_) => {}
            },
            Some(m) = c.subs.rx.recv() => {
                c.refresh(); // a revoked login ends its subscriptions
                if c.who.is_none() {
                    continue;
                }
                let mut w = W { buf: Vec::new(), v3: c.v3 };
                let Some(ev) = m.ev else {
                    // Fell behind the subscriber queue: disconnect, like Redis's
                    // client-output-buffer-limit for pubsub.
                    tracing::warn!(%peer, "resp: subscriber too slow; closing");
                    return;
                };
                let channel = format!("{}{}", pubsub::PREFIX, ev.key);
                let payload = crate::json::Out { fmt: kivy_time_core::time::Format::Rfc3339(None), tz: jiff::tz::TimeZone::UTC, now: kivy_time_core::time::Nanos::now() }.event(&ev).to_string();
                match &m.pattern {
                    Some(p) => {
                        w.push(4);
                        w.bulk(b"pmessage");
                        w.bulk(p.as_bytes());
                    }
                    None => {
                        w.push(3);
                        w.bulk(b"message");
                    }
                }
                w.bulk(channel.as_bytes());
                w.bulk(payload.as_bytes());
                if !write(&mut s, &w.buf, &mut stop).await {
                    return;
                }
            }
            _ = stop.changed() => return,
        }
    }
}

/// Writes all of `b` unless the server stops first.
async fn write<S: AsyncWrite + Unpin>(
    s: &mut S,
    b: &[u8],
    stop: &mut watch::Receiver<bool>,
) -> bool {
    tokio::select! {
        r = s.write_all(b) => r.is_ok(),
        _ = stop.changed() => false,
    }
}
