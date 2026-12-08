# Concepts

kivy-time is a temporal key/value store. Each key holds one or more entries, and
each entry has a time and a typed value. When an entry's time comes, it
fires: kivy-time emits an event that watchers, durable subscriptions, webhooks
and hook commands receive. This page explains the model. Terms are in
[glossary.md](glossary.md).

## Keys

- **Any UTF-8 text** of 1 to `limits.key_max_bytes` bytes (1024 by default)
  is a valid key, except text containing a control character. `/` has no
  special meaning, but a common prefix makes keys easy to list and watch
  together (`invoices/42`, `invoices/*`).
- **Shards.** Each key lives in one shard, picked by a hash of the key. A
  `{tag}` in the key decides the shard instead, so related keys can share
  one and be changed in one transaction ([sharding.md](sharding.md)).
- **Counters.** A key records `create_rev` (the shard revision that created
  it), `mod_rev` (the revision that last changed it) and `version` (how many
  times it changed).
- **ETags.** `mod_rev` is the key's ETag in HTTP and its compare-and-set
  value in `kivy-time cas`.

## Entries

An entry is `(time, seq, value, state)`.

| Field | Meaning |
|---|---|
| `time` | POSIX time in nanoseconds: 1677-09-21 to 2262-04-11, leap seconds not counted ([formats.md](formats.md)) |
| `seq` | per-key write counter; tells apart entries with the same time |
| `entry_id` | `time_ns:seq`, e.g. `1796644556190723078:0`: addresses one entry |
| `value` | typed, see below |
| `state` | `pending`, `fired` or `silent` |

| State | Meaning |
|---|---|
| `pending` | waiting for its time; it will fire |
| `fired` | its time came and its event was emitted |
| `silent` | written with a time at or before "now", so it never fires |

A write with a past time is stored `silent` unless it asks to fire
(`fire: true` in HTTP, `FIRE` in RESP, or a CSV import). Then it fires at
once, as an overdue entry.

## Single and history keys

| Mode | Holds | `set` | `append` |
|---|---|---|---|
| `single` (default) | one entry | replaces it | `CONFLICT` |
| `history` | many entries, in time order | adds one | adds one |

- **Becoming a history key.** `append` to a new key creates a history key.
  `set --history` (or `HISTORY` / `"history": true`) turns a single key into
  a history key and keeps its entry.
- **No way back.** A history key never becomes single again: asking for that
  is a `CONFLICT`. Delete the key and write it again instead.

### Retention

A history key can limit itself:

- `max_entries` (at least 1) keeps the newest N entries.
- `max_age` (a positive duration, e.g. `7d`) drops entries whose time is
  older than now minus the age.

Retention runs when the key is written or fires. Every shard also runs a
sweep each `storage.retention_sweep_secs` (60 s by default), so an idle key
is trimmed too. Retention never drops the entry that was just written. A
history key whose entries are all gone is removed.

## Values

| Type | CLI flag | Rules | Counted size |
|---|---|---|---|
| `none` | (no value flag) | | 0 |
| `string` | `--value` | UTF-8 | its bytes |
| `int` | `--int` | `i64` | 8 |
| `float` | `--float` | `f64`, finite only (no NaN or infinity) | 8 |
| `bool` | `--bool` | | 0 |
| `json` | `--value-json` | must be valid JSON; stored as the text it was sent as | its text |
| `bytes` | `--bytes` (`@file` reads a file) | shown as hex in JSON output | its bytes |

- **Size limit.** The counted size must be at most `limits.value_max_bytes`
  (1 MiB by default).
- **Comparisons are exact.** A transaction value condition compares type and
  value: `int 1` is not `float 1.0`, and JSON is compared as text, so
  `{"a":1}` is not `{ "a": 1 }`.
- **Large values.** With the memory engine, large values move to an on-disk
  value log at snapshot time ([durability.md](durability.md)).

## Repeats

A key can carry a schedule, written as text:

- `every 10s`: an exact interval. A day counts as 24 h.
- `calendar 1 month`: wall-clock steps in the key's zone.
- `weekdays mon-fri 09:00`: given days at a given time.
- A cron expression, e.g. `0 3 * * *` ([cron.md](cron.md)).

The schedule owns exactly one pending entry: the next occurrence. When it
fires, a single key moves the entry to the following occurrence. A history
key keeps the fired entry and adds a new pending one.

- **Ending.** `count` and `until` end a schedule, and so does deleting the
  owned entry. A plain `set` of the key removes it.
- **Downtime.** What happens to occurrences missed while the server was
  down is set by `catch_up`: `one`, `all` or `skip`
  ([events.md](events.md)).

## Revisions and durability

- **Revisions.** Each shard counts its changes. Every op that changes
  something gets the next revision (`rev`), returned in its reply. Revisions
  are per shard, so they order changes within a shard, not across shards.
- **Durable revision.** `durable_rev` is the highest revision on stable
  storage. `rev - durable_rev` is the flush lag
  (`kivy_time_shard_durable_rev`, [operations.md](operations.md)).
- **When a write replies.** Each write picks a durability mode: `async`
  replies after `write()`, while `group` and `sync` reply after an
  `fdatasync` covers it. The guarantees are in
  [durability.md](durability.md).

## Events and the ways to receive them

When a pending entry fires, its shard appends an event to its retained
event log. The event carries the key, time, value, `fired_at`, `late_by_ns`
and an id `shard-rev-idx`, e.g. `7-6-0`. The log keeps events for
`events.replay_window_secs` (1 hour by default), longer while a durable
subscription still needs them.

| Way | Delivery | Survives disconnects | Use it for |
|---|---|---|---|
| **watch** (socket, SSE, WebSocket, RESP `SUBSCRIBE`) | best effort, in order per shard; a slow watcher gets `lagged` or is cut off | resumes from a cursor while the events are retained; `reset` if not | live views, tailing |
| **durable subscription** (`kivy-time subs`, `/v1/subs`, `KT.SUB.*`) | at least once; ack, nack, claim, dead-letter queue | yes; its state is stored with the shard | work queues, billing, anything that must not be missed |
| **webhook** (`[[webhooks.endpoints]]`) | at least once, signed HTTP POST, retried, then DLQ | yes; runs on a durable subscription | other services |
| **hook command** (`[[hooks]]`) | at least once; a local command per event, no shell | yes; runs on a durable subscription | local scripts |

Details: [events.md](events.md), [webhooks.md](webhooks.md).

## Transactions and batches

- **Batch.** A batch applies independent ops, each in its own shard, and
  gives one result per op. It is not atomic across shards.
- **Transaction.** A transaction applies all its ops or none. It may hold
  conditions on `mod_rev` or on a value, and all its keys must be in one
  shard.
- **Compare-and-set.** `kivy-time cas` and HTTP `If-Match` are one-op
  transactions.

## Engines

| Engine | Data | Use |
|---|---|---|
| `memory` (default) | all keys in RAM; WAL and snapshots on disk | lowest latency |
| `fjall` | an LSM tree on disk, with a cache | data larger than RAM |

The engine is fixed when the data directory is created. A backup can be
restored into the other engine ([upgrade.md](upgrade.md)).
