//! The HTTP API (`/v1`, docs/http.md).

pub mod auth;
mod idem;
pub mod problem;
pub(crate) mod routes;
mod sse;
pub mod tls;
mod ws;

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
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
use kivy_time_core::{Db, DurabilityMode};
use kivy_time_proto::Code;
use metrics_exporter_prometheus::PrometheusHandle;
use tokio::net::TcpListener;
use tokio::sync::{Semaphore, watch};
use tower_http::compression::CompressionLayer;
use tower_http::cors::{AllowOrigin, CorsLayer};
use tracing::Instrument;

use self::auth::{Principal, Tokens};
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
    /// `[time] key_format` / `key_tz`: generated keys (`POST /v1/keys`).
    pub key_format: String,
    pub key_tz: String,
    pub durability: DurabilityMode,
    /// Plain-watch queue per stream.
    pub queue: usize,
    pub access_log: bool,
    /// `log.slow_op_ms` (0 = off).
    pub slow_op: Option<Duration>,
    pub tokens: Tokens,
    idem: idem::Store,
    requests: Semaphore,
    streams: Arc<Semaphore>,
    stop: watch::Receiver<bool>,
    pub metrics: Option<PrometheusHandle>,
    /// The effective config (`GET /v1/admin/config`), swapped on reload.
    pub config: arc_swap::ArcSwap<Config>,
    pub started: Instant,
    /// Browser tickets: id → (caller, expiry). Single use.
    tickets: Mutex<HashMap<String, (Principal, Instant)>>,
    /// HTTPS when `tls_cert` / `tls_key` are set (swapped on reload).
    tls: Option<arc_swap::ArcSwap<tokio_rustls::rustls::ServerConfig>>,
}

pub type St = Arc<App>;

impl App {
    /// # Errors
    /// Unreadable or invalid TLS files.
    pub fn new(
        db: Arc<Db>,
        cfg: &Config,
        stop: watch::Receiver<bool>,
        metrics: Option<PrometheusHandle>,
    ) -> Result<St, String> {
        let tls = tls::load(&cfg.http)?.map(arc_swap::ArcSwap::from_pointee);
        Ok(Arc::new(Self {
            db,
            http: cfg.http.clone(),
            key_max: cfg.limits.key_max_bytes,
            txn_max: cfg.limits.txn_max_ops,
            batch_max: cfg.limits.batch_max_ops,
            list_max: cfg.limits.list_max,
            default_tz: cfg.time.default_tz.clone(),
            key_format: cfg.time.key_format.clone(),
            key_tz: cfg.time.key_tz.clone(),
            durability: crate::db::durability(cfg),
            queue: cfg.events.subscriber_queue.max(1) as usize,
            access_log: cfg.log.access_log,
            slow_op: (cfg.log.slow_op_ms > 0).then(|| Duration::from_millis(cfg.log.slow_op_ms)),
            tokens: Tokens::new(&cfg.auth.tokens),
            idem: idem::Store::new(Duration::from_secs(cfg.http.idempotency_ttl_secs)),
            requests: Semaphore::new(cfg.http.max_concurrent_requests as usize),
            streams: Arc::new(Semaphore::new(cfg.http.max_streams as usize)),
            stop,
            metrics,
            config: arc_swap::ArcSwap::from_pointee(cfg.clone()),
            started: Instant::now(),
            tickets: Mutex::new(HashMap::new()),
            tls,
        }))
    }

    /// Applies what a reload may change: tokens and the TLS certificate.
    pub fn reload(&self, cfg: &Config) {
        self.tokens.set(&cfg.auth.tokens);
        if let Some(cur) = &self.tls {
            match tls::load(&cfg.http) {
                Ok(Some(c)) => cur.store(Arc::new(c)),
                Ok(None) => tracing::warn!("reload: TLS can't be turned off without a restart"),
                Err(e) => tracing::warn!("reload: keeping the old certificate: {e}"),
            }
        }
        // The running config with what the reload applied: settings that need
        // a restart keep their running values.
        let mut c = (**self.config.load()).clone();
        c.auth.tokens.clone_from(&cfg.auth.tokens);
        c.log.level.clone_from(&cfg.log.level);
        if self.tls.is_some() && matches!(tls::load(&cfg.http), Ok(Some(_))) {
            c.http.tls_cert.clone_from(&cfg.http.tls_cert);
            c.http.tls_key.clone_from(&cfg.http.tls_key);
        }
        self.config.store(Arc::new(c));
    }

    /// A single-use ticket for `p` (browsers can't send headers with
    /// `EventSource` / `WebSocket`).
    fn ticket(&self, p: Principal) -> String {
        let id = format!("ktt_{}", crate::tokens::random(32));
        let mut g = self.tickets.lock().expect("tickets");
        let now = Instant::now();
        g.retain(|_, (_, exp)| *exp > now);
        g.insert(
            id.clone(),
            (p, now + Duration::from_secs(self.http.ticket_ttl_secs)),
        );
        id
    }

    fn redeem(&self, id: &str) -> Option<Principal> {
        let (p, exp) = self.tickets.lock().expect("tickets").remove(id)?;
        (exp > Instant::now()).then_some(p)
    }

    fn stopping(&self) -> bool {
        *self.stop.borrow()
    }
}

/// The OpenAPI document (docs/openapi.json; served at `/v1/openapi.json`).
#[must_use]
pub fn openapi() -> utoipa::openapi::OpenApi {
    let (_, doc) = routes::public_routes(true)
        .merge(routes::request_routes())
        .merge(sse::routes())
        .split_for_parts();
    finish(doc)
}

/// Title, auth scheme, and a problem+json default response on every operation.
fn finish(mut doc: utoipa::openapi::OpenApi) -> utoipa::openapi::OpenApi {
    use utoipa::openapi::security::{
        HttpAuthScheme, HttpBuilder, SecurityRequirement, SecurityScheme,
    };
    use utoipa::openapi::{ContentBuilder, Ref, ResponseBuilder};
    doc.info = utoipa::openapi::InfoBuilder::new()
        .title("kivy-time HTTP API")
        // The HTTP API version (docs/versioning.md), not the crate version:
        // /health has that, and this file must not change on every release.
        .version("1")
        .description(Some(
            "Time-keyed state with events. Reference: docs/http.md.",
        ))
        .build();
    let mut c = doc.components.take().unwrap_or_default();
    c.schemas.insert(
        "Problem".into(),
        <problem::Problem as utoipa::PartialSchema>::schema(),
    );
    c.add_security_scheme(
        "token",
        SecurityScheme::Http(
            HttpBuilder::new()
                .scheme(HttpAuthScheme::Bearer)
                .description(Some("`kt_...` token (`kivy-time token create`)"))
                .build(),
        ),
    );
    doc.components = Some(c);
    doc.security = Some(vec![SecurityRequirement::new(
        "token",
        Vec::<String>::new(),
    )]);
    let problem = ResponseBuilder::new()
        .description("Error (RFC 9457)")
        .content(
            "application/problem+json",
            ContentBuilder::new()
                .schema(Some(Ref::from_schema_name("Problem")))
                .build(),
        )
        .build();
    // Aliases serve the same handler: same operation.
    for (alias, of) in [
        ("/livez", "/health"),
        ("/readyz", "/ready"),
        ("/v1/admin/compact", "/v1/admin/snapshot"),
    ] {
        if let Some(item) = doc.paths.paths.get(of).cloned() {
            doc.paths.paths.insert(alias.into(), item);
        }
    }
    {
        use utoipa::openapi::HttpMethod;
        use utoipa::openapi::path::OperationBuilder;
        let op = OperationBuilder::new()
            .tag("health")
            .summary(Some("This OpenAPI document."))
            .response(
                "200",
                ResponseBuilder::new()
                    .description("OpenAPI 3.1")
                    .content("application/json", ContentBuilder::new().build())
                    .build(),
            )
            .security(SecurityRequirement::default())
            .build();
        doc.paths
            .add_path_operation("/v1/openapi.json", vec![HttpMethod::Get], op);
    }
    for item in doc.paths.paths.values_mut() {
        for op in [
            &mut item.get,
            &mut item.put,
            &mut item.post,
            &mut item.delete,
        ]
        .into_iter()
        .flatten()
        {
            op.responses
                .responses
                .entry("default".into())
                .or_insert_with(|| problem.clone().into());
        }
    }
    doc
}

/// The whole route table with its layers.
pub fn router(st: St) -> Router {
    let limited = routes::request_routes().layer(from_fn_with_state(st.clone(), limit));
    let api = limited
        .merge(sse::routes())
        .layer(from_fn_with_state(st.clone(), authenticate));
    let (r, doc) = routes::public_routes(st.http.metrics_public)
        .merge(api)
        .split_for_parts();
    let spec = finish(doc).to_json().expect("openapi json");
    let mut r = r
        .route(
            "/v1/openapi.json",
            axum::routing::get(move || async move {
                ([(header::CONTENT_TYPE, "application/json")], spec)
            }),
        )
        .fallback(routes::not_found)
        .method_not_allowed_fallback(routes::method_not_allowed)
        .layer(DefaultBodyLimit::max(st.http.body_max_bytes as usize));
    if st.http.compression {
        // The default predicate skips event streams and tiny bodies.
        r = r.layer(CompressionLayer::new());
    }
    r = r.layer(from_fn_with_state(st.clone(), request_id));
    if let Some(c) = cors(&st.http.allowed_origins) {
        r = r.layer(c);
    }
    r.with_state(st)
}

/// Loads the TLS files the way `serve` does (for `kivy-time config check` and tests).
///
/// # Errors
/// See `tls::load`.
pub fn tls_check(h: &Http) -> Result<(), String> {
    tls::load(h).map(drop)
}

fn cors(origins: &[String]) -> Option<CorsLayer> {
    use axum::http::{HeaderName, Method};
    if origins.is_empty() {
        return None;
    }
    let allow = if origins.iter().any(|o| o == "*") {
        AllowOrigin::any()
    } else {
        AllowOrigin::list(origins.iter().filter_map(|o| HeaderValue::from_str(o).ok()))
    };
    let h = |names: &[&'static str]| {
        names
            .iter()
            .map(|n| HeaderName::from_static(n))
            .collect::<Vec<_>>()
    };
    Some(
        CorsLayer::new()
            .allow_origin(allow)
            .allow_methods([
                Method::GET,
                Method::HEAD,
                Method::PUT,
                Method::POST,
                Method::DELETE,
            ])
            .allow_headers(h(&[
                "authorization",
                "content-type",
                "if-match",
                "if-none-match",
                "idempotency-key",
                "last-event-id",
                "x-request-id",
                "traceparent",
            ]))
            .expose_headers(h(&[
                "etag",
                "link",
                "retry-after",
                "x-request-id",
                "idempotent-replayed",
            ]))
            .max_age(Duration::from_secs(3600)),
    )
}

/// The trace id of a valid W3C `traceparent` (`00-<32 hex>-<16 hex>-<2 hex>`).
fn trace_id(h: &axum::http::HeaderMap) -> Option<String> {
    let v = h.get("traceparent")?.to_str().ok()?;
    let p: Vec<&str> = v.split('-').collect();
    let hex = |s: &str, n: usize| {
        s.len() == n
            && s.bytes()
                .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
    };
    let ok = p.len() >= 4
        && hex(p[0], 2)
        && p[0] != "ff"
        && hex(p[1], 32)
        && hex(p[2], 16)
        && hex(p[3], 2);
    (ok && p[1] != "0".repeat(32) && p[2] != "0".repeat(16)).then(|| p[1].to_owned())
}

static NEXT_ID: AtomicU64 = AtomicU64::new(0);

fn new_id() -> String {
    // Unique per process run: start time plus a counter.
    static START: std::sync::OnceLock<u64> = std::sync::OnceLock::new();
    let start = *START.get_or_init(|| kivy_time_core::time::Nanos::now().0.cast_unsigned());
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
    let trace = trace_id(req.headers()).unwrap_or_default();
    let t = Instant::now();
    let span = tracing::info_span!("http", request_id = %id, trace_id = %trace);
    let mut resp = REQUEST_ID
        .scope(id.clone(), next.run(req))
        .instrument(span)
        .await;
    if let Ok(v) = HeaderValue::from_str(&id) {
        resp.headers_mut().insert("x-request-id", v);
    }
    let took = t.elapsed();
    let token = resp
        .extensions()
        .get::<Caller>()
        .map_or("-", |c| &*c.0)
        .to_owned();
    if st.access_log {
        // The path only: query strings may carry tickets (P9b).
        tracing::info!(target: "kivy_time::access", %method, path, status = resp.status().as_u16(), us = took.as_micros(), token, request_id = %id, trace_id = %trace);
    }
    // Streams stay open by design: only request/response routes count.
    let streaming = resp
        .headers()
        .get(header::CONTENT_TYPE)
        .is_some_and(|v| v.as_bytes().starts_with(b"text/event-stream"))
        || resp.status() == axum::http::StatusCode::SWITCHING_PROTOCOLS;
    // A long poll's wait is deliberate: only the rest counts.
    let waited = resp
        .extensions()
        .get::<Waited>()
        .map_or(Duration::ZERO, |w| w.0);
    let busy = took.saturating_sub(waited);
    if let Some(slow) = st.slow_op
        && busy >= slow
        && !streaming
    {
        tracing::warn!(target: "kivy_time::slow", %method, path, status = resp.status().as_u16(), ms = busy.as_millis(), waited_ms = waited.as_millis(), token, request_id = %id, "slow request");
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
    // Stream routes also take `?ticket=` (from `POST /v1/tickets`).
    let path = req.uri().path();
    let stream = path == "/v1/watch"
        || path == "/v1/ws"
        || (path.starts_with("/v1/subs/") && path.ends_with("/events"));
    let ticket = req
        .uri()
        .query()
        .and_then(|q| q.split('&').find_map(|kv| kv.strip_prefix("ticket=")))
        .filter(|_| h.is_none() && stream && req.method() == axum::http::Method::GET);
    let p = match ticket {
        Some(t) => st.redeem(t).ok_or_else(|| {
            ApiError::new(Code::WrongCredentials, "unknown, used or expired ticket")
        })?,
        None => st.tokens.check(h)?,
    };
    let name = Caller(p.name.clone());
    req.extensions_mut().insert(p);
    let mut resp = next.run(req).await;
    resp.extensions_mut().insert(name);
    Ok(resp)
}

/// The token name, for the access and slow-request logs.
#[derive(Clone)]
struct Caller(Arc<str>);

/// Time a long poll spent waiting for events, left out of the slow-request log.
#[derive(Clone, Copy)]
pub(crate) struct Waited(pub Duration);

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
    let handshake = Duration::from_millis(h.header_read_timeout_ms);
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
                let (b, svc, watcher) = (b.clone(), TowerToHyperService::new(app.clone()), graceful.watcher());
                let tls = st.tls.as_ref().map(|c| tokio_rustls::TlsAcceptor::from(c.load_full()));
                tokio::spawn(async move {
                    let r = match tls {
                        None => watcher.watch(b.serve_connection_with_upgrades(TokioIo::new(s), svc).into_owned()).await,
                        Some(acc) => match tokio::time::timeout(handshake, acc.accept(s)).await {
                            Ok(Ok(t)) => watcher.watch(b.serve_connection_with_upgrades(TokioIo::new(t), svc).into_owned()).await,
                            Ok(Err(e)) => Err(e.into()),
                            Err(_) => Err("TLS handshake timed out".into()),
                        },
                    };
                    if let Err(e) = r {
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

#[cfg(test)]
mod tests {
    #[test]
    fn traceparent() {
        let h = |v: &str| {
            let mut m = axum::http::HeaderMap::new();
            m.insert("traceparent", v.parse().unwrap());
            super::trace_id(&m)
        };
        let id = "4bf92f3577b34da6a3ce929d0e0e4736";
        assert_eq!(
            h(&format!("00-{id}-00f067aa0ba902b7-01")).as_deref(),
            Some(id)
        );
        assert_eq!(
            h(&format!("00-{}-00f067aa0ba902b7-01", "0".repeat(32))),
            None
        );
        assert_eq!(h("00-short-00f067aa0ba902b7-01"), None);
        assert_eq!(h(&format!("ff-{id}-00f067aa0ba902b7-01")), None);
        assert_eq!(
            h(&format!("00-{}-00f067aa0ba902b7-01", id.to_uppercase())),
            None
        );
    }
}
