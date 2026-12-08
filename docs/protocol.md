# Binary protocol (Unix socket)

Protocol version **1**. The version is tracked separately from the crate
version. Code: `crates/kivy-time-proto` (the frame and message codec) and
`crates/kivy-time-server/src/unix.rs` (the server).

## Frames

All integers are little-endian.

```
[u32 len][u8 kind][u16 flags][u32 req_id][payload]
```

- `len` counts everything after itself (at least 7 bytes).
- A `len` over `max_frame` (`[unix] max_frame_bytes`, default 16 MiB) is refused with `TOO_LARGE` before anything is allocated, and the connection closes.
- `flags` is reserved and must be 0. A request with other flags gets `INVALID_ARGUMENT` under its req_id; the connection stays open.
- Requests have kinds below 128; responses have kinds 128 and up.
- Payload fields use the WAL codec (`kivy_time_core::codec`):
  - strings and bytes: `u32` length, then the bytes
  - `Option`: a `u8` 0/1, then the value
  - lists: a `u32` count, then the items
  - durations: `u64` nanoseconds
  - times: `i64` nanoseconds since the Unix epoch
  - ops and values: the same encoding as in the WAL (`kivy_time_core::codec`, `put_op_body` / `put_value`)
  - booleans: a `u8` 0/1

### Shared encodings

| Name | Layout |
|---|---|
| `Value` | `u8` tag, then: 0 none; 1 string (str); 2 int (`i64`); 3 float (`u64` IEEE bits); 4 bool (`u8`); 5 json (str, the JSON text); 6 bytes |
| `TimeRange` | `start i64, end i64` (ns, half-open) |
| `Filter` | `u8` tag (0 = one key, 1 = key prefix), then str |
| `EventId` | `shard u16, rev u64, idx u32`. As text: `shard-rev-idx` |
| `Cursor` | list of `(rev u64, idx u32)`, one per shard |
| `Entry` | `time i64, seq u32, Value, state u8` (0 pending, 1 fired, 2 silent) |
| `Event` | `shard u16, delivery_count u32, rev u64, idx u32, key str, seq u32, time i64, Value, fired_at i64, late_by_ns i64, missed u64` |
| `SubConfig` | `Filter, ack_wait_ns u64, max_inflight u32, max_deliveries u32, backoff [u64 ns], ordered_per_key u8, deliver u8` (0 all, 1 new, 2 from: then `i64` ns) |
| `Mode` | `u8` 1 = single; 2 = history, then `Option<u64> max_entries, Option<i64> max_age_ns` |
| `KeyEntry` | `key str, id u64, Mode, next_seq u32, create_rev u64, mod_rev u64, version u64, created i64, updated i64`, a `u32` count of entries (`time i64, seq u32, state u8, Value` each), then `Option` of the schedule (the WAL's `put_spec` layout, `anchor i64, fired u64, template Value, next_time i64, next_seq u32`) |
| `OpResult` | `u8` tag, then: 0 put `rev u64, time i64, seq u32`; 1 deleted `rev u64, existed u8`; 2 txn `rev u64, [OpResult]`; 3 swept `rev u64, removed u64`; 4 count `rev u64, n u64`; 5 fired `rev u64, [Event]` |
| error | `code u16, message str, details str` (`details` is reserved and empty) |

## Handshake

The first frame must be `Hello` (req_id 0):

```
Hello { min_ver u16, max_ver u16, features u64, token Option<str> }
```

The server answers `Welcome` or `Error`, both with req_id 0:

```
Welcome { ver u16, features u64, max_frame u32, key_max u32, value_max u32, server_version str }
```

- A version range that does not include 1 gets `UNPROCESSABLE`.
- Any other first frame gets `INVALID_ARGUMENT`.
- The connection closes after an `Error` here.
- On the Unix socket the peer is checked with `SO_PEERCRED` (`[unix] peer_uids`, `peer_gid`). A refused peer gets `FORBIDDEN`. The token is accepted but not checked: an allowed peer has full access. Tokens and scopes apply to HTTP and RESP ([security.md](security.md)).

## Requests and responses

Many requests can be in flight on one connection. Responses come back in any order, matched by `req_id`. A `req_id` still in flight cannot be reused: the server answers `INVALID_ARGUMENT` under that id. Clients wrap ids around and skip ones in flight.

| Kind | Request (payload) | Response |
|---|---|---|
| 1 | `Hello { min_ver u16, max_ver u16, features u64, token Option<str> }` | `Welcome` (128) |
| 2 | `Write { durability u8, ops [u8 op tag + op body] }` (durability: 0 = server default, 1 async, 2 group, 3 sync) | `Results` (129): a list, per op `u8` 0 + `OpResult` or `u8` 1 + error |
| 3 | `Get { key str }` | `Key` (130): `Option<KeyEntry>` |
| 4 | `History { key str, range Option<TimeRange>, after Option<(time i64, seq u32)>, limit u32, reverse u8 }` | `Entries` (131): `[Entry]`, then `next Option<(time i64, seq u32)>` |
| 5 | `Range { range TimeRange, after Option<(time i64, key str, seq u32)>, limit u32 }` | `KeyedEntries` (132): `[(key str, Entry)]`, then `next Option<(time i64, key str, seq u32)>` |
| 6 | `Next { n u32 }` | `KeyedEntries`, `next` always absent |
| 7 | `Keys { prefix str, after Option<str>, limit u32 }` | `Keys` (133): `[str]`, then `next Option<str>` |
| 8 | `Stats` | `Stats` (134): `rev u64, keys u64, entries u64, pending u64` |
| 9 | `Health` | `Ok` (144): `server_version str` |
| 10 | `Watch { Filter, from Option<Cursor>, credit u32 }` | a stream of `Event` (135), `Lagged` (136: `dropped u64`) and `Reset` (137: `shard u16`), ended by `End` (138, empty) |
| 11 | `Credit { n u32 }` | none |
| 12 | `Cancel` (empty) | `End` |
| 13 | `SubCreate { name str, SubConfig }` | `Bool` (142: `u8`), true |
| 14 | `SubDelete { name str }` | `Bool` true, or `NOT_FOUND` |
| 15 | `SubList` | `Subs` (140): `[(name str, SubConfig)]` |
| 16 | `SubInfo { name str }` | `SubInfo` (141): `Option<SubConfig>, pending u64, inflight u64, dlq u64`; an unknown name gets `NOT_FOUND` |
| 17 | `Fetch { name str, consumer str, max u32 }` | `Events` (139): `[Event]` |
| 18 | `Ack { name str, EventId }` | `Bool`: false if it was not in flight (already acked, or unknown) |
| 19 | `Nack { name str, EventId, delay Option<u64 ns> }` | `Bool`: false if it was not in flight |
| 20 | `Claim { name str, consumer str, min_idle u64 ns, max u32 }` | `Events` |
| 21 | `Dlq { name str }` | `Events` |
| 22 | `DlqApply { name str, ids [EventId], action u8 }` (1 replay, 2 purge) | `Count` (143: `u64`), the events changed. Action 0 (add) is refused with `INVALID_ARGUMENT`: events reach the DLQ only by running out of deliveries |
| 23 | `Flush` (wait until all writes so far are durable) | `Bool` true |
| 24 | `Snapshot` (snapshot every shard now) | `Revs` (146): `[u64]`, one rev per shard |
| 25 | `Backup { dir str }` (back up a consistent cut into a new directory on the server) | `Revs`: each shard's rev at the cut |

Any request can instead be answered by `Error` (145).

- **Limits:**
  - `limit`, `n` and `max` are clamped to 1 ..= `[limits] list_max` (0 means 1).
  - A `Write` with more than `[limits] batch_max_ops` ops, or holding a transaction with more than `txn_max_ops` ops plus conditions, gets one `TOO_LARGE` `Error` (not `Results`), and nothing is applied.
  - Keys and values are checked against `key_max` / `value_max` (sent in `Welcome`) per op.
- **Paging:** `History`, `Range` and `Keys` return `next`; pass it back as `after` to get the next page.
- **Features:** `Hello.features` is ignored and `Welcome.features` is 0. New messages will come with feature bits ([versioning.md](versioning.md)).

## Errors and closing

| What happens | Answer | Connection |
|---|---|---|
| A frame shorter than its header, or over `max_frame` | `INVALID_ARGUMENT` / `TOO_LARGE` with req_id 0 | closed |
| No frame for `[unix] idle_timeout_secs` (0 = never) | `TIMEOUT` with req_id 0 | closed |
| An unknown kind, or a payload that doesn't decode | `INVALID_ARGUMENT` under the frame's req_id | stays open |
| Nonzero `flags` | `INVALID_ARGUMENT` under the req_id | stays open |
| `Hello` after the handshake | `INVALID_ARGUMENT` under the req_id | stays open |
| A req_id that is still in flight | `INVALID_ARGUMENT` under that req_id | stays open |
| `[unix] max_connections` reached | `OVERLOADED` with req_id 0 | closed |

## Flow control and cancel

`Watch` is the only stream:

- The server sends at most as many stream items as the client has granted. The first grant is `credit` in the request; more comes with `Credit { n }`, sent under the stream's req_id. `Credit` for a req_id that is not a stream is ignored.
- `Cancel` under a req_id aborts that request, stream or not. The server answers `End`, and the id is free again. `Cancel` for an id not in flight gets no answer.
- A watcher whose server-side queue (`[events] subscriber_queue`) overflows gets `Lagged`, and the stream ends with `End`. Resume with `from` set to the last event's cursor.
- The Rust client grants credit again each time half of its window has been used.

Paged requests are not streamed; they return one page per request.

## Error codes

Every code with its HTTP status and RESP prefix is in [errors.md](errors.md).

| code | name | CLI exit |
|---|---|---|
| 1 | NOT_FOUND | 3 |
| 2 | CONFLICT | 4 |
| 3 | INVALID_ARGUMENT | 2 |
| 4 | UNPROCESSABLE | 2 |
| 5 | UNSUPPORTED_MEDIA | 2 |
| 6 | TOO_LARGE | 2 |
| 7 | UNAUTHENTICATED | 5 |
| 8 | WRONG_CREDENTIALS | 5 |
| 9 | FORBIDDEN | 5 |
| 10 | RATE_LIMITED | 6 |
| 11 | OVERLOADED | 6 |
| 12 | UNAVAILABLE | 6 |
| 13 | TIMEOUT | 7 |
| 14 | INTERNAL | 1 |

- Unknown codes decode as `INTERNAL`.

## Shutdown

On SIGTERM or SIGINT the server stops accepting connections, ends every stream with `End`, lets requests in flight finish (up to `[server] shutdown_timeout_ms`), removes the socket file, and flushes the shards.
