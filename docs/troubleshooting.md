# Troubleshooting

Symptoms, their cause, and what to do. Error codes are in
[errors.md](errors.md), CLI exit codes in [cli.md](cli.md#exit-codes), log
levels in [operations.md](operations.md#logging).

## The server does not start

| Message | Cause | Fix |
|---|---|---|
| `... is in use by another kivy-time server` (exit 1) | Another `kivy-time serve` holds `LOCK` in the data directory. | Stop it, or give this one another `server.data_dir`. |
| `invalid config: http.listen: 0.0.0.0:7170 is not a loopback address; add [[auth.tokens]] (see `kivy-time token create`) first` (exit 2) | A non-loopback HTTP or RESP listener with no tokens would be open to anyone. | `kivy-time token create --name NAME --scopes SCOPES`, paste the printed `[[auth.tokens]]` lines into the config ([security.md](security.md)). |
| `config: unknown field ...` (exit 2) | A misspelled or removed setting. Unknown keys are refused, never ignored. | Fix the name. `kivy-time config check FILE` checks a file without starting. Removed settings are in [upgrade.md](upgrade.md). |
| corruption in the middle of a WAL segment, naming the segment and offset | A bad record with valid records after it: not a torn write. | Run `kivy-time admin verify` (server stopped), then pick a recovery mode below. |
| a different shard count, or a newer format, in `MANIFEST` | The directory was made with other settings or a newer build. | Set `storage.shards = 0` (use what the directory has), or `kivy-time admin reshard`. Use the newer build. |

### Damaged WAL

Recovery handles a torn tail on its own. It copies the bytes to
`quarantine/`, zeroes them and logs a `warn`. For corruption in the middle,
choose what to keep:

```sh
kivy-time admin verify                                 # server stopped; exit 1 on damage
kivy-time serve --wal-recovery=point-in-time           # keep everything before the bad record
kivy-time serve --wal-recovery=skip-corrupted          # skip bad records; revisions may have gaps
```

Either mode writes a snapshot at once, so the next start is normal. Removed
bytes stay in `quarantine/` and are never deleted automatically. Taking a
backup of the directory first (`cp -a`) costs nothing. See
[durability.md](durability.md#recovery).

## After moving from loop

| Symptom | Cause | Fix |
|---|---|---|
| The server starts empty: keys are gone | The data is still in the old place: `~/.local/share/loop`, `/var/lib/private/loop` (system unit), `~/.local/state/loop` (user unit) or the `loop-data` Docker volume. | Stop the server and move the data ([upgrade.md](upgrade.md#moving-from-loop-to-kivy-time)), or point `server.data_dir` at it. |
| Settings are ignored; defaults apply | The config is still at `~/.config/loop/loop.toml` or `/etc/loop/loop.toml`, or environment variables still start with `LOOP_` (the CLI prints `warning: ignored LOOP_...`). | Move the files to `kivy-time/kivy-time.toml`; rename the variables to `KIVY_TIME_*`. |
| Redis clients get `unknown command 'loop.set'` | The commands are now `KT.*`. | Rename them in the client; pub/sub channels are `kt:due:<key>`. |

## Clients cannot connect

| Symptom | Cause | Fix |
|---|---|---|
| `error: connecting to PATH: ... No such file or directory` (exit 6) | No server at that socket, or the CLI looks in a different place. | Check `kivy-time serve` runs. The CLI uses `--socket`, then `$KIVY_TIME_SOCKET`, then `[unix] path`, then `$XDG_RUNTIME_DIR/kivy-time/kivy-time.sock`. With the system unit, the socket is `/run/kivy-time/kivy-time.sock`. |
| exit 5 on the socket | Your uid or gid is not allowed by `[unix]`. | Add it to `[unix] peer_uids` or set `peer_gid`. With neither set, only the server's own uid and root are allowed ([security.md](security.md)). |
| HTTP `401` | No token, or an unknown one. | Send `Authorization: Bearer kt_...`. Loopback listeners with no `[[auth.tokens]]` need none. |
| HTTP `403` | The token lacks the scope, or its scope's prefix (`read:jobs/`) doesn't cover the key. | Check the token's `scopes`. |
| RESP `-NOAUTH` / `-WRONGPASS` | Tokens are configured. | `AUTH <token>`, or `HELLO 3 AUTH default <token>`. |
| Browser blocked by CORS or the WebSocket `Origin` check | The page's origin is not allowed. | Add it to `http.allowed_origins`. |

## Writes fail or are slow

| Symptom | Cause | Fix |
|---|---|---|
| `OVERLOADED: over limits.memory_budget_bytes: only deletes, acks and reads until memory is freed` | The process's anonymous resident memory (`RssAnon`, metric `kivy_time_memory_anon_bytes`) is over `limits.memory_budget_bytes`. Ops that add data (`set`, `append`, repeats, imports) are refused; deletes, acks and reads still work. | Delete data, shorten retention (`max_entries`, `max_age`, `events.replay_window_secs`), raise the budget, or move to the fjall engine. |
| `OVERLOADED: max number of clients reached` / `too many requests in progress` | Connection or in-flight request limits (`[limits]`, `[http]`). A full shard queue does not fail: the request waits. | Retry with backoff (the Rust client's `retry`, `write_retry`), or raise the limit ([config.md](config.md)). |
| warn `writes stalled: durability.max_unflushed_bytes / max_unflushed_age_ms reached (the disk is behind)` | `async` writes are ahead of the disk by more than the limits allow. Writers wait for the flusher. | A faster disk or fewer writes. Raising `max_unflushed_age_ms` buys throughput with a longer power-loss window ([tuning.md](tuning.md)). |
| warn `slow WAL fdatasync (the disk is slow or busy)` | One `fdatasync` took 500 ms or more. | Check the disk (`iostat -x`), other I/O on it, and the filesystem ([tuning.md](tuning.md#filesystems)). |
| `UNAVAILABLE` on every write, reads fine | An `fdatasync` or WAL `write()` failed. After a failed fsync the shard stops for good. | Read the `error` log line. Fix the disk (space, I/O errors), then restart: recovery rebuilds from disk ([durability.md](durability.md#fsync-errors)). |
| `UNAVAILABLE` that goes away | `ENOSPC`: the batch was rolled back. | Free space. Writes work again without a restart. |
| `TOO_LARGE` | Key, value, batch or request over a limit. | The message names the limit. Limits are in [config.md](config.md). |
| `UNPROCESSABLE` ... `CROSS_SHARD` | A transaction or `cas` touches keys in more than one shard. | Give the keys a common `{tag}` ([sharding.md](sharding.md)). |
| `CONFLICT: key "..." is single; append needs a history key` | `append` to a single key. | `set KEY TIME --history` first, or use `set` ([concepts.md](concepts.md#single-and-history-keys)). |

The flush lag of each shard is `kivy_time_shard_rev - kivy_time_shard_durable_rev`.
Slow requests are logged at `warn` (target `kivy_time::slow`) once they pass
`log.slow_op_ms`; the time a long poll spends waiting is not counted.

## Fires are late or missing

| Symptom | Cause | Fix |
|---|---|---|
| warn `late fire` with `late_max_us` | A fire pass ran later than `scheduler.late_warn_threshold_us`. Usually the writer was blocked (fsync on btrfs) or the CPU was busy. | [tuning.md](tuning.md): CPU isolation, `spin_window_us`, filesystem. |
| warn `fired entries that were overdue at startup` | The server was down while entries came due. | Expected. `catch_up` (`one`, `all`, `skip`) decides how many fire ([events.md](events.md)). |
| an entry is `silent` and never fired | It was written with a time at or before now. | Send `fire: true` (HTTP), `FIRE` (RESP), or use a future time ([concepts.md](concepts.md#entries)). |
| a watcher misses events | Watches are best effort: a slow watcher gets `lagged` or is cut off; `reset` means the events after its cursor were trimmed. | Use a durable subscription for anything that must not be missed. Raise `events.subscriber_queue` or `events.replay_window_secs`. |
| a subscription event goes to the DLQ | It was delivered `max_deliveries` times without an ack. | `kivy-time subs dlq NAME`, fix the consumer, then replay the DLQ ([events.md](events.md)). |
| webhook deliveries fail | The receiver's response, TLS or signature check. | `kivy_time_deliveries_total{outcome}` and the `warn` lines name the endpoint. See [webhooks.md](webhooks.md). |

## Memory keeps growing

Every key and its entries are in RAM with the memory engine. So are retained
events (1 hour by default, longer while a durable subscription lags).

- `kivy-time admin stats` gives key, entry and pending counts.
- `kivy_time_events_retained` shows retained events per shard.
- A subscription nobody fetches keeps its events. Delete unused ones
  (`kivy-time subs delete NAME`).
- History keys without `max_entries` or `max_age` keep everything.
- Values of at least `storage.vlog_threshold_bytes` leave RAM at the next
  snapshot (`kivy-time admin snapshot`).
- Set `limits.memory_budget_bytes` so kivy-time refuses new data before the
  kernel's OOM killer acts.

## Getting more detail

```sh
kivy-time serve --set 'log.level="debug"'
kivy-time serve --set log.access_log=true          # one line per request
```

`systemctl reload kivy-time` (SIGHUP) applies a changed `log.level` without a
restart. `/v1/admin/config` shows the running configuration (secrets
redacted). When reporting a bug, include `kivy-time --version`, the
`kivy-time admin info` output and the log lines around the problem.
