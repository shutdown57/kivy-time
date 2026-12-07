# Redis protocol (RESP)

`loop` speaks RESP2 and RESP3, so any Redis client library can reach it. Turn it on with `[resp] listen` (docs/config.md):

```toml
[resp]
listen = "127.0.0.1:6380"
```

```sh
redis-cli -p 6380 LOOP.SET jobs/report "in 10m" VALUE '{"to":"ops"}' TYPE json
redis-cli -p 6380 SUBSCRIBE loop:due:jobs/report
```

- **Protocols:** RESP2 by default; `HELLO 3` switches to RESP3, where replies use maps, booleans and doubles, and pub/sub messages are pushes.
- **Pipelining:** clients may pipeline. Replies always come back in command order.
  - A run of `LOOP.SET`, `LOOP.APPEND` and `SET` commands in one pipeline is submitted to the store together.
  - Commands still execute in order: a `GET` after a `SET` in the same pipeline sees the write.
- **TLS:** set `tls_cert` and `tls_key`, then use `rediss://`.

## Authentication

- **Without `[[auth.tokens]]`:** no login is needed. This is allowed only on a loopback `listen`.
- **With tokens:** log in with `AUTH <token>` or `AUTH <user> <token>`. The user name is ignored; the token's scopes apply (docs/http.md). `HELLO 3 AUTH <user> <token>` logs in and switches protocol in one step.
- **Login errors:** before logging in, commands get `-NOAUTH`; a bad token gets `-WRONGPASS`.
- **Scopes:** missing scope gets `-NOPERM`. Listings show only keys the token can read.
- **Rate limits:** a token's `rate_per_sec` applies to `AUTH` and to routed `LOOP.*` commands, but not to the aliases or the batched writes. Those run on the connection's login.
- **Logout:** `RESET` logs the connection out.

## Errors

| Code | RESP error |
|---|---|
| `NOT_FOUND` | `-NOTFOUND …` |
| `CONFLICT` | `-CONFLICT …` |
| `INVALID_ARGUMENT`, `UNPROCESSABLE` | `-ERR …` |
| `TOO_LARGE` | `-TOOLARGE …` |
| `UNAUTHENTICATED` / `WRONG_CREDENTIALS` / `FORBIDDEN` | `-NOAUTH` / `-WRONGPASS` / `-NOPERM` |
| `RATE_LIMITED` | `-ERR rate limited: …` |
| `OVERLOADED` | `-OVERLOADED …` |
| `UNAVAILABLE` | `-LOADING …` |
| `TIMEOUT` / `INTERNAL` | `-ERR timeout: …` / `-ERR internal: …` |

## Native commands

Arguments in `[]` are optional. Every `LOOP.*` command also takes:

- `TZ <zone>`: time zone for input and output;
- `TIMEFORMAT <format>`: output time format;
- `DURABILITY async|group|sync`: for writes.

### Replies

Replies carry the same data as the HTTP API's JSON (docs/http.md), as native RESP: objects are maps (flat arrays in RESP2), arrays are arrays, numbers are integers or doubles. Times are RFC 3339 strings unless `TIMEFORMAT` says otherwise.

### Time input

Times accept everything `loop time convert` does: `now`, `+10m`, `in 2h`, RFC 3339, epoch numbers.

In `LOOP.SET`, `LOOP.APPEND` and `LOOP.CAS` the time may be left out: when the argument after the key (or `mod_rev`) is an option name, or there is none, the time is now. A time already past is stored silently unless `FIRE`.

### Commands

| Command | |
|---|---|
| `LOOP.SET key [time] [VALUE v] [TYPE string\|int\|float\|bool\|json\|bytes\|none] [FIRE] [HISTORY] [MAXENTRIES n] [MAXAGE d] [EVERY d] [SCHEDULE s] [COUNT n] [UNTIL t] [CATCHUP one\|all\|skip]` | Write. Replies `{rev, seq, entry_id}`. The value is a string unless `TYPE` says otherwise; `bytes` takes the raw bytes. |
| `LOOP.APPEND key [time] [VALUE v] [TYPE t] [FIRE]` | Append an entry to a history key |
| `LOOP.CAS key mod_rev [time] [write options]` | Write only if the key's `mod_rev` matches; `0` means create only. Fails with `-CONFLICT`. |
| `LOOP.ADD [AT time] [PREFIX p] [KEYFORMAT f] [KEYTZ z] [write options]` | Write under a key generated from the entry's time, like `POST /v1/keys` (docs/http.md). Never overwrites. Replies `{key, rev, seq, entry_id}`. RESP has no idempotency key: a retried `LOOP.ADD` writes a second key. |
| `LOOP.GET key` | The key and its latest entry |
| `LOOP.HISTORY key [FROM t] [TO t] [LIMIT n] [CURSOR c] [REV]` | Entries, as `{items, next_cursor}` |
| `LOOP.DEL key` | `1`, or `0` when missing |
| `LOOP.DEFER key time` | Move the pending entry |
| `LOOP.AT t [LIMIT n] [CURSOR c]` | Entries in the span `t` names |
| `LOOP.RANGE from to [LIMIT n] [CURSOR c]` | Entries with `from <= time < to` |
| `LOOP.NEXT [n]` | The next pending entries |
| `LOOP.KEYS [prefix] [LIMIT n] [CURSOR c]` | Key names |
| `LOOP.CONVERT t [FORMAT f]` | Parse and format a time |

### Durable subscriptions (Redis Streams style)

| Command | |
|---|---|
| `LOOP.SUB.CREATE name [FILTER f] [ACKWAIT d] [MAXDELIVERIES n] [MAXINFLIGHT n] [ORDERED] [DELIVER new\|all\|time]` | Create |
| `LOOP.SUB.READ name [CONSUMER c] [COUNT n] [BLOCK ms]` | Fetch `{items}`, waiting up to `BLOCK` ms (capped under `[http] request_timeout_ms`) |
| `LOOP.ACK name id [id ...]` | |
| `LOOP.NACK name id [DELAY d]` | Redeliver later |
| `LOOP.CLAIM name consumer min_idle [COUNT n]` | Take over idle in-flight events |
| `LOOP.SUB.DLQ name [REPLAY\|PURGE id ...]` | List the DLQ, or replay or purge events |
| `LOOP.SUB.INFO name`, `LOOP.SUB.LIST`, `LOOP.SUB.DEL name` | |

## Redis commands

The key space appears as Redis strings whose value is the key's **time**.

| Command | Behaviour |
|---|---|
| `SET key time` | Schedules `key` at `time`, like `LOOP.SET key time`. `EX`, `NX` and other options are refused. |
| `GET key` | The latest entry's time (RFC 3339 UTC), or nil |
| `DEL key …`, `EXISTS key …`, `TYPE key` | As in Redis (`TYPE` is `string` or `none`) |
| `KEYS pattern`, `SCAN cursor [MATCH p] [COUNT n]` | Glob `*`, `?` and `\`. The scan reads the range of keys sharing the pattern's literal prefix. |
| `DBSIZE` | Number of keys |

The sorted sets `loop:due` and `loop:time` (the same set) hold every key, scored by its latest entry's time in **nanoseconds**. Scores are sent as strings, because nanoseconds don't fit a double.

| Command | Behaviour |
|---|---|
| `ZADD loop:due [NX\|XX] [CH] score member …` | Schedule `member` at `score`. `GT`, `LT` and `INCR` are refused. |
| `ZRANGEBYSCORE loop:due min max [WITHSCORES] [LIMIT off n]` | `-inf`, `+inf` and `(` exclusive bounds work |
| `ZRANGE loop:due min max BYSCORE [LIMIT off n] [WITHSCORES]` | Only `BYSCORE`: the set has no ranks |
| `ZSCORE loop:due member`, `ZREM loop:due member …`, `ZCARD loop:due` | |

## Pub/sub

- **Channels:** `SUBSCRIBE loop:due:<key>` receives that key's due events; `PSUBSCRIBE loop:due:<prefix>*` receives a prefix's (only a trailing `*`).
- **Messages:** the payload is the event JSON. Delivery is best effort, like the plain watch: there is no replay. Use a durable subscription when every event matters.
- **Restriction:** under RESP2, a subscribed connection may only send `(P)SUBSCRIBE`, `(P)UNSUBSCRIBE`, `PING`, `QUIT` and `RESET`, as in Redis. Under RESP3 every command works.
- **Slow subscribers:** a subscriber that falls more than `[events] subscriber_queue` events behind is disconnected, like Redis's `client-output-buffer-limit pubsub`.

## Compatibility

| | |
|---|---|
| `HELLO [2\|3] [AUTH u p] [SETNAME n]` | Replies `server=loop`, `version`, `proto`, `id`, `mode=standalone`, `role=master`, `modules=[]` |
| `AUTH`, `PING`, `ECHO`, `QUIT`, `RESET`, `SELECT 0`, `TIME` | As in Redis (`SELECT` takes only `0`) |
| `CLIENT SETINFO\|SETNAME\|GETNAME\|ID\|INFO` | `SETINFO` is accepted, so clients that send it on connect work (redis-py, go-redis) |
| `INFO` | `redis_version:7.4.0`, `loading:0`, and the server, clients, memory, persistence and keyspace sections |
| `COMMAND`, `COMMAND COUNT\|LIST\|INFO\|DOCS` | `DOCS` replies empty, and `redis-cli` falls back to plain completion |
| `CONFIG GET` | Always empty: `loop` is configured with its own file |
| Transactions, Lua, streams, other data types, cluster, replication | Not supported. They get `-ERR unknown command`. |

**Cross-protocol guard:** a connection whose first word is `POST` or `Host:` (a browser tricked into sending HTTP to this port) is closed without a reply.

**Limits:**

- a bulk string: up to `value_max_bytes` + 1 KiB;
- a command: up to `multibulk_max` items;
- an inline command: up to `inline_max_bytes`;
- unparsed input per client: up to `query_buffer_max_bytes`.

All of them are checked before memory is allocated. Going past one is a protocol error, and the connection is closed.

**Tested clients:** redis-rs 1.8 (RESP2 and RESP3) and redis-py 8.2 (RESP2 and RESP3, including `CLIENT SETINFO` and pub/sub).
