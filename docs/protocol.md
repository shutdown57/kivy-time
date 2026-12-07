# Binary protocol (Unix socket)

Protocol version **1**. The version is tracked separately from the crate
version. Code: `crates/loop-proto` (the frame and message codec) and
`crates/loop-server/src/unix.rs` (the server).

## Frames

All integers are little-endian.

```
[u32 len][u8 kind][u16 flags][u32 req_id][payload]
```

- `len` counts everything after itself (at least 7 bytes).
- A `len` over `max_frame` (`[unix] max_frame_bytes`, default 16 MiB) is refused with `TOO_LARGE` before anything is allocated, and the connection closes.
- `flags` is reserved and always 0.
- Requests have kinds below 128; responses have kinds 128 and up.
- Payload fields use the WAL codec (`loop_core::codec`):
  - strings and bytes: `u32` length, then the bytes
  - `Option`: a `u8` 0/1, then the value
  - lists: a `u32` count, then the items
  - durations: `u64` nanoseconds
  - times: `i64` nanoseconds since the Unix epoch
  - ops and values: the same encoding as in the WAL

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

| Kind | Request | Response |
|---|---|---|
| 1 | `Hello` | `Welcome` (128) |
| 2 | `Write { durability u8, ops [Op] }` (durability: 0 = server default, 1 async, 2 group, 3 sync) | `Results` (129): one `Ok(OpResult)` or `Err(error)` per op |
| 3 | `Get { key }` | `Key` (130): `Option<(key, KeyEntry)>` |
| 4 | `History { key, range?, after?, limit, reverse }` | `Entries` (131): entries plus the next cursor |
| 5 | `Range { range, after?, limit }` | `KeyedEntries` (132) |
| 6 | `Next { n }` | `KeyedEntries` |
| 7 | `Keys { prefix, after?, limit }` | `Keys` (133) |
| 8 | `Stats` | `Stats` (134) |
| 9 | `Health` | `Ok { server_version }` (144) |
| 10 | `Watch { filter, from: Option<Cursor>, credit u32 }` | a stream of `Event` (135), `Lagged` (136) and `Reset` (137), ended by `End` (138) |
| 11 | `Credit { n }` | none |
| 12 | `Cancel` | `End` |
| 13–22 | `SubCreate`, `SubDelete`, `SubList`, `SubInfo`, `Fetch`, `Ack`, `Nack`, `Claim`, `Dlq`, `DlqApply` | `Bool` (142), `Subs` (140), `SubInfo` (141), `Events` (139), `Count` (143) |
| 23 | `Flush` (wait until all writes so far are durable) | `Bool(true)` |
| 24 | `Snapshot` (snapshot every shard now) | `Revs` (146): one rev per shard |
| 25 | `Backup { dir str }` (back up a consistent cut into a new directory on the server) | `Revs`: each shard's rev at the cut |

Any request can instead be answered by `Error` (145): `{ code u16, message str, details str }`. `details` is reserved and empty.

`limit` is capped at 10,000. Paged requests (`History`, `Range`, `Keys`) return `next`; pass it back as `after` to get the next page.

## Flow control and cancel

`Watch` is the only stream:

- The server sends at most as many stream items as the client has granted. The first grant is `credit` in the request; more comes with `Credit { n }`, sent under the stream's req_id.
- `Cancel`, under the stream's req_id, stops the stream. The server answers `End`, and the id is free again.
- A watcher whose server-side queue (`[events] subscriber_queue`) overflows is disconnected from that stream, which ends with `End`.
- The Rust client grants credit again each time half of its window has been used.

Paged requests are not streamed (a simplification of plan.md); they return one page per request.

## Errors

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
- When the connection limit (`[unix] max_connections`) is reached, the server sends `OVERLOADED` with req_id 0 and closes the connection.

## Shutdown

On SIGTERM or SIGINT the server stops accepting connections, ends every stream with `End`, lets requests in flight finish (up to `[server] shutdown_timeout_ms`), removes the socket file, and flushes the shards.
