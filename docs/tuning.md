# Tuning

Settings and system choices that change latency, throughput and memory.
Every number here comes from [benchmarks.md](benchmarks.md).

## Scheduler

`[scheduler]` settings:

| Setting | Default | |
|---|---|---|
| `spin_window_us` | 20 | the timer goes off this early; the rest is a busy spin on the clock |
| `cpu` | unset | pin the scheduler thread to this CPU |
| `late_warn_threshold_us` | 1000 | a fire pass later than this logs a warning |
| `catch_up_default` | `one` | startup policy for entries without their own |
| `realtime_priority` | unset | **not applied yet**: logs a warning |

The scheduler sets its timer slack to 1 ns (`PR_SET_TIMERSLACK`).

For lower and steadier lateness on Linux:
- isolate a CPU for the scheduler: `isolcpus=domain,managed_irq,N nohz_full=N
  rcu_nocbs=N`, keep interrupts off it (`irqaffinity=`), then set `cpu = N`
- a larger `spin_window_us` hides timer wake-up jitter at the cost of CPU time
- `SCHED_FIFO` (once supported): since Linux 6.12 the fair server reserves
  time for normal tasks on each CPU, so a spinning FIFO task on a shared CPU
  is throttled; use it on an isolated CPU
- PREEMPT_RT (mainline since 6.12) bounds the worst case further

## Filesystems

Fire decisions are made on the shard's writer thread, so anything that blocks
the writer makes fires late. On **btrfs**, a `pwrite` to a file waits while
another thread `fdatasync`s that same file (even with NOCOW): measured here,
p99.9 0.9 ms, up to 8.5 ms, and up to tens of ms in the scheduler tests; a
write to a different file never waits. The WAL flusher syncs the segment the
writer is appending to, so with durable writes running, fires on btrfs can be
late by an fsync. This hasn't been measured on ext4 or xfs yet; if fire
lateness matters, check your filesystem with the scheduler benchmark
([benchmarks.md](benchmarks.md), P7) under write load.

kivy-time sets NOCOW on the WAL directory on btrfs ([durability.md](durability.md#btrfs)).
Only tmpfs, and btrfs on a SATA SSD, have been benchmarked.

## Write throughput

- **Shards.** Writes to different shards run in parallel. `async` writes
  scaled linearly to 4 shards on tmpfs, then flattened as hyperthreads took
  over. More shards than free cores gives little ([sharding.md](sharding.md)).
- **Batching.** A writer takes everything queued as one batch, so throughput
  rises with requests in flight: pipeline on the socket or RESP, or send
  batches.
- **mimalloc.** The `mimalloc` build is 4–10% faster.
- **Durability.** A `group` write waits for an fsync, but one fsync covers
  every write before it, so concurrent `group` writers share it.

`async` write throughput on btrfs is often set by fsync speed: when the
oldest unsynced write is older than `durability.max_unflushed_age_ms`
(100 ms), writers wait for the flusher. In the RESP benchmark (docs/benchmarks.md)
that capped a SATA SSD at 0.44M ops/s; 10 s allowed 0.57–0.70M. The
setting is the power-loss window for `async` writes, so raise it only if
losing that much is acceptable.

## Memory

With the memory engine, every key and entry is in RAM: about 450 B per
entry, plus value bytes. Retained events cost about 330 B each.

- **`limits.memory_budget_bytes`** (`0` = off). The server reads its
  anonymous resident memory (`RssAnon`) every 100 ms. While it is over the
  budget, ops that add data (`set`, `append`, repeats, imports) fail with
  `OVERLOADED`. Deletes, acks
  and reads still work. Set it below what the machine or cgroup can give,
  with room for allocator slack.
- **`storage.vlog_threshold_bytes`.** Values at least this large leave RAM
  at the next snapshot and are read from disk when needed.
- **`events.replay_window_secs`** (3600) and **`events.replay_max_events`**
  bound retained events. A durable subscription that falls behind keeps its
  events beyond both.
- **History retention.** `max_entries` and `max_age` on history keys.
- **The fjall engine** keeps keys on disk, for data larger than RAM, at
  lower throughput.

## Retention sweep

`storage.retention_sweep_secs` (60) sets how often each shard drops history
entries past their key's `max_age` and trims retained events. Without the
sweep, both happen only when the shard is written or fires, so an idle
shard keeps them. A shorter interval frees memory sooner. A sweep that
changes something is a write: it goes through the WAL and bumps the
affected keys' `mod_rev`. `0` turns it off.

## Other platforms

Other platforms use a plain condvar sleep (announced at startup); clock
changes are noticed only at the next wake-up.
