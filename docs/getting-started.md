# Getting started

This tutorial covers the basics in about ten minutes. You start a server,
schedule a few keys, watch them fire, and keep a history. Then you consume
events with a durable subscription and talk to the same data over HTTP and
the Redis protocol. Every command was run against a fresh server. Times and
ids in your output will differ.

## 1. Install

From a checkout (Rust 1.90 or newer):

```sh
cargo install --locked --path crates/kivy-time-cli
kivy-time --version
```

Packages, release binaries and Docker are in [install.md](install.md).

## 2. Start a server

```sh
kivy-time serve &
kivy-time health
```

```text
ok (kivy-time 0.0.0)
```

With no configuration, kivy-time uses these defaults:

| What | Where |
|---|---|
| data | `~/.local/share/kivy-time` (`$XDG_DATA_HOME/kivy-time`) |
| Unix socket | `$XDG_RUNTIME_DIR/kivy-time/kivy-time.sock` |
| HTTP API | `127.0.0.1:7170` |
| Redis protocol | off (`[resp] listen`) |

The data directory gets one shard per CPU. Every `kivy-time` command except `serve`
talks to the server over the socket ([cli.md](cli.md)).

## 3. Schedule a key and read it back

A key maps to a time and, optionally, a typed value:

```sh
kivy-time set invoices/42 +10s --value-json '{"amount": 120}'
kivy-time get invoices/42
```

```text
ok (rev 1)
invoices/42  2026-12-07T11:55:56.190723078Z  pending {"amount": 120}  (mod_rev 1)
```

`pending` means the entry will fire at its time. `-o json` shows the whole key:

```sh
kivy-time get invoices/42 -o json
```

```json
{"create_rev":1,"entries":1,"key":"invoices/42","latest":{"entry_id":"1796644556190723078:0","seq":0,"state":"pending","time":"2026-12-07T11:55:56.190723078Z","type":"json","value":{"amount":120}},"mod_rev":1,"mode":"single","repeating":false,"version":1}
```

Times accept many forms: `+10s`, `in 2h`, `tomorrow`, RFC 3339, Unix
seconds ([formats.md](formats.md)). Values are typed: `--int`, `--float`,
`--bool`, `--value` (a string), `--value-json`, `--bytes`.

## 4. Watch keys fire

```sh
kivy-time set invoices/43 +2s --int 7
kivy-time watch 'invoices/*' --count 1
```

```text
9-2-0  invoices/43  2026-12-07T11:55:48.1992388Z  7  late 20µs
```

The columns are the event id, key, due time, value and how late it fired.
`'invoices/*'` watches a prefix; a plain name watches one key. A watch first
replays the events the server still holds (the last hour by default), then
follows new ones. To see what fires next:

```sh
kivy-time next -n 5
```

## 5. Repeat

A key can carry a schedule: `--every` for a fixed interval, `--schedule` for
cron. The key always holds its next occurrence:

```sh
kivy-time set backup/nightly tomorrow --schedule '0 3 * * *'
kivy-time get backup/nightly
kivy-time set ping +1s --every 1d
```

```text
backup/nightly  2026-12-08T03:00:00Z  pending -  (mod_rev 2)
```

Cron schedules follow `--tz` (else the system zone) and handle DST
([cron.md](cron.md)). `--count` and `--until` end a schedule. A plain `set`
of the same key removes it.

## 6. Keep a history

By default a key holds one entry, and `set` replaces it. A history key keeps
many entries, trimmed by `--max-entries` and `--max-age`:

```sh
kivy-time set temp/office now --float 21.5 --history --max-age 7d
kivy-time append temp/office now --float 21.7
kivy-time history temp/office
```

```text
2026-12-07T11:55:56.478402471Z  silent  21.5
2026-12-07T11:55:56.481598046Z  silent  21.7
```

These entries are `silent`: they were written at a time already past, so
they never fire. `append` to a single key fails with exit code 4:

```sh
kivy-time append invoices/42 now --int 1
```

```text
error: CONFLICT: key "invoices/42" is single; append needs a history key
```

[concepts.md](concepts.md) explains modes, retention and entry states.

## 7. Consume with a durable subscription

A watch is best effort: a slow or disconnected watcher can miss events. A
durable subscription keeps every matching event until a consumer acks it:

```sh
kivy-time subs create billing --prefix invoices/
kivy-time set invoices/44 +1s --int 3
sleep 2
kivy-time subs fetch billing --consumer worker-1 -o json
```

```json
[{"delivery_count":1,"fired_at":"2026-12-07T11:55:57.493509522Z","id":"7-6-0","key":"invoices/44","late_by_ns":19371,"missed":0,"seq":0,"time":"2026-12-07T11:55:57.493490151Z","type":"int","value":3}]
```

```sh
kivy-time ack billing 7-6-0
kivy-time subs info billing
```

```text
acked
billing  pending 0  in flight 0  dlq 0
```

An event that is not acked within `--ack-wait` (default 30 s) is delivered
again. After `--max-deliveries` (default 5) it moves to the dead-letter queue
(`kivy-time subs dlq billing`). From the CLI, a new subscription starts with events
that fire after it is created. See [events.md](events.md).

## 8. The same data over HTTP

```sh
curl -X PUT localhost:7170/v1/keys/invoices%2F45 \
  -H 'content-type: application/json' -d '{"time": "+1m", "value": 7}'
curl localhost:7170/v1/keys/invoices%2F45
```

```json
{"entry_id":"1796644624114149977:0","rev":2,"seq":0}
{"create_rev":2,"entries":1,"key":"invoices/45","latest":{"entry_id":"1796644624114149977:0","seq":0,"state":"pending","time":"2026-12-07T11:57:04.114149977Z","type":"int","value":7},"mod_rev":2,"mode":"single","repeating":false,"version":1}
```

Write a value under a key generated from the current time:

```sh
curl -X POST 'localhost:7170/v1/keys?prefix=logs/' \
  -H 'content-type: application/json' -d '{"value": "disk full"}'
```

```json
{"entry_id":"1796644564122975739:0","key":"logs/2026-12-07T11:56:04.122975739Z","rev":2,"seq":0}
```

Follow events as Server-Sent Events:

```sh
curl -N 'localhost:7170/v1/watch?filter=invoices/*'
```

```text
event: due
id: 0.0,0.0,0.0,0.0,0.0,0.0,0.0,6.0,0.0,2.0,0.0,0.0,0.0,3.0
data: {"delivery_count":1,"fired_at":"2026-12-07T11:56:05.332357925Z","id":"13-3-0","key":"invoices/46",...}
```

The `id:` line is a resume cursor: reconnecting with `Last-Event-ID` (as
`EventSource` does) continues after it. A non-loopback listener needs
tokens. [http.md](http.md) covers auth, every route and WebSockets.

## 9. The same data over the Redis protocol

Stop the server from step 2, then start it again with the RESP listener on
(here on port 6380):

```sh
kill %1
kivy-time serve --set 'resp.listen="127.0.0.1:6380"' &
redis-cli -p 6380
```

```text
127.0.0.1:6380> KT.SET invoices/50 +1h VALUE 120 TYPE int
1) "entry_id"
2) "1796648190283416196:0"
3) "rev"
4) (integer) 2
5) "seq"
6) (integer) 0
127.0.0.1:6380> GET invoices/50
"2026-12-07T12:56:30.283416196Z"
```

Plain Redis commands see each key as a string holding its time. `KT.*`
commands use the full model, and `SUBSCRIBE kt:due:<key>` delivers events
([resp.md](resp.md)).

## Next steps

- [concepts.md](concepts.md): the data model in depth.
- [config.md](config.md): every setting. [operations.md](operations.md): systemd, Docker, metrics, backups.
- [sdk.md](sdk.md): the Rust client and writing your own. [examples/](../examples/): Rust, Python, Node, shell.
- [README.md](README.md): all documentation.
