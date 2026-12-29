# Operations

## Metrics

Prometheus metrics, in the text format:

- **`/metrics`.** No token needed while `[http] metrics_public = true` (the default). With `false`, the route is gone (404).
- **`/v1/admin/metrics`.** The same metrics, behind the `admin` scope.
- **When off.** With `[metrics] enabled = false`, both answer 404.
- **Sampling.** Shard gauges are read at each scrape, so they are as fresh as the scrape.
- **Naming.** Names use the `kivy_time_` prefix and base units (seconds, bytes); counters end in `_total`. Labels never contain key names.

| Metric | Type | Labels | Meaning |
|---|---|---|---|
| `kivy_time_build_info` | gauge | `version` | Build information; the value is always 1. |
| `kivy_time_start_time_seconds` | gauge | | Process start time in seconds since the Unix epoch. |
| `kivy_time_deliveries_total` | counter | `kind`, `target`, `outcome` | Webhook and hook delivery attempts by outcome (ok, failed, dead = sent to the DLQ, gone = 410). |
| `kivy_time_shard_rev` | gauge | `shard` | The shard's revision: one per changing op, so its rate is the write rate. |
| `kivy_time_shard_durable_rev` | gauge | `shard` | The shard's highest revision on stable storage; rev minus this is the flush lag. |
| `kivy_time_keys` | gauge | `shard` | Keys in the shard. |
| `kivy_time_entries` | gauge | `shard` | Entries in the shard. |
| `kivy_time_pending_entries` | gauge | `shard` | Pending (not yet fired) entries in the shard. |
| `kivy_time_events_retained` | gauge | `shard` | Events retained in the shard's log (for replay and subscriptions). |
| `kivy_time_memory_anon_bytes` | gauge | | Anonymous resident memory of the process (`RssAnon`), what `limits.memory_budget_bytes` is checked against. |
| `kivy_time_memory_over_budget` | gauge | | 1 while over `limits.memory_budget_bytes` (writes that add data get `OVERLOADED`), else 0. |

### Alerts

Prometheus rules for the conditions that need a person. Tune the thresholds
to your load.

```yaml
groups:
  - name: kivy-time
    rules:
      - alert: KivyTimeDown
        expr: up{job="kivy-time"} == 0
        for: 1m
      # A shard writes but never syncs: its fsync failed and it stopped.
      - alert: KivyTimeShardNotSyncing
        expr: rate(kivy_time_shard_rev[5m]) > 0 and rate(kivy_time_shard_durable_rev[5m]) == 0
        for: 2m
      # The disk is behind; `async` writes are near the stall limits.
      - alert: KivyTimeFlushLag
        expr: max by (shard) (kivy_time_shard_rev - kivy_time_shard_durable_rev) > 100000
        for: 5m
      # Pending entries keep growing: fires don't keep up, or keys are never cleaned up.
      - alert: KivyTimePendingGrowing
        expr: delta(sum(kivy_time_pending_entries)[1h:5m]) > 1e6
      # Retained events pile up: usually a durable subscription nobody acks.
      - alert: KivyTimeEventsRetained
        expr: sum(kivy_time_events_retained) > 5e6
        for: 15m
      - alert: KivyTimeDeadDeliveries
        expr: increase(kivy_time_deliveries_total{outcome="dead"}[15m]) > 0
      # Over the memory budget: writes that add data are refused. /health and
      # /ready stay up on purpose, so deletes and acks can free memory.
      - alert: KivyTimeOverMemoryBudget
        expr: kivy_time_memory_over_budget == 1
        for: 1m
```

The process itself: watch `kivy_time_memory_anon_bytes` against
`limits.memory_budget_bytes`, and disk space under the data directory.
Startup memory does not grow with the WAL's preallocated size: recovery
keeps only the written part of each segment in memory. Fire lateness and slow requests are logged,
not exported as metrics (see below).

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
- **Access log:** off unless `log.access_log = true`. Target `kivy_time::access`, at `info`: one line per HTTP request (method, path, status, µs, token name, request id) and per Unix-socket request (op, peer uid, µs).
- **Slow requests:** target `kivy_time::slow`, at `warn`, for requests that take at least `log.slow_op_ms` (100 ms; `0` = off). Watch streams, and the time a long poll (`subs/{name}/read` with `wait`) spends waiting, are not counted.
- **WAL warnings,** each at most once every 10 s per shard:
  - `writes stalled: durability.max_unflushed_bytes / max_unflushed_age_ms reached (the disk is behind)`
  - `slow WAL fdatasync (the disk is slow or busy)`: one fsync took 500 ms or more.
- **Late fires:** `late fire` with `late_max_us`, when a fire pass is later than `scheduler.late_warn_threshold_us`.

## Backups

`kivy-time admin backup DIR` writes a consistent cut of every shard while the server runs. The directory must be new, and the server writes it, so its user needs write access to the parent. A daily routine:

```sh
d=/var/lib/kivy-time/backup-$(date +%F)          # the system unit can write under its state directory
kivy-time admin backup "$d" && mv "$d" /srv/backups/kivy-time/
find /srv/backups/kivy-time -maxdepth 1 -name 'backup-*' -mtime +14 -exec rm -r {} +
```

- **Check backups** by restoring them: `kivy-time admin restore DIR --data-dir /tmp/check` verifies every file and the content checksum, then `kivy-time admin verify --data-dir /tmp/check`.
- **Restore** and engine or shard-count changes are in [upgrade.md](upgrade.md).
- **Filesystem snapshots** of a running server are not consistent across shards. Use `admin backup`, or stop the server first.

## Capacity planning

| Resource | What drives it | Numbers ([benchmarks.md](benchmarks.md)) |
|---|---|---|
| RAM (memory engine) | Entries, values, retained events | About 450 B per entry (10M single `int` entries: 4.2 GiB RSS), plus value bytes below `storage.vlog_threshold_bytes`. About 330 B per retained event. |
| RAM (fjall) | Cache, in-memory overlay | Data larger than RAM; 0.26M vs 0.42M ops/s for memory in the same test |
| Disk | WAL, 2 snapshots, value log | WAL segments are 64 MiB each and zero-filled ahead, so each shard holds at least two. Snapshot size follows the data. A backup needs space for one more snapshot set. |
| CPU | Shard writers, frontends | One writer thread per shard. On the benchmark machine, `async` writes scale to about 4 shards on tmpfs (1.96M ops/s), then flatten. |
| Disk speed | `group` / `sync` writes, `async` stalls | Each shard's flusher fsyncs its own WAL. `async` throughput on a SATA SSD was capped at 0.44M ops/s by the 100 ms unflushed-age limit ([tuning.md](tuning.md)). |

Set `limits.memory_budget_bytes` below the memory you can give kivy-time, so it refuses new data before the OOM killer acts. It counts anonymous memory (`RssAnon`) only: page cache and file pages can be reclaimed, so they don't count.

## systemd

`packaging/systemd/kivy-time.service` (system) and `kivy-time-user.service` (user):

- `Type=notify`: kivy-time sends `READY=1` once every shard has recovered and the listeners are up. `systemctl start` returns then.
- Data in `StateDirectory` (`/var/lib/kivy-time`, or `~/.local/state/kivy-time` for the user unit), the socket in `RuntimeDirectory` (`/run/kivy-time/kivy-time.sock`). kivy-time finds both from systemd's environment, with no config needed.
- `systemctl reload` sends SIGHUP (log filter, tokens). `stop` sends SIGTERM: in-flight writes finish and are flushed.
- The system unit runs as a `DynamicUser` with an empty capability set and a `@system-service` syscall filter.
  - `systemd-analyze security kivy-time.service` scores it **1.1 (OK)**. What remains is inherent: it opens network sockets.
  - Hooks run under the same sandbox.
- **io_uring:** the syscall filter blocks it. With `storage.io_uring = true`, uncomment the `io_uring_*` line, or kivy-time falls back to std I/O with a warning.
- **Checked:** the user unit under `systemctl --user`, with a write, `restart`, then a read of the same data.
- **No `kivy-time.socket`:** socket activation would need inherited file descriptors, which means `unsafe`, banned in this codebase. A restart briefly refuses connections; the clients' retry and `Resume` cover that.

## Docker

`Dockerfile`: a static musl build with mimalloc, running as non-root (uid 65532). The last stage, `distroless` (on `distroless/static`), is the default; `--target alpine` builds the Alpine variant. Base images are pinned by digest and bumped by Dependabot.

- **Paths:** data and the socket are in the `/data` volume. `/etc/kivy-time/kivy-time.toml` is read if you mount one.
- **HTTP:** to publish it, listen on `0.0.0.0` inside the container. kivy-time refuses a non-loopback listener without `[[auth.tokens]]`; see `packaging/compose/kivy-time.toml.example`.
- **Health check:** `HEALTHCHECK` runs `kivy-time health` over the socket.
- **io_uring:** Docker's default seccomp profile blocks it, so with `storage.io_uring = true` kivy-time logs a warning and uses std I/O. Allowing it needs a custom seccomp profile.
- **Monitoring:** `packaging/compose/` runs kivy-time with Prometheus (scraping `/metrics`) and Grafana, with a provisioned "kivy-time" dashboard: writes per second, flush lag and pending entries per shard, and deliveries by outcome.
- **Images:** `.github/workflows/docker.yml` builds both variants for amd64 and arm64 on native runners. Each image must pass `packaging/docker-smoke.sh` (health check, socket and token-guarded HTTP, clean SIGTERM stop) and a Trivy scan (no fixable high or critical CVEs) before the multi-arch tags are published on ghcr.io: for each release, and as `edge` for each push to `main` that touches the image (tags in [install.md](install.md#docker)). Pull requests that touch the image build and test it without pushing. Run the smoke test locally with `packaging/docker-smoke.sh <image>`.
- **Security refresh:** every Wednesday the workflow scans the published `latest` and `alpine` images. If either has a fixable high or critical CVE, it rebuilds the latest release's source with the `Dockerfile` on `main`, whose base images Dependabot keeps current, and moves `latest`, `alpine` and `X.Y`, never `X.Y.Z`. If the rebuild still has the CVE, the run fails: merge the pending Dependabot PR, or release a patch if it is in a crate. To run it now: `gh workflow run docker.yml` (`-f force=true` rebuilds even if clean; `--ref <branch>` is a dry run). GitHub disables scheduled workflows after 60 days without repository activity; re-enable it in the Actions tab.
- **Supply chain:** every image carries BuildKit SBOM and provenance attestations (`docker buildx imagetools inspect ghcr.io/shutdown57/kivy-time:X.Y.Z --format '{{ json .Provenance }}'`) and a GitHub artifact attestation: `gh attestation verify oci://ghcr.io/shutdown57/kivy-time:X.Y.Z --owner shutdown57`. The binary is built with `cargo auditable`, so scanners and the SBOM see its crates.
