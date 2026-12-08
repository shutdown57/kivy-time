# Sharding

A data directory is split into `N` shards. Each shard has its own writer
thread, flusher thread, WAL and snapshots, so writes to different shards run
in parallel.

## Choosing N

`storage.shards` is fixed when the data directory is created and saved in
`MANIFEST`. `0` (the default) means the CPU count for a new directory, and
whatever the directory already has otherwise. Starting with a different
non-zero count is refused; change it with `kivy-time admin reshard`.

## Routing

`shard = xxh3_64(hash_input(key), seed 0) % N`. This is part of the on-disk
format and never changes.

`hash_input` follows the Redis Cluster hash-tag rule: if the key contains `{`
and a later `}` with at least one character between them, only that part is
hashed. So `user:{42}:profile` and `user:{42}:sessions` are always in the same
shard. Only the first `{...}` counts, and `{}` (empty) is ignored:

| Key | Hashed |
|-----|--------|
| `{user1000}.following` | `user1000` |
| `foo{bar}{zap}` | `bar` |
| `foo{}{bar}` | the whole key |
| `foo{{bar}}zap` | `{bar` |

## Transactions

A transaction (and so a compare-and-set) must keep all its keys in one shard.
Otherwise it fails with `UNPROCESSABLE` and a `CROSS_SHARD` message. Use hash
tags for keys that change together.

A call with several independent ops may touch several shards; each op is
applied in its own shard, and they are not atomic together.

## Reads across shards

`get` and `history` go to the key's shard. `range`, `next_due` and `keys` read
every shard's current snapshot and merge the results:

- `range` is ordered by `(time, key, seq)`, `keys` by key. The page cursor is
  the last returned item, so it doesn't depend on shards or internal ids.
- Paging guarantee (like Redis `SCAN`): an entry that exists for the whole scan
  is returned exactly once. Entries written during the scan may or may not
  appear.
- Each shard's view is consistent in itself; different shards are not one
  point in time together.

## Resharding

```sh
kivy-time admin reshard --shards 16      # the server must be stopped
```

- `--data-dir` defaults to `server.data_dir` from the config.
- `--shards` must be at least 1 (`0` is refused).
- The memory engine only; a fjall directory is refused. To reshard fjall
  data: `admin backup`, `admin restore --engine memory`, reshard, start a
  server on it, `admin backup` again, then `admin restore --engine fjall`.
- Afterwards, set `storage.shards` to the new count or to `0`; another count
  refuses to start.
- Retained events, and each durable subscription's in-flight and acked state
  and DLQ, are per shard and are dropped. Subscriptions keep their config and
  start over from new events; saved watch cursors no longer apply. Drain
  subscriptions first if their backlog matters.

1. recovers every shard and splits the keys by the new routing
2. writes the new shards' snapshots into `reshard.tmp/` and reads them back
3. compares a checksum of every key and entry with the old data; on a
   mismatch, nothing changes
4. marks `reshard.tmp/` complete, then swaps it in with fsynced renames

A crash before step 4 leaves the old data untouched (the next start removes
`reshard.tmp/`). A crash during the swap is finished by the next start.
Revisions continue from the highest old shard revision.
