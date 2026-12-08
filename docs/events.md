# Firing and due events

## Repeating keys

`Op::Repeat { key, value, mode, spec, limits, catch_up, start }` writes one
pending entry at the schedule's first due time (after `start`, default now)
and keeps the schedule on the key (`spec` forms: docs/cron.md and
`ScheduleSpec`: `every 10s`, `calendar 1 month`, `weekdays mon-fri 09:00`,
or a cron expression).

When that entry fires:
- single key: the entry moves to the next occurrence
- history key: the fired entry stays (state `fired`) and a new pending entry
  with the original value is added; retention applies as usual

The schedule owns exactly one pending entry. Other pending entries of the key
(`append ... fire`) fire once and do not start a second chain. A plain `set`
removes the schedule (on a history key its pending occurrence goes silent);
deleting the owned entry stops it too. `limits.until` / `limits.count` end it.

## The scheduler

One thread for all shards:

1. peek the earliest pending time of every shard
2. arm a `timerfd` (`CLOCK_REALTIME`, absolute, `TFD_TIMER_CANCEL_ON_SET`)
   `spin_window` early, and wait in `epoll` on it and on an `eventfd` the
   writers signal when an earlier entry arrives
3. spin on the clock for the last stretch
4. take **everything due** from every shard and send one `Fire` op per shard
   (in chunks of 4,096 entries) through the writer's priority lane, which the
   writer applies before its normal queue
5. when the ops are applied, build one `Due` event per fired occurrence and
   route it

A clock set (`ECANCELED` from the timerfd) re-peeks and re-arms. Moving the
clock forward fires what is now due (late); moving it back fires nothing early.

A running server that falls behind fires the due occurrence of a repeating key
once and reports the occurrences it passed in `missed`.

### Startup

Entries that became due while the server was down are fired in the first pass
with a catch-up policy:
- repeating keys use their own `catch_up`: `one` (fire once, `missed` = the
  rest), `all` (each missed occurrence, at most 1,000, newest kept) or `skip`
- other entries use `[scheduler] catch_up_default`; `skip` turns them silent

A summary is logged at `warn`.

## Due events

| Field | |
|---|---|
| `id` | `(shard, rev, idx)`: the `Fire` op's rev and the position in it. Unique; receivers deduplicate on it. As text (JSON, HTTP, RESP, CLI): `shard-rev-idx`, e.g. `0-412-3` |
| `key`, `seq`, `time`, `value` | the entry; `time` is the occurrence's due time |
| `type` | in JSON only: the value's type (`none`, `string`, `int`, `float`, `bool`, `json`, `bytes`) |
| `fired_at` | when the scheduler decided to fire (`CLOCK_REALTIME`) |
| `late_by_ns` | `fired_at - time` |
| `missed` | occurrences skipped or coalesced into this one |
| `delivery_count` | 1 for plain watch; durable subscriptions count deliveries |

## Plain watch

`Db::subscribe(filter, queue, overflow)`: `Filter::Key` (exact) or
`Filter::Prefix`. Each subscriber has its own bounded queue; there is no
global broadcast and publishing never blocks. When a queue is full:
- `Disconnect` (default): the subscriber gets what is queued, then
  `Lagged(n)`, then the end
- `SkipAhead`: events are dropped; `Lagged(n)` comes before the next event

Dropping the `Subscription` unsubscribes. Plain watch is best effort: events
are routed when the `Fire` op is applied, before it is durable.

## Retained events and resume

Each shard keeps the events it fired in its state (so they are in the WAL and
in snapshots). An event is trimmed when it is older than
`[events] replay_window_secs` or beyond `replay_max_events`, **and** every
durable subscription is past it: a subscription that falls behind keeps events
(and memory) until it catches up or is deleted. `sub_info` shows its lag.

Trimming runs as the shard writes and fires, and on the periodic retention
sweep (`[storage] retention_sweep_secs`, default 60 s), so the window also applies to an
idle shard. `0` turns the sweep off: then events are trimmed only on writes
and fires.

`Db::watch(filter, queue, overflow, &cursor)` resumes a plain watch. A
`Cursor` holds the last event seen per shard (text form `rev.idx,rev.idx,...`;
`Cursor::advance(&event)` keeps it current). Retained events after the cursor
come first, then live ones, without duplicates. When a shard's events from the
cursor on were already trimmed, a `Reset { shard }` comes first and delivery
continues with that shard's oldest retained event.

A reshard (offline) starts every event log over.

## Durable subscriptions

Pull-based, after NATS JetStream pull consumers and Redis Streams groups:

```rust
db.sub_create("billing", SubConfig { filter: Filter::Prefix("invoice/".into()), ..Default::default() }).await?;
let batch = db.fetch("billing", "worker-1", 100).await?;   // each event has delivery_count
db.ack("billing", batch[0].id).await?;                      // durable; true the first time only
db.nack("billing", batch[1].id, None);                      // again after the backoff
let stuck = db.claim("billing", "worker-2", min_idle, 100); // take over idle deliveries
```

| `SubConfig` | Default | |
|---|---|---|
| `filter` | all keys | `Key` or `Prefix` |
| `ack_wait` | 30 s | unacked this long → delivered again |
| `max_inflight` | 1000 | per shard |
| `max_deliveries` | 5 | then the event goes to the DLQ |
| `backoff` | 1 s, 5 s, 30 s, 5 min | delay after the n-th nack without a delay (last repeats) |
| `ordered_per_key` | false | one event in flight per key; later events of the shard wait |
| `deliver` | `All` | `All` (oldest retained), `New`, `From(time)`: retained events that **fired** at or after `time` (compared with `fired_at`, not the due time) |

- **Frontend defaults differ:** HTTP (`POST /v1/subs`), RESP (`KT.SUB.CREATE`)
  and `kivy-time subs create` default to `new`; pass `deliver: "all"` / `--all` for
  the oldest retained event. `All` is the default only for the Rust `SubConfig`.
- **Rules:** names are 1 to 256 bytes; `ack_wait`, `max_inflight` and
  `max_deliveries` must be greater than 0 (`INVALID_ARGUMENT`).

- Several consumers can fetch from one subscription (a consumer group); each
  event is in flight with one consumer at a time.
- **At least once.** Receivers deduplicate on the event id. An ack is durable
  before it returns, and `ack` returns `true` exactly once per event.
- Acks and subscription changes (create, delete, DLQ replay or purge) are
  always written with `group` durability, whatever `[durability] default` is.
- Order: per key only with `ordered_per_key`; otherwise redelivery reorders.
  (With it, one busy key holds back the rest of its shard.)
- Only events with rev ≤ the shard's `durable_rev` are delivered, so no event
  is delivered for a write that a crash could undo.
- DLQ: `dlq(name)` lists, `dlq_apply(name, ids, Replay | Purge)` delivers
  again or drops.
- `sub_create` is idempotent with the same config; another config under the
  same name is a conflict. `sub_delete`, `subs()`, `sub_info(name)`.

**State.** Per shard, in the shard's state: the config, the ack floor (every
event up to it is done), acked events above it, the DLQ and replayed DLQ
events. In memory: the read cursor and the in-flight table (consumer,
deadline, delivery count). After a restart every unacked event is delivered
again with a count of 1. A reshard keeps subscription configs and drops their
acks and DLQ.

## Lateness

Measured on an i5-14400F, stock kernel, no tuning (`tests/scheduler.rs`,
release build):

| | p50 | p99 | max |
|---|---|---|---|
| 10k events at random ns over 5 s | 91 ns | 31 µs | 442 µs |

- A burst of 100,000 entries due at the same nanosecond: one fire decision
  (24 µs late), all events delivered 31 ms after the due time.
- p99 is the target (< 50 µs); max is reported, not promised. See
  docs/tuning.md.
