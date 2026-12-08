# Benchmarks

## P3: in-memory engine, single writer (2026-12-06)

Machine: Intel Core i5-14400F (16 threads), Linux 7.3, Rust 1.99, release build. One engine, which is one shard: no WAL, no network.

```sh
cargo bench -p kivy-time-core --bench engine                         # 1M keys
KIVY_TIME_BENCH_KEYS=62500 cargo bench -p kivy-time-core --bench engine   # 1M keys spread over 16 shards
cargo bench -p kivy-time-core --bench memory
```

Keys are `key:%08d`; every entry is `Pending` (the worst case: each update also changes the `due` index). Lookups and updates use a fixed pseudo-random key order.

| Bench | 1M keys | 62.5K keys | Target |
|---|---|---|---|
| `get` (snapshot `load` + lookup) | 228 ns | 82 ns | < 1 µs ✓ |
| `keys` prefix, page of 100 | 1.7 µs | 1.5 µs | |
| `range` by time, page of 100 | 6.2 µs | 5.1 µs | |
| `next_due`, 100 | 5.6 µs | 4.6 µs | |
| random updates, batches of 1000 | 102K/s | 329K/s | 2–5M/s across shards: see below |
| history appends (1000 hot keys, `max_entries` 10) | 279K/s | 677K/s | |

### Write throughput

**Why writes cost what they do:** each batch is published as an immutable snapshot. The first write in a batch to any tree node copies that node (copy-on-write). So a random update copies one path in each tree it touches: `keys`, `by_time` and `due`. Smaller shards make each update cheaper in two ways: the trees are shallower, and a batch revisits the same nodes more often.

**What this means for the target:** the 2–5M/s target is across shards. At shard size (62.5K keys) one writer does 329K worst-case updates per second, so 16 shards give at most about 5.3M/s if nothing else competes for memory bandwidth. This is checked for real in P5 (sharding).

**Tried and rejected:** imbl's `small-chunks` feature made every number worse (updates −25%, appends −40%, memory +20%).

**Changed after measuring:**
- **`keys` index:** it became a hash map (foldhash, randomly seeded), and a separate ordered set now serves prefix scans. That ordered set changes only when a key is created or deleted. `get` went from 739 ns to 228 ns.
- **Updates:** they edit the key in place with `get_mut`, which takes one traversal instead of two.

**Not compared:** `rpds`. imbl meets the read target, and the write cost comes from copy-on-write itself, which `rpds` shares.

### Memory

| Entries | RSS | Per entry |
|---|---|---|
| 1M | 647 MiB | 678 B |
| 10M | 4261 MiB | 446 B |

This is with single keys, `Pending` entries, `Int` values and 12-byte keys. The 1M figure includes allocator growth, so 10M is the better estimate: about 450 B per entry, above the plan's rough 200–300 B estimate.

**Where it goes:**
- `KeyEntry`: 128 B, behind an `Arc`.
- The key string.
- Five index entries: `keys`, the ordered key set, `ids`, `by_time`, and `due` (pending only).

**Ways to shrink it, if needed:**
- Box `Mode` (32 B), which is mostly unused on single keys.
- Store `created`/`updated` as deltas.
- Intern short keys inline.
- Drop `ids` by resolving key IDs through a vector.

## P4: recovery

`cargo test --release -p kivy-time-core --test store recovery_speed -- --ignored --nocapture`

| Records replayed | Keys | Time | Rate |
|---|---|---|---|
| 1M (`Set`, no snapshot) | 100K | 375 ms | 2.66M records/s |

Target: ≥ 1M records/s. Replay applies into the writer's private state with
no publishing in between, so every update edits in place (no copy-on-write).
The whole WAL is read into memory one segment at a time (64 MiB each).

## P5: write throughput vs shards

Machine: Intel i5-14400F (6 performance cores with hyperthreading + 4
efficiency cores = 16 threads), SATA SSD, btrfs. Worst case: random updates
to 1M keys, every entry pending.

**The engine alone** (`cargo bench -p kivy-time-core --bench engine_par`), N
independent engines on N threads, no WAL:

| Ops per publish | 1 thread | 4 threads | 16 threads |
|---|---|---|---|
| 1,024 | 0.12M/s | 0.60M/s | 1.36M/s |
| 65,536 | 0.26M/s | 1.41M/s | 3.86M/s |

Copy-on-write is the cost: after a publish, the first change to each tree node
copies it. Random updates touch different nodes, so the copying is
memory-bound and is shared only by ops in the same batch. Larger batches
(more ops between publishes) help much more than more threads.

**The full write path** (`cargo bench -p kivy-time-core --bench shards`): 8 client
threads, 512 ops per call, 2,048 calls in flight per client, `async`:

| Shards | tmpfs | SSD (4M ops) | SSD (24M ops) |
|---|---|---|---|
| 1 | 0.56M/s | 0.46M/s | |
| 2 | 1.08M/s | 0.65M/s | |
| 4 | 1.96M/s | 1.31M/s | |
| 8 | 2.28M/s | 0.76M/s | 1.29M/s |
| 16 | 2.57M/s | 1.07M/s | 1.62M/s |

On tmpfs, scaling is linear to 4 shards (as many as there are free
performance cores next to the clients), then flattens as hyperthreads and
efficiency cores take over.

- Batches come from whatever is queued, so throughput depends on how much load
  is waiting: with 32 calls in flight per client, 16 shards reach only 0.95M/s.
  With 2,048, the writers take batches of tens of thousands of ops.
- Short SSD runs are noisy: opening 16 shards zero-fills two 64 MiB segments
  each (2 GiB) in the background while the benchmark runs.
- On disk, zero-filling new segments doubles the bytes written. Recycling old
  segments (the plan's alternative) would remove that; it needs recovery to
  treat stale bytes after the last valid frame as the end of the log.
- `group` mode measured 0.2M/s (1 shard) to 1.41M/s (8 shards) in the short runs.

The 2–5M/s target is reached on tmpfs at 16 shards with deep queues; on this
SSD the steady state is 1.6M/s.

## P7: scheduler lateness

Fire-decision lateness (`late_by_ns`), release build, stock kernel, no CPU
isolation (`cargo test --release -p kivy-time-core --test scheduler -- --ignored --nocapture`):

| | p50 | p99 | max |
|---|---|---|---|
| 1k events over 1 s | 86 ns | 47 µs | 443 µs |
| 10k events over 5 s | 91 ns | 31 µs | 442 µs |

100,000 entries due at the same nanosecond: one fire pass, 24 µs late; all
100k events delivered 31 ms after the due time (4 shards).

## P8: pipelining on one connection

`cargo bench -p kivy-time-client --bench pipeline`. Setup:

- one Unix socket connection
- 4096 requests in flight
- `async` durability, 16 shards, release build

| ops per request | ops/s | requests/s |
|---|---|---|
| 1 | 274k | 274k |
| 64 | 2.20M | 34k |

The 1M ops/s target is met only with batching (`Write` takes many ops).
With one op per request the cost is per request: client task, server task and
one `submit` each. Merging consecutive `Write` frames into one `submit` was
tried in P16 and didn't help (see "Plan targets (P16)").

## RESP: pipelined `KT.SET` (P11)

`cargo test --release -p kivy-time-server --test resp bench -- --ignored --nocapture`.
The server and the client run in one process on a 16-core desktop, with async
durability and 2,048,000 or more commands per run. The client counts replies without
parsing them. Set `B_CONNS` and `B_DEPTH` to change the load.

| Connections | Pipeline depth | ops/s |
|---|---|---|
| 32 | 16 | 0.77M |
| 32 | 64 | 1.04M |

Each pipelined run of writes from a connection becomes one `submit`, so the
cost is mostly per batch: deeper pipelines go past 1M ops/s, and `-P 16` does
not yet. `redis-benchmark` isn't installed here. With it the client would run in
a separate process, on cores the server doesn't use. Merging batches from
several connections into one `submit` (P16) is the next step.

## fjall vs memory engine (P12)

`cargo test --release -p kivy-time-core --test fjall bench -- --ignored --nocapture`:
4 shards, async durability, one client submitting 1000-op batches one after the
other, 100,000 keys with 100-byte values, 16-core desktop, tmpfs.

| Engine | ops/s |
|---|---|
| memory | 0.42M |
| fjall | 0.26M |

The first fjall version did 39k ops/s: every batch re-scanned the tombstones
that replaced entries leave at the head of the `due` index. Due scans now seek
from a lower bound kept in memory.

## WAL I/O: std vs io_uring (P12)

`KIVY_TIME_BENCH_DIR=<dir> cargo test --release -p kivy-time-core --features io-uring --test uring bench -- --ignored --nocapture`.
One shard on a SATA SSD (btrfs, WAL directory NOCOW), 40-byte values, two rounds.

| I/O | group commit (64-op batches, each waits for fsync) | async (1000-op batches) |
|---|---|---|
| std | 31k ops/s | 0.95–0.99M ops/s |
| io_uring | 31k ops/s | 0.93–0.96M ops/s |

There is no difference. Each operation still waits for its own completion,
and writes and syncs happen on different threads, so io_uring saves no
syscalls here. `storage.io_uring` stays off by default and std I/O is the
default build.

## RESP with a separate client (P16)

`valkey-benchmark` (same tool and options as `redis-benchmark`, from the
`valkey/valkey:8` image, `--network host`) against `kivy-time serve` with defaults
(16 shards, `async`), `KT.SET bench/__rand_int__ +1h VALUE x`, 100k keys:

| Connections × pipeline | Shards | ops/s |
|---|---|---|
| 32 × 16 | 16 | 0.44–0.47M (same with 1 or 4 client threads) |
| 128 × 16 | 16 | 0.47M |
| 512 × 16 | 16 | 0.55M (p50 9.7 ms) |
| 32 × 16 | 4 | 0.35M |
| 32 × 16 | 1 | 0.21M |

**Profile** (`samply`, `kernel.perf_event_paranoid=1`). The CPUs weren't the
limit: the I/O threads were about 19% busy and the shard writers about 33%.
The cap was **async backpressure on btrfs**. Under this load an fsync takes
longer than `durability.max_unflushed_age_ms` (100 ms), so writers stall until
the flusher catches up. Every run then lands within 1 ms of 443.8k ops/s,
whatever the code changes.

| Same benchmark (128 × 16, 16 shards) | ops/s |
|---|---|
| SSD (btrfs), defaults | 0.43–0.44M |
| SSD (btrfs), `max_unflushed_age_ms = 10000` | 0.57–0.70M |
| tmpfs | 0.70–0.75M |
| tmpfs, after the time-parse fast path below | 0.75–0.80M |

That stall is what `async` promises (at most `max_unflushed_age_ms` of
acknowledged writes lost on power failure), so it stays. Raising the limit
trades a longer loss window for throughput (tuning.md).

Where the CPU time goes on the RESP path:
- **Time parsing, 10%:** `+1h` used to fail six jiff parses, each allocating
  an error, before reaching the relative-time parser. `+…` and `in …` are now
  tried as relative times first, worth 5–13% on tmpfs.
- **The JSON detour:** RESP commands become the HTTP JSON body and go through
  the same `write_op`. For small writes, it costs much less than the earlier
  estimate of 25%: building the body is 0.18 µs and the reply 0.29 µs of the
  10.5 µs of server CPU per `KT.SET` (see "JSON" below).
- **glibc malloc lock contention, about 10%:** the mimalloc build is 4–10%
  faster.
- The rest is socket syscalls, tokio, and the fan-out of each pipeline to up
  to 16 shards.

The 1M target at `-P 16` is not met (0.80M on tmpfs). Tried and dropped:
letting the flusher batch `async`-only fsyncs (`flush_interval_ms` 1 vs 10)
made no difference.

`examples/shell/redis-cli.sh` passes with `valkey-cli` standing in for `redis-cli`.

## JSON (P16c)

`taskset -c 2-11 cargo bench -p kivy-time-server --bench json` (micro) and
`valkey-benchmark` (valkey/valkey:8, 128 conns × `-P 16`, 4 client threads on
CPUs 10–15) against `kivy-time serve` (CPUs 0–9, data dir on tmpfs). The server's CPU
per op comes from `/proc/PID/stat` (utime + stime) across each run.

| Workload | ops/s before → after | server CPU per op before → after |
|---|---|---|
| `KT.SET k +1h VALUE x` | 726k → 726k | 10.5 → 10.5 µs |
| `KT.SET k +1h TYPE json VALUE <1 KB object>` | 181k → 200k | 50 → 44.5 µs |

| Micro bench | Before | After |
|---|---|---|
| `parse_value`, 4 KB JSON (HTTP body and RESP `TYPE json`) | 20.4 µs | 5.1 µs |
| `parse_value`, 1 KB | 5.6 µs | 1.5 µs |
| RESP write reply (`Put`, RESP3) | 289 ns | 185 ns |
| `hex`, 1 KB (bytes values in JSON and RESP) | 24 µs | 0.95 µs |

The changes:
- **A JSON value is parsed once.** It used to be parsed, re-serialized, then
  checked again by `Value::json`. `serde_json::value::to_raw_value` keeps the
  same canonical bytes (sorted keys, compact) without the second parse.
- **RESP write replies are written directly** (`W::result`) instead of
  through a `serde_json::Value`. The bytes are identical, numbers past
  `i64::MAX` included.
- **`hex`** uses a lookup table instead of a `format!` per byte.

**SIMD JSON was measured and not adopted.** simd-json 0.19 (AVX2, picked at
runtime) against serde_json, building `serde_json::Value` (what canonical
storage and output need):

| Input | 100 B | 1 KB | 4 KB | 64 KB |
|---|---|---|---|---|
| value (RESP `TYPE json`, stored JSON read back) | +37% slower | +11% | +8% | +6% |
| HTTP write body (`WriteBody`) | +25% slower | +2% | −2% | −2% |

- The time goes into allocating the tree's nodes, not into scanning bytes,
  which is the only part SIMD speeds up. simd-json's own tape types would be
  faster, but they don't give serde_json's sorted, last-wins objects, so stored
  bytes would change.
- sonic-rs needs `-C target-cpu=native` (no runtime detection), which the
  portable release binaries can't use.
- simdutf8 is 8× faster than `std` at 1 KB and equal at ≤ 64 B. RESP
  arguments are mostly small, and at 1 KB it would save about 0.4 µs of a
  44 µs op, so it isn't used either.

**Tried and dropped:** building the RESP write's `WriteBody` without the
intermediate `serde_json::Map`. No measurable change (176 vs 184 ns, within
run-to-run noise).

**Not done:**
- **Serializing each fired event once for all subscribers.** Each subscriber
  pays about 1.2 µs per event, or 79 µs for a 4 KB JSON value, because the
  stored value is parsed and re-serialized. Sharing one serialization across
  connections needs a cross-thread cache; no end-to-end fan-out benchmark has
  been run to justify it.
- **Copying the stored JSON text straight into responses.** Values written
  over the Unix socket are stored as the client sent them, not in canonical
  form, so the output bytes would change.

## Round-trip latency (P16)

`cargo test --release -p kivy-time-cli --test latency -- --ignored --nocapture`:
the real `kivy-time serve`, 10,000 keys, one `get` at a time, random keys, idle machine.

| Path | p50 | p99 | p99.9 | Target (p99) |
|---|---|---|---|---|
| Unix socket (`kivy-time-client`) | 8.5 µs | 21.6 µs | 59 µs | < 30 µs |
| HTTP/1.1 keep-alive | 19.5 µs | 49.2 µs | 124 µs | < 200 µs |

## Plan targets (P16)

| Target | Result | Section |
|---|---|---|
| socket get < 30 µs p99 | 21.6 µs | Round-trip latency |
| HTTP get < 200 µs p99 | 49.2 µs | Round-trip latency |
| async writes 2–5M/s | 2.57M/s tmpfs, 1.6M/s SATA SSD | P5 |
| group-commit writes ≥ 500k/s | 1.41M/s (8 shards) | P5 |
| RESP ≥ 1M/s (`redis-benchmark -P 16`) | **not met:** 0.44M/s on btrfs (capped by async backpressure), 0.80M/s on tmpfs; 1.04M/s in-process at `-P 64` | RESP with a separate client |
| fire lateness p99 < 50 µs | 31–47 µs (tmpfs, no write load) | P7 |
| recovery ≥ 1M records/s | 2.66M/s | P4 |

One op per socket request stays at about 270k ops/s. Merging the writes
pipelined on a connection into one submit was tried in P16: about 50 requests
shared each submit, and throughput didn't move (264–267k before, 265–275k
after), so the cost is per request (tasks, framing, the response channel), not
per submit. The change was dropped. Finding the real cost needs a profiler
(`perf` isn't installed on the bench machine).

## Soak and chaos (P16)

`KIVY_TIME_SOAK_SECS=900 cargo test --release -p kivy-time-cli --test soak -- --ignored --nocapture`.

**`soak_steady`:** the real server (4 shards, 4 MiB segments, fired events kept
60 s). Four writers do `group` writes over 8,000 keys (every fifth write
schedules a fire 1 s ahead), with one watch, one durable subscription
(fetch + ack), and socket and HTTP reads. RSS, fds and the server's own
`kivy_time_entries` / `kivy_time_events_retained` are sampled every 5 s.

| Run | Writes | RSS | fds |
|---|---|---|---|
| 15 min, glibc malloc | 718k | 26 → 41 MiB, slow climb | 30, flat |
| 14 min, `--features mimalloc` | 675k | 49 → 54–58 MiB, flat after 5 min | 30, flat |

Entries (8,000) and retained events (about 9.5k) stay flat in both runs.
A jemalloc heap profile of the glibc build's workload shows the live heap
growing 263 KB over 8 minutes (normal copy-on-write churn), so the glibc
climb is allocator retention, not a leak. The Docker image uses
mimalloc. Under this load, get p99 is 100–200 µs on the socket and
0.2–0.4 ms over HTTP (a new HTTP connection per request).

With the default 1-hour replay window, RSS grows by about 330 bytes per
retained fired event until the window or `events.replay_max_events` caps it.

**`soak_sigkill`:** the same writers while the server is SIGKILLed every
0.5–3 s and restarted. After each restart, every key must hold at least its
last acknowledged value. 5 minutes: more than 120 kills, no acknowledged write
lost. (`crates/kivy-time-core/tests/crash.rs` covers the same at the store level.)

**ENOSPC** (`tests/chaos/enospc.sh`, no root: a 48 MiB tmpfs in a user + mount
namespace). 300 KB values until the disk is full:

- Failing writes return `UNAVAILABLE: WAL write failed: No space left on device`.
- The server stays up, and writes to shards that still have room keep succeeding.
- After moving the data to a bigger filesystem and restarting, all 166
  acknowledged writes are there, and new writes work.

**Power loss** (`tests/chaos/lazyfs.sh`, also a CI job). LazyFS 0.3.1 runs
in a container (`/dev/fuse`, not a VM) under the data directory. One writer
issues sequential `kivy-time set` calls for 1–3 s, then the server is SIGKILLed,
`lazyfs::clear-cache` drops every byte that wasn't fsynced, and the server
restarts. 5 runs per case:

| Engine | `group` | `async` |
|---|---|---|
| memory | 5/5, no acknowledged write lost | 5/5, nothing lost |
| memory + vlog (5 KB values) | 5/5, no acknowledged write lost | 5/5, nothing lost |
| fjall | 5/5, no acknowledged write lost | 5/5, nothing lost |

Recovery was clean every time, and the keys were always a contiguous prefix
of the writes. A self-check first confirms that the fault drops unsynced
data and keeps fsynced data. A mutant WAL that skipped `fdatasync` failed
every memory and vlog case: everything was lost, against 150–900 acknowledged
writes. `async` lost nothing here because one sequential writer never gets
ahead of the flusher; the check allows up to 100 ms of writes.

**Not run:** a slow disk needs `dm-delay` (root).
