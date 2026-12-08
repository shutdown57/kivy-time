//! Request/response routes.

use std::sync::Arc;
use std::time::Duration;

use axum::body::Bytes;
use axum::extract::{FromRequest, Path, Query, Request, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode, Uri, header};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Extension, Json};
use jiff::tz::TimeZone;
use kivy_time_core::engine::RangeCursor;
use kivy_time_core::schedule::CatchUp;
use kivy_time_core::time::{self, Format, Nanos, ParseOpts, TimeRange};
use kivy_time_core::{
    Check, Cond, Deliver, DlqAction, DurabilityMode, Event, EventId, Filter, HistoryQuery, Key, Op,
    OpResult, SubConfig,
};
use kivy_time_proto::Code;
use serde::Deserialize;
use serde::de::DeserializeOwned;
use serde_json::{Value as J, json};
use utoipa_axum::router::OpenApiRouter;
use utoipa_axum::routes;

use super::auth::{Need, Principal};
use super::idem::Begin;
use super::problem::{ApiError, Problem, Result};
use super::{St, idem};
use crate::input;
use crate::json::{self, Out};

pub fn public_routes(metrics_public: bool) -> OpenApiRouter<St> {
    let r = OpenApiRouter::new()
        .routes(routes!(health))
        .route("/livez", get(health))
        .routes(routes!(ready))
        .route("/readyz", get(ready));
    if metrics_public {
        r.routes(routes!(metrics))
    } else {
        r
    }
}

pub fn request_routes() -> OpenApiRouter<St> {
    OpenApiRouter::new()
        .routes(routes!(list_keys, add_key))
        .routes(routes!(put_key, get_key, del_key))
        .routes(routes!(defer))
        .routes(routes!(append, entries))
        .routes(routes!(del_entry))
        .routes(routes!(at))
        .routes(routes!(range))
        .routes(routes!(next))
        .routes(routes!(txn))
        .routes(routes!(batch))
        .routes(routes!(sub_create, sub_list))
        .routes(routes!(sub_info, sub_delete))
        .routes(routes!(sub_read))
        .routes(routes!(sub_ack))
        .routes(routes!(sub_nack))
        .routes(routes!(sub_claim))
        .routes(routes!(sub_dlq, sub_dlq_apply))
        .routes(routes!(time_convert))
        .routes(routes!(admin_reload))
        .routes(routes!(admin_flush))
        .routes(routes!(admin_snapshot))
        .route("/v1/admin/compact", post(admin_snapshot))
        .routes(routes!(admin_backup))
        .routes(routes!(admin_stats))
        .routes(routes!(admin_info))
        .routes(routes!(admin_config))
        // For `metrics_public = false`: behind the token, admin scope.
        .routes(routes!(metrics_admin))
        .routes(routes!(ticket))
}

// ---- common ----

/// Options most routes take.
#[derive(Debug, Default, Deserialize, utoipa::IntoParams)]
#[into_params(parameter_in = Query)]
pub struct Opts {
    /// How times are written in the response (`rfc3339`, `ns`, …; docs/formats.md). Default `rfc3339`.
    pub time_format: Option<String>,
    /// IANA zone for civil times in and out. Default `[time] default_tz`.
    pub tz: Option<String>,
    /// Writes only: `async`, `group` or `sync`. Default `[durability] default`.
    pub durability: Option<String>,
}

/// `Opts` as read routes document them (they ignore `durability`).
#[allow(dead_code)] // OpenAPI only: handlers parse `Opts`
#[derive(utoipa::IntoParams)]
#[into_params(parameter_in = Query)]
struct OutQ {
    /// How times are written in the response (`rfc3339`, `ns`, …; docs/formats.md). Default `rfc3339`.
    time_format: Option<String>,
    /// IANA zone for civil times in and out. Default `[time] default_tz`.
    tz: Option<String>,
}

impl super::App {
    pub fn zone(&self, o: &Opts) -> Result<(TimeZone, String)> {
        let name = o.tz.clone().unwrap_or_else(|| self.default_tz.clone());
        let tz = TimeZone::get(&name).map_err(|e| ApiError::bad(format!("tz {name:?}: {e}")))?;
        Ok((tz, name))
    }

    pub fn out(&self, o: &Opts) -> Result<Out> {
        let fmt: Format = o
            .time_format
            .as_deref()
            .unwrap_or("rfc3339")
            .parse()
            .map_err(|e: time::TimeError| ApiError::bad(e.to_string()))?;
        Ok(Out {
            fmt,
            tz: self.zone(o)?.0,
            now: Nanos::now(),
        })
    }

    fn parse_time(&self, o: &Opts, s: &str) -> Result<time::Parsed> {
        let opts = ParseOpts {
            now: Nanos::now(),
            tz: self.zone(o)?.0,
            unit: None,
            input_format: None,
        };
        Ok(time::parse(s, &opts)?)
    }

    fn at(&self, o: &Opts, s: &str) -> Result<Nanos> {
        Ok(self.parse_time(o, s)?.start())
    }

    /// A time in a JSON body: a string, a number, or missing (= now).
    fn time_json(&self, o: &Opts, v: Option<&J>) -> Result<Nanos> {
        match v {
            None | Some(J::Null) => Ok(Nanos::now()),
            Some(J::String(s)) => self.at(o, s),
            Some(J::Number(n)) => self.at(o, &n.to_string()),
            Some(v) => Err(ApiError::bad(format!("bad time {v}"))),
        }
    }

    pub(crate) fn durability(&self, o: &Opts) -> Result<DurabilityMode> {
        Ok(match o.durability.as_deref() {
            None => self.durability,
            Some("async") => DurabilityMode::Async,
            Some("group") => DurabilityMode::Group,
            Some("sync") => DurabilityMode::Sync,
            Some(d) => {
                return Err(ApiError::bad(format!(
                    "bad durability {d:?} (want async, group or sync)"
                )));
            }
        })
    }

    fn limit(&self, l: Option<u32>, default: u32) -> usize {
        l.unwrap_or(default).clamp(1, self.list_max.max(1)) as usize
    }

    async fn submit(
        &self,
        ops: Vec<Op>,
        o: &Opts,
    ) -> Result<Vec<std::result::Result<OpResult, kivy_time_core::Error>>> {
        Ok(self.db.submit(ops, self.durability(o)?).await)
    }

    async fn submit_one(&self, op: Op, o: &Opts) -> Result<OpResult> {
        let mut r = self.submit(vec![op], o).await?;
        Ok(r.pop().expect("one result")?)
    }
}

/// A request body: JSON content type, size limit as 413.
pub struct Body(pub Bytes);

impl<S: Send + Sync> FromRequest<S> for Body {
    type Rejection = ApiError;

    async fn from_request(req: Request, st: &S) -> Result<Self> {
        let json = req
            .headers()
            .get(header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .is_some_and(|c| {
                c.split(';')
                    .next()
                    .is_some_and(|m| m.trim().eq_ignore_ascii_case("application/json"))
            });
        let b = Bytes::from_request(req, st).await.map_err(|e| {
            if e.status() == StatusCode::PAYLOAD_TOO_LARGE {
                ApiError::new(Code::TooLarge, "request body over http.body_max_bytes")
            } else {
                ApiError::bad(e.body_text())
            }
        })?;
        if !b.is_empty() && !json {
            return Err(ApiError::new(
                Code::UnsupportedMedia,
                "send Content-Type: application/json",
            ));
        }
        Ok(Self(b))
    }
}

/// Parses a JSON body: bad syntax 400, wrong shape 422. Empty = `{}`.
pub fn parse<T: DeserializeOwned>(b: &Bytes) -> Result<T> {
    let b: &[u8] = if b.is_empty() { b"{}" } else { b };
    serde_json::from_slice(b).map_err(|e| {
        let code = if e.is_data() {
            Code::Unprocessable
        } else {
            Code::InvalidArgument
        };
        ApiError::new(code, format!("request body: {e}"))
    })
}

/// Query string errors are 400.
pub struct Q<T>(pub T);

impl<S: Send + Sync, T: DeserializeOwned> axum::extract::FromRequestParts<S> for Q<T> {
    type Rejection = ApiError;

    async fn from_request_parts(p: &mut axum::http::request::Parts, st: &S) -> Result<Self> {
        Query::<T>::from_request_parts(p, st)
            .await
            .map(|Query(t)| Self(t))
            .map_err(|e| ApiError::bad(e.body_text()))
    }
}

/// Path errors are 400.
pub struct P<T>(pub T);

impl<S: Send + Sync, T: DeserializeOwned + Send> axum::extract::FromRequestParts<S> for P<T> {
    type Rejection = ApiError;

    async fn from_request_parts(p: &mut axum::http::request::Parts, st: &S) -> Result<Self> {
        Path::<T>::from_request_parts(p, st)
            .await
            .map(|Path(t)| Self(t))
            .map_err(|e| ApiError::bad(e.body_text()))
    }
}

pub async fn not_found() -> ApiError {
    ApiError::not_found("no such route")
}

pub async fn method_not_allowed() -> ApiError {
    let mut e = ApiError::bad("method not allowed on this route");
    e.status = Some(StatusCode::METHOD_NOT_ALLOWED);
    e
}

fn etag(rev: u64) -> HeaderValue {
    HeaderValue::from_str(&format!("\"{rev}\"")).expect("ascii")
}

/// `"12"` → 12 (weak tags are not CAS-able).
fn parse_etag(h: &HeaderValue) -> Result<u64> {
    let s = h.to_str().unwrap_or("").trim();
    s.strip_prefix('"')
        .and_then(|s| s.strip_suffix('"'))
        .and_then(|s| s.parse().ok())
        .ok_or_else(|| ApiError::bad(format!("bad ETag {s:?} (want \"<mod_rev>\")")))
}

/// `If-Match: "<rev>"` → CAS; `If-None-Match: *` → create only. Failure = 412.
fn conditional(h: &HeaderMap, key: &Key, op: Op) -> Result<(Op, bool)> {
    if let Some(m) = h.get(header::IF_MATCH) {
        return Ok((Op::cas(key.clone(), parse_etag(m)?, op), true));
    }
    match h.get(header::IF_NONE_MATCH) {
        Some(v) if v.as_bytes() == b"*" => Ok((Op::cas(key.clone(), 0, op), true)),
        Some(_) => Err(ApiError::bad("If-None-Match supports only *")),
        None => Ok((op, false)),
    }
}

fn precondition(e: ApiError, cond: bool) -> ApiError {
    if cond && e.code == Code::Conflict {
        ApiError {
            status: Some(StatusCode::PRECONDITION_FAILED),
            ..e
        }
    } else {
        e
    }
}

pub fn result_json(r: &OpResult) -> J {
    match r {
        OpResult::Put { rev, time, seq } => {
            json!({"rev": rev, "seq": seq, "entry_id": format!("{}:{}", time.0, seq)})
        }
        OpResult::Deleted { rev, existed } => json!({"rev": rev, "deleted": existed}),
        OpResult::Txn { rev, results } => {
            json!({"rev": rev, "results": results.iter().map(result_json).collect::<Vec<_>>()})
        }
        OpResult::Swept { rev, removed } => json!({"rev": rev, "removed": removed}),
        OpResult::Count { rev, n } => json!({"rev": rev, "count": n}),
        OpResult::Fired { rev, events } => json!({"rev": rev, "fired": events.len()}),
    }
}

fn rev_of(r: &OpResult) -> u64 {
    match r {
        OpResult::Put { rev, .. }
        | OpResult::Deleted { rev, .. }
        | OpResult::Txn { rev, .. }
        | OpResult::Swept { rev, .. }
        | OpResult::Count { rev, .. }
        | OpResult::Fired { rev, .. } => *rev,
    }
}

/// Percent-encodes everything but unreserved characters (RFC 3986).
pub fn pct(s: &str) -> String {
    s.bytes()
        .map(|b| {
            if b.is_ascii_alphanumeric() || b"-._~".contains(&b) {
                char::from(b).to_string()
            } else {
                format!("%{b:02X}")
            }
        })
        .collect()
}

/// A page: `{items, next_cursor}` plus an RFC 8288 `Link: rel="next"`.
fn page(uri: &Uri, items: Vec<J>, next: Option<String>) -> Response {
    let mut r = Json(json!({"items": items, "next_cursor": next})).into_response();
    if let Some(c) = next {
        let q: Vec<&str> = uri
            .query()
            .unwrap_or("")
            .split('&')
            .filter(|p| !p.is_empty() && !p.starts_with("cursor="))
            .collect();
        let mut url = format!("{}?", uri.path());
        for p in q {
            url.push_str(p);
            url.push('&');
        }
        url.push_str("cursor=");
        url.push_str(&pct(&c));
        if let Ok(v) = HeaderValue::from_str(&format!("<{url}>; rel=\"next\"")) {
            r.headers_mut().insert(header::LINK, v);
        }
    }
    r
}

/// `<time_ns>:<seq>` (entry ids and history cursors).
fn entry_id(s: &str) -> Result<(Nanos, u32)> {
    let bad = || ApiError::bad(format!("bad entry id {s:?} (want <time_ns>:<seq>)"));
    let (t, q) = s.split_once(':').ok_or_else(bad)?;
    Ok((
        Nanos(t.parse().map_err(|_| bad())?),
        q.parse().map_err(|_| bad())?,
    ))
}

/// `<time_ns>:<seq>:<hex key>`.
fn range_cursor(s: &str) -> Result<RangeCursor> {
    let bad = || ApiError::bad(format!("bad cursor {s:?}"));
    let mut p = s.splitn(3, ':');
    let (Some(t), Some(q), Some(k)) = (p.next(), p.next(), p.next()) else {
        return Err(bad());
    };
    let key = String::from_utf8(json::unhex(k).map_err(|_| bad())?).map_err(|_| bad())?;
    Ok((
        Nanos(t.parse().map_err(|_| bad())?),
        Key::from(key.as_str()),
        q.parse().map_err(|_| bad())?,
    ))
}

fn range_cursor_text(c: &RangeCursor) -> String {
    format!("{}:{}:{}", c.0.0, c.2, json::hex(c.1.as_bytes()))
}

/// `jobs/*` = prefix, `*` or empty = everything, else one key.
pub use crate::input::filter;

pub fn filter_text(f: &Filter) -> String {
    match f {
        Filter::Key(k) => k.to_string(),
        Filter::Prefix(p) => format!("{p}*"),
    }
}

pub fn need_filter(p: &Principal, need: Need, f: &Filter) -> Result<()> {
    match f {
        Filter::Key(k) => p.need(need, k),
        Filter::Prefix(pre) => p.need_prefix(need, pre),
    }
}

// ---- health / metrics ----

#[utoipa::path(get, path = "/health", tag = "health", summary = "Liveness (also `/livez`).", responses((status = 200, description = "Alive", body = serde_json::Value)), security(()))]
async fn health(State(st): State<St>) -> Response {
    Json(json!({"status": "ok", "server_version": env!("CARGO_PKG_VERSION"), "shards": st.db.shards()})).into_response()
}

#[utoipa::path(get, path = "/ready", tag = "health", summary = "Readiness (also `/readyz`).", responses((status = 200, description = "Ready", body = serde_json::Value), (status = 503, description = "Shutting down", body = serde_json::Value)), security(()))]
async fn ready(State(st): State<St>) -> Result<Response> {
    if st.stopping() {
        return Err(ApiError::new(Code::Unavailable, "shutting down"));
    }
    Ok(Json(json!({"status": "ready"})).into_response())
}

fn render_metrics(st: &St) -> Result<Response> {
    let h = st
        .metrics
        .as_ref()
        .ok_or_else(|| ApiError::not_found("metrics are off ([metrics] enabled = false)"))?;
    crate::metrics::sample(&st.db);
    Ok((
        [(header::CONTENT_TYPE, "text/plain; version=0.0.4")],
        h.render(),
    )
        .into_response())
}

#[utoipa::path(get, path = "/metrics", tag = "health", summary = "Prometheus metrics. Served only while `[metrics] enabled` and `[http] metrics_public` are on (the default); else 404.", responses((status = 200, description = "Prometheus metrics", body = String, content_type = "text/plain")), security(()))]
async fn metrics(State(st): State<St>) -> Result<Response> {
    render_metrics(&st)
}

#[utoipa::path(get, path = "/v1/admin/metrics", tag = "admin", summary = "Prometheus metrics behind the admin scope.", responses((status = 200, description = "Prometheus metrics", body = String, content_type = "text/plain")))]
async fn metrics_admin(
    State(st): State<St>,
    Extension(p): Extension<Principal>,
) -> Result<Response> {
    p.need_all(Need::Admin)?;
    render_metrics(&st)
}

// ---- keys ----

/// The body of `PUT /keys/{key}`, `POST /keys/{key}/entries` and txn/batch ops.
#[derive(Debug, Default, Deserialize, utoipa::ToSchema)]
pub struct WriteBody {
    time: Option<J>,
    #[serde(default)]
    value: J,
    #[serde(rename = "type")]
    ty: Option<String>,
    #[serde(default)]
    fire: bool,
    #[serde(default)]
    history: bool,
    max_entries: Option<u64>,
    max_age: Option<String>,
    every: Option<String>,
    schedule: Option<String>,
    count: Option<u64>,
    until: Option<J>,
    catch_up: Option<String>,
}

fn unproc(e: String) -> ApiError {
    ApiError::new(Code::Unprocessable, e)
}

impl super::App {
    pub(crate) fn write_op(&self, o: &Opts, key: Key, w: WriteBody, append: bool) -> Result<Op> {
        self.write(o, w)?
            .op(key, append, &self.zone(o)?.1)
            .map_err(unproc)
    }

    /// The write a body asks for, its time resolved (missing = now).
    fn write(&self, o: &Opts, w: WriteBody) -> Result<input::Write> {
        let value = json::parse_value(&w.value, w.ty.as_deref()).map_err(ApiError::bad)?;
        Ok(input::Write {
            time: self.time_json(o, w.time.as_ref())?,
            value,
            fire: w.fire,
            mode: input::mode(w.history, w.max_entries, w.max_age.as_deref())
                .map_err(ApiError::bad)?,
            schedule: match (w.every, w.schedule) {
                (Some(e), _) => Some(format!("every {e}")),
                (None, s) => s,
            },
            count: w.count,
            until: w
                .until
                .as_ref()
                .map(|u| self.time_json(o, Some(u)))
                .transpose()?,
            catch_up: w
                .catch_up
                .as_deref()
                .map(input::catch_up)
                .transpose()
                .map_err(ApiError::bad)?
                .unwrap_or(CatchUp::One),
        })
    }

    /// `POST /v1/keys`: writes under a key made from the entry's time
    /// (`input::auto_key`). Create-only, so a taken key is never overwritten:
    /// it retries with a `-N` suffix.
    async fn add(&self, p: &Principal, o: &Opts, a: &AddQ, w: WriteBody) -> Result<J> {
        let fmt = input::key_format(a.key_format.as_deref().unwrap_or(&self.key_format))
            .map_err(ApiError::bad)?;
        let tz = input::zone(a.key_tz.as_deref().unwrap_or(&self.key_tz)).map_err(ApiError::bad)?;
        let prefix = a.prefix.as_deref().unwrap_or("");
        let write = self.write(o, w)?;
        let sched_tz = self.zone(o)?.1;
        for attempt in 0..input::AUTO_KEY_TRIES {
            let key =
                input::auto_key(prefix, write.time, &fmt, &tz, attempt).map_err(ApiError::bad)?;
            p.need(Need::Write, &key)?;
            let op = write
                .clone()
                .op(key.clone(), false, &sched_tz)
                .map_err(unproc)?;
            match self.submit_one(Op::cas(key.clone(), 0, op), o).await {
                Ok(OpResult::Txn { results, .. }) => {
                    let mut j = results.first().map(result_json).unwrap_or_default();
                    j["key"] = J::from(&*key);
                    return Ok(j);
                }
                Ok(r) => return Ok(result_json(&r)),
                Err(e) if e.code == Code::Conflict => {}
                Err(e) => return Err(e),
            }
        }
        Err(ApiError::new(
            Code::Conflict,
            format!(
                "{} generated keys were all taken; use a finer key_format",
                input::AUTO_KEY_TRIES
            ),
        ))
    }
}

/// `POST /v1/keys` options: how the key is generated.
#[derive(Debug, Default, Deserialize, utoipa::IntoParams)]
#[into_params(parameter_in = Query)]
pub struct AddQ {
    /// Put before the generated part, e.g. `logs/`.
    pub prefix: Option<String>,
    /// Default `[time] key_format`.
    pub key_format: Option<String>,
    /// Default `[time] key_tz`.
    pub key_tz: Option<String>,
}

#[utoipa::path(post, path = "/v1/keys", tag = "keys", summary = "Write a value under a key generated from its time (create only).", params(Opts, AddQ, ("Idempotency-Key" = Option<String>, Header, description = "Replays the first response for this key (per token)")), request_body = WriteBody, responses((status = 201, description = "`{key, rev, seq, entry_id}`", body = serde_json::Value)))]
async fn add_key(
    State(st): State<St>,
    Extension(p): Extension<Principal>,
    Q(o): Q<Opts>,
    Q(a): Q<AddQ>,
    uri: Uri,
    h: HeaderMap,
    Body(b): Body,
) -> Result<Response> {
    // The key options are in the query: a replay must match them too.
    let fp = Bytes::from([uri.query().unwrap_or("").as_bytes(), b"\n", &b].concat());
    idempotent(&st, &p, &h, &fp, StatusCode::CREATED, async || {
        st.add(&p, &o, &a, parse(&b)?).await
    })
    .await
}

#[utoipa::path(put, path = "/v1/keys/{key}", tag = "keys", summary = "Write a key.", params(("key" = String, Path, description = "The key, percent-encoded"), Opts, ("If-Match" = Option<String>, Header, description = "Compare-and-set on mod_rev"), ("If-None-Match" = Option<String>, Header, description = "`*`: create only")), request_body = WriteBody, responses((status = 200, description = "`{rev, seq, entry_id}`", body = serde_json::Value), (status = 412, description = "Condition failed", body = Problem, content_type = "application/problem+json")))]
async fn put_key(
    State(st): State<St>,
    Extension(p): Extension<Principal>,
    P(key): P<String>,
    Q(o): Q<Opts>,
    h: HeaderMap,
    Body(b): Body,
) -> Result<Response> {
    p.need(Need::Write, &key)?;
    let k = Key::from(key.as_str());
    let op = st.write_op(&o, k.clone(), parse(&b)?, false)?;
    let (op, cond) = conditional(&h, &k, op)?;
    let r = st
        .submit_one(op, &o)
        .await
        .map_err(|e| precondition(e, cond))?;
    let mut resp = Json(result_json(&r)).into_response();
    resp.headers_mut().insert(header::ETAG, etag(rev_of(&r)));
    Ok(resp)
}

#[utoipa::path(get, path = "/v1/keys/{key}", tag = "keys", summary = "Read a key (also HEAD).", params(("key" = String, Path, description = "The key, percent-encoded"), OutQ), responses((status = 200, description = "The key and its latest entry", body = serde_json::Value)))]
async fn get_key(
    State(st): State<St>,
    Extension(p): Extension<Principal>,
    P(key): P<String>,
    Q(o): Q<Opts>,
) -> Result<Response> {
    p.need(Need::Read, &key)?;
    let out = st.out(&o)?;
    let view = st.db.view();
    let ke = view
        .get(&key)
        .ok_or_else(|| ApiError::not_found(format!("key {key:?}")))?;
    let mut r = Json(out.key(&key, &ke)).into_response();
    r.headers_mut().insert(header::ETAG, etag(ke.mod_rev));
    Ok(r)
}

#[utoipa::path(delete, path = "/v1/keys/{key}", tag = "keys", summary = "Delete a key.", params(("key" = String, Path, description = "The key, percent-encoded"), Opts, ("If-Match" = Option<String>, Header, description = "Delete only if the key's ETag (mod_rev) still matches")), responses((status = 204, description = "Deleted"), (status = 404, description = "No such key", body = super::problem::Problem, content_type = "application/problem+json"), (status = 412, description = "If-Match did not match", body = super::problem::Problem, content_type = "application/problem+json")))]
async fn del_key(
    State(st): State<St>,
    Extension(p): Extension<Principal>,
    P(key): P<String>,
    Q(o): Q<Opts>,
    h: HeaderMap,
) -> Result<Response> {
    p.need(Need::Write, &key)?;
    let k = Key::from(key.as_str());
    let (op, cond) = conditional(&h, &k, Op::Del { key: k.clone() })?;
    let r = st
        .submit_one(op, &o)
        .await
        .map_err(|e| precondition(e, cond))?;
    match r {
        OpResult::Deleted { existed: false, .. } => {
            Err(ApiError::not_found(format!("key {key:?}")))
        }
        OpResult::Txn { ref results, .. }
            if matches!(
                results.first(),
                Some(OpResult::Deleted { existed: false, .. })
            ) =>
        {
            Err(ApiError::not_found(format!("key {key:?}")))
        }
        _ => Ok(StatusCode::NO_CONTENT.into_response()),
    }
}

#[derive(Deserialize, utoipa::ToSchema)]
#[serde(deny_unknown_fields)]
struct DeferBody {
    to: J,
}

#[utoipa::path(post, path = "/v1/keys/{key}/defer", tag = "keys", summary = "Move the pending entry.", params(("key" = String, Path, description = "The key, percent-encoded"), Opts), request_body = DeferBody, responses((status = 200, description = "OK", body = serde_json::Value)))]
async fn defer(
    State(st): State<St>,
    Extension(p): Extension<Principal>,
    P(key): P<String>,
    Q(o): Q<Opts>,
    Body(b): Body,
) -> Result<Response> {
    p.need(Need::Write, &key)?;
    let d: DeferBody = parse(&b)?;
    let to = st.time_json(&o, Some(&d.to))?;
    let r = st
        .submit_one(
            Op::Defer {
                key: Key::from(key.as_str()),
                to,
            },
            &o,
        )
        .await?;
    Ok(Json(result_json(&r)).into_response())
}

#[utoipa::path(post, path = "/v1/keys/{key}/entries", tag = "keys", summary = "Append an entry to a history key.", params(("key" = String, Path, description = "The key, percent-encoded"), Opts), request_body = WriteBody, responses((status = 201, description = "Appended", body = serde_json::Value)))]
async fn append(
    State(st): State<St>,
    Extension(p): Extension<Principal>,
    P(key): P<String>,
    Q(o): Q<Opts>,
    Body(b): Body,
) -> Result<Response> {
    p.need(Need::Write, &key)?;
    let op = st.write_op(&o, Key::from(key.as_str()), parse(&b)?, true)?;
    let r = st.submit_one(op, &o).await?;
    Ok((StatusCode::CREATED, Json(result_json(&r))).into_response())
}

#[derive(Deserialize, utoipa::IntoParams)]
#[into_params(parameter_in = Query)]
struct EntriesQ {
    /// Only entries at or after this time.
    from: Option<String>,
    /// Only entries before this time.
    to: Option<String>,
    /// Page size, default 100, at most `[limits] list_max`.
    limit: Option<u32>,
    /// Newest first.
    #[serde(default)]
    reverse: bool,
    /// `next_cursor` of the previous page.
    cursor: Option<String>,
}

#[derive(Deserialize, utoipa::IntoParams)]
#[into_params(parameter_in = Query)]
struct AtQ {
    /// A time; its precision is the span (`2026-12-06` = that whole day).
    t: Option<String>,
    /// Page size, default 100, at most `[limits] list_max`.
    limit: Option<u32>,
    /// `next_cursor` of the previous page.
    cursor: Option<String>,
}

#[derive(Deserialize, utoipa::IntoParams)]
#[into_params(parameter_in = Query)]
struct RangeQ {
    /// Start, inclusive.
    from: Option<String>,
    /// End, exclusive.
    to: Option<String>,
    /// Page size, default 100, at most `[limits] list_max`.
    limit: Option<u32>,
    /// `next_cursor` of the previous page.
    cursor: Option<String>,
}

#[derive(Deserialize, utoipa::IntoParams)]
#[into_params(parameter_in = Query)]
struct NextQ {
    /// How many, default 10, at most `[limits] list_max`.
    n: Option<u32>,
}

#[derive(Deserialize, utoipa::IntoParams)]
#[into_params(parameter_in = Query)]
struct KeysQ {
    /// Only keys starting with this.
    prefix: Option<String>,
    /// Page size, default 100, at most `[limits] list_max`.
    limit: Option<u32>,
    /// `next_cursor` of the previous page.
    cursor: Option<String>,
}

#[utoipa::path(get, path = "/v1/keys/{key}/entries", tag = "keys", summary = "A key's entries.", params(("key" = String, Path, description = "The key, percent-encoded"), OutQ, EntriesQ), responses((status = 200, description = "`{items, next_cursor}`", body = serde_json::Value)))]
async fn entries(
    State(st): State<St>,
    Extension(p): Extension<Principal>,
    P(key): P<String>,
    Q(o): Q<Opts>,
    Q(q): Q<EntriesQ>,
    uri: Uri,
) -> Result<Response> {
    p.need(Need::Read, &key)?;
    let range = match (&q.from, &q.to) {
        (None, None) => None,
        (f, t) => Some(TimeRange {
            start: f
                .as_deref()
                .map(|f| st.at(&o, f))
                .transpose()?
                .unwrap_or(Nanos(i64::MIN)),
            end: t
                .as_deref()
                .map(|t| st.at(&o, t))
                .transpose()?
                .unwrap_or(Nanos(i64::MAX)),
        }),
    };
    let hq = HistoryQuery {
        range,
        after: q.cursor.as_deref().map(entry_id).transpose()?,
        limit: st.limit(q.limit, 100),
        reverse: q.reverse,
    };
    let pg = st.db.view().history(&key, &hq)?;
    let out = st.out(&o)?;
    Ok(page(
        &uri,
        pg.items.iter().map(|e| out.entry(e)).collect(),
        pg.next.map(|(t, s)| format!("{}:{s}", t.0)),
    ))
}

#[utoipa::path(delete, path = "/v1/keys/{key}/entries/{entry_id}", tag = "keys", summary = "Delete one entry.", params(("key" = String, Path, description = "The key, percent-encoded"), ("entry_id" = String, Path, description = "`time_ns:seq`"), Opts), responses((status = 204, description = "Deleted")))]
async fn del_entry(
    State(st): State<St>,
    Extension(p): Extension<Principal>,
    P((key, id)): P<(String, String)>,
    Q(o): Q<Opts>,
) -> Result<Response> {
    p.need(Need::Write, &key)?;
    let (time, seq) = entry_id(&id)?;
    match st
        .submit_one(
            Op::DelEntry {
                key: Key::from(key.as_str()),
                time,
                seq,
            },
            &o,
        )
        .await?
    {
        OpResult::Deleted { existed: false, .. } => {
            Err(ApiError::not_found(format!("entry {id} of {key:?}")))
        }
        _ => Ok(StatusCode::NO_CONTENT.into_response()),
    }
}

fn keyed(out: &Out, p: &Principal, items: &[(Key, kivy_time_core::Entry)]) -> Vec<J> {
    // Prefix-scoped tokens see only their keys.
    items
        .iter()
        .filter(|(k, _)| p.can(Need::Read, k))
        .map(|(k, e)| {
            let mut j = out.entry(e);
            j["key"] = J::from(&**k);
            j
        })
        .collect()
}

#[utoipa::path(get, path = "/v1/at", tag = "queries", summary = "Entries in the span `t` names.", params(OutQ, AtQ), responses((status = 200, description = "`{items, next_cursor}`", body = serde_json::Value)))]
async fn at(
    State(st): State<St>,
    Extension(p): Extension<Principal>,
    Q(o): Q<Opts>,
    Q(q): Q<AtQ>,
    uri: Uri,
) -> Result<Response> {
    let t = q.t.as_deref().ok_or_else(|| ApiError::bad("missing t"))?;
    let r = st.parse_time(&o, t)?.range;
    let pg = st.db.view().range(
        r,
        q.cursor.as_deref().map(range_cursor).transpose()?,
        st.limit(q.limit, 100),
    );
    Ok(page(
        &uri,
        keyed(&st.out(&o)?, &p, &pg.items),
        pg.next.as_ref().map(range_cursor_text),
    ))
}

#[utoipa::path(get, path = "/v1/range", tag = "queries", summary = "Entries with `from <= time < to`.", params(OutQ, RangeQ), responses((status = 200, description = "`{items, next_cursor}`", body = serde_json::Value)))]
async fn range(
    State(st): State<St>,
    Extension(p): Extension<Principal>,
    Q(o): Q<Opts>,
    Q(q): Q<RangeQ>,
    uri: Uri,
) -> Result<Response> {
    let (Some(f), Some(t)) = (&q.from, &q.to) else {
        return Err(ApiError::bad("missing from / to"));
    };
    let r = TimeRange {
        start: st.at(&o, f)?,
        end: st.at(&o, t)?,
    };
    let pg = st.db.view().range(
        r,
        q.cursor.as_deref().map(range_cursor).transpose()?,
        st.limit(q.limit, 100),
    );
    Ok(page(
        &uri,
        keyed(&st.out(&o)?, &p, &pg.items),
        pg.next.as_ref().map(range_cursor_text),
    ))
}

#[utoipa::path(get, path = "/v1/next", tag = "queries", summary = "The next pending entries.", params(OutQ, NextQ), responses((status = 200, description = "The next pending entries", body = serde_json::Value)))]
async fn next(
    State(st): State<St>,
    Extension(p): Extension<Principal>,
    Q(o): Q<Opts>,
    Q(q): Q<NextQ>,
) -> Result<Response> {
    let items = st.db.view().next_due(st.limit(q.n, 10));
    Ok(Json(json!({"items": keyed(&st.out(&o)?, &p, &items)})).into_response())
}

#[utoipa::path(get, path = "/v1/keys", tag = "keys", summary = "Key names (only those the token can read).", params(KeysQ), responses((status = 200, description = "`{items, next_cursor}`", body = serde_json::Value)))]
async fn list_keys(
    State(st): State<St>,
    Extension(p): Extension<Principal>,
    Q(q): Q<KeysQ>,
    uri: Uri,
) -> Result<Response> {
    let prefix = q.prefix.unwrap_or_default();
    let pg = st
        .db
        .view()
        .keys(&prefix, q.cursor.as_deref(), st.limit(q.limit, 100));
    let items = pg
        .items
        .iter()
        .filter(|k| p.can(Need::Read, k))
        .map(|k| J::from(&**k))
        .collect();
    Ok(page(&uri, items, pg.next.map(|k| k.to_string())))
}

// ---- txn / batch ----

#[derive(Deserialize, utoipa::ToSchema)]
pub struct OpBody {
    op: String,
    key: String,
    entry_id: Option<String>,
    to: Option<J>,
    #[serde(flatten)]
    w: WriteBody,
}

impl super::App {
    fn op_of(&self, o: &Opts, p: &Principal, b: OpBody) -> Result<Op> {
        p.need(Need::Write, &b.key)?;
        let key = Key::from(b.key.as_str());
        Ok(match b.op.as_str() {
            "set" => self.write_op(o, key, b.w, false)?,
            "append" => self.write_op(o, key, b.w, true)?,
            "del" => Op::Del { key },
            "del_entry" => {
                let (time, seq) = entry_id(
                    b.entry_id
                        .as_deref()
                        .ok_or_else(|| ApiError::bad("del_entry needs entry_id"))?,
                )?;
                Op::DelEntry { key, time, seq }
            }
            "defer" => Op::Defer {
                key,
                to: self.time_json(
                    o,
                    Some(
                        b.to.as_ref()
                            .ok_or_else(|| ApiError::bad("defer needs to"))?,
                    ),
                )?,
            },
            other => {
                return Err(ApiError::bad(format!(
                    "unknown op {other:?} (want set, append, del, del_entry or defer)"
                )));
            }
        })
    }
}

#[derive(Deserialize, utoipa::ToSchema)]
#[serde(deny_unknown_fields)]
struct CondBody {
    key: String,
    mod_rev: Option<u64>,
    value: Option<J>,
    #[serde(rename = "type")]
    ty: Option<String>,
}

#[derive(Deserialize, utoipa::ToSchema)]
#[serde(deny_unknown_fields)]
struct TxnBody {
    #[serde(default)]
    conds: Vec<CondBody>,
    ops: Vec<OpBody>,
}

#[derive(Deserialize, utoipa::ToSchema)]
#[serde(deny_unknown_fields)]
struct BatchBody {
    ops: Vec<OpBody>,
}

/// Runs `f` once per (token, `Idempotency-Key`); replays the stored response.
async fn idempotent(
    st: &St,
    p: &Principal,
    h: &HeaderMap,
    body: &Bytes,
    ok: StatusCode,
    f: impl AsyncFnOnce() -> Result<J>,
) -> Result<Response> {
    let Some(key) = h.get("idempotency-key") else {
        return Ok((ok, Json(f().await?)).into_response());
    };
    let key = key
        .to_str()
        .ok()
        .filter(|k| !k.is_empty() && k.len() <= 255)
        .ok_or_else(|| ApiError::bad("bad Idempotency-Key"))?;
    let hash = crate::tokens::hash(&String::from_utf8_lossy(body));
    let respond = |status: u16, body: String| {
        let mut r = (StatusCode::from_u16(status).unwrap_or(StatusCode::OK), body).into_response();
        let ct = if status >= 400 {
            "application/problem+json"
        } else {
            "application/json"
        };
        r.headers_mut()
            .insert(header::CONTENT_TYPE, HeaderValue::from_static(ct));
        r
    };
    match st.idem.begin(&p.name, key, &hash) {
        Begin::Replay { status, body } => {
            let mut r = respond(status, body);
            r.headers_mut()
                .insert("idempotent-replayed", HeaderValue::from_static("true"));
            Ok(r)
        }
        Begin::Busy => Err(ApiError::new(
            Code::Conflict,
            "a request with this Idempotency-Key is in progress",
        )),
        Begin::Mismatch => Err(ApiError::new(
            Code::Unprocessable,
            "Idempotency-Key reused with a different body",
        )),
        Begin::New => {
            // Dropped before `finish` when the request is cancelled (timeout,
            // client gone): the key is freed instead of staying in progress.
            struct Guard<'a>(&'a idem::Store, &'a str, &'a str);
            impl Drop for Guard<'_> {
                fn drop(&mut self) {
                    self.0.abandon(self.1, self.2);
                }
            }
            let _g = Guard(&st.idem, &p.name, key);
            let (status, text) = match f().await {
                Ok(j) => (ok.as_u16(), j.to_string()),
                Err(e) => (e.status().as_u16(), e.body().to_string()),
            };
            idem::Store::finish(&st.idem, &p.name, key, status, text.clone());
            Ok(respond(status, text))
        }
    }
}

#[utoipa::path(post, path = "/v1/txn", tag = "txn", summary = "All-or-nothing ops with conditions (one shard).", params(Opts, ("Idempotency-Key" = Option<String>, Header, description = "Replays the first response for this key (per token)")), request_body = TxnBody, responses((status = 200, description = "OK", body = serde_json::Value)))]
async fn txn(
    State(st): State<St>,
    Extension(p): Extension<Principal>,
    Q(o): Q<Opts>,
    h: HeaderMap,
    Body(b): Body,
) -> Result<Response> {
    let body: TxnBody = parse(&b)?;
    if body.ops.len() + body.conds.len() > st.txn_max as usize {
        return Err(ApiError::new(
            Code::TooLarge,
            format!("txn over limits.txn_max_ops ({})", st.txn_max),
        ));
    }
    let mut conds = Vec::with_capacity(body.conds.len());
    for c in body.conds {
        p.need(Need::Read, &c.key)?;
        let check = match (c.mod_rev, c.value) {
            (Some(r), None) => Check::ModRev(r),
            (None, Some(v)) => {
                Check::Value(json::parse_value(&v, c.ty.as_deref()).map_err(ApiError::bad)?)
            }
            _ => return Err(ApiError::bad("a cond needs exactly one of mod_rev, value")),
        };
        conds.push(Cond {
            key: Key::from(c.key.as_str()),
            check,
        });
    }
    let ops = body
        .ops
        .into_iter()
        .map(|b| st.op_of(&o, &p, b))
        .collect::<Result<Vec<_>>>()?;
    let st2 = st.clone();
    idempotent(&st, &p, &h, &b, StatusCode::OK, async move || {
        let r = st2.submit_one(Op::Txn { conds, ops }, &o).await?;
        Ok(result_json(&r))
    })
    .await
}

#[utoipa::path(post, path = "/v1/batch", tag = "txn", summary = "Independent ops.", params(Opts, ("Idempotency-Key" = Option<String>, Header, description = "Replays the first response for this key (per token)")), request_body = BatchBody, responses((status = 200, description = "`{results}`", body = serde_json::Value)))]
async fn batch(
    State(st): State<St>,
    Extension(p): Extension<Principal>,
    Q(o): Q<Opts>,
    h: HeaderMap,
    Body(b): Body,
) -> Result<Response> {
    let body: BatchBody = parse(&b)?;
    if body.ops.len() > st.batch_max as usize {
        return Err(ApiError::new(
            Code::TooLarge,
            format!("batch over limits.batch_max_ops ({})", st.batch_max),
        ));
    }
    let ops = body
        .ops
        .into_iter()
        .map(|b| st.op_of(&o, &p, b))
        .collect::<Result<Vec<_>>>()?;
    let st2 = st.clone();
    idempotent(&st, &p, &h, &b, StatusCode::OK, async move || {
        let rs = st2.submit(ops, &o).await?;
        let results: Vec<J> = rs
            .into_iter()
            .map(|r| match r {
                Ok(r) => json!({"ok": result_json(&r)}),
                Err(e) => json!({"error": ApiError::from(e).body()}),
            })
            .collect();
        Ok(json!({ "results": results }))
    })
    .await
}

// ---- subscriptions ----

#[derive(Deserialize, utoipa::ToSchema)]
#[serde(deny_unknown_fields)]
struct SubBody {
    name: String,
    #[serde(default)]
    filter: String,
    ack_wait: Option<String>,
    max_deliveries: Option<u32>,
    max_inflight: Option<u32>,
    #[serde(default)]
    ordered_per_key: bool,
    /// `new` (default), `all`, or a time.
    deliver: Option<String>,
}

pub fn sub_json(name: &str, c: &SubConfig) -> J {
    json!({
        "name": name,
        "filter": filter_text(&c.filter),
        "ack_wait_ms": u64::try_from(c.ack_wait.as_millis()).unwrap_or(u64::MAX),
        "max_deliveries": c.max_deliveries,
        "max_inflight": c.max_inflight,
        "ordered_per_key": c.ordered_per_key,
    })
}

/// The subscription's filter must be within the token's `need` scope.
pub fn need_sub(st: &St, p: &Principal, need: Need, name: &str) -> Result<SubConfig> {
    let cfg = st
        .db
        .sub_info(name)
        .config
        .ok_or_else(|| ApiError::not_found(format!("subscription {name:?}")))?;
    need_filter(p, need, &cfg.filter)?;
    Ok(cfg)
}

#[utoipa::path(post, path = "/v1/subs", tag = "subscriptions", summary = "Create a durable subscription.", params(OutQ), request_body = SubBody, responses((status = 201, description = "Created", body = serde_json::Value)))]
async fn sub_create(
    State(st): State<St>,
    Extension(p): Extension<Principal>,
    Q(o): Q<Opts>,
    Body(b): Body,
) -> Result<Response> {
    let s: SubBody = parse(&b)?;
    let filter = filter(&s.filter);
    need_filter(&p, Need::Write, &filter)?;
    need_filter(&p, Need::Read, &filter)?;
    let d = SubConfig::default();
    let cfg = SubConfig {
        filter,
        ack_wait: s
            .ack_wait
            .as_deref()
            .map(input::duration)
            .transpose()
            .map_err(ApiError::bad)?
            .unwrap_or(d.ack_wait),
        max_deliveries: s.max_deliveries.unwrap_or(d.max_deliveries),
        max_inflight: s.max_inflight.unwrap_or(d.max_inflight),
        ordered_per_key: s.ordered_per_key,
        deliver: match s.deliver.as_deref() {
            None | Some("new") => Deliver::New,
            Some("all") => Deliver::All,
            Some(t) => Deliver::From(st.at(&o, t)?),
        },
        ..d
    };
    st.db.sub_create(&s.name, cfg.clone()).await?;
    Ok((StatusCode::CREATED, Json(sub_json(&s.name, &cfg))).into_response())
}

#[utoipa::path(get, path = "/v1/subs", tag = "subscriptions", summary = "List subscriptions.", responses((status = 200, description = "OK", body = serde_json::Value)))]
async fn sub_list(State(st): State<St>, Extension(p): Extension<Principal>) -> Result<Response> {
    let items: Vec<J> = st
        .db
        .subs()
        .into_iter()
        .filter(|(_, c)| need_filter(&p, Need::Read, &c.filter).is_ok())
        .map(|(n, c)| sub_json(&n, &c))
        .collect();
    Ok(Json(json!({ "items": items })).into_response())
}

#[utoipa::path(get, path = "/v1/subs/{name}", tag = "subscriptions", summary = "Subscription info with counts.", params(("name" = String, Path, description = "Subscription name")), responses((status = 200, description = "OK", body = serde_json::Value)))]
async fn sub_info(
    State(st): State<St>,
    Extension(p): Extension<Principal>,
    P(name): P<String>,
) -> Result<Response> {
    let cfg = need_sub(&st, &p, Need::Read, &name)?;
    let i = st.db.sub_info(&name);
    let mut j = sub_json(&name, &cfg);
    j["pending"] = i.pending.into();
    j["inflight"] = i.inflight.into();
    j["dlq"] = i.dlq.into();
    Ok(Json(j).into_response())
}

#[utoipa::path(delete, path = "/v1/subs/{name}", tag = "subscriptions", summary = "Delete a subscription.", params(("name" = String, Path, description = "Subscription name")), responses((status = 204, description = "Deleted")))]
async fn sub_delete(
    State(st): State<St>,
    Extension(p): Extension<Principal>,
    P(name): P<String>,
) -> Result<Response> {
    need_sub(&st, &p, Need::Write, &name)?;
    st.db.sub_delete(&name).await?;
    Ok(StatusCode::NO_CONTENT.into_response())
}

#[derive(Deserialize, utoipa::ToSchema)]
#[serde(deny_unknown_fields)]
struct ReadBody {
    consumer: Option<String>,
    max: Option<u32>,
    /// Wait up to this long for events (long poll), e.g. `5s`.
    wait: Option<String>,
}

/// `fetch`, polling until something arrives or `wait` passes. Also returns
/// the time spent asleep between polls, which the slow-request log leaves out.
// ponytail: polls (2 → 200 ms backoff); a per-subscription notify would cut the latency.
pub async fn fetch_wait(
    st: &St,
    name: &str,
    consumer: &str,
    max: usize,
    wait: Duration,
) -> Result<(Vec<Arc<Event>>, Duration)> {
    let end = tokio::time::Instant::now() + wait;
    let mut pause = Duration::from_millis(2);
    let mut slept = Duration::ZERO;
    loop {
        let got = st.db.fetch(name, consumer, max).await?;
        if !got.is_empty() || tokio::time::Instant::now() >= end || st.stopping() {
            return Ok((got, slept));
        }
        let t = tokio::time::Instant::now();
        tokio::time::sleep(pause.min(end - t)).await;
        slept += t.elapsed();
        pause = (pause * 2).min(Duration::from_millis(200));
    }
}

fn events_json(out: &Out, es: &[Arc<Event>]) -> J {
    json!({"items": es.iter().map(|e| out.event(e)).collect::<Vec<_>>()})
}

#[utoipa::path(post, path = "/v1/subs/{name}/read", tag = "subscriptions", summary = "Fetch events (long poll with `wait`).", params(("name" = String, Path, description = "Subscription name"), OutQ), request_body = ReadBody, responses((status = 200, description = "OK", body = serde_json::Value)))]
async fn sub_read(
    State(st): State<St>,
    Extension(p): Extension<Principal>,
    P(name): P<String>,
    Q(o): Q<Opts>,
    Body(b): Body,
) -> Result<Response> {
    need_sub(&st, &p, Need::Read, &name)?;
    let r: ReadBody = parse(&b)?;
    // Stay under the request timeout.
    let cap = Duration::from_millis(st.http.request_timeout_ms.saturating_sub(1000));
    let wait = r
        .wait
        .as_deref()
        .map(input::duration)
        .transpose()
        .map_err(ApiError::bad)?
        .unwrap_or_default()
        .min(cap);
    let (got, slept) = fetch_wait(
        &st,
        &name,
        r.consumer.as_deref().unwrap_or("http"),
        st.limit(r.max, 10),
        wait,
    )
    .await?;
    let mut resp = Json(events_json(&st.out(&o)?, &got)).into_response();
    resp.extensions_mut().insert(super::Waited(slept));
    Ok(resp)
}

#[derive(Deserialize, utoipa::ToSchema)]
#[serde(deny_unknown_fields)]
struct AckBody {
    id: Option<String>,
    #[serde(default)]
    ids: Vec<String>,
    delay: Option<String>,
}

impl AckBody {
    fn ids(&self) -> Result<Vec<EventId>> {
        let all: Vec<&String> = self.id.iter().chain(&self.ids).collect();
        if all.is_empty() {
            return Err(ApiError::bad("give id or ids"));
        }
        all.into_iter()
            .map(|s| s.parse::<EventId>().map_err(ApiError::bad))
            .collect()
    }
}

#[utoipa::path(post, path = "/v1/subs/{name}/ack", tag = "subscriptions", summary = "Acknowledge events.", params(("name" = String, Path, description = "Subscription name")), request_body = AckBody, responses((status = 200, description = "OK", body = serde_json::Value)))]
async fn sub_ack(
    State(st): State<St>,
    Extension(p): Extension<Principal>,
    P(name): P<String>,
    Body(b): Body,
) -> Result<Response> {
    need_sub(&st, &p, Need::Read, &name)?;
    let a: AckBody = parse(&b)?;
    let mut acked = Vec::new();
    for id in a.ids()? {
        acked.push(st.db.ack(&name, id).await?);
    }
    Ok(Json(json!({ "acked": acked })).into_response())
}

#[utoipa::path(post, path = "/v1/subs/{name}/nack", tag = "subscriptions", summary = "Redeliver events (after `delay`).", params(("name" = String, Path, description = "Subscription name")), request_body = AckBody, responses((status = 200, description = "OK", body = serde_json::Value)))]
async fn sub_nack(
    State(st): State<St>,
    Extension(p): Extension<Principal>,
    P(name): P<String>,
    Body(b): Body,
) -> Result<Response> {
    need_sub(&st, &p, Need::Read, &name)?;
    let a: AckBody = parse(&b)?;
    let delay = a
        .delay
        .as_deref()
        .map(input::duration)
        .transpose()
        .map_err(ApiError::bad)?;
    let nacked: Vec<bool> = a
        .ids()?
        .into_iter()
        .map(|id| st.db.nack(&name, id, delay))
        .collect();
    Ok(Json(json!({ "nacked": nacked })).into_response())
}

#[derive(Deserialize, utoipa::ToSchema)]
#[serde(deny_unknown_fields)]
struct ClaimBody {
    consumer: Option<String>,
    min_idle: Option<String>,
    max: Option<u32>,
}

#[utoipa::path(post, path = "/v1/subs/{name}/claim", tag = "subscriptions", summary = "Take over idle in-flight events.", params(("name" = String, Path, description = "Subscription name"), OutQ), request_body = ClaimBody, responses((status = 200, description = "OK", body = serde_json::Value)))]
async fn sub_claim(
    State(st): State<St>,
    Extension(p): Extension<Principal>,
    P(name): P<String>,
    Q(o): Q<Opts>,
    Body(b): Body,
) -> Result<Response> {
    need_sub(&st, &p, Need::Read, &name)?;
    let c: ClaimBody = parse(&b)?;
    let idle = c
        .min_idle
        .as_deref()
        .map(input::duration)
        .transpose()
        .map_err(ApiError::bad)?
        .unwrap_or(Duration::from_secs(60));
    let got = st.db.claim(
        &name,
        c.consumer.as_deref().unwrap_or("http"),
        idle,
        st.limit(c.max, 10),
    );
    Ok(Json(events_json(&st.out(&o)?, &got)).into_response())
}

#[utoipa::path(get, path = "/v1/subs/{name}/dlq", tag = "subscriptions", summary = "List the dead-letter queue.", params(("name" = String, Path, description = "Subscription name"), OutQ), responses((status = 200, description = "OK", body = serde_json::Value)))]
async fn sub_dlq(
    State(st): State<St>,
    Extension(p): Extension<Principal>,
    P(name): P<String>,
    Q(o): Q<Opts>,
) -> Result<Response> {
    need_sub(&st, &p, Need::Read, &name)?;
    Ok(Json(events_json(&st.out(&o)?, &st.db.dlq(&name))).into_response())
}

#[derive(Deserialize, utoipa::ToSchema)]
#[serde(deny_unknown_fields)]
struct DlqBody {
    action: String,
    ids: Vec<String>,
}

#[utoipa::path(post, path = "/v1/subs/{name}/dlq", tag = "subscriptions", summary = "Replay or purge DLQ events.", params(("name" = String, Path, description = "Subscription name")), request_body = DlqBody, responses((status = 200, description = "OK", body = serde_json::Value)))]
async fn sub_dlq_apply(
    State(st): State<St>,
    Extension(p): Extension<Principal>,
    P(name): P<String>,
    Body(b): Body,
) -> Result<Response> {
    need_sub(&st, &p, Need::Write, &name)?;
    let d: DlqBody = parse(&b)?;
    let action = match d.action.as_str() {
        "replay" => DlqAction::Replay,
        "purge" => DlqAction::Purge,
        a => {
            return Err(ApiError::bad(format!(
                "bad action {a:?} (want replay or purge)"
            )));
        }
    };
    let ids = d
        .ids
        .iter()
        .map(|s| s.parse::<EventId>().map_err(ApiError::bad))
        .collect::<Result<Vec<_>>>()?;
    let n = st.db.dlq_apply(&name, &ids, action).await?;
    Ok(Json(json!({ "changed": n })).into_response())
}

// ---- time ----

#[derive(Deserialize, utoipa::IntoParams)]
#[into_params(parameter_in = Query)]
struct ConvertQ {
    t: String,
    format: Option<String>,
}

#[utoipa::path(get, path = "/v1/time/convert", tag = "time", summary = "Parse and format a time.", params(OutQ, ConvertQ), responses((status = 200, description = "OK", body = serde_json::Value)))]
async fn time_convert(State(st): State<St>, Q(o): Q<Opts>, Q(q): Q<ConvertQ>) -> Result<Response> {
    let parsed = st.parse_time(&o, &q.t)?;
    let out = st.out(&Opts {
        time_format: q.format.or(o.time_format.clone()),
        ..o
    })?;
    Ok(Json(json!({
        "input": q.t,
        "ns": parsed.start().0,
        "formatted": out.time(parsed.start()),
        "range": {"start": out.time(parsed.range.start), "end": out.time(parsed.range.end)},
        "precision": format!("{:?}", parsed.precision).to_lowercase(),
    }))
    .into_response())
}

// ---- tickets ----

/// A single-use ticket with the caller's scopes, for `?ticket=` on stream
/// routes (browsers' `EventSource` / `WebSocket` can't send headers).
#[utoipa::path(post, path = "/v1/tickets", tag = "auth", summary = "A single-use ticket for `?ticket=` on stream routes.", responses((status = 201, description = "`{ticket, expires_in_secs}`", body = serde_json::Value)))]
async fn ticket(State(st): State<St>, Extension(p): Extension<Principal>) -> Result<Response> {
    let t = st.ticket(p);
    Ok((
        StatusCode::CREATED,
        Json(json!({"ticket": t, "expires_in_secs": st.http.ticket_ttl_secs})),
    )
        .into_response())
}

// ---- admin ----

#[utoipa::path(post, path = "/v1/admin/reload", tag = "admin", summary = "Reload the config (SIGHUP).", responses((status = 202, description = "`{reloading: true}`; the reload runs in the background", body = serde_json::Value)))]
async fn admin_reload(Extension(p): Extension<Principal>) -> Result<Response> {
    p.need_all(Need::Admin)?;
    // Same path as `systemctl reload`: SIGHUP to ourselves.
    rustix::process::kill_process(rustix::process::getpid(), rustix::process::Signal::HUP)
        .map_err(|e| ApiError::new(Code::Internal, format!("SIGHUP: {e}")))?;
    Ok((StatusCode::ACCEPTED, Json(json!({"reloading": true}))).into_response())
}

#[utoipa::path(post, path = "/v1/admin/flush", tag = "admin", summary = "Wait until everything written is durable.", responses((status = 200, description = "OK", body = serde_json::Value)))]
async fn admin_flush(State(st): State<St>, Extension(p): Extension<Principal>) -> Result<Response> {
    p.need_all(Need::Admin)?;
    st.db.flush().await?;
    Ok(Json(json!({"flushed": true})).into_response())
}

#[utoipa::path(post, path = "/v1/admin/snapshot", tag = "admin", summary = "Snapshot every shard (also `/v1/admin/compact`).", responses((status = 200, description = "OK", body = serde_json::Value)))]
async fn admin_snapshot(
    State(st): State<St>,
    Extension(p): Extension<Principal>,
) -> Result<Response> {
    p.need_all(Need::Admin)?;
    Ok(Json(json!({"revs": st.db.snapshot().await?})).into_response())
}

#[derive(Deserialize, utoipa::ToSchema)]
#[serde(deny_unknown_fields)]
struct BackupBody {
    /// Absolute path on the server; must not exist, its parent must.
    dir: String,
}

#[utoipa::path(post, path = "/v1/admin/backup", tag = "admin", summary = "Back up a consistent cut of every shard into a new directory on the server.", request_body = BackupBody, responses((status = 200, description = "BACKUP.json", body = serde_json::Value)))]
async fn admin_backup(
    State(st): State<St>,
    Extension(p): Extension<Principal>,
    Body(b): Body,
) -> Result<Response> {
    p.need_all(Need::Admin)?;
    let body: BackupBody = parse(&b)?;
    let info = st.db.backup(body.dir.into()).await?;
    Ok(Json(info).into_response())
}

fn stats_json(st: &St) -> J {
    let v = st.db.view();
    let s = v.stats();
    let shards: Vec<J> = (0..usize::from(st.db.shards()))
        .map(|i| {
            let (sv, d) = (v.shard(i), st.db.durability(i).durable_rev());
            let x = sv.stats();
            json!({
                "shard": i, "rev": x.rev, "durable_rev": d, "flush_lag_revs": x.rev.saturating_sub(d),
                "keys": x.keys, "entries": x.entries, "pending": x.pending, "events": sv.events().len(),
            })
        })
        .collect();
    json!({"rev": s.rev, "keys": s.keys, "entries": s.entries, "pending": s.pending, "shards": shards})
}

#[utoipa::path(get, path = "/v1/admin/stats", tag = "admin", summary = "Counters.", responses((status = 200, description = "OK", body = serde_json::Value)))]
async fn admin_stats(State(st): State<St>, Extension(p): Extension<Principal>) -> Result<Response> {
    p.need_all(Need::Admin)?;
    Ok(Json(stats_json(&st)).into_response())
}

#[utoipa::path(get, path = "/v1/admin/info", tag = "admin", summary = "Version, uptime, layout.", responses((status = 200, description = "OK", body = serde_json::Value)))]
async fn admin_info(State(st): State<St>, Extension(p): Extension<Principal>) -> Result<Response> {
    p.need_all(Need::Admin)?;
    let mut j = stats_json(&st);
    j["server_version"] = env!("CARGO_PKG_VERSION").into();
    j["shards"] = st.db.shards().into();
    j["uptime_secs"] = st.started.elapsed().as_secs().into();
    j["tokens"] = (!st.config.load().auth.tokens.is_empty()).into();
    Ok(Json(j).into_response())
}

#[utoipa::path(get, path = "/v1/admin/config", tag = "admin", summary = "The effective config.", responses((status = 200, description = "Effective config", body = String, content_type = "application/toml")))]
async fn admin_config(
    State(st): State<St>,
    Extension(p): Extension<Principal>,
) -> Result<Response> {
    p.need_all(Need::Admin)?;
    Ok((
        [(header::CONTENT_TYPE, "application/toml")],
        st.config.load().to_toml(),
    )
        .into_response())
}
