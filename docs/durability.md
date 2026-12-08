# Durability

How kivy-time stores data on disk, what each durability mode promises, and what
happens when the disk misbehaves.

## Layout

```text
<data_dir>/
  LOCK                      flock'd by the running server
  MANIFEST                  JSON: format version, feature flags, shard count, engine, hash
  quarantine/               bytes removed by recovery (never deleted automatically)
  shard-<i>/wal/<seq>.log   write-ahead log segments (64 MiB, zero-filled)
  shard-<i>/snap/<rev>.snap snapshots (2 kept)
  shard-<i>/snap/<rev>.segs value-log segments that snapshot references
  shard-<i>/vlog/<seg>.vlog value log: large values (memory engine)
  fjall/                    the fjall engine's database (storage.engine = "fjall")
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

The default mode is `[durability] default`; a request can ask for another.

Two `warn` logs show a disk that can't keep up, each at most once every 10 s:

- `writes stalled: ...`: a writer hit the `async` limits above.
- `slow WAL fdatasync`: one took 500 ms or more.

## fsync errors

An `fdatasync` error is never retried (after a failed fsync, Linux may have
dropped the dirty pages and a retry can falsely succeed). The shard stops:
pending `group`/`sync` waiters fail, and every later write fails with
`UNAVAILABLE`. Reads keep working. Restart the server; recovery rebuilds the
state from disk. Under `async`, readers may have seen writes that recovery
won't contain.

## Snapshots

Taken every `snapshot_interval_secs` or after `snapshot_wal_bytes` of WAL, on a
background thread, from an O(1) copy of the state. `kivy-time admin snapshot` takes
one on every shard now.

Format: file header, CRC32C'd chunks of key records, footer
`{rev, next_id, count, xxh3}`. A file counts only with a valid footer. Written
as tmp file → fsync → rename → directory fsync. After a new snapshot is
durable, older snapshots beyond the newest `snapshots_keep` (2) are deleted, then WAL segments
that only hold revisions covered by the oldest kept snapshot.

`sync_file_range` is not used; add it if snapshot writeback causes latency spikes.

## Recovery

1. take `LOCK`; check `MANIFEST` (see [Format versions](#format-versions);
   another engine or a different non-zero `storage.shards` also refuse to
   start)
2. load the newest snapshot that passes all checks, else the older one
3. replay WAL frames after the snapshot rev; revisions must be continuous
4. a bad record:
   - **torn tail**: no valid record follows it. Its bytes are copied to
     `quarantine/` and zeroed in the segment; a `warn` is logged.
   - **corruption in the middle**: valid records follow. kivy-time refuses to start
     and names the segment and offset, unless started with
     - `--wal-recovery=point-in-time`: keep everything before the bad record,
       quarantine the rest
     - `--wal-recovery=skip-corrupted`: skip bad records and continue
       (revisions may have gaps)

     Either mode writes a snapshot right away, so the next start is normal.
     The default is `--wal-recovery=strict`, which refuses.

Frames carry the segment's random salt in their CRC, so stale bytes from a
previous use of a file or from another segment never validate.

Replay runs at about 2.7M records/s (release build, see benchmarks.md).

## btrfs

When the WAL directory is created on btrfs (detected with `statfs`), kivy-time sets
NOCOW on it (`chattr +C`), as systemd-journald does, so WAL files aren't
copy-on-write. Snapshot files keep CoW. A btrfs snapshot or reflink of the
directory makes the files CoW again until they are rewritten. If NOCOW can't be
set, kivy-time logs a warning and continues.

## Checking a data directory

`kivy-time admin verify [--data-dir DIR]` checks every snapshot and WAL checksum.
It changes no data; like any open, it finishes an interrupted reshard and
records `last_writer_version` in `MANIFEST`. On a fjall directory it opens every shard and
reads back every key record and index entry (fjall checks block checksums),
and compares the key count with the shard's own. The server must be stopped (it takes `LOCK`).
`WARN` lines are things the next start repairs (a torn tail); `ERROR` lines
make it exit with status 1.

## Value log

With the memory engine, entry values of at least `storage.vlog_threshold_bytes` (4 KiB) leave RAM:

- **Writing:** a large value is first written inside the WAL like any other, so one fsync covers it.
- **Moving:** when a snapshot is written, large values move into a new segment `vlog/<seg>.vlog`, which is fsynced before the snapshot. The snapshot stores pointers `(segment, offset, length, crc32c)`. When the snapshot is done, the in-memory entries swap their value for the same pointer.
- **Reading:** reads resolve pointers with `pread`, through a 64 MiB cache per shard. Reads and events always carry the value itself.
  - A read that fails or fails its checksum stops that reader, or the shard's writer when an entry fires. The log is written once and fsynced, so that means a damaged disk.
  - `get` on a history key reads all of its moved values. Read long histories page by page.
- **Garbage collection:** in the same snapshot job, the live values of any segment less than half live are copied into the new segment.
- **Deleting:** a segment is deleted when no retained snapshot lists it in its `.segs` file. Backups don't refer to segments: they inline values.

Moving a value changes no revision and writes no WAL record. Recovery gives the same state: the snapshot's pointers plus the WAL's inline values. `kivy-time admin reshard` inlines values.

## Retention

Entries past a history key's `max_age` or `max_entries`, and retained events
past `[events]` limits, are removed when the shard writes or fires, and on a
periodic sweep every `[storage] retention_sweep_secs` (60 s; `0` turns it
off). The sweep is applied by each shard's writer like a write, so it is in
the WAL. With the fjall engine a sweep reads every key.

## Backup and restore

`kivy-time admin backup DIR` (or `POST /v1/admin/backup`) runs while the server is live:

1. **Cut:** every shard writer finishes its current batch, takes an O(1) view of its state and waits at a barrier until all shards have one. Writes pause for about as long as the longest batch. The cut is consistent: if a write was acknowledged before another one began, a backup holding the second also holds the first, on any shard.
2. **Write:** each shard's view goes into `DIR/shard-<i>/snap/<rev>.snap`, in the snapshot format, with value-log values inlined. Then `DIR/BACKUP.json` is written, last. A backup without `BACKUP.json` is incomplete.

`BACKUP.json`:

| Field | Meaning |
|---|---|
| `format_version` | Data format (now 1) |
| `version` | The kivy-time version that wrote it |
| `engine` | `memory` or `fjall`, the server's engine |
| `shards` | Shard count |
| `revs` | Each shard's revision at the cut |
| `keys` | Key count |
| `checksum` | Content checksum of every key and entry; restore compares it |
| `files` | `[{path, bytes, xxh3}]` for every snapshot file |

`DIR` must be an absolute path that doesn't exist yet. The server process writes it, with mode 0600 files.

`kivy-time admin restore DIR --data-dir X [--engine memory|fjall]` runs offline:

1. checks every file against `BACKUP.json` and refuses a newer format
2. builds the data directory in `X.restore-tmp`, with the backup's engine or the one given (so it also moves data between engines)
3. reopens it and compares its content checksum with the backup's
4. fsyncs and renames it to `X`, which must not exist

Limits: a fjall shard is read into memory to write its backup, and restore reads each snapshot file whole.

## Format versions

`MANIFEST`:

```json
{
  "format_version": 1,
  "compat": [],
  "ro_compat": [],
  "incompat": [],
  "shards": 4,
  "engine": "memory",
  "hash": "xxh3_64/seed0",
  "last_writer_version": "0.1.0",
  "created": "2026-12-07T11:57:09.279494026Z"
}
```

Feature flags, as in ext4:

- `compat`: an older build may ignore the feature.
- `ro_compat`: an older build could open the directory read-only. kivy-time has no
  read-only mode, so an unknown `ro_compat` feature also refuses to start.
- `incompat`: an older build must refuse.

A build refuses a directory or backup with a newer `format_version` or an unknown incompatible feature, and names the version that last wrote it (`last_writer_version`, updated whenever a build opens the directory). No feature flags are defined yet. `crates/kivy-time-core/tests/fixtures/v1/` is a data directory written in format 1 (snapshot, value log, WAL to replay); every build must open it with the same content. When the format changes, the old fixture stays and a new one is added.

## The fjall engine

`storage.engine = "fjall"` keeps keys and the time indexes in a [fjall](https://docs.rs/fjall) LSM tree under `<data_dir>/fjall`, so the data can be larger than RAM. The engine is recorded in `MANIFEST`: a directory made with one engine won't open with the other.

- **Same semantics:** the write path is the memory engine's, run over an overlay of the keys a batch touches. A differential test checks that both engines give identical results and reads.
- **Atomic batches:** each batch is committed as one fjall `WriteBatch` covering keys, indexes, events, subscription state and the shard's revision. A failed commit rolls the batch back, as a failed WAL write does.
- **Durability:**
  - `async` replies after the commit, which has reached the OS: it survives a process crash.
  - `group` and `sync` wait for a flusher thread that calls `persist(SyncData)` on the journal.
  - fsync errors stop the shard, as with the WAL.
- **Large values:** fjall's own key-value separation (blob files) holds them, on the `keys` and `events` keyspaces.
- **In RAM:** retained events and subscription state (bounded by `[events]` retention), a lower bound for the next due time, and the keys of the current batch.
- **Startup:** fjall replays its journals, which are capped at 64 MiB.

Limits:

- A history key is one record, so each write rewrites all its entries. Prefer `max_entries` or `max_age` for long histories.
- A retention sweep reads every key.
- `kivy-time admin reshard` is memory-engine only. `admin snapshot` syncs the journal.
- Read errors on this engine are logged and read as missing. Writes fail instead.

## Tests

- SIGKILL: the writer process is killed at random moments, 200 runs each for
  `group` and `async` (`KIVY_TIME_CRASH_RUNS=200`; CI runs 40). No acknowledged
  write is lost, and the recovered state is always an exact prefix of the
  workload. SIGKILL keeps the page cache, so this covers process crashes only.
- Failpoints (`--features failpoints`): ENOSPC on write, EIO on fsync after
  earlier successes, failures on snapshot rename, directory fsync and WAL unlink.
- Corruption: torn tail, bit flip in the middle (refuse / point-in-time /
  skip-corrupted), damaged newest snapshot.
- Not yet: power-loss tests with LazyFS (not installed on the build machine).
