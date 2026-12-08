//! `GET /v1/ws?filter=&cursor=`: the plain watch over a WebSocket.
//! Server → client JSON text messages: `{"type":"due","cursor","event"}`,
//! `{"type":"lagged","dropped"}`, `{"type":"reset","shard"}`. A client too
//! slow for `[events] subscriber_queue` gets `lagged`, then close 1013.

use std::time::Duration;

use axum::Extension;
use axum::extract::State;
use axum::extract::ws::{CloseFrame, Message, WebSocket, WebSocketUpgrade};
use axum::http::{HeaderMap, header};
use axum::response::Response;
use futures_util::{SinkExt, StreamExt};
use kivy_time_core::{Cursor, Delivery, Overflow};
use kivy_time_proto::Code;
use serde_json::json;

use super::St;
use super::auth::{Need, Principal};
use super::problem::{ApiError, Result};
use super::routes::{Opts, Q, filter, need_filter};
use super::sse::{WatchQ, permit};

/// `Origin` (sent by browsers) must be in `[http] allowed_origins`.
pub fn origin_ok(st: &St, h: &HeaderMap) -> bool {
    let Some(o) = h.get(header::ORIGIN).and_then(|v| v.to_str().ok()) else {
        return true;
    };
    st.http
        .allowed_origins
        .iter()
        .any(|a| a == "*" || a.eq_ignore_ascii_case(o))
}

#[utoipa::path(get, path = "/v1/ws", tag = "events", summary = "Watch due events over a WebSocket.", params(("ticket" = Option<String>, Query, description = "Single-use ticket from `POST /v1/tickets`, for browsers that can't send `Authorization`"), Opts, WatchQ), responses((status = 101, description = "WebSocket: JSON `due`, `lagged`, `reset` messages")))]
pub async fn ws(
    State(st): State<St>,
    Extension(p): Extension<Principal>,
    Q(o): Q<Opts>,
    Q(q): Q<WatchQ>,
    h: HeaderMap,
    up: WebSocketUpgrade,
) -> Result<Response> {
    if !origin_ok(&st, &h) {
        return Err(ApiError::new(
            Code::Forbidden,
            "Origin not in http.allowed_origins",
        ));
    }
    let f = filter(&q.filter);
    need_filter(&p, Need::Read, &f)?;
    let cursor: Cursor = q
        .cursor
        .as_deref()
        .unwrap_or("")
        .parse()
        .map_err(|e: String| ApiError::bad(format!("bad cursor: {e}")))?;
    let out = st.out(&o)?;
    let slot = permit(&st)?;
    let max = st.http.ws_max_message_bytes as usize;
    Ok(up
        .max_message_size(max)
        .max_frame_size(max)
        .on_upgrade(move |socket| async move {
            let sub = st.db.watch(f, st.queue, Overflow::Disconnect, &cursor);
            run(socket, sub, cursor, &st, &out).await;
            drop(slot);
        }))
}

fn close(code: u16, reason: &'static str) -> Message {
    Message::Close(Some(CloseFrame {
        code,
        reason: reason.into(),
    }))
}

async fn run(
    socket: WebSocket,
    mut sub: kivy_time_core::Subscription,
    mut cur: Cursor,
    st: &St,
    out: &crate::json::Out,
) {
    let (mut tx, mut rx) = socket.split();
    let mut ping = tokio::time::interval(Duration::from_secs(st.http.ws_ping_secs.max(1)));
    ping.tick().await;
    let mut stop = st.stop.clone();
    let mut lagged = false;
    loop {
        let msg = tokio::select! {
            d = sub.recv() => match d {
                Some(Delivery::Event(e)) => {
                    cur.advance(&e);
                    json!({"type": "due", "cursor": cur.to_string(), "event": out.event(&e)})
                }
                Some(Delivery::Lagged(n)) => {
                    lagged = true;
                    json!({"type": "lagged", "dropped": n})
                }
                Some(Delivery::Reset { shard }) => json!({"type": "reset", "shard": shard}),
                None => {
                    let _ = tx.send(if lagged { close(1013, "too slow") } else { close(1000, "end") }).await;
                    return;
                }
            },
            m = rx.next() => match m {
                // The client sends nothing but pongs and close.
                Some(Ok(Message::Close(_)) | Err(_)) | None => return,
                Some(Ok(_)) => continue,
            },
            _ = ping.tick() => {
                if tx.send(Message::Ping(Default::default())).await.is_err() {
                    return;
                }
                continue;
            }
            _ = stop.changed() => {
                let _ = tx.send(close(1001, "server shutting down")).await;
                return;
            }
        };
        if tx
            .send(Message::Text(msg.to_string().into()))
            .await
            .is_err()
        {
            return;
        }
    }
}
