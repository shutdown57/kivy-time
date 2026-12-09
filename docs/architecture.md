# Architecture

How kivy-time is built, for contributors. The data model is in
[concepts.md](concepts.md), on-disk details in [durability.md](durability.md).

## Crates

| Crate | Role |
|---|---|
| `kivy-time-core` | Storage engine, time, schedules, scheduler, events and subscriptions. No networking. `Db` is usable on its own (`examples/rust/embedded.rs`). |
| `kivy-time-proto` | The Unix-socket wire protocol: frames, requests, responses, error codes ([protocol.md](protocol.md)). Reuses `kivy-time-core`'s binary codec. |
| `kivy-time-server` | Configuration, logging, metrics, and the frontends: Unix socket, HTTP/SSE/WebSocket, RESP, webhooks and hooks. |
| `kivy-time-client` | Async Rust client over the socket ([sdk.md](sdk.md)). |
| `kivy-time-cli` | The `kivy-time` binary: `serve` plus every client and admin command. |

The workspace denies `unsafe`. System calls go through `rustix`.

## The picture

```mermaid
flowchart LR
  subgraph clients
    CLI[kivy-time CLI / kivy-time-client]
    H[HTTP / SSE / WS]
    R[Redis clients]
  end
  CLI -- Unix socket --> U[unix.rs]
  H --> HT[http/]
  R --> RE[resp/]
  RE -- "KT.* via the HTTP router" --> HT
  U --> DB
  HT --> DB
  RE -- "SET/GET/Z*" --> DB
  subgraph DB[Db: N shards]
    direction TB
    W[writer thread] --> WAL[(WAL segments)]
    W --> PUB[published snapshot]
    F[flusher thread] -- fdatasync --> WAL
    S[snapshot job] --> SNAP[(snapshots, vlog)]
  end
  SCH[scheduler thread] -- "Fire op (priority lane)" --> W
  W -- events --> EV[event log + router]
  EV --> U & HT & RE
  EV --> WH[webhooks / hooks]
```

## Shards

A data directory has `N` shards (`storage.shards`, fixed at creation).

- **Routing.** A key's shard is `xxh3_64(hash_input(key)) % N`, where
  `hash_input` is the `{tag}` part if there is one, like Redis Cluster
  ([sharding.md](sharding.md)). The routing is part of the on-disk format
  (`router.rs`).
- **What a shard owns:**
  - a **writer thread**, fed by a bounded tokio channel (`queue`, 8192
    requests)
  - a **flusher thread**
  - its **WAL**, **snapshots** and **value log**
  - its state: keys, the time index, the retained event log and its durable
    subscriptions
- **No locks between shards.** Writes to different shards run in parallel.
  Reads load the shard's last published snapshot and never block the writer.
- **Cross-shard ops.** A transaction must stay in one shard. A batch is
  split by shard, and each part is sent to its shard (`Db::submit`).

## Life of a write

1. **Frontend.** The frontend parses the request into `Op`s
   (`kivy-time-core/src/entry.rs`) and calls `Db::submit`. `submit` routes each op
   to its shard (`Db::route`). While the process is over
   `limits.memory_budget_bytes`, `route` refuses ops that add data with
   `OVERLOADED`.
2. **Batch.** The shard's writer takes whatever is queued, up to
   `batch_max` (4096) requests, as one batch.
3. **Apply and encode.** For each op, the writer applies it to its working
   state, built on `imbl` persistent collections. If the op changed
   something, the writer gives it the next revision and encodes it as one
   WAL frame. A transaction is one frame.
4. **Write.** The frames are `write()`n into the current WAL segment, which
   was zero-filled ahead of time. If the write fails, the whole batch is
   rolled back and fails with `UNAVAILABLE`.
5. **Publish.** The new state is published with an O(1) clone through
   `ArcSwap`. Only then do replies go out, so a reply always follows the
   publish (read-your-writes).
6. **Durability.** `async` callers are answered at this point. `group` and
   `sync` callers wait until `durable_rev` reaches their revision.
7. **Flush.** The flusher thread runs `fdatasync` whenever unsynced data
   exists, then advances `durable_rev`. Writes that land during an fsync are
   covered by the next one: group commit without a timer. Writers stall
   while too much is unsynced (`max_unflushed_bytes`, `max_unflushed_age_ms`).
   The stall is logged (`writes stalled`), at most every 10 s.

[durability.md](durability.md) covers the guarantees per mode, fsync errors
(the shard stops; never retried) and recovery.

## Snapshots and the value log

A snapshot is written on a background thread from an O(1) copy of the state.

- **When.** Every `snapshot_interval_secs`, or after `snapshot_wal_bytes`
  of WAL.
- **What it frees.** Once a new snapshot is durable, older snapshots beyond
  `snapshots_keep` and the WAL segments they cover are deleted.
- **Large values.** With the memory engine, values of at least
  `vlog_threshold_bytes` move into value-log segments at snapshot time. RAM
  then holds a pointer instead of the value (`vlog.rs`).
- **Recovery.** A shard loads its newest valid snapshot, then replays the
  WAL after it (`store.rs`).

## The fjall engine

With `storage.engine = "fjall"`, keys and the time index live in a
[fjall](https://github.com/fjall-rs/fjall) LSM tree under `fjall/`, with an
in-memory overlay. The rest is the same as the memory engine: shards,
revisions, the event log and subscriptions. WAL and snapshot settings do
nothing with fjall. Both engines go through the `KeyTable` / `IdxTable`
traits in `engine.rs`.

## Life of a fire

1. **Wait.** One scheduler thread serves all shards (`scheduler.rs`). It
   peeks the earliest pending time of each shard. It arms a `timerfd`
   (`CLOCK_REALTIME`, absolute, cancelled when the clock is set)
   `spin_window_us` early, and waits in `epoll` on that timer and on an
   `eventfd` that writers signal when an earlier entry arrives.
2. **Spin.** It spins on the clock for the last stretch, then takes
   everything due in every shard.
3. **Fire.** Each shard with due entries gets one `Fire` op through the
   writer's priority lane. The writer applies it like any op, so it is in
   the WAL and recovery replays it.
4. **Record.** Applying `Fire` marks entries `fired`, moves repeats to their
   next occurrence and appends events to the shard's retained event log. It
   then advances the durable subscriptions' floors and trims events every
   subscription is done with.
5. **Route.** The scheduler hands the events to the router (`events.rs`). The
   router keeps an exact-key map plus prefixes, and gives each watcher its
   own bounded queue.
6. **Deliver.** Durable subscriptions read the retained log through
   `fetch`/`ack`. Webhooks and hook commands are durable subscriptions
   driven by delivery tasks in `kivy-time-server/src/webhooks/`.

A late fire pass (over `late_warn_threshold_us`) is logged.
[tuning.md](tuning.md) covers CPU isolation and filesystem effects.

## Frontends

All frontends run on one tokio runtime (threads named `kt-io`) in
`kivy-time serve` (`serve.rs`).

| Frontend | Code | Notes |
|---|---|---|
| Unix socket | `unix.rs` | Binary frames, pipelined requests, credit-based flow control for watches. Access by peer credentials, not tokens. |
| HTTP | `http/` | axum. Bearer tokens with scopes, idempotency keys, SSE, WebSocket, OpenAPI (`docs/openapi.json` is generated and checked by a test). |
| RESP | `resp/` | RESP2/RESP3. Plain Redis commands go straight to `Db`; pipelined `SET`/`KT.SET`/`KT.APPEND` are batched per pipeline. Other `KT.*` commands are turned into HTTP requests and run through the HTTP router in-process, so they share its auth, limits and timeouts. |
| Webhooks, hooks | `webhooks/`, `hooks.rs` | Each endpoint or hook is a durable subscription. Delivery tasks POST signed requests (or run the command) and ack, nack or dead-letter. |

Background tasks in `serve.rs` and `db.rs`:

- the memory-budget sampler (`RssAnon` every 100 ms)
- the periodic retention sweep (`Op::RetentionSweep` per shard)
- metrics, sampled on each scrape
- SIGHUP reload: log filter, tokens and TLS certificates

## Where to look

| Question | File |
|---|---|
| What an op does | `kivy-time-core/src/engine.rs` (`write`, `put`, `fire`, `sweep`) |
| Ops and their encoding | `entry.rs`, `codec.rs` |
| WAL, flusher, stalls | `wal.rs` |
| Recovery, snapshots | `store.rs`, `snapshot.rs` |
| Scheduling math | `schedule/` |
| Subscriptions | `subs.rs` |
| Config keys and validation | `kivy-time-server/src/config.rs` |
| Every HTTP route | `kivy-time-server/src/http/routes.rs` |
| Every RESP command | `kivy-time-server/src/resp/cmds.rs` |

Tests and tooling: [testing.md](testing.md).
