# Client libraries

Rust programs use `kivy-time-client`, which speaks the Unix-socket protocol.
Other languages use HTTP or the Redis protocol, which need no kivy-time-specific
library. To embed the database in your own process, with no server, use
`kivy_time_core::Db` (`examples/rust/embedded.rs`).

## Rust: `kivy-time-client`

The crates are not on crates.io. Depend on the git repository, pinned to a
commit (or to a `v<version>` tag once releases exist):

```toml
[dependencies]
kivy-time-client = { git = "https://github.com/shutdown57/kivy-time", rev = "<commit>" }
tokio = { version = "1", features = ["macros", "rt-multi-thread"] }
```

`kivy-time-client` re-exports `kivy_time_core`, so one dependency gives every type:
`Op`, `Value`, `Filter`, `Cursor`, `SubConfig`, and `time::Nanos`, which
converts to and from `jiff::Timestamp`. Build the API docs locally with
`cargo doc -p kivy-time-client --open`.

### Connecting

```rust
use kivy_time_client::{Backoff, Client};

let c = kivy_time_client::retry(Backoff::default(), || {
    Client::connect("/run/kivy-time/kivy-time.sock".as_ref(), None)
})
.await?;
println!("server {}", c.welcome().server_version);
```

- **One connection carries many requests.** A `Client` is one socket
  connection. Requests are pipelined: any number can be in flight, and
  clones share the connection.
- **The handshake.** `connect` agrees on the protocol version. The
  `Welcome` it returns carries the server version and the limits (frame,
  key and value sizes).
- **Tokens.** The socket decides access by the peer's Unix uid and gid
  (`[unix]` config), not by token. The token argument is sent in the
  handshake and not checked today.

### Writing

| Method | Use |
|---|---|
| `write(ops, durability)` | Any number of ops in one request. One result per op, in order. |
| `write_one(op, durability)` | One op; its error becomes `Err`. |
| `write_retry(ops, durability, backoff)` | Like `write`, resending ops that failed with a transient error. |

`Durability::Default` uses the server's `[durability] default`. `Async`,
`Group` and `Sync` are in [durability.md](durability.md).

Ops come from `kivy_time_core`: `Op::Set`, `Op::Append`, `Op::Del`, `Op::Repeat`,
`Op::Defer`, `Op::Txn`. `Op::cas(key, mod_rev, op)` is a compare-and-set;
`mod_rev` 0 means create-only.

### Reading

`get`, `history`, `range`, `next_due`, `keys` and `stats` read the latest
published state. Pages return `(items, next)`: pass `next` back to get the
following page.

### Errors and retries

`ClientError::code()` gives the error-table code ([errors.md](errors.md)).
`is_transient()` is true for `OVERLOADED`, `UNAVAILABLE`, `RATE_LIMITED`,
`TIMEOUT` and a lost connection.

- **`retry(backoff, f)`** runs `f` until it succeeds, fails with a
  non-transient error, or runs out of tries.
- **`Backoff::default()`** starts at 50 ms, doubles up to 5 s, with jitter
  (each pause is between half and all of the step), for 10 tries in all.
- **Duplicates.** `write_retry` may apply an op twice if a reply was lost.
  Use it only for ops that are safe to repeat: a `Set` of a single key, a
  `Del`. For anything else, make the op idempotent, e.g. with a
  compare-and-set.

### Watching

| Type | Behaviour |
|---|---|
| `Client::watch(filter, from, window)` | A stream on one connection. `window` is the credit: how many events the server may send ahead. Dropping it cancels the stream. |
| `Resume::new(path, token, filter, from, window)` | A watch that reconnects with backoff after a disconnect or server restart, and resumes after the last event it returned. Save `resume.cursor()` to continue after your process restarts. |

`next()` returns `Response::Event`, `Response::Lagged(n)` (you were too slow
and `n` events were dropped) or `Response::Reset { shard }` (the server no
longer holds events after your cursor; the stream continues from now).
`Cursor::default()` starts with every retained event.

A watch is best effort. For at-least-once processing, use a durable
subscription: `sub_create`, `fetch`, `ack`, `nack`, `claim`, `dlq`,
`dlq_apply` ([events.md](events.md)).

### Example

`examples/rust/client.rs` shows the whole flow: connecting with retry, a
`Resume` watch, a `write_retry`, and receiving the event. Run it against a
server:

```sh
KIVY_TIME_SOCKET=$XDG_RUNTIME_DIR/kivy-time/kivy-time.sock cargo run -p kivy-time-client --example client
```

## Other languages

| Protocol | Good for | Reference |
|---|---|---|
| HTTP + SSE / WebSocket | any language, browsers, remote clients with tokens | [http.md](http.md), [openapi.json](openapi.json) (OpenAPI 3.1, also served at `/v1/openapi.json`) |
| Redis protocol | languages with a Redis client; pipelining | [resp.md](resp.md). Send `KT.*` commands with your client's raw-command call, e.g. `r.execute_command("KT.SET", ...)` in redis-py, `redis.call(...)` in ioredis. |
| Unix socket | local, lowest latency | [protocol.md](protocol.md): framing, handshake, flow control, every message |

- **Generated clients.** OpenAPI generators can produce an HTTP client from
  `openapi.json`. Error bodies are RFC 9457 problem documents with a stable
  `code`.
- **Tested Redis clients.** `tests/clients/run.sh` checks redis-py, ioredis,
  go-redis, Jedis and redis-rs against the RESP frontend.

[examples/](../examples/README.md) has working Python, Node and shell
clients, including webhook receivers that check signatures.
