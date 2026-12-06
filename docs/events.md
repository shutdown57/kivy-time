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
| `id` | `(shard, rev, idx)`: the `Fire` op's rev and the position in it. Unique; receivers deduplicate on it |
| `key`, `seq`, `time`, `value` | the entry; `time` is the occurrence's due time |
| `fired_at` | when the scheduler decided to fire (`CLOCK_REALTIME`) |
| `late_by_ns` | `fired_at - time` |
| `missed` | occurrences skipped or coalesced into this one |
| `delivery_count` | 1 for plain watch |

## Plain watch

`Db::subscribe(filter, queue, overflow)`: `Filter::Key` (exact) or
`Filter::Prefix`. Each subscriber has its own bounded queue; there is no
global broadcast and publishing never blocks. When a queue is full:
- `Disconnect` (default): the subscriber gets what is queued, then
  `Lagged(n)`, then the end
- `SkipAhead`: events are dropped; `Lagged(n)` comes before the next event

Dropping the `Subscription` unsubscribes. Plain watch is best effort: events
are routed when the `Fire` op is applied, before it is durable.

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
