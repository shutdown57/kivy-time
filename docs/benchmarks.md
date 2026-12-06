# Benchmarks

## P3: in-memory engine, single writer (2026-12-06)

Machine: Intel Core i5-14400F (16 threads), Linux 7.3, Rust 1.99, release build. One engine, which is one shard: no WAL, no network.

```sh
cargo bench -p loop-core --bench engine                         # 1M keys
LOOP_BENCH_KEYS=62500 cargo bench -p loop-core --bench engine   # 1M keys spread over 16 shards
cargo bench -p loop-core --bench memory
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

`cargo test --release -p loop-core --test store recovery_speed -- --ignored --nocapture`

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

**The engine alone** (`cargo bench -p loop-core --bench engine_par`), N
independent engines on N threads, no WAL:

| Ops per publish | 1 thread | 4 threads | 16 threads |
|---|---|---|---|
| 1,024 | 0.12M/s | 0.60M/s | 1.36M/s |
| 65,536 | 0.26M/s | 1.41M/s | 3.86M/s |

Copy-on-write is the cost: after a publish, the first change to each tree node
copies it. Random updates touch different nodes, so the copying is
memory-bound and is shared only by ops in the same batch. Larger batches
(more ops between publishes) help much more than more threads.

**The full write path** (`cargo bench -p loop-core --bench shards`): 8 client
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
isolation (`cargo test --release -p loop-core --test scheduler -- --ignored --nocapture`):

| | p50 | p99 | max |
|---|---|---|---|
| 1k events over 1 s | 86 ns | 47 µs | 443 µs |
| 10k events over 5 s | 91 ns | 31 µs | 442 µs |

100,000 entries due at the same nanosecond: one fire pass, 24 µs late; all
100k events delivered 31 ms after the due time (4 shards).

## P8: pipelining on one connection

`cargo bench -p loop-client --bench pipeline`. Setup:

- one Unix socket connection
- 4096 requests in flight
- `async` durability, 16 shards, release build

| ops per request | ops/s | requests/s |
|---|---|---|
| 1 | 274k | 274k |
| 64 | 2.20M | 34k |

The 1M ops/s target is met only with batching (`Write` takes many ops).
With one op per request the cost is per request: client task, server task and
one `submit` each. The planned fix (P16) is for the server to merge
consecutive `Write` frames from a connection into one `submit`.

## RESP: pipelined `LOOP.SET` (P11)

`cargo test --release -p loop-server --test resp bench -- --ignored --nocapture`.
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

`cargo test --release -p loop-core --test fjall bench -- --ignored --nocapture`:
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

`LOOP_BENCH_DIR=<dir> cargo test --release -p loop-core --features io-uring --test uring bench -- --ignored --nocapture`.
One shard on a SATA SSD (btrfs, WAL directory NOCOW), 40-byte values, two rounds.

| I/O | group commit (64-op batches, each waits for fsync) | async (1000-op batches) |
|---|---|---|
| std | 31k ops/s | 0.95–0.99M ops/s |
| io_uring | 31k ops/s | 0.93–0.96M ops/s |

There is no difference. Each operation still waits for its own completion,
and writes and syncs happen on different threads, so io_uring saves no
syscalls here. `storage.io_uring` stays off by default and std I/O is the
default build.
