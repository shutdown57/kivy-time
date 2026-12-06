# Durability

How loop stores data on disk, what each durability mode promises, and what
happens when the disk misbehaves.

## Layout

```text
<data_dir>/
  LOCK                      flock'd by the running server
  MANIFEST                  JSON: format version, feature flags, shard count, hash
  quarantine/               bytes removed by recovery (never deleted automatically)
  shard-<i>/wal/<seq>.log   write-ahead log segments (64 MiB, zero-filled)
  shard-<i>/snap/<rev>.snap snapshots (2 kept)
```

## Write path

For every batch, the shard writer:

1. applies the ops in memory, without making them visible
2. encodes each op that changed state as one WAL frame (a transaction is one frame)
3. `write()`s the frames into the current segment
4. publishes the new state to readers and replies

A failed `write()` (ENOSPC, EIO) rolls the batch back: every op in it fails
with `UNAVAILABLE`, readers never see it, and the bytes that may have reached
the page cache are overwritten with zeros. Writes succeed again once space
returns.

A separate flusher thread per shard runs `fdatasync` whenever there is unsynced
data and advances `durable_rev`. Writes that land during an fsync are covered
by the next one, so fsyncs pipeline with writes (group commit without a timer).

When a segment is full, the writer fsyncs it before switching to the next one,
which a background thread has already created and zero-filled. So after a
power loss, a torn record can only be in the last segment.

## Durability modes

| Mode | Reply after | Lost on process crash | Lost on power loss |
|------|-------------|----------------------|--------------------|
| `async` | `write()` | nothing | up to `max_unflushed_age` (100 ms) |
| `group` | `fdatasync` covering the batch | nothing | nothing |
| `sync` | same as `group` (for now) | nothing | nothing |

Under `async`, writers stall while more than `max_unflushed_bytes` (64 MiB) or
data older than `max_unflushed_age` is unsynced, which bounds the loss window.

## fsync errors

An `fdatasync` error is never retried (after a failed fsync, Linux may have
dropped the dirty pages and a retry can falsely succeed). The shard stops:
pending `group`/`sync` waiters fail, and every later write fails with
`UNAVAILABLE`. Reads keep working. Restart the server; recovery rebuilds the
state from disk. Under `async`, readers may have seen writes that recovery
won't contain.

## Snapshots

Taken every `snapshot_interval_secs` or after `snapshot_wal_bytes` of WAL, on a
background thread, from an O(1) copy of the state.

Format: file header, CRC32C'd chunks of key records, footer
`{rev, next_id, count, xxh3}`. A file counts only with a valid footer. Written
as tmp file → fsync → rename → directory fsync. After a new snapshot is
durable, older snapshots beyond the newest 2 are deleted, then WAL segments
that only hold revisions covered by the oldest kept snapshot.

`sync_file_range` is not used; add it if snapshot writeback causes latency spikes.

## Recovery

1. take `LOCK`; check `MANIFEST` (unknown incompatible features, newer format
   or a different shard count refuse to start)
2. load the newest snapshot that passes all checks, else the older one
3. replay WAL frames after the snapshot rev; revisions must be continuous
4. a bad record:
   - **torn tail**: no valid record follows it. Its bytes are copied to
     `quarantine/` and zeroed in the segment; a `warn` is logged.
   - **corruption in the middle**: valid records follow. loop refuses to start
     and names the segment and offset, unless started with
     - `--wal-recovery=point-in-time`: keep everything before the bad record,
       quarantine the rest
     - `--wal-recovery=skip-corrupted`: skip bad records and continue
       (revisions may have gaps)

     Either mode writes a snapshot right away, so the next start is normal.

Frames carry the segment's random salt in their CRC, so stale bytes from a
previous use of a file or from another segment never validate.

Replay runs at about 2.7M records/s (release build, see benchmarks.md).

## btrfs

When the WAL directory is created on btrfs (detected with `statfs`), loop sets
NOCOW on it (`chattr +C`), as systemd-journald does, so WAL files aren't
copy-on-write. Snapshot files keep CoW. A btrfs snapshot or reflink of the
directory makes the files CoW again until they are rewritten. If NOCOW can't be
set, loop logs a warning and continues.

## Checking a data directory

`loop admin verify [--data-dir DIR]` checks every snapshot and WAL checksum
without changing anything. The server must be stopped (it takes `LOCK`).
`WARN` lines are things the next start repairs (a torn tail); `ERROR` lines
make it exit with status 1.

## Tests

- SIGKILL: the writer process is killed at random moments, 200 runs each for
  `group` and `async` (`LOOP_CRASH_RUNS=200`; CI runs 40). No acknowledged
  write is lost, and the recovered state is always an exact prefix of the
  workload. SIGKILL keeps the page cache, so this covers process crashes only.
- Failpoints (`--features failpoints`): ENOSPC on write, EIO on fsync after
  earlier successes, failures on snapshot rename, directory fsync and WAL unlink.
- Corruption: torn tail, bit flip in the middle (refuse / point-in-time /
  skip-corrupted), damaged newest snapshot.
- Not yet: power-loss tests with LazyFS (not installed on the build machine).
