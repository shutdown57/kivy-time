# HTTP API

Base URL: `http://127.0.0.1:7170` by default (`[http] listen`; docs/config.md).
Routes live under `/v1`.

- **Request bodies:** JSON, with `Content-Type: application/json`.
- **Keys in paths:** percent-encoded, so `jobs/a` is `/v1/keys/jobs%2Fa`. Keys may contain any characters.
- **Errors:** RFC 9457 `application/problem+json`, with fields `type`, `title`, `status`, `detail`, `code` and `request_id`. The codes are listed in docs/protocol.md.
- **OpenAPI 3.1:** `GET /v1/openapi.json`, also checked in as docs/openapi.json. It is generated from the handlers, and a test fails when the file is stale (`UPDATE_OPENAPI=1 cargo test -p loop-server --test http openapi` rewrites it).
- **HTTPS:** set `[http] tls_cert` and `tls_key` (PEM). HTTP/2 is negotiated with ALPN. A new certificate is picked up on SIGHUP.
- **Tracing:** a valid W3C `traceparent` header puts its trace id on the request's log lines (`trace_id`), next to `request_id`.
- **Compression:** gzip for clients that send `Accept-Encoding: gzip` (`[http] compression`). Event streams are not compressed.

## Auth

`Authorization: Bearer loop_...`. Create tokens with `loop token create` and list them in `[[auth.tokens]]`.

- **Without tokens:** no header is needed, which the server allows only on a loopback address.
- **Scopes:**
  - `read`, `write` and `admin`; `admin` includes the other two.
  - A scope can be limited to a key prefix, e.g. `read:jobs/`.
  - Listings (`/keys`, `/range`, `/at`, `/next`, `/subs`) show only the keys a token can read.
  - Watch and subscription filters must fall inside the token's scope.
- **Errors:**
  - no token: `401 UNAUTHENTICATED`
  - unknown token: `401 WRONG_CREDENTIALS`
  - missing scope: `403 FORBIDDEN`
  - over `rate_per_sec`: `429 RATE_LIMITED` with `Retry-After`
- `/health`, `/livez`, `/ready`, `/readyz`, `/v1/openapi.json` and `/metrics` (with `metrics_public`) need no token.

### Browsers

- **CORS:** list the page origins in `[http] allowed_origins` (`"*"` allows any). Preflights are answered, and the headers the API uses (`ETag`, `Link`, `Retry-After`, `X-Request-Id`) are exposed.
- **Tickets:** `EventSource` and `WebSocket` can't send an `Authorization` header. `POST /v1/tickets` (with the token) returns `{"ticket", "expires_in_secs"}`. Pass it as `?ticket=` on `/v1/watch`, `/v1/ws` or `/v1/subs/{name}/events`. A ticket works once, carries the token's scopes, expires after `ticket_ttl_secs`, and is accepted nowhere else. The access log records the path only, so tickets don't reach the logs.

## Common query options

| Option | Meaning |
|---|---|
| `time_format` | Output time format (`rfc3339` default, `ns`, `s`, ...; numeric formats are JSON numbers) |
| `tz` | Zone for time input and output (default `[time] default_tz`) |
| `durability` | `async`, `group`, `sync` for writes (default `[durability] default`) |

Times in input accept everything `loop time convert` does: RFC 3339, `+10m`, `in 2h`, epoch numbers, and so on.

## Keys

| Route | |
|---|---|
| `PUT /v1/keys/{key}` | Write (body below). Responds `{rev, seq, entry_id}` with `ETag: "<rev>"`. |
| `POST /v1/keys` | Write under a key generated from the entry's time (below); `201 {key, rev, seq, entry_id}` |
| `GET /v1/keys/{key}` / `HEAD` | The key and its latest entry. `ETag: "<mod_rev>"`. |
| `DELETE /v1/keys/{key}` | `204`, or `404` |
| `POST /v1/keys/{key}/defer` | `{"to": time}`: moves the pending entry |
| `POST /v1/keys/{key}/entries` | Appends an entry (history key); `201` |
| `GET /v1/keys/{key}/entries` | `from`, `to`, `limit`, `reverse`, `cursor` |
| `DELETE /v1/keys/{key}/entries/{time_ns}:{seq}` | Deletes one entry |

`If-Match: "<mod_rev>"` on `PUT` or `DELETE` makes the write a compare-and-set. `If-None-Match: *` creates the key only if it is missing. A failed condition returns `412`.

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
# {"key":"temp/2026-12-07T09:51:03.123456789Z","rev":7,"seq":0,"entry_id":"1796636463123456789:0"}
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

Paged routes accept `limit` (at most `[limits] list_max`) and return `{items, next_cursor}`, plus a `Link: <...>; rel="next"` header. To get the next page, pass `cursor=<next_cursor>`.

## Transactions and batches

- `POST /v1/txn` takes `{"conds": [{"key", "mod_rev"} | {"key", "value", "type"?}], "ops": [op]}`. It is all or nothing, and every key must be in one shard (otherwise `422`).
- `POST /v1/batch` takes `{"ops": [op]}` and applies each op on its own. The response is `{"results": [{"ok": {...}} | {"error": problem}]}`.
- An op is `{"op": "set"|"append"|"del"|"del_entry"|"defer", "key": ..., ...}`. `set` and `append` take the write body fields; `del_entry` takes `entry_id`; `defer` takes `to`.
- **`Idempotency-Key`:**
  - Accepted on `POST /v1/txn`, `POST /v1/batch` and `POST /v1/keys`.
  - The first response for a (token, key) pair is kept for `[http] idempotency_ttl_secs` and replayed, with `Idempotent-Replayed: true`.
  - The same key with a different body returns `422`; a key whose request is still running returns `409`.
  - Kept responses are stored in memory, so they are lost on restart.

## Events (SSE)

`GET /v1/watch?filter=tick` watches one key; `filter=jobs/*` watches a prefix, and `*` or nothing watches everything.

- Event types:
  - `event: due`: the event as JSON; `id:` is a resume cursor
  - `event: lagged`: the client was too slow and events were dropped
  - `event: reset`: history was trimmed past the cursor; the stream resumes from now
- **Resuming:** send `Last-Event-ID` (or `?cursor=`). Events still within `[events] replay_window_secs` / `replay_max_events` are replayed; older history gives `reset`.
- The server sends a keep-alive comment every `sse_keepalive_secs` and `retry:` set to `sse_retry_ms`.
- More than `max_streams` open streams gets `503 OVERLOADED`.
- Browsers allow about 6 HTTP/1.1 connections per origin, so put the API behind HTTP/2 for many streams.

### WebSocket

`GET /v1/ws?filter=&cursor=` is the same watch over a WebSocket. The server sends JSON text messages:

- `{"type": "due", "cursor", "event"}`
- `{"type": "lagged", "dropped"}`
- `{"type": "reset", "shard"}`

- **Origin:** a browser `Origin` must be in `allowed_origins`, otherwise `403`. Clients that send no `Origin` are not checked.
- **Pings:** sent every `ws_ping_secs`.
- **Client messages:** anything the client sends besides pongs and close is ignored. Messages over `ws_max_message_bytes` close the connection.
- **Close codes:** a client too slow for `[events] subscriber_queue` gets `lagged`, then close `1013`. Shutdown closes with `1001`.
- **Limits:** WebSockets count against `max_streams`.

## Subscriptions

| Route | |
|---|---|
| `POST /v1/subs` | `{"name", "filter", "ack_wait", "max_deliveries", "max_inflight", "ordered_per_key", "deliver": "new"/"all"/time}`; `201` |
| `GET /v1/subs`, `GET /v1/subs/{name}`, `DELETE /v1/subs/{name}` | List, info (with pending, inflight and DLQ counts), delete |
| `POST /v1/subs/{name}/read` | `{"consumer", "max", "wait": "5s"}`: long poll; the wait is capped under the request timeout |
| `GET /v1/subs/{name}/events?consumer=` | SSE: `due` events, with `id:` set to the event id |
| `POST /v1/subs/{name}/ack` / `nack` | `{"id"}` or `{"ids": [...]}`; `nack` also takes `delay` |
| `POST /v1/subs/{name}/claim` | `{"consumer", "min_idle", "max"}` |
| `GET /v1/subs/{name}/dlq`, `POST /v1/subs/{name}/dlq` | List the DLQ; `{"action": "replay"/"purge", "ids": [...]}` |

Managing a subscription needs `write` on its filter; consuming it needs `read`.

## Other

| Route | Scope | |
|---|---|---|
| `GET /v1/time/convert?t=&format=` | any | Parse and format a time |
| `POST /v1/admin/{reload,flush,snapshot,compact}` | admin | `reload` = SIGHUP (log filter, tokens); `compact` = `snapshot` |
| `GET /v1/admin/{stats,info,config,metrics}` | admin | `config` returns the effective TOML; `stats` has a `shards` list (rev, durable_rev, flush_lag_revs, keys, entries, pending, events) |
| `POST /v1/admin/backup` `{"dir": "/abs/path"}` | admin | Backs up a consistent cut into a new server-side directory; returns `BACKUP.json`. An existing directory or a relative path → 400 |
| `GET /health`, `/livez`, `/ready`, `/readyz` | none | `ready` returns 503 while shutting down |
| `GET /metrics` | none (`metrics_public`) | Prometheus |

## Limits and timeouts

All of these are in `[http]`:

- **Header read timeout** (slowloris protection) and **max header size**: past either, the connection is closed.
- **Body limit:** returns `413`.
- **Request timeout:** returns `504`. It applies to request/response routes only.
- **Concurrency limit:** returns `503` with `Retry-After`. It applies to request/response routes only.
- **Connection limit:** extra connections are closed right after they are accepted.
- **HTTP/2:** a cap on streams per connection.
