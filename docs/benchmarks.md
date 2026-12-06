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
