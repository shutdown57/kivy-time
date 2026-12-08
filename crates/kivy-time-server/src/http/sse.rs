//! Server-sent event streams: plain watch and durable subscriptions.

use std::collections::VecDeque;
use std::convert::Infallible;
use std::sync::Arc;
use std::time::Duration;

use axum::Extension;
use axum::extract::State;
use axum::http::{HeaderMap, HeaderValue};
use axum::response::sse::{Event as SseEvent, KeepAlive, Sse};
use axum::response::{IntoResponse, Response};
use futures_util::stream::{self, Stream, StreamExt};
use kivy_time_core::{Cursor, Delivery, Event, Overflow};
use kivy_time_proto::Code;
use serde::Deserialize;
use serde_json::json;
use tokio::sync::OwnedSemaphorePermit;
use utoipa_axum::router::OpenApiRouter;
use utoipa_axum::routes;

use super::St;
use super::auth::{Need, Principal};
use super::problem::{ApiError, Result};
use super::routes::{Opts, P, Q, fetch_wait, filter, need_filter, need_sub};
use crate::json::Out;

pub fn routes() -> OpenApiRouter<St> {
    OpenApiRouter::new()
        .routes(routes!(watch))
        .routes(routes!(super::ws::ws))
        .routes(routes!(sub_events))
}

pub fn permit(st: &St) -> Result<OwnedSemaphorePermit> {
    if st.stopping() {
        return Err(ApiError::new(Code::Unavailable, "shutting down"));
    }
    st.streams.clone().try_acquire_owned().map_err(|_| {
        let mut e = ApiError::new(
            Code::Overloaded,
            format!(
                "too many open streams (http.max_streams = {})",
                st.http.max_streams
            ),
        );
        e.retry_after = Some(1);
        e
    })
}

fn respond<S>(st: &St, s: S) -> Response
where
    S: Stream<Item = std::result::Result<SseEvent, Infallible>> + Send + 'static,
{
    let hello = SseEvent::default()
        .retry(Duration::from_millis(st.http.sse_retry_ms))
        .comment("kivy-time");
    let s = stream::once(async move { Ok(hello) }).chain(s);
    let mut r = Sse::new(s)
        .keep_alive(
            KeepAlive::new().interval(Duration::from_secs(st.http.sse_keepalive_secs.max(1))),
        )
        .into_response();
    r.headers_mut()
        .insert("x-accel-buffering", HeaderValue::from_static("no"));
    r.headers_mut()
        .insert("cache-control", HeaderValue::from_static("no-cache"));
    r
}

fn due(out: &Out, e: &Event, id: String) -> SseEvent {
    SseEvent::default()
        .event("due")
        .id(id)
        .data(out.event(e).to_string())
}

#[derive(Deserialize, utoipa::IntoParams)]
#[into_params(parameter_in = Query)]
pub struct WatchQ {
    #[serde(default)]
    pub filter: String,
    /// Resume after this cursor (or send `Last-Event-ID`).
    pub cursor: Option<String>,
}

/// `GET /v1/watch?filter=` : `due` events (`id:` = resume cursor), `lagged`,
/// `reset` (history trimmed past the cursor: resuming from now).
#[utoipa::path(get, path = "/v1/watch", tag = "events", summary = "Watch due events (SSE).", params(("ticket" = Option<String>, Query, description = "Single-use ticket from `POST /v1/tickets`, for browsers that can't send `Authorization`"), Opts, WatchQ, ("Last-Event-ID" = Option<String>, Header, description = "Resume after this cursor")), responses((status = 200, description = "`due`, `lagged` and `reset` events", body = String, content_type = "text/event-stream")))]
async fn watch(
    State(st): State<St>,
    Extension(p): Extension<Principal>,
    Q(o): Q<Opts>,
    Q(q): Q<WatchQ>,
    h: HeaderMap,
) -> Result<Response> {
    let f = filter(&q.filter);
    need_filter(&p, Need::Read, &f)?;
    let from = h
        .get("last-event-id")
        .and_then(|v| v.to_str().ok())
        .map(str::to_owned)
        .or(q.cursor);
    let cursor: Cursor = from
        .as_deref()
        .unwrap_or("")
        .parse()
        .map_err(|e: String| ApiError::bad(format!("bad cursor: {e}")))?;
    let out = st.out(&o)?;
    let slot = permit(&st)?;
    let sub = st.db.watch(f, st.queue, Overflow::Disconnect, &cursor);
    let stop = st.stop.clone();
    let s = stream::unfold(
        (sub, cursor, stop, out, slot),
        |(mut sub, mut cur, mut stop, out, slot)| async move {
            let d = tokio::select! {
                d = sub.recv() => d?,
                _ = stop.changed() => return None,
            };
            let ev = match d {
                Delivery::Event(e) => {
                    cur.advance(&e);
                    due(&out, &e, cur.to_string())
                }
                Delivery::Lagged(n) => SseEvent::default()
                    .event("lagged")
                    .data(json!({"dropped": n}).to_string()),
                Delivery::Reset { shard } => SseEvent::default()
                    .event("reset")
                    .data(json!({"shard": shard}).to_string()),
            };
            Some((Ok(ev), (sub, cur, stop, out, slot)))
        },
    );
    Ok(respond(&st, s))
}

#[derive(Deserialize, utoipa::IntoParams)]
#[into_params(parameter_in = Query)]
struct SubQ {
    consumer: Option<String>,
}

/// `GET /v1/subs/{name}/events`: the subscription's events as `due`
/// (`id:` = event id; ack each with `POST /v1/subs/{name}/ack`).
#[utoipa::path(get, path = "/v1/subs/{name}/events", tag = "events", summary = "A subscription's events (SSE).", params(("ticket" = Option<String>, Query, description = "Single-use ticket from `POST /v1/tickets`, for browsers that can't send `Authorization`"), ("name" = String, Path, description = "Subscription name"), Opts, SubQ), responses((status = 200, description = "`due` events", body = String, content_type = "text/event-stream")))]
async fn sub_events(
    State(st): State<St>,
    Extension(p): Extension<Principal>,
    P(name): P<String>,
    Q(o): Q<Opts>,
    Q(q): Q<SubQ>,
) -> Result<Response> {
    need_sub(&st, &p, Need::Read, &name)?;
    let out = st.out(&o)?;
    let slot = permit(&st)?;
    let consumer = q.consumer.unwrap_or_else(|| "sse".into());
    let (st2, name) = (st.clone(), Arc::<str>::from(name));
    let buf: VecDeque<Arc<Event>> = VecDeque::new();
    // An error (the subscription was deleted, a shard stopped) is sent as one
    // `error` event, then the stream ends; the client reconnects if it wants.
    let s = stream::unfold((buf, slot, false), move |(mut buf, slot, failed)| {
        let (st, name, consumer, out) = (st2.clone(), name.clone(), consumer.clone(), out.clone());
        async move {
            while buf.is_empty() {
                if failed || st.stopping() {
                    return None;
                }
                match fetch_wait(&st, &name, &consumer, 100, Duration::from_secs(1)).await {
                    Ok((v, _)) => buf.extend(v),
                    Err(e) => {
                        let ev = SseEvent::default()
                            .event("error")
                            .data(e.body().to_string());
                        return Some((Ok(ev), (buf, slot, true)));
                    }
                }
            }
            let e = buf.pop_front()?;
            Some((Ok(due(&out, &e, e.id.to_string())), (buf, slot, failed)))
        }
    });
    Ok(respond(&st, s))
}
