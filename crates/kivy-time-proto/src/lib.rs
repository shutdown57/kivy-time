//! Binary wire protocol for the `kivy-time` Unix socket (docs/protocol.md).
//!
//! Frame: `[u32 len][u8 kind][u16 flags][u32 req_id][payload]`, little-endian;
//! `len` counts everything after itself. Requests have kinds below 128,
//! responses 128 and up. The first frame of a connection is `Hello`
//! (req_id 0), answered by `Welcome` or `Error`. Payloads use the codec of
//! `kivy_time_core::codec` (shared with the WAL).

#![warn(missing_docs)]

use std::sync::Arc;
use std::time::Duration;

use kivy_time_core::codec::{self, Dec, DecodeError};
use kivy_time_core::engine::RangeCursor;
use kivy_time_core::time::{Nanos, TimeRange};
use kivy_time_core::{
    Cursor, DlqAction, Entry, EntryState, Error, EvPos, Event, EventId, Filter, Key, KeyEntry, Op,
    OpResult, Stats, SubConfig, SubInfo,
};

/// Protocol version (independent of the crate version).
pub const VERSION: u16 = 1;
/// Bytes after `len`: kind, flags, req_id.
pub const HEADER_REST: usize = 1 + 2 + 4;
/// Largest frame (`len`) a server accepts by default (`[unix] max_frame_bytes`).
pub const DEFAULT_MAX_FRAME: u32 = 16 << 20;

/// Error codes, shared by every frontend (docs/errors.md), with their CLI
/// exit codes. The number is what goes on the wire.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
#[repr(u16)]
pub enum Code {
    /// No such key, entry, subscription or event.
    NotFound = 1,
    /// A condition failed (CAS, transaction, create-only) or the request
    /// clashes with the current state (append to a single key).
    Conflict = 2,
    /// The request is malformed or a value is out of range.
    InvalidArgument = 3,
    /// Well-formed but not doable (a cross-shard transaction).
    Unprocessable = 4,
    /// HTTP only: the body is not JSON.
    UnsupportedMedia = 5,
    /// Over a size limit (key, value, frame, ops per batch or transaction).
    TooLarge = 6,
    /// No credentials where they are required.
    Unauthenticated = 7,
    /// Unknown, expired or used-up credentials.
    WrongCredentials = 8,
    /// The credentials don't allow this (scope, peer uid).
    Forbidden = 9,
    /// Over the token's request rate; retry later.
    RateLimited = 10,
    /// Over a server limit (connections, requests, memory budget); retry later.
    Overloaded = 11,
    /// Shutting down, or a shard stopped after a storage failure.
    Unavailable = 12,
    /// No answer in time (idle connection, request timeout).
    Timeout = 13,
    /// A bug or an unknown code.
    Internal = 14,
}

impl Code {
    const ALL: [Code; 14] = [
        Code::NotFound,
        Code::Conflict,
        Code::InvalidArgument,
        Code::Unprocessable,
        Code::UnsupportedMedia,
        Code::TooLarge,
        Code::Unauthenticated,
        Code::WrongCredentials,
        Code::Forbidden,
        Code::RateLimited,
        Code::Overloaded,
        Code::Unavailable,
        Code::Timeout,
        Code::Internal,
    ];

    /// The code with this wire number; unknown numbers are `Internal`.
    #[must_use]
    pub fn from_u16(v: u16) -> Self {
        Self::ALL
            .into_iter()
            .find(|c| *c as u16 == v)
            .unwrap_or(Code::Internal)
    }

    /// The stable name: `NOT_FOUND`, `CONFLICT`, …
    #[must_use]
    pub fn name(self) -> &'static str {
        match self {
            Code::NotFound => "NOT_FOUND",
            Code::Conflict => "CONFLICT",
            Code::InvalidArgument => "INVALID_ARGUMENT",
            Code::Unprocessable => "UNPROCESSABLE",
            Code::UnsupportedMedia => "UNSUPPORTED_MEDIA",
            Code::TooLarge => "TOO_LARGE",
            Code::Unauthenticated => "UNAUTHENTICATED",
            Code::WrongCredentials => "WRONG_CREDENTIALS",
            Code::Forbidden => "FORBIDDEN",
            Code::RateLimited => "RATE_LIMITED",
            Code::Overloaded => "OVERLOADED",
            Code::Unavailable => "UNAVAILABLE",
            Code::Timeout => "TIMEOUT",
            Code::Internal => "INTERNAL",
        }
    }

    /// The `kivy-time` CLI's exit code for this error.
    #[must_use]
    pub fn exit_code(self) -> u8 {
        match self {
            Code::NotFound => 3,
            Code::Conflict => 4,
            Code::InvalidArgument
            | Code::Unprocessable
            | Code::UnsupportedMedia
            | Code::TooLarge => 2,
            Code::Unauthenticated | Code::WrongCredentials | Code::Forbidden => 5,
            Code::RateLimited | Code::Overloaded | Code::Unavailable => 6,
            Code::Timeout => 7,
            Code::Internal => 1,
        }
    }

    /// The code of an engine error.
    #[must_use]
    pub fn of(e: &Error) -> Self {
        match e {
            Error::NotFound(_) => Code::NotFound,
            Error::Conflict(_) => Code::Conflict,
            Error::InvalidArgument(_) => Code::InvalidArgument,
            Error::Unprocessable(_) => Code::Unprocessable,
            Error::TooLarge(_) => Code::TooLarge,
            Error::Unavailable(_) => Code::Unavailable,
            Error::Overloaded(_) => Code::Overloaded,
        }
    }
}

/// An error as sent on the wire.
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
#[error("{}: {message}", code.name())]
pub struct WireError {
    /// What went wrong, as a stable code.
    pub code: Code,
    /// For people; don't match on it.
    pub message: String,
}

impl WireError {
    /// An error with this code and message.
    #[must_use]
    pub fn new(code: Code, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
        }
    }
}

impl From<&Error> for WireError {
    fn from(e: &Error) -> Self {
        // The message without the code's prefix ("not found: ").
        let full = e.to_string();
        let message = full
            .split_once(": ")
            .map_or(full.as_str(), |(_, m)| m)
            .to_owned();
        Self {
            code: Code::of(e),
            message,
        }
    }
}

/// The first frame a client sends (req_id 0).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Hello {
    /// Oldest protocol version the client speaks.
    pub min_ver: u16,
    /// Newest protocol version the client speaks.
    pub max_ver: u16,
    /// Optional features the client wants (none are defined; servers ignore it).
    pub features: u64,
    /// A token, if the client has one. The socket authorizes by peer
    /// credentials (`[unix] peer_uids` / `peer_gid`), so servers ignore it.
    pub token: Option<String>,
}

/// The server's answer to `Hello`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Welcome {
    /// The protocol version the connection uses.
    pub ver: u16,
    /// Features the server turned on (none are defined: 0).
    pub features: u64,
    /// Largest frame the server accepts.
    pub max_frame: u32,
    /// `[limits] key_max_bytes`.
    pub key_max: u32,
    /// `[limits] value_max_bytes`.
    pub value_max: u32,
    /// The server's crate version.
    pub server_version: String,
}

/// Write acknowledgement for `Request::Write` (0 = the server's default).
#[derive(Copy, Clone, Debug, Default, PartialEq, Eq)]
pub enum Durability {
    /// The server's `[durability] default`.
    #[default]
    Default,
    /// Reply once written to the OS (lost on power failure until synced).
    Async,
    /// Reply after the next shared `fdatasync`.
    Group,
    /// Reply after an `fdatasync` (currently the same as `Group`).
    Sync,
}

/// A request frame (kinds 1–25). Each gets the `Response` named in its
/// doc, or `Error`.
#[derive(Clone, Debug, PartialEq)]
pub enum Request {
    /// The handshake (`Welcome`).
    Hello(Hello),
    /// Apply ops; each gets its own result, in order (`Results`). At most
    /// `[limits] batch_max_ops` ops, `txn_max_ops` per transaction.
    Write {
        /// When to reply.
        durability: Durability,
        /// The ops, in order (not atomic together: use `Op::Txn`).
        ops: Vec<Op>,
    },
    /// One key (`Key`, `None` if missing).
    Get {
        /// The key.
        key: Key,
    },
    /// A key's entries (`Entries`; `NOT_FOUND` for a missing key).
    History {
        /// The key.
        key: Key,
        /// Only entries in this time range.
        range: Option<TimeRange>,
        /// Continue after this `(time, seq)` (the previous page's `next`).
        after: Option<(Nanos, u32)>,
        /// Page size, 1 to `[limits] list_max` (0 means 1).
        limit: u32,
        /// Newest first.
        reverse: bool,
    },
    /// Entries of every key in a time range (`KeyedEntries`).
    Range {
        /// `start <= time < end`.
        range: TimeRange,
        /// The previous page's `next`.
        after: Option<RangeCursor>,
        /// Page size, 1 to `[limits] list_max` (0 means 1).
        limit: u32,
    },
    /// The next pending entries (`KeyedEntries`, no `next`).
    Next {
        /// How many, 1 to `[limits] list_max`.
        n: u32,
    },
    /// Key names in order (`Keys`).
    Keys {
        /// Only keys starting with this.
        prefix: String,
        /// Continue after this key (the previous page's `next`).
        after: Option<String>,
        /// Page size, 1 to `[limits] list_max` (0 means 1).
        limit: u32,
    },
    /// Counts (`Stats`).
    Stats,
    /// Liveness (`Ok`).
    Health,
    /// A stream: `Event`/`Lagged`/`Reset` frames, as many as granted credit
    /// (`credit` now, more with `Credit`), until `Cancel` or the end.
    Watch {
        /// Which keys.
        filter: Filter,
        /// Resume after this cursor (`Reset` if it is too old).
        from: Option<Cursor>,
        /// Events the server may send before more `Credit`.
        credit: u32,
    },
    /// More credit for the stream with this frame's req_id (no answer;
    /// ignored for other req_ids).
    Credit {
        /// How many more events.
        n: u32,
    },
    /// Stop the request with this frame's req_id, a stream or not
    /// (answered with `End`; nothing if no such request is in flight).
    Cancel,
    /// Create a durable subscription (`Bool(true)`; again with the same
    /// config is fine, with another config `CONFLICT`).
    SubCreate {
        /// 1 to 256 bytes.
        name: String,
        /// Filter, start point and delivery limits.
        cfg: SubConfig,
    },
    /// Delete a subscription (`Bool(true)`; `NOT_FOUND` if there is none).
    SubDelete {
        /// The subscription.
        name: String,
    },
    /// Every subscription (`Subs`).
    SubList,
    /// One subscription with its counts (`SubInfo`).
    SubInfo {
        /// The subscription.
        name: String,
    },
    /// Take up to `max` events for `consumer` (`Events`); unacked ones come
    /// back after the subscription's `ack_wait`.
    Fetch {
        /// The subscription.
        name: String,
        /// Who takes them (for `Claim` and stats).
        consumer: String,
        /// At most this many, 1 to `[limits] list_max`.
        max: u32,
    },
    /// Done with an event (`Bool`: false if it was not in flight).
    Ack {
        /// The subscription.
        name: String,
        /// The event.
        id: EventId,
    },
    /// Give an event back (`Bool`): redelivered after `delay`, or after the
    /// subscription's backoff.
    Nack {
        /// The subscription.
        name: String,
        /// The event.
        id: EventId,
        /// Wait this long first.
        delay: Option<Duration>,
    },
    /// Take over events in flight for at least `min_idle` (`Events`).
    Claim {
        /// The subscription.
        name: String,
        /// The new owner.
        consumer: String,
        /// Only events idle this long.
        min_idle: Duration,
        /// At most this many, 1 to `[limits] list_max`.
        max: u32,
    },
    /// The dead-letter queue (`Events`).
    Dlq {
        /// The subscription.
        name: String,
    },
    /// Replay or purge dead-lettered events (`Count`: how many changed).
    /// `DlqAction::Add` is refused: events reach the DLQ after
    /// `max_deliveries`.
    DlqApply {
        /// The subscription.
        name: String,
        /// The events.
        ids: Vec<EventId>,
        /// Replay or purge.
        action: DlqAction,
    },
    /// Wait until every write so far is durable (answered with `Bool(true)`).
    Flush,
    /// Snapshot every shard now (answered with `Revs`).
    Snapshot,
    /// Back up a consistent cut into `dir`, an absolute path on the
    /// server that must not exist (answered with `Revs`: the cut).
    Backup {
        /// Where to write it.
        dir: String,
    },
}

/// A response frame (kinds 128–146), under the req_id of its request.
#[derive(Clone, Debug, PartialEq)]
pub enum Response {
    /// Answer to `Hello`.
    Welcome(Welcome),
    /// One result per op of a `Write`, in order.
    Results(Vec<Result<OpResult, WireError>>),
    /// Answer to `Get`: the key and all its state, or `None`.
    Key(Option<(Key, KeyEntry)>),
    /// A page of one key's entries.
    Entries {
        /// The entries.
        items: Vec<Entry>,
        /// Pass as `after` for the next page; `None` at the end.
        next: Option<(Nanos, u32)>,
    },
    /// A page of entries of many keys.
    KeyedEntries {
        /// The entries with their keys.
        items: Vec<(Key, Entry)>,
        /// Pass as `after` for the next page; `None` at the end.
        next: Option<RangeCursor>,
    },
    /// A page of key names.
    Keys {
        /// The keys.
        items: Vec<Key>,
        /// Pass as `after` for the next page; `None` at the end.
        next: Option<Key>,
    },
    /// Counts.
    Stats(Stats),
    /// A due event on a `Watch` stream (uses one credit).
    Event(Arc<Event>),
    /// The stream fell behind and this many events were dropped.
    Lagged(u64),
    /// The resume cursor was too old for this shard: events were missed.
    Reset {
        /// The shard.
        shard: u16,
    },
    /// The stream (or cancelled request) is over.
    End,
    /// Events of a subscription (`Fetch`, `Claim`, `Dlq`).
    Events(Vec<Arc<Event>>),
    /// Every subscription with its config.
    Subs(Vec<(String, SubConfig)>),
    /// One subscription with its counts.
    SubInfo(SubInfo),
    /// `SubCreate`, `SubDelete`, `Flush`: always true. `Ack`, `Nack`:
    /// whether the event was in flight.
    Bool(bool),
    /// How many (`DlqApply`).
    Count(u64),
    /// Answer to `Health`.
    Ok {
        /// The server's crate version.
        server_version: String,
    },
    /// The request failed.
    Error(WireError),
    /// One rev per shard.
    Revs(Vec<u64>),
}

// ---- kinds ----

mod kind {
    pub const HELLO: u8 = 1;
    pub const WRITE: u8 = 2;
    pub const GET: u8 = 3;
    pub const HISTORY: u8 = 4;
    pub const RANGE: u8 = 5;
    pub const NEXT: u8 = 6;
    pub const KEYS: u8 = 7;
    pub const STATS: u8 = 8;
    pub const HEALTH: u8 = 9;
    pub const WATCH: u8 = 10;
    pub const CREDIT: u8 = 11;
    pub const CANCEL: u8 = 12;
    pub const SUB_CREATE: u8 = 13;
    pub const SUB_DELETE: u8 = 14;
    pub const SUB_LIST: u8 = 15;
    pub const SUB_INFO: u8 = 16;
    pub const FETCH: u8 = 17;
    pub const ACK: u8 = 18;
    pub const NACK: u8 = 19;
    pub const CLAIM: u8 = 20;
    pub const DLQ: u8 = 21;
    pub const DLQ_APPLY: u8 = 22;
    pub const FLUSH: u8 = 23;
    pub const SNAPSHOT: u8 = 24;
    pub const BACKUP: u8 = 25;

    pub const WELCOME: u8 = 128;
    pub const RESULTS: u8 = 129;
    pub const KEY: u8 = 130;
    pub const ENTRIES: u8 = 131;
    pub const KEYED: u8 = 132;
    pub const KEYS_PAGE: u8 = 133;
    pub const STATS_R: u8 = 134;
    pub const EVENT: u8 = 135;
    pub const LAGGED: u8 = 136;
    pub const RESET: u8 = 137;
    pub const END: u8 = 138;
    pub const EVENTS: u8 = 139;
    pub const SUBS: u8 = 140;
    pub const SUB_INFO_R: u8 = 141;
    pub const BOOL: u8 = 142;
    pub const COUNT: u8 = 143;
    pub const OK: u8 = 144;
    pub const ERROR: u8 = 145;
    pub const REVS: u8 = 146;
}

/// The name of a request kind (`Write`, `Get`, …), for logs; `?` if unknown.
#[must_use]
pub fn request_name(kind: u8) -> &'static str {
    const NAMES: [&str; 25] = [
        "Hello",
        "Write",
        "Get",
        "History",
        "Range",
        "Next",
        "Keys",
        "Stats",
        "Health",
        "Watch",
        "Credit",
        "Cancel",
        "SubCreate",
        "SubDelete",
        "SubList",
        "SubInfo",
        "Fetch",
        "Ack",
        "Nack",
        "Claim",
        "Dlq",
        "DlqApply",
        "Flush",
        "Snapshot",
        "Backup",
    ];
    NAMES
        .get(usize::from(kind).wrapping_sub(1))
        .copied()
        .unwrap_or("?")
}

/// A decoded frame header plus payload.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Frame {
    /// Request kinds are below 128, responses 128 and up.
    pub kind: u8,
    /// Reserved: 0 (servers refuse anything else).
    pub flags: u16,
    /// Chosen by the client; responses carry their request's.
    pub req_id: u32,
    /// The encoded request or response.
    pub payload: Vec<u8>,
}

impl Frame {
    /// Splits the bytes after `len` into a frame.
    ///
    /// # Errors
    /// Shorter than the header.
    pub fn parse(rest: &[u8]) -> Result<Self, WireError> {
        if rest.len() < HEADER_REST {
            return Err(WireError::new(
                Code::InvalidArgument,
                "frame shorter than its header",
            ));
        }
        Ok(Self {
            kind: rest[0],
            flags: u16::from_le_bytes([rest[1], rest[2]]),
            req_id: u32::from_le_bytes(rest[3..7].try_into().expect("4")),
            payload: rest[HEADER_REST..].to_vec(),
        })
    }
}

/// Checks a frame's `len` before anything is allocated.
///
/// # Errors
/// Over `max_frame` or shorter than the header.
pub fn check_len(len: u32, max_frame: u32) -> Result<usize, WireError> {
    if len > max_frame {
        return Err(WireError::new(
            Code::TooLarge,
            format!("frame of {len} bytes over the limit of {max_frame}"),
        ));
    }
    let len = len as usize;
    if len < HEADER_REST {
        return Err(WireError::new(
            Code::InvalidArgument,
            "frame shorter than its header",
        ));
    }
    Ok(len)
}

/// Writes a payload.
type Body<'a> = Box<dyn FnOnce(&mut Vec<u8>) + 'a>;

fn frame(kind: u8, req_id: u32, body: impl FnOnce(&mut Vec<u8>)) -> Vec<u8> {
    let mut b = vec![0; 4];
    codec::put_u8(&mut b, kind);
    codec::put_u16(&mut b, 0);
    codec::put_u32(&mut b, req_id);
    body(&mut b);
    let len = u32::try_from(b.len() - 4).expect("frames are under 4 GiB");
    b[..4].copy_from_slice(&len.to_le_bytes());
    b
}

fn put_str(b: &mut Vec<u8>, s: &str) {
    codec::put_bytes(b, s.as_bytes());
}

fn put_opt_str(b: &mut Vec<u8>, s: Option<&str>) {
    match s {
        None => codec::put_u8(b, 0),
        Some(s) => {
            codec::put_u8(b, 1);
            put_str(b, s);
        }
    }
}

fn len32(n: usize) -> u32 {
    u32::try_from(n).expect("fewer than 4G items")
}

fn put_range(b: &mut Vec<u8>, r: TimeRange) {
    codec::put_i64(b, r.start.0);
    codec::put_i64(b, r.end.0);
}

fn put_entry(b: &mut Vec<u8>, e: &Entry) {
    codec::put_i64(b, e.time.0);
    codec::put_u32(b, e.seq);
    codec::put_value(b, &e.value);
    codec::put_u8(
        b,
        match e.state {
            EntryState::Pending => 0,
            EntryState::Fired => 1,
            EntryState::Silent => 2,
        },
    );
}

fn put_id(b: &mut Vec<u8>, id: EventId) {
    codec::put_u16(b, id.shard);
    codec::put_u64(b, id.rev);
    codec::put_u32(b, id.idx);
}

fn put_event(b: &mut Vec<u8>, e: &Event) {
    codec::put_u16(b, e.id.shard);
    codec::put_u32(b, e.delivery_count);
    codec::put_event(b, e);
}

fn put_dur(b: &mut Vec<u8>, d: Duration) {
    codec::put_u64(b, u64::try_from(d.as_nanos()).unwrap_or(u64::MAX));
}

fn put_error(b: &mut Vec<u8>, e: &WireError) {
    codec::put_u16(b, e.code as u16);
    put_str(b, &e.message);
    put_str(b, ""); // details (reserved)
}

fn put_op_result(b: &mut Vec<u8>, r: &OpResult) {
    match r {
        OpResult::Put { rev, time, seq } => {
            codec::put_u8(b, 0);
            codec::put_u64(b, *rev);
            codec::put_i64(b, time.0);
            codec::put_u32(b, *seq);
        }
        OpResult::Deleted { rev, existed } => {
            codec::put_u8(b, 1);
            codec::put_u64(b, *rev);
            codec::put_u8(b, u8::from(*existed));
        }
        OpResult::Txn { rev, results } => {
            codec::put_u8(b, 2);
            codec::put_u64(b, *rev);
            codec::put_u32(b, len32(results.len()));
            results.iter().for_each(|r| put_op_result(b, r));
        }
        OpResult::Swept { rev, removed } => {
            codec::put_u8(b, 3);
            codec::put_u64(b, *rev);
            codec::put_u64(b, *removed);
        }
        OpResult::Count { rev, n } => {
            codec::put_u8(b, 4);
            codec::put_u64(b, *rev);
            codec::put_u64(b, *n);
        }
        OpResult::Fired { rev, events } => {
            codec::put_u8(b, 5);
            codec::put_u64(b, *rev);
            codec::put_u32(b, len32(events.len()));
            events.iter().for_each(|e| put_event(b, e));
        }
    }
}

impl Request {
    /// The whole frame, `len` included.
    #[must_use]
    pub fn encode(&self, req_id: u32) -> Vec<u8> {
        use codec::{put_u8, put_u32, put_u64};
        let (k, body): (u8, Body<'_>) = match self {
            Request::Hello(h) => (
                kind::HELLO,
                Box::new(move |b| {
                    codec::put_u16(b, h.min_ver);
                    codec::put_u16(b, h.max_ver);
                    put_u64(b, h.features);
                    put_opt_str(b, h.token.as_deref());
                }),
            ),
            Request::Write { durability, ops } => (
                kind::WRITE,
                Box::new(move |b| {
                    put_u8(b, *durability as u8);
                    put_u32(b, len32(ops.len()));
                    for op in ops {
                        put_u8(b, codec::op_tag(op));
                        codec::put_op_body(b, op);
                    }
                }),
            ),
            Request::Get { key } => (kind::GET, Box::new(move |b| put_str(b, key))),
            Request::History {
                key,
                range,
                after,
                limit,
                reverse,
            } => (
                kind::HISTORY,
                Box::new(move |b| {
                    put_str(b, key);
                    put_u8(b, u8::from(range.is_some()));
                    if let Some(r) = range {
                        put_range(b, *r);
                    }
                    put_u8(b, u8::from(after.is_some()));
                    if let Some((t, q)) = after {
                        codec::put_i64(b, t.0);
                        put_u32(b, *q);
                    }
                    put_u32(b, *limit);
                    put_u8(b, u8::from(*reverse));
                }),
            ),
            Request::Range {
                range,
                after,
                limit,
            } => (
                kind::RANGE,
                Box::new(move |b| {
                    put_range(b, *range);
                    put_u8(b, u8::from(after.is_some()));
                    if let Some((t, k, q)) = after {
                        codec::put_i64(b, t.0);
                        put_str(b, k);
                        put_u32(b, *q);
                    }
                    put_u32(b, *limit);
                }),
            ),
            Request::Next { n } => (kind::NEXT, Box::new(move |b| put_u32(b, *n))),
            Request::Keys {
                prefix,
                after,
                limit,
            } => (
                kind::KEYS,
                Box::new(move |b| {
                    put_str(b, prefix);
                    put_opt_str(b, after.as_deref());
                    put_u32(b, *limit);
                }),
            ),
            Request::Stats => (kind::STATS, Box::new(|_| {})),
            Request::Health => (kind::HEALTH, Box::new(|_| {})),
            Request::Watch {
                filter,
                from,
                credit,
            } => (
                kind::WATCH,
                Box::new(move |b| {
                    put_filter(b, filter);
                    put_u8(b, u8::from(from.is_some()));
                    if let Some(c) = from {
                        put_u32(b, len32(c.0.len()));
                        for (r, i) in &c.0 {
                            put_u64(b, *r);
                            put_u32(b, *i);
                        }
                    }
                    put_u32(b, *credit);
                }),
            ),
            Request::Credit { n } => (kind::CREDIT, Box::new(move |b| put_u32(b, *n))),
            Request::Cancel => (kind::CANCEL, Box::new(|_| {})),
            Request::SubCreate { name, cfg } => (
                kind::SUB_CREATE,
                Box::new(move |b| {
                    put_str(b, name);
                    codec::put_sub_config(b, cfg);
                }),
            ),
            Request::SubDelete { name } => (kind::SUB_DELETE, Box::new(move |b| put_str(b, name))),
            Request::SubList => (kind::SUB_LIST, Box::new(|_| {})),
            Request::SubInfo { name } => (kind::SUB_INFO, Box::new(move |b| put_str(b, name))),
            Request::Fetch {
                name,
                consumer,
                max,
            } => (
                kind::FETCH,
                Box::new(move |b| {
                    put_str(b, name);
                    put_str(b, consumer);
                    put_u32(b, *max);
                }),
            ),
            Request::Ack { name, id } => (
                kind::ACK,
                Box::new(move |b| {
                    put_str(b, name);
                    put_id(b, *id);
                }),
            ),
            Request::Nack { name, id, delay } => (
                kind::NACK,
                Box::new(move |b| {
                    put_str(b, name);
                    put_id(b, *id);
                    put_u8(b, u8::from(delay.is_some()));
                    if let Some(d) = delay {
                        put_dur(b, *d);
                    }
                }),
            ),
            Request::Claim {
                name,
                consumer,
                min_idle,
                max,
            } => (
                kind::CLAIM,
                Box::new(move |b| {
                    put_str(b, name);
                    put_str(b, consumer);
                    put_dur(b, *min_idle);
                    put_u32(b, *max);
                }),
            ),
            Request::Dlq { name } => (kind::DLQ, Box::new(move |b| put_str(b, name))),
            Request::DlqApply { name, ids, action } => (
                kind::DLQ_APPLY,
                Box::new(move |b| {
                    put_str(b, name);
                    put_u32(b, len32(ids.len()));
                    ids.iter().for_each(|id| put_id(b, *id));
                    put_u8(
                        b,
                        match action {
                            DlqAction::Add => 0,
                            DlqAction::Replay => 1,
                            DlqAction::Purge => 2,
                        },
                    );
                }),
            ),
            Request::Flush => (kind::FLUSH, Box::new(|_| {})),
            Request::Snapshot => (kind::SNAPSHOT, Box::new(|_| {})),
            Request::Backup { dir } => (kind::BACKUP, Box::new(move |b| put_str(b, dir))),
        };
        frame(k, req_id, body)
    }

    /// # Errors
    /// Unknown kind or a malformed payload.
    pub fn decode(f: &Frame) -> Result<Self, WireError> {
        let mut d = Dec::new(&f.payload);
        let r = decode_request(f.kind, &mut d).map_err(bad)?;
        done(&d)?;
        Ok(r)
    }
}

fn put_filter(b: &mut Vec<u8>, f: &Filter) {
    match f {
        Filter::Key(k) => {
            codec::put_u8(b, 0);
            put_str(b, k);
        }
        Filter::Prefix(p) => {
            codec::put_u8(b, 1);
            put_str(b, p);
        }
    }
}

fn bad(e: DecodeError) -> WireError {
    WireError::new(Code::InvalidArgument, format!("malformed frame: {e}"))
}

fn done(d: &Dec<'_>) -> Result<(), WireError> {
    if d.is_empty() {
        Ok(())
    } else {
        Err(WireError::new(
            Code::InvalidArgument,
            "malformed frame: bytes after the payload",
        ))
    }
}

fn get_string(d: &mut Dec<'_>) -> Result<String, DecodeError> {
    d.str().map(str::to_owned)
}

fn get_opt_string(d: &mut Dec<'_>) -> Result<Option<String>, DecodeError> {
    Ok(if d.bool()? {
        Some(get_string(d)?)
    } else {
        None
    })
}

fn get_range(d: &mut Dec<'_>) -> Result<TimeRange, DecodeError> {
    Ok(TimeRange {
        start: Nanos(d.i64()?),
        end: Nanos(d.i64()?),
    })
}

fn get_dur(d: &mut Dec<'_>) -> Result<Duration, DecodeError> {
    d.duration()
}

fn get_id(d: &mut Dec<'_>) -> Result<EventId, DecodeError> {
    Ok(EventId {
        shard: d.u16()?,
        rev: d.u64()?,
        idx: d.u32()?,
    })
}

fn get_filter(d: &mut Dec<'_>) -> Result<Filter, DecodeError> {
    match d.u8()? {
        0 => Ok(Filter::Key(d.key()?)),
        1 => Ok(Filter::Prefix(d.str()?.into())),
        _ => d.err("bad filter tag"),
    }
}

fn get_entry(d: &mut Dec<'_>) -> Result<Entry, DecodeError> {
    Ok(Entry {
        time: Nanos(d.i64()?),
        seq: d.u32()?,
        value: d.value()?,
        state: match d.u8()? {
            0 => EntryState::Pending,
            1 => EntryState::Fired,
            2 => EntryState::Silent,
            _ => return d.err("bad entry state"),
        },
    })
}

fn get_event(d: &mut Dec<'_>) -> Result<Arc<Event>, DecodeError> {
    let shard = d.u16()?;
    let count = d.u32()?;
    let mut e = d.event(shard)?;
    e.delivery_count = count;
    Ok(Arc::new(e))
}

fn get_error(d: &mut Dec<'_>) -> Result<WireError, DecodeError> {
    let code = Code::from_u16(d.u16()?);
    let message = get_string(d)?;
    let _details = d.str()?;
    Ok(WireError { code, message })
}

fn get_list<'a, T>(
    d: &mut Dec<'a>,
    mut f: impl FnMut(&mut Dec<'a>) -> Result<T, DecodeError>,
) -> Result<Vec<T>, DecodeError> {
    let n = d.u32()? as usize;
    let mut v = Vec::with_capacity(n.min(1024));
    for _ in 0..n {
        v.push(f(d)?);
    }
    Ok(v)
}

fn decode_request(k: u8, d: &mut Dec<'_>) -> Result<Request, DecodeError> {
    Ok(match k {
        kind::HELLO => Request::Hello(Hello {
            min_ver: d.u16()?,
            max_ver: d.u16()?,
            features: d.u64()?,
            token: get_opt_string(d)?,
        }),
        kind::WRITE => {
            let durability = match d.u8()? {
                0 => Durability::Default,
                1 => Durability::Async,
                2 => Durability::Group,
                3 => Durability::Sync,
                _ => return d.err("bad durability"),
            };
            let ops = get_list(d, |d| {
                let t = d.u8()?;
                d.op_body(t)
            })?;
            Request::Write { durability, ops }
        }
        kind::GET => Request::Get { key: d.key()? },
        kind::HISTORY => Request::History {
            key: d.key()?,
            range: if d.bool()? { Some(get_range(d)?) } else { None },
            after: if d.bool()? {
                Some((Nanos(d.i64()?), d.u32()?))
            } else {
                None
            },
            limit: d.u32()?,
            reverse: d.bool()?,
        },
        kind::RANGE => Request::Range {
            range: get_range(d)?,
            after: if d.bool()? {
                Some((Nanos(d.i64()?), d.key()?, d.u32()?))
            } else {
                None
            },
            limit: d.u32()?,
        },
        kind::NEXT => Request::Next { n: d.u32()? },
        kind::KEYS => Request::Keys {
            prefix: get_string(d)?,
            after: get_opt_string(d)?,
            limit: d.u32()?,
        },
        kind::STATS => Request::Stats,
        kind::HEALTH => Request::Health,
        kind::WATCH => Request::Watch {
            filter: get_filter(d)?,
            from: if d.bool()? {
                Some(Cursor(get_list(d, |d| Ok((d.u64()?, d.u32()?)))?))
            } else {
                None
            },
            credit: d.u32()?,
        },
        kind::CREDIT => Request::Credit { n: d.u32()? },
        kind::CANCEL => Request::Cancel,
        kind::SUB_CREATE => Request::SubCreate {
            name: get_string(d)?,
            cfg: d.sub_config()?,
        },
        kind::SUB_DELETE => Request::SubDelete {
            name: get_string(d)?,
        },
        kind::SUB_LIST => Request::SubList,
        kind::SUB_INFO => Request::SubInfo {
            name: get_string(d)?,
        },
        kind::FETCH => Request::Fetch {
            name: get_string(d)?,
            consumer: get_string(d)?,
            max: d.u32()?,
        },
        kind::ACK => Request::Ack {
            name: get_string(d)?,
            id: get_id(d)?,
        },
        kind::NACK => Request::Nack {
            name: get_string(d)?,
            id: get_id(d)?,
            delay: if d.bool()? { Some(get_dur(d)?) } else { None },
        },
        kind::CLAIM => Request::Claim {
            name: get_string(d)?,
            consumer: get_string(d)?,
            min_idle: get_dur(d)?,
            max: d.u32()?,
        },
        kind::DLQ => Request::Dlq {
            name: get_string(d)?,
        },
        kind::DLQ_APPLY => Request::DlqApply {
            name: get_string(d)?,
            ids: get_list(d, get_id)?,
            action: match d.u8()? {
                0 => DlqAction::Add,
                1 => DlqAction::Replay,
                2 => DlqAction::Purge,
                _ => return d.err("bad DLQ action"),
            },
        },
        kind::FLUSH => Request::Flush,
        kind::SNAPSHOT => Request::Snapshot,
        kind::BACKUP => Request::Backup {
            dir: get_string(d)?,
        },
        _ => return d.err("unknown request kind"),
    })
}

impl Response {
    /// The whole frame, `len` included.
    #[must_use]
    pub fn encode(&self, req_id: u32) -> Vec<u8> {
        use codec::{put_u8, put_u32, put_u64};
        let (k, body): (u8, Body<'_>) = match self {
            Response::Welcome(w) => (
                kind::WELCOME,
                Box::new(move |b| {
                    codec::put_u16(b, w.ver);
                    put_u64(b, w.features);
                    put_u32(b, w.max_frame);
                    put_u32(b, w.key_max);
                    put_u32(b, w.value_max);
                    put_str(b, &w.server_version);
                }),
            ),
            Response::Results(rs) => (
                kind::RESULTS,
                Box::new(move |b| {
                    put_u32(b, len32(rs.len()));
                    for r in rs {
                        match r {
                            Ok(r) => {
                                put_u8(b, 0);
                                put_op_result(b, r);
                            }
                            Err(e) => {
                                put_u8(b, 1);
                                put_error(b, e);
                            }
                        }
                    }
                }),
            ),
            Response::Key(k) => (
                kind::KEY,
                Box::new(move |b| {
                    put_u8(b, u8::from(k.is_some()));
                    if let Some((k, ke)) = k {
                        codec::put_key_entry(b, k, ke);
                    }
                }),
            ),
            Response::Entries { items, next } => (
                kind::ENTRIES,
                Box::new(move |b| {
                    put_u32(b, len32(items.len()));
                    items.iter().for_each(|e| put_entry(b, e));
                    put_u8(b, u8::from(next.is_some()));
                    if let Some((t, q)) = next {
                        codec::put_i64(b, t.0);
                        put_u32(b, *q);
                    }
                }),
            ),
            Response::KeyedEntries { items, next } => (
                kind::KEYED,
                Box::new(move |b| {
                    put_u32(b, len32(items.len()));
                    for (k, e) in items {
                        put_str(b, k);
                        put_entry(b, e);
                    }
                    put_u8(b, u8::from(next.is_some()));
                    if let Some((t, k, q)) = next {
                        codec::put_i64(b, t.0);
                        put_str(b, k);
                        put_u32(b, *q);
                    }
                }),
            ),
            Response::Keys { items, next } => (
                kind::KEYS_PAGE,
                Box::new(move |b| {
                    put_u32(b, len32(items.len()));
                    items.iter().for_each(|k| put_str(b, k));
                    put_opt_str(b, next.as_deref());
                }),
            ),
            Response::Stats(s) => (
                kind::STATS_R,
                Box::new(move |b| {
                    put_u64(b, s.rev);
                    put_u64(b, s.keys as u64);
                    put_u64(b, s.entries as u64);
                    put_u64(b, s.pending as u64);
                }),
            ),
            Response::Event(e) => (kind::EVENT, Box::new(move |b| put_event(b, e))),
            Response::Lagged(n) => (kind::LAGGED, Box::new(move |b| put_u64(b, *n))),
            Response::Reset { shard } => {
                (kind::RESET, Box::new(move |b| codec::put_u16(b, *shard)))
            }
            Response::End => (kind::END, Box::new(|_| {})),
            Response::Events(es) => (
                kind::EVENTS,
                Box::new(move |b| {
                    put_u32(b, len32(es.len()));
                    es.iter().for_each(|e| put_event(b, e));
                }),
            ),
            Response::Subs(v) => (
                kind::SUBS,
                Box::new(move |b| {
                    put_u32(b, len32(v.len()));
                    for (n, c) in v {
                        put_str(b, n);
                        codec::put_sub_config(b, c);
                    }
                }),
            ),
            Response::SubInfo(i) => (
                kind::SUB_INFO_R,
                Box::new(move |b| {
                    put_u8(b, u8::from(i.config.is_some()));
                    if let Some(c) = &i.config {
                        codec::put_sub_config(b, c);
                    }
                    put_u64(b, i.pending);
                    put_u64(b, i.inflight);
                    put_u64(b, i.dlq);
                }),
            ),
            Response::Bool(v) => (kind::BOOL, Box::new(move |b| put_u8(b, u8::from(*v)))),
            Response::Count(n) => (kind::COUNT, Box::new(move |b| put_u64(b, *n))),
            Response::Ok { server_version } => {
                (kind::OK, Box::new(move |b| put_str(b, server_version)))
            }
            Response::Error(e) => (kind::ERROR, Box::new(move |b| put_error(b, e))),
            Response::Revs(v) => (
                kind::REVS,
                Box::new(move |b| {
                    put_u32(b, len32(v.len()));
                    v.iter().for_each(|r| put_u64(b, *r));
                }),
            ),
        };
        frame(k, req_id, body)
    }

    /// # Errors
    /// Unknown kind or a malformed payload.
    pub fn decode(f: &Frame) -> Result<Self, WireError> {
        let mut d = Dec::new(&f.payload);
        let r = decode_response(f.kind, &mut d).map_err(bad)?;
        done(&d)?;
        Ok(r)
    }

    /// Ends a request (anything but a stream item).
    #[must_use]
    pub fn is_final(&self) -> bool {
        !matches!(
            self,
            Response::Event(_) | Response::Lagged(_) | Response::Reset { .. }
        )
    }
}

fn get_op_result(d: &mut Dec<'_>) -> Result<OpResult, DecodeError> {
    Ok(match d.u8()? {
        0 => OpResult::Put {
            rev: d.u64()?,
            time: Nanos(d.i64()?),
            seq: d.u32()?,
        },
        1 => OpResult::Deleted {
            rev: d.u64()?,
            existed: d.bool()?,
        },
        2 => OpResult::Txn {
            rev: d.u64()?,
            results: get_list(d, get_op_result)?,
        },
        3 => OpResult::Swept {
            rev: d.u64()?,
            removed: d.u64()?,
        },
        4 => OpResult::Count {
            rev: d.u64()?,
            n: d.u64()?,
        },
        5 => OpResult::Fired {
            rev: d.u64()?,
            events: get_list(d, get_event)?,
        },
        _ => return d.err("bad op result"),
    })
}

fn usize_of(v: u64) -> usize {
    usize::try_from(v).unwrap_or(usize::MAX)
}

fn decode_response(k: u8, d: &mut Dec<'_>) -> Result<Response, DecodeError> {
    Ok(match k {
        kind::WELCOME => Response::Welcome(Welcome {
            ver: d.u16()?,
            features: d.u64()?,
            max_frame: d.u32()?,
            key_max: d.u32()?,
            value_max: d.u32()?,
            server_version: get_string(d)?,
        }),
        kind::RESULTS => Response::Results(get_list(d, |d| {
            Ok(if d.bool()? {
                Err(get_error(d)?)
            } else {
                Ok(get_op_result(d)?)
            })
        })?),
        kind::KEY => Response::Key(if d.bool()? {
            Some(d.key_entry()?)
        } else {
            None
        }),
        kind::ENTRIES => Response::Entries {
            items: get_list(d, get_entry)?,
            next: if d.bool()? {
                Some((Nanos(d.i64()?), d.u32()?))
            } else {
                None
            },
        },
        kind::KEYED => Response::KeyedEntries {
            items: get_list(d, |d| Ok((d.key()?, get_entry(d)?)))?,
            next: if d.bool()? {
                Some((Nanos(d.i64()?), d.key()?, d.u32()?))
            } else {
                None
            },
        },
        kind::KEYS_PAGE => Response::Keys {
            items: get_list(d, Dec::key)?,
            next: get_opt_string(d)?.map(Key::from),
        },
        kind::STATS_R => Response::Stats(Stats {
            rev: d.u64()?,
            keys: usize_of(d.u64()?),
            entries: usize_of(d.u64()?),
            pending: usize_of(d.u64()?),
        }),
        kind::EVENT => Response::Event(get_event(d)?),
        kind::LAGGED => Response::Lagged(d.u64()?),
        kind::RESET => Response::Reset { shard: d.u16()? },
        kind::END => Response::End,
        kind::EVENTS => Response::Events(get_list(d, get_event)?),
        kind::SUBS => Response::Subs(get_list(d, |d| Ok((get_string(d)?, d.sub_config()?)))?),
        kind::SUB_INFO_R => Response::SubInfo(SubInfo {
            config: if d.bool()? {
                Some(d.sub_config()?)
            } else {
                None
            },
            pending: d.u64()?,
            inflight: d.u64()?,
            dlq: d.u64()?,
        }),
        kind::BOOL => Response::Bool(d.bool()?),
        kind::COUNT => Response::Count(d.u64()?),
        kind::OK => Response::Ok {
            server_version: get_string(d)?,
        },
        kind::ERROR => Response::Error(get_error(d)?),
        kind::REVS => Response::Revs(get_list(d, Dec::u64)?),
        _ => return d.err("unknown response kind"),
    })
}

/// Splits one encoded frame (with `len`) into a `Frame`, for tests and fuzzing.
///
/// # Errors
/// Truncated or over `max_frame`.
pub fn split(buf: &[u8], max_frame: u32) -> Result<Frame, WireError> {
    if buf.len() < 4 {
        return Err(WireError::new(Code::InvalidArgument, "truncated frame"));
    }
    let len = check_len(
        u32::from_le_bytes(buf[..4].try_into().expect("4")),
        max_frame,
    )?;
    if buf.len() - 4 != len {
        return Err(WireError::new(
            Code::InvalidArgument,
            "frame length mismatch",
        ));
    }
    Frame::parse(&buf[4..])
}

/// `EvPos` of an id (for subscription ops).
#[must_use]
pub fn pos(id: EventId) -> EvPos {
    (id.rev, id.idx)
}

#[cfg(test)]
mod tests;
