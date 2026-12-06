//! The HTTP API (`/v1`, docs/http.md).

pub mod auth;
mod idem;
pub mod problem;
mod routes;
mod sse;

use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use axum::Router;
use axum::extract::{DefaultBodyLimit, Request, State};
use axum::http::{HeaderValue, header};
use axum::middleware::{Next, from_fn_with_state};
use axum::response::Response;
use hyper_util::rt::{TokioExecutor, TokioIo, TokioTimer};
use hyper_util::server::conn::auto;
use hyper_util::server::graceful::GracefulShutdown;
use hyper_util::service::TowerToHyperService;
use loop_core::{Db, DurabilityMode};
use loop_proto::Code;
use metrics_exporter_prometheus::PrometheusHandle;
use tokio::net::TcpListener;
use tokio::sync::{Semaphore, watch};

use self::auth::Tokens;
use self::problem::{ApiError, REQUEST_ID};
use crate::config::{Config, Http};

/// Shared by every request.
#[derive(Debug)]
pub struct App {
    pub db: Arc<Db>,
    pub http: Http,
    pub key_max: u32,
    pub txn_max: u32,
    pub batch_max: u32,
    pub list_max: u32,
    pub default_tz: String,
    pub durability: DurabilityMode,
    /// Plain-watch queue per stream.
    pub queue: usize,
    pub access_log: bool,
    pub tokens: Tokens,
    idem: idem::Store,
    requests: Semaphore,
    streams: Arc<Semaphore>,
    stop: watch::Receiver<bool>,
    pub metrics: Option<PrometheusHandle>,
    /// The effective config (`GET /v1/admin/config`), swapped on reload.
    pub config: arc_swap::ArcSwap<Config>,
    pub started: Instant,
}

pub type St = Arc<App>;

impl App {
    #[must_use]
    pub fn new(
        db: Arc<Db>,
        cfg: &Config,
        stop: watch::Receiver<bool>,
        metrics: Option<PrometheusHandle>,
    ) -> St {
        Arc::new(Self {
            db,
            http: cfg.http.clone(),
            key_max: cfg.limits.key_max_bytes,
            txn_max: cfg.limits.txn_max_ops,
            batch_max: cfg.limits.batch_max_ops,
            list_max: cfg.limits.list_max,
            default_tz: cfg.time.default_tz.clone(),
            durability: crate::db::durability(cfg),
            queue: cfg.events.subscriber_queue.max(1) as usize,
            access_log: cfg.log.access_log,
            tokens: Tokens::new(&cfg.auth.tokens),
            idem: idem::Store::new(Duration::from_secs(cfg.http.idempotency_ttl_secs)),
            requests: Semaphore::new(cfg.http.max_concurrent_requests as usize),
            streams: Arc::new(Semaphore::new(cfg.http.max_streams as usize)),
            stop,
            metrics,
            config: arc_swap::ArcSwap::from_pointee(cfg.clone()),
            started: Instant::now(),
        })
    }

    /// Applies what a reload may change: tokens.
    pub fn reload(&self, cfg: &Config) {
        self.tokens.set(&cfg.auth.tokens);
        self.config.store(Arc::new(cfg.clone()));
    }

    fn stopping(&self) -> bool {
        *self.stop.borrow()
    }
}

/// The whole route table with its layers.
pub fn router(st: St) -> Router {
    let limited = routes::request_routes().layer(from_fn_with_state(st.clone(), limit));
    let api = limited
        .merge(sse::routes())
        .layer(from_fn_with_state(st.clone(), authenticate));
    routes::public_routes(&st)
        .merge(api)
        .fallback(routes::not_found)
        .method_not_allowed_fallback(routes::method_not_allowed)
        .layer(DefaultBodyLimit::max(st.http.body_max_bytes as usize))
        .layer(from_fn_with_state(st.clone(), request_id))
        .with_state(st)
}

static NEXT_ID: AtomicU64 = AtomicU64::new(0);

fn new_id() -> String {
    // Unique per process run: start time plus a counter.
    static START: std::sync::OnceLock<u64> = std::sync::OnceLock::new();
    let start = *START.get_or_init(|| loop_core::time::Nanos::now().0.cast_unsigned());
    format!(
        "{:x}-{:x}",
        start >> 20,
        NEXT_ID.fetch_add(1, Ordering::Relaxed)
    )
}

/// `X-Request-Id` (kept when the client sends a sane one) and the access log.
async fn request_id(State(st): State<St>, req: Request, next: Next) -> Response {
    let id = req
        .headers()
        .get("x-request-id")
        .and_then(|v| v.to_str().ok())
        .filter(|s| !s.is_empty() && s.len() <= 64 && s.bytes().all(|b| b.is_ascii_graphic()))
        .map_or_else(new_id, str::to_owned);
    let (method, path) = (req.method().clone(), req.uri().path().to_owned());
    let t = Instant::now();
    let mut resp = REQUEST_ID.scope(id.clone(), next.run(req)).await;
    if let Ok(v) = HeaderValue::from_str(&id) {
        resp.headers_mut().insert("x-request-id", v);
    }
    if st.access_log {
        // The path only: query strings may carry tickets (P9b).
        tracing::info!(target: "loop::access", %method, path, status = resp.status().as_u16(), us = t.elapsed().as_micros(), request_id = %id);
    }
    resp
}

/// Bearer token → `Principal` extension (or 401 / 429).
async fn authenticate(
    State(st): State<St>,
    mut req: Request,
    next: Next,
) -> Result<Response, ApiError> {
    let h = req
        .headers()
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok());
    let p = st.tokens.check(h)?;
    req.extensions_mut().insert(p);
    Ok(next.run(req).await)
}

/// Concurrency limit and timeout, for request/response routes only.
async fn limit(State(st): State<St>, req: Request, next: Next) -> Result<Response, ApiError> {
    if st.stopping() {
        return Err(ApiError::new(Code::Unavailable, "shutting down"));
    }
    let Ok(_permit) = st.requests.try_acquire() else {
        let mut e = ApiError::new(Code::Overloaded, "too many requests in progress");
        e.retry_after = Some(1);
        return Err(e);
    };
    let d = Duration::from_millis(st.http.request_timeout_ms);
    tokio::time::timeout(d, next.run(req))
        .await
        .map_err(|_| ApiError::new(Code::Timeout, format!("no response within {d:?}")))
}

/// Serves until `stop` turns true, then drains for up to `grace`.
pub async fn run(listener: TcpListener, st: St, mut stop: watch::Receiver<bool>, grace: Duration) {
    let app = router(st.clone());
    let h = &st.http;
    let mut b = auto::Builder::new(TokioExecutor::new());
    b.http1()
        .timer(TokioTimer::new())
        .header_read_timeout(Duration::from_millis(h.header_read_timeout_ms))
        .max_buf_size((h.header_max_bytes as usize).max(8192));
    b.http2()
        .timer(TokioTimer::new())
        .max_concurrent_streams(h.http2_max_concurrent_streams)
        .max_header_list_size(h.header_max_bytes);
    let graceful = GracefulShutdown::new();
    let conns = Arc::new(Semaphore::new(h.max_connections as usize));
    loop {
        tokio::select! {
            r = listener.accept() => {
                let (s, peer) = match r {
                    Ok(x) => x,
                    Err(e) => {
                        tracing::warn!("http accept: {e}");
                        continue;
                    }
                };
                let Ok(permit) = conns.clone().try_acquire_owned() else {
                    tracing::warn!(%peer, "http connection limit reached ({})", h.max_connections);
                    continue;
                };
                let _ = s.set_nodelay(true);
                let conn = b.serve_connection_with_upgrades(TokioIo::new(s), TowerToHyperService::new(app.clone()));
                let conn = graceful.watch(conn.into_owned());
                tokio::spawn(async move {
                    if let Err(e) = conn.await {
                        tracing::debug!(%peer, "http connection: {e}");
                    }
                    drop(permit);
                });
            }
            _ = stop.changed() => break,
        }
    }
    drop(listener);
    tokio::select! {
        () = graceful.shutdown() => {}
        () = tokio::time::sleep(grace) => tracing::warn!("http connections did not drain within {grace:?}"),
    }
}
