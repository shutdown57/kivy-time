# Operations

## Metrics

Prometheus metrics, served at `/metrics` once the HTTP API exists (P9). Names use the `loop_` prefix and base units (seconds, bytes); counters end in `_total`. Labels never contain key names.

| Metric | Type | Labels | Meaning |
|---|---|---|---|
| `loop_build_info` | gauge | `version` | Build information; the value is always 1. |
| `loop_start_time_seconds` | gauge | | Process start time in seconds since the Unix epoch. |
| `loop_deliveries_total` | counter | `kind`, `target`, `outcome` | Webhook and hook delivery attempts by outcome (ok, failed, dead = sent to the DLQ, gone = 410). |

## Logging

Configured in `[log]` (see [config.md](config.md)). `RUST_LOG` overrides `log.level`.

| Level | What it covers |
|---|---|
| `error` | WAL write/fsync failure (shard stopped), snapshot failure, corruption detected, webhook dead-letter, panic |
| `warn` | backpressure stalls, slow fsync, late events, retries, auth failures, settings that need a restart, catch-up, missing realtime capability, io_uring fallback, btrfs without NOCOW |
| `info` | startup (version, config summary, filesystem type), listeners, recovery stats, snapshot/compaction/backup, reload, shutdown |
| `debug` | request summaries, batch/flush timings, scheduler wakeups, deliveries |
| `trace` | frames, WAL encoding, values (cut short) |

- **`text` format** is colored only on a terminal, and never when `NO_COLOR` is set.
- **`json` format** writes one object per line: `timestamp` (RFC 3339, nanoseconds), `level`, `target`, `message`, the event's fields, and the current `span`.
- **Panics** are logged at `error` with target `panic` before the default panic message.
