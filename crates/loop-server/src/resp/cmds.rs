//! Commands: connection and compatibility commands, aliases on the key
//! space, and the `LOOP.*` commands (most go through the HTTP router
//! in-process, so they behave exactly like `/v1`).

use std::net::SocketAddr;
use std::sync::atomic::Ordering;

use axum::body::Body;
use axum::http::{Method, Request};
use loop_core::time::{Format, Nanos, TimeRange};
use loop_core::{DurabilityMode, Op, OpResult};
use loop_proto::Code;
use serde_json::{Map, Value as J, json};
use tower_service::Service;

use super::parser::W;
use super::pubsub::Subs;
use super::{CLIENTS, Server};
use crate::http::St;
use crate::http::auth::{Need, Principal};
use crate::http::problem::ApiError;
use crate::http::routes::{Opts, WriteBody, pct};
use crate::json::Out;

pub enum Flow {
    Next,
    Close,
}

/// One client connection.
pub struct Conn {
    pub srv: std::sync::Arc<Server>,
    pub v3: bool,
    pub id: u64,
    pub peer: SocketAddr,
    pub name: Option<String>,
    pub lib: (Option<String>, Option<String>),
    /// `None` until authenticated; the token goes to routed commands.
    pub who: Option<(Principal, Option<String>)>,
    /// `Tokens::generation` when `who` was last checked.
    pub tokens_gen: u64,
    pub subs: Subs,
}

pub type R<T> = Result<T, ApiError>;

/// The RESP error line for an API error (docs/resp.md, error table).
pub fn err_line(e: &ApiError) -> String {
    let p = match e.code {
        Code::NotFound => "NOTFOUND",
        Code::Conflict => "CONFLICT",
        Code::TooLarge => "TOOLARGE",
        Code::Unauthenticated => "NOAUTH",
        Code::WrongCredentials => "WRONGPASS",
        Code::Forbidden => "NOPERM",
        Code::RateLimited => "ERR rate limited:",
        Code::Overloaded => "OVERLOADED",
        Code::Unavailable => "LOADING",
        Code::Timeout => "ERR timeout:",
        Code::Internal => "ERR internal:",
        Code::InvalidArgument | Code::Unprocessable | Code::UnsupportedMedia => "ERR",
    };
    format!("{p} {}", e.detail)
}

fn syntax() -> ApiError {
    ApiError::bad("syntax error")
}

fn utf8(b: &[u8]) -> R<String> {
    String::from_utf8(b.to_vec()).map_err(|_| ApiError::bad("arguments must be UTF-8"))
}

fn upper(b: &[u8]) -> String {
    String::from_utf8_lossy(b).to_ascii_uppercase()
}

fn utc() -> Out {
    Out {
        fmt: Format::Rfc3339(None),
        tz: jiff::tz::TimeZone::UTC,
        now: Nanos::now(),
    }
}

fn wrong_args(name: &str) -> ApiError {
    ApiError::bad(format!(
        "wrong number of arguments for '{}' command",
        name.to_ascii_lowercase()
    ))
}

// ---- options ----

#[derive(Clone, Copy)]
enum Kind {
    Str,
    Int,
    Flag,
    /// Milliseconds → a duration string (`BLOCK`).
    Ms,
}

#[derive(Clone, Copy)]
enum To {
    Body,
    Query,
}

/// `OPTION` → (field, where, kind).
type Spec = [(&'static str, &'static str, To, Kind)];

const WRITE_OPTS: &Spec = &[
    ("TYPE", "type", To::Body, Kind::Str),
    ("FIRE", "fire", To::Body, Kind::Flag),
    ("HISTORY", "history", To::Body, Kind::Flag),
    ("MAXENTRIES", "max_entries", To::Body, Kind::Int),
    ("MAXAGE", "max_age", To::Body, Kind::Str),
    ("EVERY", "every", To::Body, Kind::Str),
    ("SCHEDULE", "schedule", To::Body, Kind::Str),
    ("COUNT", "count", To::Body, Kind::Int),
    ("UNTIL", "until", To::Body, Kind::Str),
    ("CATCHUP", "catch_up", To::Body, Kind::Str),
];

/// `LOOP.ADD`: the write options, `AT time` and how the key is generated.
const ADD_OPTS: &Spec = &[
    ("AT", "time", To::Body, Kind::Str),
    ("PREFIX", "prefix", To::Query, Kind::Str),
    ("KEYFORMAT", "key_format", To::Query, Kind::Str),
    ("KEYTZ", "key_tz", To::Query, Kind::Str),
    ("TYPE", "type", To::Body, Kind::Str),
    ("FIRE", "fire", To::Body, Kind::Flag),
    ("HISTORY", "history", To::Body, Kind::Flag),
    ("MAXENTRIES", "max_entries", To::Body, Kind::Int),
    ("MAXAGE", "max_age", To::Body, Kind::Str),
    ("EVERY", "every", To::Body, Kind::Str),
    ("SCHEDULE", "schedule", To::Body, Kind::Str),
    ("COUNT", "count", To::Body, Kind::Int),
    ("UNTIL", "until", To::Body, Kind::Str),
    ("CATCHUP", "catch_up", To::Body, Kind::Str),
];

/// Whether `a` names a write option, so a `[time]` before it was left out.
fn is_write_opt(a: &[u8]) -> bool {
    let n = upper(a);
    matches!(n.as_str(), "VALUE" | "TZ" | "TIMEFORMAT" | "DURABILITY")
        || WRITE_OPTS.iter().any(|s| s.0 == n)
}

/// Parsed options: body fields, query parameters, and `VALUE` raw bytes.
#[derive(Default)]
struct Parsed {
    body: Map<String, J>,
    query: Vec<(String, String)>,
    value: Option<Vec<u8>>,
}

impl Parsed {
    fn opts(&self) -> Opts {
        let q = |k: &str| {
            self.query
                .iter()
                .find(|(n, _)| n == k)
                .map(|(_, v)| v.clone())
        };
        Opts {
            time_format: q("time_format"),
            tz: q("tz"),
            durability: q("durability"),
        }
    }
}

/// Options after the positional arguments. Every command takes `TZ`,
/// `TIMEFORMAT` and `DURABILITY`; `VALUE` only where `value` is set.
fn options(args: &[Vec<u8>], spec: &Spec, value: bool) -> R<Parsed> {
    let mut p = Parsed::default();
    let mut it = args.iter();
    while let Some(a) = it.next() {
        let name = upper(a);
        let mut next = || it.next().ok_or_else(syntax);
        match name.as_str() {
            "VALUE" if value => p.value = Some(next()?.clone()),
            "TZ" => p.query.push(("tz".into(), utf8(next()?)?)),
            "TIMEFORMAT" => p.query.push(("time_format".into(), utf8(next()?)?)),
            "DURABILITY" => p.query.push(("durability".into(), utf8(next()?)?)),
            _ => {
                let &(_, field, to, kind) = spec.iter().find(|s| s.0 == name).ok_or_else(syntax)?;
                let v = match kind {
                    Kind::Flag => J::Bool(true),
                    Kind::Str => J::String(utf8(next()?)?),
                    Kind::Int => J::from(
                        utf8(next()?)?
                            .parse::<i64>()
                            .map_err(|_| ApiError::bad(format!("{name}: not an integer")))?,
                    ),
                    Kind::Ms => J::String(format!(
                        "{}ms",
                        utf8(next()?)?
                            .parse::<u64>()
                            .map_err(|_| ApiError::bad(format!(
                                "{name}: not a number of milliseconds"
                            )))?
                    )),
                };
                match to {
                    To::Body => drop(p.body.insert(field.into(), v)),
                    To::Query => p.query.push((
                        field.into(),
                        v.as_str().map_or_else(|| v.to_string(), str::to_owned),
                    )),
                }
            }
        }
    }
    Ok(p)
}

/// A RESP string value as the JSON the write body takes, per `TYPE`.
fn value_json(raw: &[u8], ty: Option<&str>) -> R<J> {
    let text = || utf8(raw);
    let bad = |t: &str| ApiError::bad(format!("VALUE is not a valid {t}"));
    Ok(match ty {
        None | Some("string") => J::String(text()?),
        Some("int") => J::from(text()?.parse::<i64>().map_err(|_| bad("int"))?),
        Some("float") => J::from(text()?.parse::<f64>().map_err(|_| bad("float"))?),
        Some("bool") => J::Bool(match text()?.to_ascii_lowercase().as_str() {
            "true" | "1" => true,
            "false" | "0" => false,
            _ => return Err(bad("bool")),
        }),
        Some("json") => serde_json::from_str(&text()?).map_err(|_| bad("json"))?,
        Some("bytes") => J::String(crate::json::hex(raw)),
        Some(_) => J::Null, // parse_value names the bad type
    })
}

/// `key [time] [VALUE v] [TYPE t] ...` → the HTTP write body. Without a
/// time (the next argument is an option, or there is none) it is now.
fn write_body(args: &[Vec<u8>], name: &str) -> R<(String, Parsed)> {
    let [key, rest @ ..] = args else {
        return Err(wrong_args(name));
    };
    let (time, rest) = match rest {
        [t, r @ ..] if !is_write_opt(t) => (Some(t), r),
        _ => (None, rest),
    };
    let mut p = options(rest, WRITE_OPTS, true)?;
    if let Some(t) = time {
        p.body.insert("time".into(), J::String(utf8(t)?));
    }
    take_value(&mut p)?;
    Ok((utf8(key)?, p))
}

/// Moves `VALUE` into the body as the JSON its `TYPE` calls for.
fn take_value(p: &mut Parsed) -> R<()> {
    if let Some(v) = p.value.take() {
        let ty = p.body.get("type").and_then(J::as_str).map(str::to_owned);
        p.body
            .insert("value".into(), value_json(&v, ty.as_deref())?);
    }
    Ok(())
}

/// The `WriteBody` that `batchable` builds for `LOOP.SET args...` (no auth,
/// no store): the RESP→body step alone, for `benches/json.rs`.
#[doc(hidden)]
pub fn resp_write(args: &[Vec<u8>]) -> R<WriteBody> {
    let (_, parsed) = write_body(args, "LOOP.SET")?;
    serde_json::from_value(J::Object(parsed.body)).map_err(|e| ApiError::bad(e.to_string()))
}

// ---- pipelined writes ----

/// What a batchable write turned into, before submitting.
pub struct Pending {
    pub op: R<Op>,
    pub durability: DurabilityMode,
    /// `SET`: reply `+OK` instead of the result map.
    pub plain: bool,
}

/// `LOOP.SET`, `LOOP.APPEND` and `SET` are collected and submitted together;
/// `None` for every other command (and before authentication).
pub fn batchable(c: &Conn, args: &[Vec<u8>]) -> Option<Pending> {
    let name = upper(&args[0]);
    let (append, plain) = match name.as_str() {
        "LOOP.SET" => (false, false),
        "LOOP.APPEND" => (true, false),
        "SET" => (false, true),
        _ => return None,
    };
    let (p, _) = c.who.as_ref()?;
    if c.subs.active() && !c.v3 {
        return None; // refused by `run`
    }
    let st = &c.srv.st;
    let mut durability = st.durability;
    let op = (|| {
        let (key, parsed) = if plain {
            match &args[1..] {
                [k, t] => {
                    let mut pp = Parsed::default();
                    pp.body.insert("time".into(), J::String(utf8(t)?));
                    (utf8(k)?, pp)
                }
                _ => {
                    return Err(ApiError::bad(
                        "SET takes key and time only (the value is the time; see LOOP.SET)",
                    ));
                }
            }
        } else {
            write_body(&args[1..], &name)?
        };
        p.need(Need::Write, &key)?;
        let o = parsed.opts();
        durability = st.durability(&o)?;
        let w: WriteBody = serde_json::from_value(J::Object(parsed.body))
            .map_err(|e| ApiError::bad(e.to_string()))?;
        st.write_op(&o, key.as_str().into(), w, append)
    })();
    Some(Pending {
        op,
        durability,
        plain,
    })
}

/// Submits `batch` as one call and writes each reply in order.
pub async fn flush(st: &St, batch: &mut Vec<Pending>, w: &mut W) {
    if batch.is_empty() {
        return;
    }
    let d = batch[0].durability;
    let mut ops = Vec::new();
    let items: Vec<(R<()>, bool)> = batch
        .drain(..)
        .map(|p| match p.op {
            Ok(op) => {
                ops.push(op);
                (Ok(()), p.plain)
            }
            Err(e) => (Err(e), p.plain),
        })
        .collect();
    let mut results = st.db.submit(ops, d).await.into_iter();
    for (it, plain) in items {
        match it.and_then(|()| results.next().expect("one per op").map_err(ApiError::from)) {
            Ok(_) if plain => w.ok(),
            Ok(r) => w.result(&r),
            Err(e) => w.err(&err_line(&e)),
        }
    }
}

// ---- routed LOOP.* commands ----

#[derive(Clone, Copy)]
enum Pos {
    /// Fills the next `{}` in the path.
    Path,
    Body(&'static str),
    Query(&'static str),
    /// Optional, last.
    QueryOpt(&'static str),
    /// Every remaining argument, as a JSON array.
    BodyRest(&'static str),
}

#[derive(Clone, Copy, PartialEq)]
enum Reply {
    Json,
    /// 204 → 1, 404 → 0 (like `DEL`).
    Count,
}

struct Routed {
    name: &'static str,
    method: Method,
    path: &'static str,
    pos: &'static [Pos],
    opts: &'static Spec,
    reply: Reply,
}

const PAGE: &Spec = &[
    ("LIMIT", "limit", To::Query, Kind::Str),
    ("CURSOR", "cursor", To::Query, Kind::Str),
];

macro_rules! routed {
    ($name:literal, $m:ident, $path:literal, [$($p:expr),*], $opts:expr, $reply:ident) => {
        Routed { name: $name, method: Method::$m, path: $path, pos: &[$($p),*], opts: $opts, reply: Reply::$reply }
    };
}

const ROUTED: &[Routed] = &[
    routed!("LOOP.GET", GET, "/v1/keys/{}", [Pos::Path], &[], Json),
    routed!(
        "LOOP.HISTORY",
        GET,
        "/v1/keys/{}/entries",
        [Pos::Path],
        &[
            ("FROM", "from", To::Query, Kind::Str),
            ("TO", "to", To::Query, Kind::Str),
            ("LIMIT", "limit", To::Query, Kind::Str),
            ("CURSOR", "cursor", To::Query, Kind::Str),
            ("REV", "reverse", To::Query, Kind::Flag)
        ],
        Json
    ),
    routed!("LOOP.DEL", DELETE, "/v1/keys/{}", [Pos::Path], &[], Count),
    routed!(
        "LOOP.DEFER",
        POST,
        "/v1/keys/{}/defer",
        [Pos::Path, Pos::Body("to")],
        &[],
        Json
    ),
    routed!("LOOP.AT", GET, "/v1/at", [Pos::Query("t")], PAGE, Json),
    routed!(
        "LOOP.RANGE",
        GET,
        "/v1/range",
        [Pos::Query("from"), Pos::Query("to")],
        PAGE,
        Json
    ),
    routed!(
        "LOOP.NEXT",
        GET,
        "/v1/next",
        [Pos::QueryOpt("n")],
        &[],
        Json
    ),
    routed!(
        "LOOP.KEYS",
        GET,
        "/v1/keys",
        [Pos::QueryOpt("prefix")],
        PAGE,
        Json
    ),
    routed!(
        "LOOP.CONVERT",
        GET,
        "/v1/time/convert",
        [Pos::Query("t")],
        &[("FORMAT", "format", To::Query, Kind::Str)],
        Json
    ),
    routed!(
        "LOOP.SUB.CREATE",
        POST,
        "/v1/subs",
        [Pos::Body("name")],
        &[
            ("FILTER", "filter", To::Body, Kind::Str),
            ("ACKWAIT", "ack_wait", To::Body, Kind::Str),
            ("MAXDELIVERIES", "max_deliveries", To::Body, Kind::Int),
            ("MAXINFLIGHT", "max_inflight", To::Body, Kind::Int),
            ("ORDERED", "ordered_per_key", To::Body, Kind::Flag),
            ("DELIVER", "deliver", To::Body, Kind::Str)
        ],
        Json
    ),
    routed!(
        "LOOP.SUB.READ",
        POST,
        "/v1/subs/{}/read",
        [Pos::Path],
        &[
            ("CONSUMER", "consumer", To::Body, Kind::Str),
            ("COUNT", "max", To::Body, Kind::Int),
            ("BLOCK", "wait", To::Body, Kind::Ms)
        ],
        Json
    ),
    routed!("LOOP.SUB.INFO", GET, "/v1/subs/{}", [Pos::Path], &[], Json),
    routed!("LOOP.SUB.LIST", GET, "/v1/subs", [], &[], Json),
    routed!(
        "LOOP.SUB.DEL",
        DELETE,
        "/v1/subs/{}",
        [Pos::Path],
        &[],
        Count
    ),
    routed!(
        "LOOP.ACK",
        POST,
        "/v1/subs/{}/ack",
        [Pos::Path, Pos::BodyRest("ids")],
        &[],
        Json
    ),
    routed!(
        "LOOP.NACK",
        POST,
        "/v1/subs/{}/nack",
        [Pos::Path, Pos::Body("id")],
        &[("DELAY", "delay", To::Body, Kind::Str)],
        Json
    ),
    routed!(
        "LOOP.CLAIM",
        POST,
        "/v1/subs/{}/claim",
        [Pos::Path, Pos::Body("consumer"), Pos::Body("min_idle")],
        &[("COUNT", "max", To::Body, Kind::Int)],
        Json
    ),
    routed!(
        "LOOP.SUB.DLQ",
        GET,
        "/v1/subs/{}/dlq",
        [Pos::Path],
        &[],
        Json
    ),
];

/// Every command name, for `COMMAND`.
pub const NAMES: &[&str] = &[
    "PING",
    "ECHO",
    "QUIT",
    "HELLO",
    "AUTH",
    "CLIENT",
    "RESET",
    "SELECT",
    "INFO",
    "COMMAND",
    "CONFIG",
    "DBSIZE",
    "TIME",
    "GET",
    "SET",
    "DEL",
    "EXISTS",
    "TYPE",
    "KEYS",
    "SCAN",
    "ZADD",
    "ZREM",
    "ZSCORE",
    "ZCARD",
    "ZRANGEBYSCORE",
    "ZRANGE",
    "SUBSCRIBE",
    "UNSUBSCRIBE",
    "PSUBSCRIBE",
    "PUNSUBSCRIBE",
    "LOOP.SET",
    "LOOP.APPEND",
    "LOOP.CAS",
    "LOOP.ADD",
    "LOOP.GET",
    "LOOP.HISTORY",
    "LOOP.DEL",
    "LOOP.DEFER",
    "LOOP.AT",
    "LOOP.RANGE",
    "LOOP.NEXT",
    "LOOP.KEYS",
    "LOOP.CONVERT",
    "LOOP.SUB.CREATE",
    "LOOP.SUB.READ",
    "LOOP.SUB.INFO",
    "LOOP.SUB.LIST",
    "LOOP.SUB.DEL",
    "LOOP.ACK",
    "LOOP.NACK",
    "LOOP.CLAIM",
    "LOOP.SUB.DLQ",
];

impl Conn {
    /// Calls the HTTP API in-process with the connection's token.
    async fn call(
        &self,
        method: Method,
        path: &str,
        query: &[(String, String)],
        body: Option<J>,
        headers: &[(&str, String)],
    ) -> R<Option<J>> {
        let mut uri = path.to_owned();
        for (i, (k, v)) in query.iter().enumerate() {
            uri.push(if i == 0 { '?' } else { '&' });
            uri.push_str(&format!("{k}={}", pct(v)));
        }
        let mut b = Request::builder().method(method).uri(uri);
        if let Some((_, Some(t))) = &self.who {
            b = b.header("authorization", format!("Bearer {t}"));
        }
        for (k, v) in headers {
            b = b.header(*k, v);
        }
        let req = match body {
            Some(j) => b
                .header("content-type", "application/json")
                .body(Body::from(j.to_string())),
            None => b.body(Body::empty()),
        }
        .map_err(|e| ApiError::new(Code::Internal, e.to_string()))?;
        let resp = self
            .srv
            .router
            .clone()
            .call(req)
            .await
            .map_err(|e| ApiError::new(Code::Internal, e.to_string()))?;
        let status = resp.status();
        let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .map_err(|e| ApiError::new(Code::Internal, e.to_string()))?;
        let j: Option<J> = serde_json::from_slice(&bytes).ok();
        if status.is_success() {
            return Ok(j);
        }
        let j = j.unwrap_or_default();
        let name = j["code"].as_str().unwrap_or("INTERNAL");
        let code = (1..=14)
            .map(Code::from_u16)
            .find(|c| c.name() == name)
            .unwrap_or(Code::Internal);
        Err(ApiError::new(
            code,
            j["detail"].as_str().unwrap_or("").to_owned(),
        ))
    }

    async fn routed(&self, r: &Routed, args: &[Vec<u8>], w: &mut W) -> R<()> {
        let mut path = r.path.to_owned();
        let (mut body, mut query) = (Map::new(), Vec::new());
        let mut i = 0;
        for p in r.pos {
            let arg = args.get(i);
            match (p, arg) {
                (Pos::QueryOpt(_), None) => {}
                (Pos::BodyRest(f), _) => {
                    let rest: Vec<J> = args[i..]
                        .iter()
                        .map(|a| utf8(a).map(J::String))
                        .collect::<R<_>>()?;
                    if rest.is_empty() {
                        return Err(wrong_args(r.name));
                    }
                    body.insert((*f).into(), J::Array(rest));
                    i = args.len();
                    continue;
                }
                (_, None) => return Err(wrong_args(r.name)),
                (Pos::Path, Some(a)) => path = path.replacen("{}", &pct(&utf8(a)?), 1),
                (Pos::Body(f), Some(a)) => drop(body.insert((*f).into(), J::String(utf8(a)?))),
                (Pos::Query(f) | Pos::QueryOpt(f), Some(a)) => query.push(((*f).into(), utf8(a)?)),
            }
            i += 1;
        }
        let mut p = options(&args[i.min(args.len())..], r.opts, false)?;
        body.append(&mut p.body);
        query.append(&mut p.query);
        let body =
            (r.method != Method::GET && r.method != Method::DELETE).then_some(J::Object(body));
        match (
            self.call(r.method.clone(), &path, &query, body, &[]).await,
            r.reply,
        ) {
            (Ok(_), Reply::Count) => w.int(1),
            (Err(e), Reply::Count) if e.code == Code::NotFound => w.int(0),
            (Ok(j), Reply::Json) => w.json(&j.unwrap_or(J::Null)),
            (Err(e), _) => return Err(e),
        }
        Ok(())
    }

    /// `LOOP.ADD [AT t] [PREFIX p] [KEYFORMAT f] [KEYTZ z] [write options]`:
    /// a write under a key generated from its time (`POST /v1/keys`).
    async fn add(&self, args: &[Vec<u8>], w: &mut W) -> R<()> {
        let mut p = options(args, ADD_OPTS, true)?;
        take_value(&mut p)?;
        let j = self
            .call(
                Method::POST,
                "/v1/keys",
                &p.query,
                Some(J::Object(p.body)),
                &[],
            )
            .await?;
        w.json(&j.unwrap_or(J::Null));
        Ok(())
    }

    /// `LOOP.CAS key mod_rev [time] [write options]`: `mod_rev` 0 = create only.
    async fn cas(&self, args: &[Vec<u8>], w: &mut W) -> R<()> {
        let [key, rev, rest @ ..] = args else {
            return Err(wrong_args("LOOP.CAS"));
        };
        let rev: u64 = utf8(rev)?
            .parse()
            .map_err(|_| ApiError::bad("mod_rev: not a number"))?;
        let mut a = vec![key.clone()];
        a.extend_from_slice(rest);
        let (key, p) = write_body(&a, "LOOP.CAS")?;
        let h = if rev == 0 {
            ("if-none-match", "*".to_owned())
        } else {
            ("if-match", format!("\"{rev}\""))
        };
        let j = self
            .call(
                Method::PUT,
                &format!("/v1/keys/{}", pct(&key)),
                &p.query,
                Some(J::Object(p.body)),
                &[h],
            )
            .await?;
        w.json(&j.unwrap_or(J::Null));
        Ok(())
    }

    /// `LOOP.SUB.DLQ name [REPLAY|PURGE id...]`.
    async fn dlq(&self, args: &[Vec<u8>], w: &mut W) -> R<()> {
        let [name, action, ids @ ..] = args else {
            let r = ROUTED
                .iter()
                .find(|r| r.name == "LOOP.SUB.DLQ")
                .expect("listed");
            return self.routed(r, args, w).await;
        };
        let ids: Vec<J> = ids
            .iter()
            .map(|a| utf8(a).map(J::String))
            .collect::<R<_>>()?;
        let body = json!({"action": utf8(action)?.to_ascii_lowercase(), "ids": ids});
        let j = self
            .call(
                Method::POST,
                &format!("/v1/subs/{}/dlq", pct(&utf8(name)?)),
                &[],
                Some(body),
                &[],
            )
            .await?;
        w.json(&j.unwrap_or(J::Null));
        Ok(())
    }

    fn principal(&self) -> R<&Principal> {
        self.who
            .as_ref()
            .map(|w| &w.0)
            .ok_or_else(|| ApiError::new(Code::Unauthenticated, "Authentication required."))
    }

    /// After a reload changed the tokens, checks this connection's login
    /// again: a removed token (or tokens added while it was anonymous) loses
    /// access, and its pub/sub subscriptions end.
    pub fn refresh(&mut self) {
        let tokens = &self.srv.st.tokens;
        let g = tokens.generation();
        if g == self.tokens_gen {
            return;
        }
        self.tokens_gen = g;
        let Some((_, tok)) = self.who.take() else {
            return;
        };
        let header = tok.as_ref().map(|t| format!("Bearer {t}"));
        match tokens.check(header.as_deref()) {
            Ok(p) => self.who = Some((p, tok)),
            Err(_) => self.subs.clear(),
        }
    }

    /// `AUTH [user] token`: the user name is ignored; the token decides.
    fn auth(&mut self, token: &[u8]) -> R<()> {
        let t = utf8(token)?;
        let p = self
            .srv
            .st
            .tokens
            .check(Some(&format!("Bearer {t}")))
            .map_err(|e| match e.code {
                Code::RateLimited => e,
                _ => ApiError::new(
                    Code::WrongCredentials,
                    "invalid username-password pair or user is disabled.",
                ),
            })?;
        self.who = Some((p, Some(t)));
        self.tokens_gen = self.srv.st.tokens.generation();
        Ok(())
    }
}

/// Keys the caller may read (`DBSIZE`, `ZCARD`, `INFO` keyspace).
// ponytail: a scoped token counts by listing its prefixes; keep a per-prefix
// counter if scoped tokens over millions of keys call this often.
fn visible_keys(st: &St, p: &Principal) -> i64 {
    let v = st.db.view();
    let n = match p.read_prefixes() {
        None => v.stats().keys,
        Some(ps) => ps
            .iter()
            .map(|pre| v.keys(pre, None, usize::MAX).items.len())
            .sum(),
    };
    i64::try_from(n).unwrap_or(i64::MAX)
}

// ---- dispatch ----

/// Runs one command (not a batched write), writing its reply.
pub async fn run(c: &mut Conn, args: Vec<Vec<u8>>, w: &mut W) -> Flow {
    let name = upper(&args[0]);
    match dispatch(c, &name, &args[1..], w).await {
        Ok(f) => f,
        Err(e) => {
            w.err(&err_line(&e));
            Flow::Next
        }
    }
}

const SUBSCRIBED_OK: &[&str] = &[
    "SUBSCRIBE",
    "UNSUBSCRIBE",
    "PSUBSCRIBE",
    "PUNSUBSCRIBE",
    "PING",
    "QUIT",
    "RESET",
];

#[allow(clippy::too_many_lines)] // a flat command table
async fn dispatch(c: &mut Conn, name: &str, a: &[Vec<u8>], w: &mut W) -> R<Flow> {
    if c.who.is_none() && !matches!(name, "HELLO" | "AUTH" | "QUIT" | "RESET") {
        return Err(ApiError::new(
            Code::Unauthenticated,
            "Authentication required.",
        ));
    }
    if c.subs.active() && !c.v3 && !SUBSCRIBED_OK.contains(&name) {
        return Err(ApiError::bad(format!(
            "Can't execute '{}': only (P)SUBSCRIBE / (P)UNSUBSCRIBE / PING / QUIT / RESET are allowed in this context",
            name.to_ascii_lowercase()
        )));
    }
    let st = c.srv.st.clone();
    match name {
        "PING" => match (a, c.subs.active() && !c.v3) {
            ([], false) => w.simple("PONG"),
            ([m], false) => w.bulk(m),
            ([] | [_], true) => {
                w.arr(2);
                w.bulk(b"pong");
                w.bulk(a.first().map_or(&b""[..], |m| m));
            }
            _ => return Err(wrong_args(name)),
        },
        "ECHO" => match a {
            [m] => w.bulk(m),
            _ => return Err(wrong_args(name)),
        },
        "QUIT" => {
            w.ok();
            return Ok(Flow::Close);
        }
        "HELLO" => {
            let mut it = a.iter();
            let mut v3 = c.v3;
            if let Some(v) = it.next() {
                match &v[..] {
                    b"2" => v3 = false,
                    b"3" => v3 = true,
                    _ => {
                        w.err("NOPROTO unsupported protocol version");
                        return Ok(Flow::Next);
                    }
                }
            }
            while let Some(o) = it.next() {
                match upper(o).as_str() {
                    "AUTH" => {
                        let (_user, pass) =
                            (it.next().ok_or_else(syntax)?, it.next().ok_or_else(syntax)?);
                        c.auth(pass)?;
                    }
                    "SETNAME" => c.name = Some(utf8(it.next().ok_or_else(syntax)?)?),
                    _ => return Err(syntax()),
                }
            }
            if c.who.is_none() {
                return Err(ApiError::new(
                    Code::Unauthenticated,
                    "HELLO must be called with the client already authenticated, otherwise the HELLO <proto> AUTH <user> <pass> option can be used to authenticate the client and select the RESP protocol version at the same time",
                ));
            }
            c.v3 = v3;
            w.v3 = v3;
            w.map(7);
            w.bulk(b"server");
            w.bulk(b"loop");
            w.bulk(b"version");
            w.bulk(env!("CARGO_PKG_VERSION").as_bytes());
            w.bulk(b"proto");
            w.int(if c.v3 { 3 } else { 2 });
            w.bulk(b"id");
            w.int(i64::try_from(c.id).unwrap_or(i64::MAX));
            w.bulk(b"mode");
            w.bulk(b"standalone");
            w.bulk(b"role");
            w.bulk(b"master");
            w.bulk(b"modules");
            w.arr(0);
        }
        "AUTH" => match a {
            [t] | [_, t] => {
                c.auth(t)?;
                w.ok();
            }
            _ => return Err(wrong_args(name)),
        },
        "CLIENT" => {
            let sub = a.first().map(|s| upper(s)).unwrap_or_default();
            match (sub.as_str(), &a[a.len().min(1)..]) {
                ("SETINFO", [k, v]) => {
                    match upper(k).as_str() {
                        "LIB-NAME" => c.lib.0 = Some(utf8(v)?),
                        "LIB-VER" => c.lib.1 = Some(utf8(v)?),
                        _ => return Err(ApiError::bad("Unrecognized option")),
                    }
                    w.ok();
                }
                ("SETNAME", [n]) => {
                    c.name = (!n.is_empty()).then(|| utf8(n)).transpose()?;
                    w.ok();
                }
                ("GETNAME", []) => match &c.name {
                    Some(n) => w.bulk(n.as_bytes()),
                    None => w.null(),
                },
                ("ID", []) => w.int(i64::try_from(c.id).unwrap_or(i64::MAX)),
                ("INFO", []) => {
                    let s = format!(
                        "id={} addr={} name={} resp={} sub={} lib-name={} lib-ver={}\n",
                        c.id,
                        c.peer,
                        c.name.as_deref().unwrap_or(""),
                        if c.v3 { 3 } else { 2 },
                        c.subs.count(),
                        c.lib.0.as_deref().unwrap_or(""),
                        c.lib.1.as_deref().unwrap_or("")
                    );
                    w.bulk(s.as_bytes());
                }
                _ => {
                    return Err(ApiError::bad(format!(
                        "unknown subcommand '{}' for CLIENT",
                        sub.to_ascii_lowercase()
                    )));
                }
            }
        }
        "RESET" => {
            c.subs.clear();
            c.v3 = false;
            w.v3 = false;
            c.name = None;
            c.who = st.tokens.check(None).ok().map(|p| (p, None));
            c.tokens_gen = st.tokens.generation();
            w.simple("RESET");
        }
        "SELECT" => match a {
            [b] if &b[..] == b"0" => w.ok(),
            [_] => return Err(ApiError::bad("DB index is out of range")),
            _ => return Err(wrong_args(name)),
        },
        "INFO" => {
            let keys = visible_keys(&st, c.principal()?);
            let up = st.started.elapsed().as_secs();
            let text = format!(
                "# Server\r\nredis_version:7.4.0\r\nloop_version:{}\r\nredis_mode:standalone\r\nuptime_in_seconds:{up}\r\n\r\n# Clients\r\nconnected_clients:{}\r\n\r\n# Memory\r\nused_memory:0\r\n\r\n# Persistence\r\nloading:0\r\n\r\n# Keyspace\r\ndb0:keys={},expires=0\r\n",
                env!("CARGO_PKG_VERSION"),
                CLIENTS.load(Ordering::Relaxed),
                keys
            );
            w.bulk(text.as_bytes());
        }
        "COMMAND" => {
            let sub = a.first().map(|s| upper(s));
            match sub.as_deref() {
                None => {
                    w.arr(NAMES.len());
                    NAMES.iter().for_each(|n| command_info(w, n));
                }
                Some("COUNT") => w.int(i64::try_from(NAMES.len()).unwrap_or(0)),
                Some("LIST") => {
                    w.arr(NAMES.len());
                    NAMES
                        .iter()
                        .for_each(|n| w.bulk(n.to_ascii_lowercase().as_bytes()));
                }
                // No docs: clients (redis-cli) fall back to plain completion.
                Some("DOCS") => w.map(0),
                Some("INFO") => {
                    w.arr(a.len() - 1);
                    for n in &a[1..] {
                        let n = upper(n);
                        if NAMES.contains(&n.as_str()) {
                            command_info(w, &n);
                        } else {
                            w.null();
                        }
                    }
                }
                Some(s) => {
                    return Err(ApiError::bad(format!(
                        "unknown subcommand '{}' for COMMAND",
                        s.to_ascii_lowercase()
                    )));
                }
            }
        }
        "CONFIG" => match a.first().map(|s| upper(s)).as_deref() {
            Some("GET") => w.map(0),
            _ => {
                return Err(ApiError::bad(
                    "CONFIG supports GET only (and returns nothing): loop is configured with its own config file",
                ));
            }
        },
        "DBSIZE" => w.int(visible_keys(&st, c.principal()?)),
        "TIME" => {
            let now = Nanos::now().0;
            w.arr(2);
            w.bulk(now.div_euclid(1_000_000_000).to_string().as_bytes());
            w.bulk(
                (now.rem_euclid(1_000_000_000) / 1000)
                    .to_string()
                    .as_bytes(),
            );
        }
        "SUBSCRIBE" | "PSUBSCRIBE" => {
            if a.is_empty() {
                return Err(wrong_args(name));
            }
            let p = c.principal()?.clone();
            for ch in a {
                let ch = utf8(ch)?;
                c.subs.subscribe(&st, &p, name == "PSUBSCRIBE", &ch)?;
                w.push(3);
                w.bulk(name.to_ascii_lowercase().as_bytes());
                w.bulk(ch.as_bytes());
                w.int(i64::try_from(c.subs.count()).unwrap_or(0));
            }
        }
        "UNSUBSCRIBE" | "PUNSUBSCRIBE" => {
            let pattern = name == "PUNSUBSCRIBE";
            let names: Vec<String> = if a.is_empty() {
                c.subs.names(pattern)
            } else {
                a.iter().map(|x| utf8(x)).collect::<R<_>>()?
            };
            let kind = name.to_ascii_lowercase();
            if names.is_empty() {
                w.push(3);
                w.bulk(kind.as_bytes());
                w.null();
                w.int(i64::try_from(c.subs.count()).unwrap_or(0));
            }
            for n in names {
                c.subs.unsubscribe(pattern, &n);
                w.push(3);
                w.bulk(kind.as_bytes());
                w.bulk(n.as_bytes());
                w.int(i64::try_from(c.subs.count()).unwrap_or(0));
            }
        }
        "LOOP.SET" | "LOOP.APPEND" | "SET" => {
            // Batched by the connection; here only when refused there.
            let mut b: Vec<Pending> = batchable(
                c,
                &[name.as_bytes().to_vec()]
                    .into_iter()
                    .chain(a.iter().cloned())
                    .collect::<Vec<_>>(),
            )
            .into_iter()
            .collect();
            flush(&st, &mut b, w).await;
        }
        "LOOP.CAS" => c.cas(a, w).await?,
        "LOOP.ADD" => c.add(a, w).await?,
        "LOOP.SUB.DLQ" => c.dlq(a, w).await?,
        _ if name.starts_with("LOOP.") => {
            let r = ROUTED
                .iter()
                .find(|r| r.name == name)
                .ok_or_else(|| unknown(name, a))?;
            c.routed(r, a, w).await?;
        }
        _ => compat(c, name, a, w).await?,
    }
    Ok(Flow::Next)
}

fn unknown(name: &str, a: &[Vec<u8>]) -> ApiError {
    let args: Vec<String> = a
        .iter()
        .take(5)
        .map(|x| format!("'{}'", String::from_utf8_lossy(x)))
        .collect();
    ApiError::bad(format!(
        "unknown command '{}', with args beginning with: {}",
        name.to_ascii_lowercase(),
        args.join(" ")
    ))
}

fn command_info(w: &mut W, name: &str) {
    // [name, arity, flags, first key, last key, step]: arity -1 = variable.
    w.arr(6);
    w.bulk(name.to_ascii_lowercase().as_bytes());
    w.int(-1);
    w.arr(0);
    let keyed = !matches!(
        name,
        "PING"
            | "ECHO"
            | "QUIT"
            | "HELLO"
            | "AUTH"
            | "CLIENT"
            | "RESET"
            | "SELECT"
            | "INFO"
            | "COMMAND"
            | "CONFIG"
            | "DBSIZE"
            | "TIME"
            | "KEYS"
            | "SCAN"
            | "SUBSCRIBE"
            | "UNSUBSCRIBE"
            | "PSUBSCRIBE"
            | "PUNSUBSCRIBE"
    );
    w.int(i64::from(keyed));
    w.int(i64::from(keyed));
    w.int(i64::from(keyed));
}

// ---- Redis aliases: the value of a key is its time ----

/// Redis `KEYS` / `SCAN` glob: `*`, `?`, `\x`.
fn glob(p: &[u8], s: &[u8]) -> bool {
    match (p.first(), s.first()) {
        (None, None) => true,
        (Some(b'*'), _) => glob(&p[1..], s) || (!s.is_empty() && glob(p, &s[1..])),
        (Some(b'?'), Some(_)) => glob(&p[1..], &s[1..]),
        (Some(b'\\'), Some(c)) if p.get(1) == Some(c) => glob(&p[2..], &s[1..]),
        (Some(a), Some(b)) if a == b && *a != b'\\' => glob(&p[1..], &s[1..]),
        _ => false,
    }
}

/// The literal start of a glob, for the key-range scan.
fn glob_prefix(p: &str) -> &str {
    &p[..p.find(['*', '?', '[', '\\']).unwrap_or(p.len())]
}

/// `"-inf"`, `"+inf"`, `"(123"` (exclusive), `"123"` → nanoseconds.
fn score(s: &[u8], low: bool) -> R<i64> {
    let s = String::from_utf8_lossy(s);
    let (excl, n) = s.strip_prefix('(').map_or((false, &*s), |n| (true, n));
    let v = match n {
        "-inf" => i64::MIN,
        "+inf" | "inf" => i64::MAX,
        _ => n
            .parse::<i64>()
            .map_err(|_| ApiError::bad("min or max is not an integer (scores are nanoseconds)"))?,
    };
    Ok(if excl {
        if low {
            v.saturating_add(1)
        } else {
            v.saturating_sub(1)
        }
    } else {
        v
    })
}

fn zset(k: &[u8]) -> R<()> {
    match k {
        b"loop:due" | b"loop:time" => Ok(()),
        _ => Err(ApiError::bad(
            "the only sorted sets are loop:due and loop:time (keys scored by time in nanoseconds)",
        )),
    }
}

#[allow(clippy::too_many_lines)] // a flat command table
async fn compat(c: &mut Conn, name: &str, a: &[Vec<u8>], w: &mut W) -> R<()> {
    let st = c.srv.st.clone();
    let p = c.principal()?.clone();
    let view = st.db.view();
    let read = |k: &str| p.need(Need::Read, k);
    match name {
        "GET" => {
            let [k] = a else { return Err(wrong_args(name)) };
            let k = utf8(k)?;
            read(&k)?;
            match view.get(&k) {
                Some(ke) => w.bulk(
                    utc()
                        .time(ke.latest().time)
                        .as_str()
                        .unwrap_or_default()
                        .as_bytes(),
                ),
                None => w.null(),
            }
        }
        "EXISTS" => {
            if a.is_empty() {
                return Err(wrong_args(name));
            }
            let mut n = 0;
            for k in a {
                let k = utf8(k)?;
                read(&k)?;
                n += i64::from(view.get(&k).is_some());
            }
            w.int(n);
        }
        "TYPE" => {
            let [k] = a else { return Err(wrong_args(name)) };
            let k = utf8(k)?;
            read(&k)?;
            w.simple(if view.get(&k).is_some() {
                "string"
            } else {
                "none"
            });
        }
        "DEL" | "ZREM" => {
            let keys = if name == "ZREM" {
                let [z, rest @ ..] = a else {
                    return Err(wrong_args(name));
                };
                zset(z)?;
                rest
            } else {
                a
            };
            if keys.is_empty() {
                return Err(wrong_args(name));
            }
            let mut ops = Vec::new();
            for k in keys {
                let k = utf8(k)?;
                p.need(Need::Write, &k)?;
                ops.push(Op::Del {
                    key: k.as_str().into(),
                });
            }
            let n = st
                .db
                .submit(ops, st.durability)
                .await
                .iter()
                .filter(|r| matches!(r, Ok(OpResult::Deleted { existed: true, .. })))
                .count();
            w.int(i64::try_from(n).unwrap_or(0));
        }
        "KEYS" => {
            let [pat] = a else {
                return Err(wrong_args(name));
            };
            let pat = utf8(pat)?;
            let mut out = Vec::new();
            let mut after: Option<String> = None;
            loop {
                let pg = view.keys(glob_prefix(&pat), after.as_deref(), st.list_max as usize);
                out.extend(
                    pg.items
                        .iter()
                        .filter(|k| p.can(Need::Read, k) && glob(pat.as_bytes(), k.as_bytes()))
                        .cloned(),
                );
                match pg.next {
                    Some(n) => after = Some(n.to_string()),
                    None => break,
                }
            }
            w.arr(out.len());
            out.iter().for_each(|k| w.bulk(k.as_bytes()));
        }
        "SCAN" => {
            let [cur, rest @ ..] = a else {
                return Err(wrong_args(name));
            };
            let (mut pat, mut count) = ("*".to_owned(), 10usize);
            let mut it = rest.iter();
            while let Some(o) = it.next() {
                let v = it.next().ok_or_else(syntax)?;
                match upper(o).as_str() {
                    "MATCH" => pat = utf8(v)?,
                    "COUNT" => {
                        count = utf8(v)?.parse().map_err(|_| {
                            ApiError::bad("value is not an integer or out of range")
                        })?;
                    }
                    "TYPE" => {}
                    _ => return Err(syntax()),
                }
            }
            // The cursor is the hex of the last key returned; "0" starts and ends.
            let after = match &cur[..] {
                b"0" => None,
                h => Some(
                    String::from_utf8(
                        crate::json::unhex(&utf8(h)?)
                            .map_err(|_| ApiError::bad("invalid cursor"))?,
                    )
                    .map_err(|_| ApiError::bad("invalid cursor"))?,
                ),
            };
            let pg = view.keys(
                glob_prefix(&pat),
                after.as_deref(),
                count.clamp(1, st.list_max as usize),
            );
            let next = pg
                .next
                .as_ref()
                .map_or_else(|| "0".to_owned(), |k| crate::json::hex(k.as_bytes()));
            let keys: Vec<_> = pg
                .items
                .iter()
                .filter(|k| p.can(Need::Read, k) && glob(pat.as_bytes(), k.as_bytes()))
                .collect();
            w.arr(2);
            w.bulk(next.as_bytes());
            w.arr(keys.len());
            keys.iter().for_each(|k| w.bulk(k.as_bytes()));
        }
        "ZADD" => {
            let [z, rest @ ..] = a else {
                return Err(wrong_args(name));
            };
            zset(z)?;
            let (mut nx, mut xx, mut ch, mut i) = (false, false, false, 0);
            while let Some(o) = rest.get(i) {
                match upper(o).as_str() {
                    "NX" => nx = true,
                    "XX" => xx = true,
                    "CH" => ch = true,
                    "GT" | "LT" | "INCR" => {
                        return Err(ApiError::bad("ZADD: GT, LT and INCR are not supported"));
                    }
                    _ => break,
                }
                i += 1;
            }
            let pairs = &rest[i..];
            if pairs.is_empty() || pairs.len() % 2 != 0 || (nx && xx) {
                return Err(syntax());
            }
            let (mut ops, mut added, mut changed) = (Vec::new(), 0, 0);
            for pr in pairs.chunks(2) {
                let t = score(&pr[0], true)?;
                let k = utf8(&pr[1])?;
                p.need(Need::Write, &k)?;
                let old = view.get(&k).map(|ke| ke.latest().time.0);
                if (nx && old.is_some()) || (xx && old.is_none()) {
                    continue;
                }
                added += i64::from(old.is_none());
                changed += i64::from(old != Some(t));
                ops.push(Op::Set {
                    key: k.as_str().into(),
                    time: Nanos(t),
                    value: loop_core::Value::None,
                    fire: false,
                    mode: None,
                });
            }
            for r in st.db.submit(ops, st.durability).await {
                r.map_err(ApiError::from)?;
            }
            w.int(if ch { changed } else { added });
        }
        "ZSCORE" => {
            let [z, k] = a else {
                return Err(wrong_args(name));
            };
            zset(z)?;
            let k = utf8(k)?;
            read(&k)?;
            match view.get(&k) {
                Some(ke) => w.bulk(ke.latest().time.0.to_string().as_bytes()),
                None => w.null(),
            }
        }
        "ZCARD" => {
            let [z] = a else { return Err(wrong_args(name)) };
            zset(z)?;
            w.int(visible_keys(&st, c.principal()?));
        }
        "ZRANGEBYSCORE" | "ZRANGE" => {
            let [z, min, max, rest @ ..] = a else {
                return Err(wrong_args(name));
            };
            zset(z)?;
            let (mut scores, mut byscore, mut limit) = (false, name == "ZRANGEBYSCORE", None);
            let mut it = rest.iter();
            while let Some(o) = it.next() {
                match upper(o).as_str() {
                    "WITHSCORES" => scores = true,
                    "BYSCORE" => byscore = true,
                    "LIMIT" => {
                        let mut n = || -> R<i64> {
                            utf8(it.next().ok_or_else(syntax)?)?
                                .parse()
                                .map_err(|_| syntax())
                        };
                        limit = Some((n()?, n()?));
                    }
                    _ => return Err(syntax()),
                }
            }
            if !byscore {
                return Err(ApiError::bad(
                    "ZRANGE needs BYSCORE: loop:due is ordered by time only",
                ));
            }
            let (lo, hi) = (score(min, true)?, score(max, false)?);
            let (skip, take) = limit.map_or((0, usize::MAX), |(o, n)| {
                (
                    usize::try_from(o).unwrap_or(0),
                    usize::try_from(n).unwrap_or(usize::MAX),
                )
            });
            // The latest entry of each key in [lo, hi] (the range end is exclusive).
            let range = TimeRange {
                start: Nanos(lo),
                end: Nanos(hi.saturating_add(1).max(lo)),
            };
            let mut out = Vec::new();
            let mut after = None;
            'pages: loop {
                let pg = view.range(range, after, st.list_max as usize);
                for (k, e) in &pg.items {
                    let latest = view.get(k).is_some_and(|ke| ke.latest().seq == e.seq);
                    if latest && p.can(Need::Read, k) {
                        out.push((k.clone(), e.time.0));
                        if out.len() >= skip.saturating_add(take) {
                            break 'pages;
                        }
                    }
                }
                match pg.next {
                    Some(n) => after = Some(n),
                    None => break,
                }
            }
            let out: Vec<_> = out.into_iter().skip(skip).collect();
            if scores && c.v3 {
                w.arr(out.len());
                for (k, t) in &out {
                    w.arr(2);
                    w.bulk(k.as_bytes());
                    w.bulk(t.to_string().as_bytes());
                }
            } else {
                w.arr(out.len() * if scores { 2 } else { 1 });
                for (k, t) in &out {
                    w.bulk(k.as_bytes());
                    if scores {
                        w.bulk(t.to_string().as_bytes());
                    }
                }
            }
        }
        _ => return Err(unknown(name, a)),
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn globs_and_scores() {
        assert!(
            glob(b"jobs/*", b"jobs/a")
                && glob(b"*", b"")
                && glob(b"a?c", b"abc")
                && glob(b"a\\*", b"a*")
        );
        assert!(!glob(b"jobs/*", b"job") && !glob(b"a?c", b"ac") && !glob(b"a\\*", b"ab"));
        assert_eq!(glob_prefix("jobs/*x"), "jobs/");
        assert_eq!(score(b"(5", true).unwrap(), 6);
        assert_eq!(score(b"(5", false).unwrap(), 4);
        assert_eq!(score(b"-inf", true).unwrap(), i64::MIN);
        assert!(score(b"1.5", true).is_err());
        assert_eq!(value_json(b"5", Some("int")).unwrap(), J::from(5));
        assert_eq!(
            value_json(b"{\"a\":1}", Some("json")).unwrap(),
            json!({"a": 1})
        );
        assert!(value_json(b"x", Some("bool")).is_err());
    }
}
