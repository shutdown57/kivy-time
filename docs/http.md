# HTTP API

Base URL: `http://127.0.0.1:7170` by default (`[http] listen`; docs/config.md).
Routes live under `/v1`.

- **Request bodies:** JSON, with `Content-Type: application/json`.
- **Keys in paths:** percent-encoded, so `jobs/a` is `/v1/keys/jobs%2Fa`. A key is non-empty UTF-8 with no control characters (else `400`), at most `[limits] key_max_bytes` bytes (else `413`).
- **Errors:** RFC 9457 `application/problem+json`, with fields `type`, `title`, `status`, `detail`, `code` and `request_id`. Every code, with its status, is in [errors.md](errors.md).
- **Request ids:** every response carries `X-Request-Id`. A client's own id is kept when it is 1 to 64 visible ASCII characters (no spaces); otherwise the server makes one.
- **Examples:** [examples/python/http_sse.py](../examples/python/http_sse.py) (SSE) and [examples/node/http_ws.mjs](../examples/node/http_ws.mjs) (WebSocket).
- **OpenAPI 3.1:** `GET /v1/openapi.json`, also checked in as [openapi.json](openapi.json). It is generated from the handlers, and a test fails when the file is stale (`UPDATE_OPENAPI=1 cargo test -p kivy-time-server --test http openapi` rewrites it).
- **HTTPS:** set `[http] tls_cert` and `tls_key` (PEM). HTTP/2 is negotiated with ALPN. A new certificate is picked up on SIGHUP.
- **Tracing:** a valid W3C `traceparent` header puts its trace id on the request's log lines (`trace_id`), next to `request_id`.
- **Compression:** gzip for clients that send `Accept-Encoding: gzip` (`[http] compression`). Event streams are not compressed.

## Auth

`Authorization: Bearer kt_...`. Create tokens with `kivy-time token create` and list them in `[[auth.tokens]]`. A token is `kt_` plus 36 base62 characters; tokens made before the project was renamed (`loop_...`) still work.

- **Without tokens:** no header is needed, which the server allows only on a loopback address.
- **Scopes:**
  - `read`, `write` and `admin`; `admin` includes the other two.
  - A scope can be limited to a key prefix, e.g. `read:jobs/`.
  - Listings (`/keys`, `/range`, `/at`, `/next`, `/subs`) show only the keys a token can read. They filter each page after reading it, so a page can be short or even empty while `next_cursor` is set: keep paging until there is no cursor.
  - Watch and subscription filters must fall inside the token's scope.
- **Errors:**
  - no token: `401 UNAUTHENTICATED`
  - unknown token: `401 WRONG_CREDENTIALS`
  - both `401`s carry `WWW-Authenticate: Bearer`
  - missing scope: `403 FORBIDDEN`
  - over `rate_per_sec`: `429 RATE_LIMITED` with `Retry-After`
- `/health`, `/livez`, `/ready`, `/readyz`, `/v1/openapi.json` and `/metrics` (with `metrics_public`) need no token.

### Browsers

- **CORS:** list the page origins in `[http] allowed_origins` (`"*"` allows any). Preflights are answered, and the headers the API uses (`ETag`, `Link`, `Retry-After`, `X-Request-Id`, `Idempotent-Replayed`) are exposed.
- **Tickets:** `EventSource` and `WebSocket` can't send an `Authorization` header. `POST /v1/tickets` (with the token) returns `201 {"ticket": "ktt_…", "expires_in_secs": 30}`.
  - Pass it as `?ticket=` on a `GET` of `/v1/watch`, `/v1/ws` or `/v1/subs/{name}/events`, without an `Authorization` header (a request with the header ignores the ticket). It is accepted nowhere else.
  - A ticket works once, carries the token's scopes, and expires after `ticket_ttl_secs`. An unknown, used or expired one is `401 WRONG_CREDENTIALS`.
  - Redeeming a ticket does not count against the token's rate limit.
  - The access log records the path only, so tickets don't reach the logs.

## Common query options

| Option | Meaning |
|---|---|
| `time_format` | Output time format (`rfc3339` default, `ns`, `s`, ...; numeric formats are JSON numbers) |
| `tz` | Zone for time input and output (default `[time] default_tz`) |
| `durability` | `async`, `group`, `sync` for writes (default `[durability] default`) |

Times in input accept everything `kivy-time time convert` does: RFC 3339, `+10m`, `in 2h`, epoch numbers, and so on.

## Keys

| Route | |
|---|---|
| `PUT /v1/keys/{key}` | Write (body below). `200 {rev, seq, entry_id}` with `ETag: "<rev>"` |
| `POST /v1/keys` | Write under a key generated from the entry's time (below); `201 {key, rev, seq, entry_id}` |
| `GET /v1/keys/{key}` / `HEAD` | `200 {key, mode, entries, create_rev, mod_rev, version, repeating, latest}`, `latest` being an entry; `ETag: "<mod_rev>"` |
| `DELETE /v1/keys/{key}` | `204`, or `404` |
| `POST /v1/keys/{key}/defer` | `{"to": time}`: moves the pending entry; `200 {rev, seq, entry_id}` of the new entry |
| `POST /v1/keys/{key}/entries` | Appends an entry (history key; a single key is `409`); `201 {rev, seq, entry_id}` |
| `GET /v1/keys/{key}/entries` | `from`, `to`, `limit` (default 100), `reverse`, `cursor`; `{items, next_cursor}` |
| `DELETE /v1/keys/{key}/entries/{time_ns}:{seq}` | Deletes one entry; `204`, or `404` |

An entry is `{time, seq, entry_id, state, type, value}`: `state` is `pending`, `fired` or `silent`, and `type` is the value's type.

**Conditional writes** (`PUT` and `DELETE` on `/v1/keys/{key}`):

- `If-Match: "<mod_rev>"` makes the write a compare-and-set. Only a strong tag works; anything else (`W/"3"`, `*`) is `400`.
- `If-None-Match: *` creates the key only if it is missing. Any other `If-None-Match` value is `400`.
- With both headers, `If-Match` wins.
- A failed condition is `412 CONFLICT`.
- A conditional `PUT` runs as a one-op transaction, so it answers `{rev, results: [{rev, seq, entry_id}]}` rather than the plain write's body.

Write body (every field is optional):

```json
{"time": "2026-12-10T15:00:00Z", "value": {"any": "json"}, "type": "json",
 "fire": false, "history": true, "max_entries": 10, "max_age": "7d",
 "every": "10s", "schedule": "0 9 * * mon-fri", "count": 5, "until": "+1d", "catch_up": "one"}
```

- `time` defaults to now. A time that is already past (now included) is stored silently, with no event, unless `fire` is set.
- Value types:
  - Without `type`, JSON strings, integers, floats, booleans and null map to the same value type; arrays and objects become `json`.
  - `type` can force `string`, `int`, `float`, `bool`, `json`, `bytes` (as hex) or `none`.

### Generated keys

`POST /v1/keys` takes the write body and makes the key from the entry's time:
`prefix` + the time in `key_format`, written in `key_tz`. All three are query
parameters; the last two default to `[time] key_format` (`rfc3339:9`) and
`key_tz` (`UTC`). See [formats.md](formats.md#generated-keys).

```sh
curl -X POST 'localhost:7170/v1/keys?prefix=temp/' -H 'content-type: application/json' -d '{"value": 21.5}'
# {"key":"temp/2026-12-07T09:51:03.123456789Z","rev":7,"seq":0,"entry_id":"1796637063123456789:0"}
```

- **Never overwrites.** The write is create-only. If the key exists, the
  server tries `<key>-1`, `<key>-2`, … up to 64 times, then answers `409`.
- **Scopes** are checked on the final key, so a token with `write:temp/` must
  send `prefix=temp/`.
- **Retries:** send `Idempotency-Key`. Without it, a retried request writes a
  second key.
- **Not in `txn`/`batch`**: those ops name their keys.
- Generated keys contain `:` and `+`; percent-encode them in paths.

## Queries

| Route | |
|---|---|
| `GET /v1/at?t=2026-12-10` | Entries in the span `t` names (here, the whole day) |
| `GET /v1/range?from=&to=` | Entries with `from <= time < to` |
| `GET /v1/next?n=10` | The next pending entries |
| `GET /v1/keys?prefix=` | Key names |

Paged routes accept `limit` (default 100, at most `[limits] list_max`; 0 means 1) and return `{items, next_cursor}`, plus a `Link: <...>; rel="next"` header. To get the next page, pass `cursor=<next_cursor>`. Items of `at`, `range` and `next` are entries with their `key`. `next` takes `n` (default 10) instead of `limit` and is not paged.

## Transactions and batches

- `POST /v1/txn` takes `{"conds": [{"key", "mod_rev"} | {"key", "value", "type"?}], "ops": [op]}`. It is all or nothing, and every key must be in one shard (otherwise `422`, naming a `{tag}` to share). It answers `{rev, results: [...]}`, one result per op. A failed condition is `409 CONFLICT`.
- `POST /v1/batch` takes `{"ops": [op]}` and applies each op on its own. The response is `{"results": [{"ok": {...}} | {"error": problem}]}`.
- Op results: a write `{rev, seq, entry_id}`; a delete `{rev, deleted}` (`rev` is 0 when nothing was deleted).
- An op is `{"op": "set"|"append"|"del"|"del_entry"|"defer", "key": ..., ...}`. `set` and `append` take the write body fields; `del_entry` takes `entry_id`; `defer` takes `to`.
- **`Idempotency-Key`:**
  - Accepted on `POST /v1/txn`, `POST /v1/batch` and `POST /v1/keys`.
  - The first response for a (token, key) pair is kept for `[http] idempotency_ttl_secs` and replayed, with `Idempotent-Replayed: true`.
  - The same key with a different body returns `422`; a key whose request is still running returns `409`.
  - A request that is cancelled before it answers (the client hung up) frees its key, so a retry runs again.
  - Kept responses are stored in memory, so they are lost on restart.

## Events (SSE)

`GET /v1/watch?filter=tick` watches one key; `filter=jobs/*` watches a prefix, and `*` or nothing watches everything.

- Event types:
  - `event: due`: the event as JSON; `id:` is a resume cursor
  - `event: lagged`: the client was too slow and events were dropped
  - `event: reset`: history was trimmed past the cursor; the stream resumes from now
- **Resuming:** send `Last-Event-ID` (or `?cursor=`). Events still within `[events] replay_window_secs` / `replay_max_events` are replayed; older history gives `reset`.
- The stream opens with `retry:` (`sse_retry_ms`) and a `: kivy-time` comment, so proxies and clients see it at once; a keep-alive comment follows every `sse_keepalive_secs`.
- Headers: `Content-Type: text/event-stream`, `Cache-Control: no-cache` and `X-Accel-Buffering: no` (nginx doesn't buffer it).
- A watcher that falls more than `[events] subscriber_queue` events behind gets `lagged`, and the stream ends. Reconnect with the last `id:` to resume.
- More than `max_streams` open streams gets `503 OVERLOADED`.
- Browsers allow about 6 HTTP/1.1 connections per origin, so put the API behind HTTP/2 for many streams.

### WebSocket

`GET /v1/ws?filter=&cursor=` is the same watch over a WebSocket. It resumes only from `?cursor=` (WebSocket has no `Last-Event-ID`). The server sends JSON text messages:

- `{"type": "due", "cursor", "event"}`
- `{"type": "lagged", "dropped"}`
- `{"type": "reset", "shard"}`

- **Origin:** a browser `Origin` must be in `allowed_origins`, otherwise `403`. Clients that send no `Origin` are not checked.
- **Pings:** sent every `ws_ping_secs`.
- **Client messages:** anything the client sends besides pongs and close is ignored. Messages over `ws_max_message_bytes` close the connection.
- **Close codes:** a client too slow for `[events] subscriber_queue` gets `lagged`, then close `1013` ("too slow"). Shutdown closes with `1001`. A watch that ends otherwise closes with `1000` ("end").
- **Limits:** WebSockets count against `max_streams`.

## Subscriptions

| Route | |
|---|---|
| `POST /v1/subs` | `{"name", "filter", "ack_wait", "max_deliveries", "max_inflight", "ordered_per_key", "deliver": "new"/"all"/time}`; `deliver` defaults to `new`. `201 {name, filter, ack_wait_ms, max_deliveries, max_inflight, ordered_per_key}`, also when the same config already exists; another config under the name is `409` |
| `GET /v1/subs` | `{items: [config]}` |
| `GET /v1/subs/{name}` | The config plus `pending`, `inflight` and `dlq` counts |
| `DELETE /v1/subs/{name}` | `204`, or `404` |
| `POST /v1/subs/{name}/read` | `{"consumer", "max", "wait": "5s"}` (defaults `http`, 10, no wait): long poll; the wait is capped under the request timeout. `{items: [event]}` |
| `GET /v1/subs/{name}/events?consumer=` | SSE (consumer `sse` by default): `due` events, with `id:` set to the event id |
| `POST /v1/subs/{name}/ack`, `POST /v1/subs/{name}/nack` | `{"id"}` or `{"ids": [...]}`; `nack` also takes `delay`. `{"acked": [bool]}` / `{"nacked": [bool]}`, one per id: false when it was not in flight |
| `POST /v1/subs/{name}/claim` | `{"consumer", "min_idle", "max"}` (defaults `http`, `60s`, 10); `{items: [event]}` |
| `GET /v1/subs/{name}/dlq` | `{items: [event]}` |
| `POST /v1/subs/{name}/dlq` | `{"action": "replay"/"purge", "ids": [...]}`; `{"changed": n}` |

Events are the JSON of [events.md](events.md#due-events), with the id as `shard-rev-idx`.

- **Scopes:** creating a subscription needs both `read` and `write` on its filter; deleting or changing it needs `write`; reading, acking and the event stream need `read`.
- **Event stream errors:** if fetching fails (the subscription was deleted, a shard stopped), the stream sends one `event: error` whose data is the problem JSON, then ends. Reconnect if you want to go on.

## Other

| Route | Scope | |
|---|---|---|
| `GET /v1/time/convert?t=&format=` | any | Parse and format a time |
| `POST /v1/admin/reload` | admin | `202 {"reloading": true}`; same as SIGHUP (log filter, tokens, TLS certificate). The reload runs in the background |
| `POST /v1/admin/flush` | admin | `{"flushed": true}` once everything written so far is durable |
| `POST /v1/admin/snapshot`, `/v1/admin/compact` | admin | `{"revs": [...]}`, each shard's snapshot rev |
| `GET /v1/admin/stats` | admin | `{rev, keys, entries, pending, shards: [{shard, rev, durable_rev, flush_lag_revs, keys, entries, pending, events}]}` |
| `GET /v1/admin/info` | admin | `{server_version, uptime_secs, shards, tokens, rev, keys, entries, pending}`; `shards` is the count (per-shard numbers are in `stats`), `tokens` whether tokens are configured |
| `GET /v1/admin/config` | admin | The running config as TOML (`application/toml`), including what a reload changed. Tokens appear as their `sha256` hashes; webhook secrets as `whsec_<hidden>` |
| `GET /v1/admin/metrics` | admin | Prometheus, for `metrics_public = false` |
| `POST /v1/admin/backup` `{"dir": "/abs/path"}` | admin | Backs up a consistent cut into a new server-side directory; returns `BACKUP.json`. An existing directory or a relative path → 400 |
| `GET /health`, `/livez` | none | `{status: "ok", server_version, shards}` |
| `GET /ready`, `/readyz` | none | `{status: "ready"}`; `503` while shutting down |
| `GET /metrics` | none (`metrics_public`, the default) | Prometheus. `404` when `[metrics] enabled = false` or `metrics_public = false` |

## Status codes

| Status | Code | When |
|---|---|---|
| 400 | `INVALID_ARGUMENT` | The request is malformed: bad JSON, a bad time, key, cursor or query parameter |
| 401 | `UNAUTHENTICATED` / `WRONG_CREDENTIALS` | No token; a bad token or ticket |
| 403 | `FORBIDDEN` | The token lacks the scope |
| 404 | `NOT_FOUND` | No such key, entry, subscription or route |
| 405 | `INVALID_ARGUMENT` | The route exists, the method doesn't; `Allow` lists the methods |
| 409 | `CONFLICT` | A transaction condition failed, the key exists (generated keys), the key is single (append), a subscription exists with another config, an idempotent request is still running |
| 412 | `CONFLICT` | `If-Match` / `If-None-Match` failed |
| 413 | `TOO_LARGE` | Body, key, value or op count over its limit |
| 415 | `UNSUPPORTED_MEDIA` | A body without `Content-Type: application/json` |
| 422 | `UNPROCESSABLE` | Well-formed but can't be done: keys of a transaction in different shards, an `Idempotency-Key` reused with another body |
| 429 | `RATE_LIMITED` | Over the token's rate; `Retry-After` says when |
| 503 | `OVERLOADED` / `UNAVAILABLE` | Too many requests or streams (`Retry-After`), over the memory budget; shutting down |
| 504 | `TIMEOUT` | Over `request_timeout_ms` |

`400` means the input could not be read; `422` means it was read but can't be applied.

## Limits and timeouts

All of these are in `[http]`:

- **Header read timeout** (slowloris protection) and **max header size**: past either, the connection is closed.
- **Body limit:** returns `413 TOO_LARGE`.
- **Request timeout:** returns `504 TIMEOUT`. It applies to request/response routes only.
- **Concurrency limit:** returns `503 OVERLOADED` with `Retry-After: 1`. It applies to request/response routes only.
- **Shutdown:** once shutdown starts, new requests get `503 UNAVAILABLE`.
- **Connection limit:** extra connections are closed right after they are accepted.
- **HTTP/2:** a cap on streams per connection.
