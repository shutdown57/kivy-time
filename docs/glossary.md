# Glossary

| Term | Meaning |
|---|---|
| **ack** | A consumer's confirmation that it handled a subscription event. Acked events are not delivered again. |
| **ack floor** | Per subscription: every event at or before it is done. Events above it are tracked one by one. |
| **ack wait** | How long a fetched event may stay unacked before it is delivered again (`ack_wait`, default 30 s). |
| **append** | Adding an entry to a history key. Fails with `CONFLICT` on a single key. |
| **backup** | A consistent cut of every shard, written by `kivy-time admin backup` while the server runs ([upgrade.md](upgrade.md#backups)). |
| **batch** | Several independent ops in one request. Each applies in its own shard; not atomic together. Also: the requests a shard writer takes from its queue at once. |
| **catch-up** | What a repeating key does about occurrences missed while the server was down: `one`, `all` or `skip`. |
| **cas** | Compare-and-set: a write that applies only if the key's `mod_rev` matches. `0` means "must not exist". |
| **claim** | Taking over an event another consumer fetched and did not ack ([events.md](events.md)). |
| **consumer** | A named reader of a durable subscription (`--consumer worker-1`). |
| **create_rev** | The shard revision that created a key. |
| **cursor** | A position in the event stream of every shard, used to resume a watch. SSE sends it as the `id:` line. |
| **DLQ** | Dead-letter queue: events a subscription gave up on after `max_deliveries`. They can be replayed or purged. |
| **due** | An entry whose time has come. Also the event type sent when it fires. |
| **durability mode** | When a write replies: `async` (after `write()`), `group` or `sync` (after an `fdatasync` covers it) ([durability.md](durability.md)). |
| **durable_rev** | The highest revision of a shard on stable storage. |
| **durable subscription** | A stored, named filter with at-least-once delivery, acks and a DLQ. It survives restarts. |
| **engine** | How keys are stored: `memory` (RAM plus WAL and snapshots) or `fjall` (an LSM tree on disk). |
| **entry** | One `(time, seq, value, state)` record of a key. |
| **entry id** | `time_ns:seq`, e.g. `1796644556190723078:0`. Addresses one entry. |
| **event** | The record emitted when an entry fires: key, time, value, `fired_at`, `late_by_ns`, and an id `shard-rev-idx`. |
| **event log** | Each shard's retained events, kept for `events.replay_window_secs` or while a subscription needs them. |
| **fire** | An entry reaching its time: it becomes `fired` and an event is emitted. |
| **flush lag** | `rev - durable_rev` of a shard: changes written but not yet synced. |
| **flusher** | The per-shard thread that runs `fdatasync` on the WAL. |
| **hash tag** | The `{...}` part of a key. When present, only it picks the shard ([sharding.md](sharding.md)). |
| **history key** | A key that keeps many entries (`mode: history`), trimmed by retention. |
| **hook** | A local command run for each event (`[[hooks]]`), with the event JSON on stdin. |
| **idempotency key** | An HTTP header that makes a retried write apply once ([http.md](http.md)). |
| **lagged** | A message telling a watcher that `n` events were dropped because it was too slow. |
| **late_by_ns** | How long after its time an entry fired. |
| **MANIFEST** | The file that records a data directory's format version, engine, features and shard count. |
| **memory budget** | `limits.memory_budget_bytes`: above this anonymous resident memory (`RssAnon`), writes that add data get `OVERLOADED`. |
| **mod_rev** | The shard revision that last changed a key. Used as its ETag and for `cas`. |
| **nack** | Giving an event back for redelivery, now or after a delay. |
| **next_due** | The pending entries that fire soonest (`kivy-time next`, `/v1/next`). |
| **op** | One operation: set, append, delete, repeat, defer, transaction and so on. |
| **pending** | An entry that will fire at its time. |
| **priority lane** | The scheduler's path into a shard writer: fires go before queued writes. |
| **quarantine** | `<data_dir>/quarantine/`: bytes recovery removed from the WAL. Never deleted automatically. |
| **repeat** | A schedule on a key (`every`, `calendar`, `weekdays`, cron). The key always holds its next occurrence. |
| **replay window** | How long fired events are kept for watch resume and new subscriptions. |
| **reset** | A message telling a watcher that events after its cursor were trimmed; the stream continues from now. |
| **reshard** | Changing a data directory's shard count, offline (`kivy-time admin reshard`). |
| **RESP** | The Redis protocol (RESP2/RESP3). kivy-time serves it when `[resp] listen` is set ([resp.md](resp.md)). |
| **retention** | A history key's `max_entries` and `max_age` limits, applied on writes, fires and periodic sweeps. |
| **rev** | A shard's revision: it increases by one for each op that changes state. |
| **scope** | What a token may do: `read`, `write` or `admin`, optionally limited to a key prefix ([security.md](security.md)). |
| **seq** | A per-key write counter. It tells apart entries with the same time. |
| **shard** | One partition of the data, with its own writer, flusher, WAL and snapshots. |
| **silent** | An entry written with a time at or before now. It never fires. |
| **single key** | A key that holds one entry (`mode: single`, the default). `set` replaces it. |
| **snapshot** | A file with a shard's whole state at a revision. Recovery loads it, then replays the WAL after it. |
| **token** | An HTTP or RESP credential, `kt_` plus 36 characters (tokens made before the rename start with `loop_` and still work). The server stores only its sha256. |
| **transaction** | Ops (with optional conditions) applied all or none, within one shard. |
| **value log (vlog)** | Files that hold large values outside RAM (memory engine). |
| **WAL** | Write-ahead log: each shard's append-only file of changes, replayed on recovery. |
| **watch** | A best-effort stream of events matching a filter (a key, or a prefix with `*`). |
| **webhook** | A signed HTTP POST to an endpoint for each event, retried with backoff ([webhooks.md](webhooks.md)). |
| **writer** | The per-shard thread that applies ops in batches, writes the WAL and publishes state. |
