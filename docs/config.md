# Configuration

`kivy-time` reads TOML. Every setting has a default, and unknown keys are rejected.

Priority, highest first:

1. `--set section.key=value` on the command line (repeatable)
2. `KIVY_TIME_<SECTION>_<KEY>` environment variables, e.g. `KIVY_TIME_LOG_LEVEL=debug`, `KIVY_TIME_LIMITS_TXN_MAX_OPS=500`
3. `--config <file>`
4. `$XDG_CONFIG_HOME/kivy-time/kivy-time.toml` (default `~/.config/kivy-time/kivy-time.toml`)
5. `/etc/kivy-time/kivy-time.toml`
6. built-in defaults

Files merge table by table: a file sets only the keys it names. Arrays
(`allow_hosts`, `[[auth.tokens]]`, ...) are replaced whole, not appended to.

## Overrides

`--set` and `KIVY_TIME_<SECTION>_<KEY>` set one key of one section:

- The value is read as a TOML value (`5`, `true`, `"text"`, `[1, 2]`).
  Anything that isn't valid TOML is taken as a plain string, so
  `KIVY_TIME_TIME_DEFAULT_TZ=Asia/Tehran` works without quotes.
- The section is the first word after `KIVY_TIME_`, matched without case; the rest,
  lowercased, is the key: `KIVY_TIME_LOG_FILE_DIR` is `[log] file_dir`.
- An unknown key is fatal, from the environment too:
  `KIVY_TIME_HTTP_FOO=1 kivy-time serve` refuses to start. Variables whose second word
  isn't a section (`KIVY_TIME_TOKEN`, `KIVY_TIME_SOCKET`, `KIVY_TIME_PROFILE`) are not config
  and are ignored here.
- Only one level: `--set webhooks.endpoints.x=1` is an unknown key. Tables
  inside a section (`[[auth.tokens]]`, `[[webhooks.endpoints]]`) and
  `[[hooks]]` can only be set as a whole array (`--set 'auth.tokens=[...]'`)
  or in a file. `[[hooks]]` has no section, so it can only come from a file.

```sh
kivy-time serve --set 'http.listen="127.0.0.1:8080"' --set log.level=debug
KIVY_TIME_DURABILITY_DEFAULT=group kivy-time serve
```

## Commands

- `kivy-time config print-default` prints the defaults below.
- `kivy-time config check` checks the full effective config (files, environment),
  as `kivy-time serve` would. `kivy-time config check FILE` checks FILE on its own: no
  `/etc` or XDG file, and no `KIVY_TIME_*` variables.
- `kivy-time config show [-c FILE] [--set …]` prints the effective config, webhook
  secrets hidden.

An invalid config stops `kivy-time serve` before it opens anything, and the CLI
exits with status 2. The message names the setting.

Durations and sizes are plain integers, with the unit in the key name (`_ms`, `_us`, `_secs`, `_bytes`). The exception is `webhooks.retry_schedule`, a list of duration strings (`["1s", "5s"]`).

## [server]

| Key | Default | Meaning |
|---|---|---|
| `data_dir` | see below | Data directory. Unset: `$STATE_DIRECTORY` (set by systemd `StateDirectory=`), else `$XDG_DATA_HOME/kivy-time`, else `~/.local/share/kivy-time`. |
| `shutdown_timeout_ms` | `30000` | How long a graceful shutdown waits for clients before closing. |

## [storage]

| Key | Default | Meaning |
|---|---|---|
| `engine` | `"memory"` | `memory` (RAM index + WAL + snapshots) or `fjall` (LSM, for data larger than RAM; docs/durability.md). Fixed when the data directory is created. With `fjall`, the WAL and snapshot keys do nothing. |
| `shards` | `0` | Shard count, fixed when the data directory is created. `0` = number of CPUs for a new directory, and the saved count for an existing one. Another count on an existing directory is refused; see [sharding.md](sharding.md). |
| `wal_segment_bytes` | `67108864` | WAL segment size (64 MiB). At least 1 MiB. |
| `snapshot_interval_secs` | `300` | Snapshot every this many seconds… |
| `snapshot_wal_bytes` | `268435456` | …or after this much WAL (256 MiB), whichever comes first. |
| `snapshots_keep` | `2` | Snapshots kept per shard. At least 1. |
| `vlog_threshold_bytes` | `4096` | Memory engine: entry values this large or larger move to the value log at snapshot time (docs/durability.md). |
| `io_uring` | `false` | WAL writes and syncs through io_uring. Needs a build with the `io-uring` feature. Falls back to std I/O with a warning when the kernel, a container's seccomp profile or systemd refuses io_uring. Benchmarks show no gain (docs/benchmarks.md). |
| `retention_sweep_secs` | `60` | Every this many seconds, each shard drops entries past their key's `max_age` and trims retained events past `[events]` `replay_window_secs` that every subscription is done with. Without it both happen only when the shard is written or fires. `0` = off. |

## [durability]

| Key | Default | Meaning |
|---|---|---|
| `default` | `"async"` | `async` (reply after `write()`), `group` (reply after the next `fdatasync`), or `sync`. Can be overridden per request. |
| `max_unflushed_bytes` | `67108864` | Writers stall when this much is written but not synced. |
| `max_unflushed_age_ms` | `100` | …or when the oldest unsynced write is this old. This bounds `async` loss on power failure. |

## [limits]

| Key | Default | Meaning |
|---|---|---|
| `key_max_bytes` | `1024` | Maximum key length (UTF-8 bytes). Every frontend. |
| `value_max_bytes` | `1048576` | Maximum value size (1 MiB). Every frontend. |
| `txn_max_ops` | `1000` | Maximum operations and conditions in one transaction. Every frontend. |
| `batch_max_ops` | `10000` | Maximum operations in one write call: a socket `Write`, `POST /v1/batch`. |
| `list_max` | `10000` | Largest page for list and range queries (socket, HTTP, RESP). A larger `limit` is lowered to it. |
| `memory_budget_bytes` | `0` | `0` = unlimited. Otherwise the server reads its anonymous resident memory (`RssAnon` in `/proc/self/status`: heap and stacks, not page cache or file pages) every 100 ms. While it is above the budget, writes that add data (set, append, repeat, import, and transactions holding one) get `OVERLOADED`; deletes, acks and reads still work. Crossing the line logs a `warn` (over) or `info` (back under). Allocator caches count, so leave headroom. |

## [time]

| Key | Default | Meaning |
|---|---|---|
| `default_tz` | `"UTC"` | IANA zone for civil times without an offset. See [formats.md](formats.md). |
| `key_format` | `"rfc3339:9"` | Format of the keys that value-only writes generate (`POST /v1/keys`, `KT.ADD`, `kivy-time add`): any output format except `relative`. See [formats.md](formats.md#generated-keys). |
| `key_tz` | `"UTC"` | IANA zone the generated keys are written in. |

## [scheduler]

| Key | Default | Meaning |
|---|---|---|
| `spin_window_us` | `20` | Busy-wait this long before each due time for precise firing. At most 50. |
| `realtime_priority` | unset | `SCHED_FIFO` priority 1–99. Needs `CAP_SYS_NICE`. **Not applied yet** (logs a warning). |
| `cpu` | unset | Pin the scheduler thread to this CPU. |
| `late_warn_threshold_us` | `1000` | Log a `warn` when an event fires later than this. |
| `catch_up_default` | `"one"` | Overdue entries without their own policy after downtime: `one` or `all` fire them, `skip` doesn't. Repeating keys use their own policy. |

## [events]

| Key | Default | Meaning |
|---|---|---|
| `replay_window_secs` | `3600` | Keep fired events this long for watch resume and new subscriptions; longer while a durable subscription still needs them. See [events.md](events.md). |
| `replay_max_events` | `1000000` | At most this many retained events per shard (same exception). |
| `subscriber_queue` | `1024` | Queue length of each plain-watch subscriber. |

## [unix]

| Key | Default | Meaning |
|---|---|---|
| `path` | unset | Socket path. Unset: `$RUNTIME_DIRECTORY/kivy-time.sock` (systemd), else `$XDG_RUNTIME_DIR/kivy-time/kivy-time.sock`, else `<data_dir>/kivy-time.sock`. |
| `mode` | `0o600` | Socket file mode; `0o660` with `gid` to share it with a group. |
| `gid` | unset | Group id of the socket file. |
| `peer_uids` | `[]` | Peer uids allowed (checked with `SO_PEERCRED`). Empty: the server's own uid and root. |
| `peer_gid` | unset | Peers with this primary group are allowed too. |
| `max_connections` | `1024` | More connections get `OVERLOADED` and are closed. |
| `idle_timeout_secs` | `0` | Close connections that send nothing for this long. `0` = never. |
| `max_frame_bytes` | `16777216` | Larger frames are rejected before anything is allocated. |

## [http]

| Key | Default | Meaning |
|---|---|---|
| `listen` | `"127.0.0.1:7170"` | `host:port`; empty turns HTTP off. A non-loopback address needs at least one `[[auth.tokens]]`. |
| `body_max_bytes` | `8388608` | Larger bodies get `413 TOO_LARGE`. |
| `header_max_bytes` | `16384` | Larger request headers close the connection. |
| `header_read_timeout_ms` | `10000` | Connections that don't finish sending headers in time are closed (slowloris). |
| `request_timeout_ms` | `30000` | Request/response routes only; streams are not limited. Past it: `504 TIMEOUT`. |
| `max_connections` | `10000` | More connections are closed right after they are accepted. |
| `max_concurrent_requests` | `1024` | Request/response routes in progress; more get `503 OVERLOADED`. |
| `max_streams` | `1000` | Open event streams (SSE); more get `503 OVERLOADED`. |
| `http2_max_concurrent_streams` | `100` | Per HTTP/2 connection. |
| `sse_keepalive_secs` | `15` | Interval of SSE keep-alive comments. |
| `sse_retry_ms` | `3000` | The `retry:` sent to SSE clients. |
| `idempotency_ttl_secs` | `86400` | How long a response to a request with an `Idempotency-Key` is kept for replays. |
| `metrics_public` | `true` | Serve `/metrics` without a token. With `false`, `/metrics` is not served (404); use `GET /v1/admin/metrics`, which needs the `admin` scope and is there either way. |
| `allowed_origins` | `[]` | Browser origins allowed by CORS and by the WebSocket `Origin` check, e.g. `["https://app.example.com"]`; `"*"` allows any. Requests without `Origin` (non-browser clients) are not affected. |
| `compression` | `true` | gzip responses for clients that accept it. Event streams are never compressed. |
| `tls_cert` | unset | PEM certificate chain: serve HTTPS. Needs `tls_key`. Both files are read again on SIGHUP. |
| `tls_key` | unset | PEM private key. |
| `ws_ping_secs` | `30` | WebSocket ping interval. |
| `ws_max_message_bytes` | `65536` | Largest message a WebSocket client may send. |
| `ticket_ttl_secs` | `30` | Lifetime of a single-use `POST /v1/tickets` ticket. |

## [auth]

| Key | Default | Meaning |
|---|---|---|
| `tokens` | `[]` | Accepted tokens, as `[[auth.tokens]]` tables (below). Empty: no token needed, which is allowed only with a loopback `http.listen`. |

Each `[[auth.tokens]]` table (`kivy-time token create` prints one):

| Key | Meaning |
|---|---|
| `name` | Shown in logs and metrics. |
| `sha256` | Lowercase hex sha256 of the token; the token itself is never stored. |
| `scopes` | `read`, `write`, `admin`, each optionally limited to a key prefix: `read:jobs/`. `admin` includes the others. |
| `rate_per_sec` | Requests per second (0 = unlimited). Over it: `429 RATE_LIMITED` with `Retry-After`. |
| `burst` | Requests allowed at once on top of the rate (default: the rate). |

Tokens are reloaded on SIGHUP and `POST /v1/admin/reload`.

## [resp]

The Redis protocol listener (docs/resp.md). Changes need a restart.

| Key | Default | Meaning |
|---|---|---|
| `listen` | `""` (off) | `host:port`, e.g. `127.0.0.1:6380`. A non-loopback address needs `[[auth.tokens]]`. |
| `tls_cert` | unset | PEM certificate chain: TLS on this listener. Needs `tls_key`. |
| `tls_key` | unset | PEM private key. |
| `max_connections` | `10000` | Further clients get `-ERR max number of clients reached`. |
| `query_buffer_max_bytes` | `1073741824` | Unparsed input kept per client. Past it, the client is disconnected. |
| `multibulk_max` | `1000000` | Items in one command. A bulk string may be up to `[limits] value_max_bytes` + 1 KiB. |
| `inline_max_bytes` | `65536` | One inline (plain text) command line. |

## [webhooks]

Webhook deliveries (docs/webhooks.md). Changes need a restart.

| Key | Default | Meaning |
|---|---|---|
| `retry_schedule` | `["0s", "5s", "5m", "30m", "2h", "5h", "10h", "10h"]` | Wait before each attempt. The first attempt is immediate, so the list starts with `"0s"`. Its length is the number of attempts; after the last one the event goes to the DLQ. Each wait gets ±20% jitter. A `Retry-After` from the receiver replaces the wait. |
| `allow_private` | `false` | Allow private, loopback, link-local and other special addresses. This turns off SSRF protection. |
| `allow_hosts` | `[]` | Host names or IPs exempt from the private-address check, e.g. `["10.0.0.5", "hooks.internal"]`. |
| `https_only` | `false` | Refuse `http://` endpoints. |
| `connect_timeout_ms` | `5000` | |
| `timeout_ms` | `15000` | Whole request, including the response body. |
| `max_response_bytes` | `65536` | Response bodies are read up to this size, then dropped. |
| `per_host_concurrency` | `8` | Requests in flight per receiving host, across endpoints. |
| `max_inflight` | `16` | Deliveries in flight per endpoint. |
| `endpoints` | `[]` | Receivers, as `[[webhooks.endpoints]]` tables (below). |

Each `[[webhooks.endpoints]]` table:

| Key | Meaning |
|---|---|
| `name` | Unique; 1–64 characters of `A-Z a-z 0-9 - _`. Delivery uses the subscription `webhook/<name>`. |
| `url` | `http://` or `https://`. Redirects are not followed. |
| `filter` | `key`, `prefix*`, `*` or empty (everything). |
| `secrets` | `whsec_<base64>` signing secrets (24–64 bytes). Every secret signs. To rotate, add the new one, update receivers, then drop the old one. `kivy-time config show` and `/v1/admin/config` hide them. |

## [[hooks]]

Commands run for matching events (docs/webhooks.md). Each `[[hooks]]` table is one command; changes need a restart.

| Key | Default | Meaning |
|---|---|---|
| `name` | | Unique, like endpoint names. Delivery uses the subscription `hook/<name>`. |
| `filter` | `""` | As for endpoints. |
| `command` | | argv, e.g. `["/usr/local/bin/notify", "--quiet"]`. It runs without a shell. |
| `timeout_secs` | `30` | After this the command's process group is killed and the run counts as failed. |
| `max_concurrency` | `1` | Runs at once for this hook. |
| `max_attempts` | `5` | Runs per event. Retries wait 1s, 5s, 30s, then 5m. After the last attempt the event goes to the DLQ. |

## [log]

| Key | Default | Meaning |
|---|---|---|
| `level` | `"info"` | `EnvFilter` directives, e.g. `info,kivy_time_core=debug`. `RUST_LOG` overrides it. Can be reloaded live. |
| `format` | `"text"` | `text` or `json` (one object per line). |
| `output` | `"stderr"` | `stderr`, `stdout`, `file`, or `journald`. |
| `file_dir` | unset | Directory for `output = "file"`. Unset: `<data_dir>/log`. |
| `file_rotation` | `"daily"` | `hourly`, `daily`, or `never`. |
| `access_log` | `false` | Log every Unix-socket and HTTP request at `info`, target `kivy_time::access`: operation or method and path, status, duration, uid or token name. |
| `slow_op_ms` | `100` | Log Unix-socket and HTTP requests that take at least this long at `warn`, target `kivy_time::slow`. Watch streams are not counted. `0` = off. |

## [metrics]

| Key | Default | Meaning |
|---|---|---|
| `enabled` | `true` | Export Prometheus metrics at `/metrics` (while `http.metrics_public` is on) and `/v1/admin/metrics` (`admin` scope). With `false`, both return 404. The list is in [operations.md](operations.md). |

## Validation

Besides types and unknown keys, loading checks:

| Setting | Rule |
|---|---|
| `time.default_tz`, `time.key_tz` | A known IANA zone |
| `time.key_format` | An output format other than `relative` that makes a non-empty key without control characters |
| `scheduler.spin_window_us` | At most 50 |
| `scheduler.realtime_priority` | 1–99 |
| `log.level` | Valid `EnvFilter` directives |
| `storage.snapshots_keep` | At least 1 |
| `storage.wal_segment_bytes` | At least 1 MiB |
| `http.listen`, `resp.listen` | `host:port` (an IP address, not a name). Non-loopback needs at least one `[[auth.tokens]]` |
| `http.tls_cert` / `tls_key`, `resp.tls_cert` / `tls_key` | Both or neither |
| `auth.tokens` | `sha256` is 64 lowercase hex digits; every scope is valid |
| `webhooks.retry_schedule` | Not empty, starts with `"0s"`, every item a duration |
| `webhooks.timeout_ms`, `per_host_concurrency`, `max_inflight` | At least 1 |
| `webhooks.endpoints` | Unique valid names, a valid URL (`https://` with `https_only`), at least one valid secret |
| `hooks` | Unique valid names, a non-empty program, `timeout_secs`, `max_concurrency`, `max_attempts` at least 1 |
